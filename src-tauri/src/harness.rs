// SPDX-License-Identifier: Apache-2.0
// harness.rs — model-agnostic persistence for the Personal Agent's chat thread.
//
// The thread is stored per conversation ('main' for now) as ordered message
// JSON rows keyed by the frontend message id. Every model that runs in the
// harness reads and writes the SAME thread — swapping models keeps the whole
// conversation, exactly like a person who was there all along. Schema v4;
// the table is also created lazily here (idempotent, additive, never
// destructive).

use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
use std::sync::{Mutex, MutexGuard, OnceLock};
use tauri::Manager;

static THREAD_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn thread_lock() -> Result<MutexGuard<'static, ()>, String> {
    THREAD_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .map_err(|_| "thread lock poisoned".to_string())
}

pub const MIGRATION_HARNESS_V4: &str = "
CREATE TABLE IF NOT EXISTS agent_thread_messages (
    conversation_id TEXT NOT NULL DEFAULT 'main',
    seq             INTEGER NOT NULL,
    message_id      TEXT NOT NULL,
    data_json       TEXT NOT NULL,
    PRIMARY KEY (conversation_id, seq)
);
";

pub const MIGRATION_HARNESS_V5: &str = "
CREATE TABLE IF NOT EXISTS agent_conversations (
    id          TEXT PRIMARY KEY,
    workspace   TEXT NOT NULL DEFAULT 'agent',
    title       TEXT NOT NULL DEFAULT 'New chat',
    pinned      INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_agent_conversations_ws ON agent_conversations(workspace, updated_at DESC);
";

pub const CONVERSATION: &str = "main";

#[derive(Debug, Clone, Serialize)]
pub struct ConversationSummary {
    pub id: String,
    pub workspace: String,
    pub title: String,
    pub pinned: bool,
    pub message_count: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let conn =
        Connection::open(dir.join("guild-foundry-ai.db")).map_err(|e| e.to_string())?;
    // The debounced thread saver races MCP/scheduler writers on this same
    // SQLite file; wait for the lock instead of failing (and losing) a save.
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(MIGRATION_HARNESS_V4)
        .map_err(|e| e.to_string())?;
    conn.execute_batch(MIGRATION_HARNESS_V5)
        .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn derive_title(messages: &[Value]) -> Option<String> {
    for m in messages {
        if m.get("role").and_then(|r| r.as_str()) == Some("user") {
            let text = m
                .get("text")
                .or_else(|| m.get("full"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if !text.is_empty() {
                let first_line = text.lines().next().unwrap_or(text).trim();
                let clipped: String = first_line.chars().take(52).collect();
                return Some(if first_line.chars().count() > 52 {
                    format!("{}…", clipped.trim_end())
                } else {
                    clipped
                });
            }
        }
    }
    None
}

fn workspace_for_id(conv_id: &str) -> &'static str {
    if conv_id == "projects" || conv_id.starts_with("projects-") {
        "projects"
    } else {
        "agent"
    }
}

/// Load the persisted thread in order (empty when nothing was saved yet).
#[tauri::command(rename_all = "snake_case")]
pub fn harness_thread_load(
    app: tauri::AppHandle,
    conversation_id: Option<String>,
) -> Result<Vec<Value>, String> {
    load_thread_unlocked(&app, conversation_id)
}

fn load_thread_unlocked(
    app: &tauri::AppHandle,
    conversation_id: Option<String>,
) -> Result<Vec<Value>, String> {
    let conv = conversation_id.unwrap_or_else(|| CONVERSATION.to_string());
    let conn = open_db(app)?;
    let mut stmt = conn
        .prepare(
            "SELECT data_json FROM agent_thread_messages WHERE conversation_id = ?1 ORDER BY seq ASC",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([conv], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows.flatten() {
        if let Ok(v) = serde_json::from_str::<Value>(&row) {
            out.push(v);
        }
    }
    Ok(out)
}

/// Replace the persisted thread with `messages` (transactional; an empty
/// array persists a cleared history).
#[tauri::command(rename_all = "snake_case")]
pub fn harness_thread_save(
    app: tauri::AppHandle,
    messages: Vec<Value>,
    conversation_id: Option<String>,
) -> Result<usize, String> {
    let _guard = thread_lock()?;
    save_thread_unlocked(&app, messages, conversation_id)
}

/// Serialize thread writes so the desktop's debounced saver and mobile/API
/// appends cannot clobber each other's read-modify-write.
pub fn append_thread_messages(
    app: &tauri::AppHandle,
    conversation_id: Option<String>,
    extra: Vec<Value>,
) -> Result<usize, String> {
    let _guard = thread_lock()?;
    let conv = conversation_id.unwrap_or_else(|| CONVERSATION.to_string());
    let existing = load_thread_unlocked(app, Some(conv.clone()))?;
    let mut merged = existing;
    merged.extend(extra);
    save_thread_unlocked(app, merged, Some(conv))
}

fn save_thread_unlocked(
    app: &tauri::AppHandle,
    messages: Vec<Value>,
    conversation_id: Option<String>,
) -> Result<usize, String> {
    let conv = conversation_id.unwrap_or_else(|| CONVERSATION.to_string());
    let mut conn = open_db(app)?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM agent_thread_messages WHERE conversation_id = ?1",
        [conv.as_str()],
    )
    .map_err(|e| e.to_string())?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO agent_thread_messages (conversation_id, seq, message_id, data_json)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(|e| e.to_string())?;
        for (i, m) in messages.iter().enumerate() {
            let id = m
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            stmt.execute(rusqlite::params![
                conv.as_str(),
                i as i64,
                id,
                m.to_string()
            ])
            .map_err(|e| e.to_string())?;
        }
    }
    let now = chrono::Utc::now().timestamp_millis();
    let ws = workspace_for_id(&conv);
    let auto_title = derive_title(&messages);
    tx.execute(
        "INSERT INTO agent_conversations (id, workspace, title, pinned, created_at, updated_at)
         VALUES (?1, ?2, ?3, 0, ?4, ?4)
         ON CONFLICT(id) DO UPDATE SET
            updated_at = excluded.updated_at,
            title = CASE
                WHEN agent_conversations.title IN ('New chat', '') AND ?5 IS NOT NULL THEN ?5
                ELSE agent_conversations.title
            END",
        rusqlite::params![
            conv.as_str(),
            ws,
            auto_title.as_deref().unwrap_or("New chat"),
            now,
            auto_title.as_deref(),
        ],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(messages.len())
}

/// Clear the persisted thread.
#[tauri::command(rename_all = "snake_case")]
pub fn harness_thread_clear(
    app: tauri::AppHandle,
    conversation_id: Option<String>,
) -> Result<(), String> {
    let _guard = thread_lock()?;
    let conv = conversation_id.unwrap_or_else(|| CONVERSATION.to_string());
    let conn = open_db(&app)?;
    conn.execute(
        "DELETE FROM agent_thread_messages WHERE conversation_id = ?1",
        [conv.as_str()],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "UPDATE agent_conversations SET title = 'New chat', updated_at = ?2 WHERE id = ?1",
        rusqlite::params![conv.as_str(), chrono::Utc::now().timestamp_millis()],
    );
    Ok(())
}

/// List conversations for a workspace ('agent' or 'projects'), pinned first then newest.
#[tauri::command(rename_all = "snake_case")]
pub fn harness_conversations_list(
    app: tauri::AppHandle,
    workspace: Option<String>,
) -> Result<Vec<ConversationSummary>, String> {
    let ws = workspace.unwrap_or_else(|| "agent".to_string());
    let default_id = if ws == "projects" { "projects" } else { CONVERSATION };
    let conn = open_db(&app)?;
    let now = chrono::Utc::now().timestamp_millis();
    // Ensure the default conversation exists so upgrades are seamless.
    let _ = conn.execute(
        "INSERT OR IGNORE INTO agent_conversations (id, workspace, title, pinned, created_at, updated_at)
         VALUES (?1, ?2, 'New chat', 0, ?3, ?3)",
        rusqlite::params![default_id, ws.as_str(), now],
    );
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.workspace, c.title, c.pinned, c.created_at, c.updated_at,
                    (SELECT COUNT(*) FROM agent_thread_messages m WHERE m.conversation_id = c.id) AS cnt
             FROM agent_conversations c
             WHERE c.workspace = ?1
             ORDER BY c.pinned DESC, c.updated_at DESC
             LIMIT 200",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([ws.as_str()], |r| {
            Ok(ConversationSummary {
                id: r.get(0)?,
                workspace: r.get(1)?,
                title: r.get(2)?,
                pinned: r.get::<_, i64>(3)? != 0,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
                message_count: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub fn harness_conversation_create(
    app: tauri::AppHandle,
    workspace: Option<String>,
    title: Option<String>,
) -> Result<ConversationSummary, String> {
    let ws = workspace.unwrap_or_else(|| "agent".to_string());
    let prefix = if ws == "projects" { "projects-" } else { "chat-" };
    let id = format!("{}{}", prefix, uuid::Uuid::new_v4().simple());
    let title = title
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "New chat".to_string());
    let now = chrono::Utc::now().timestamp_millis();
    let conn = open_db(&app)?;
    conn.execute(
        "INSERT INTO agent_conversations (id, workspace, title, pinned, created_at, updated_at)
         VALUES (?1, ?2, ?3, 0, ?4, ?4)",
        rusqlite::params![id, ws, title, now],
    )
    .map_err(|e| e.to_string())?;
    Ok(ConversationSummary {
        id,
        workspace: ws,
        title,
        pinned: false,
        message_count: 0,
        created_at: now,
        updated_at: now,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub fn harness_conversation_rename(
    app: tauri::AppHandle,
    conversation_id: String,
    title: String,
    pinned: Option<bool>,
) -> Result<(), String> {
    let title = title.trim().to_string();
    if title.is_empty() {
        return Err("conversation title cannot be empty".to_string());
    }
    let conn = open_db(&app)?;
    if let Some(p) = pinned {
        conn.execute(
            "UPDATE agent_conversations SET title = ?1, pinned = ?2 WHERE id = ?3",
            rusqlite::params![title, p as i64, conversation_id],
        )
        .map_err(|e| e.to_string())?;
    } else {
        conn.execute(
            "UPDATE agent_conversations SET title = ?1 WHERE id = ?2",
            rusqlite::params![title, conversation_id],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn harness_conversation_delete(
    app: tauri::AppHandle,
    conversation_id: String,
) -> Result<(), String> {
    let _guard = thread_lock()?;
    let conn = open_db(&app)?;
    conn.execute(
        "DELETE FROM agent_thread_messages WHERE conversation_id = ?1",
        [conversation_id.as_str()],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM agent_conversations WHERE id = ?1",
        [conversation_id.as_str()],
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.execute(
        "DELETE FROM suggestions WHERE conversation_id = ?1",
        [conversation_id.as_str()],
    );
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub fn harness_conversation_search(
    app: tauri::AppHandle,
    workspace: Option<String>,
    query: String,
) -> Result<Vec<ConversationSummary>, String> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return harness_conversations_list(app, workspace);
    }
    let ws = workspace.unwrap_or_else(|| "agent".to_string());
    let pattern = format!("%{}%", q.replace('%', "\\%").replace('_', "\\_"));
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT c.id, c.workspace, c.title, c.pinned, c.created_at, c.updated_at,
                    (SELECT COUNT(*) FROM agent_thread_messages m2 WHERE m2.conversation_id = c.id) AS cnt
             FROM agent_conversations c
             LEFT JOIN agent_thread_messages m ON m.conversation_id = c.id
             WHERE c.workspace = ?1
               AND (LOWER(c.title) LIKE ?2 ESCAPE '\\' OR LOWER(COALESCE(m.data_json,'')) LIKE ?2 ESCAPE '\\')
             ORDER BY c.pinned DESC, c.updated_at DESC
             LIMIT 100",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params![ws.as_str(), pattern], |r| {
            Ok(ConversationSummary {
                id: r.get(0)?,
                workspace: r.get(1)?,
                title: r.get(2)?,
                pinned: r.get::<_, i64>(3)? != 0,
                created_at: r.get(4)?,
                updated_at: r.get(5)?,
                message_count: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}
