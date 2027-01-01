// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Reusable Slash Skills & Playbooks (`skills_*`).
//
// Persists user-editable /slash skills in SQLite and seeds practical built-in
// skills on first run so the agent works out of the box with 1-key workflows.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use tauri::Manager;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentSkill {
    pub id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub prompt_template: String,
    pub builtin: bool,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SkillInput {
    pub id: Option<String>,
    pub slug: String,
    pub title: String,
    pub description: String,
    pub prompt_template: String,
}

const BUILTIN_SKILLS: &[(&str, &str, &str, &str)] = &[
    (
        "morning-brief",
        "Morning Brief",
        "Summarize unread emails, today's calendar events, and top priorities.",
        "Check my email inbox and today's calendar events (using email.list and calendar.gcal_events or calendar.list if connected). Summarize anything urgent, deadlines today, and a clear top-3 action list. If an account isn't connected yet, tell me which card in Connections to fill in.",
    ),
    (
        "libreoffice-doc",
        "Create LibreOffice Document",
        "Draft a document, spreadsheet, or slide deck and generate it with LibreOffice.",
        "Help me create a polished LibreOffice file using `system.libreoffice` (Writer .odt/.docx, Calc .ods/.xlsx, or Impress .odp/.pptx). Ask for any missing details if needed, then build the file cleanly and ask before opening it on my desktop. User request: {{input}}",
    ),
    (
        "clean-pc",
        "Audit & Clean Local PC",
        "Preview safe reclaimable caches/trash on this computer before asking to clean.",
        "Run `system.cleanup` with target='all' and apply=false first (read-only audit). Report exact reclaimable space by category and ask for my explicit approval before running apply=true to delete anything.",
    ),
    (
        "python-analyze",
        "Sandboxed Python Analysis",
        "Run Python in the Agent's Own Computer to analyze data, verify math, or plot charts.",
        "Use `code.run_python` inside your private sandbox computer to perform exact calculations, analyze any attached data, and save any matplotlib charts into `$GF_OUTPUT_DIR` as PNG files so I can view them directly. Task: {{input}}",
    ),
    (
        "call-assistant",
        "Place a Phone Call",
        "Draft a spoken phone script, confirm the number, and place the call via Twilio.",
        "Help me place an outbound phone call using `phone.call_start`. First confirm the E.164 phone number and the exact spoken message with me before executing the approval-gated call tool. Details: {{input}}",
    ),
    (
        "screen-help",
        "Inspect My Screen",
        "Capture the current desktop screen (with approval) and diagnose what's visible.",
        "Capture my current screen with `screen.capture` (asking my permission first), inspect the image carefully, and help with what is on screen. Focus: {{input}}",
    ),
    (
        "code-review",
        "Workspace Code Review",
        "Review git status/diff in the current project for bugs, security risks, and fixes.",
        "Inspect the current project with `git.status` and `git.diff`, check for logic bugs, security vulnerabilities, or missing edge cases, and report concrete line-by-line fixes. Focus: {{input}}",
    ),
];

fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let conn = Connection::open(dir.join("guild-foundry-ai.db")).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS agent_skills (
            id              TEXT PRIMARY KEY,
            slug            TEXT NOT NULL UNIQUE,
            title           TEXT NOT NULL,
            description     TEXT NOT NULL,
            prompt_template TEXT NOT NULL,
            builtin         INTEGER NOT NULL DEFAULT 0,
            updated_at      TEXT NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM agent_skills", [], |r| r.get(0))
        .unwrap_or(0);
    if count == 0 {
        let now = chrono::Utc::now().to_rfc3339();
        for (slug, title, desc, tmpl) in BUILTIN_SKILLS {
            let _ = conn.execute(
                "INSERT OR IGNORE INTO agent_skills (id, slug, title, description, prompt_template, builtin, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6)",
                params![Uuid::new_v4().to_string(), slug, title, desc, tmpl, now],
            );
        }
    }
    Ok(conn)
}

fn sanitize_slug(raw: &str) -> Result<String, String> {
    let slug: String = raw
        .trim()
        .trim_start_matches('/')
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() || slug.len() > 40 {
        return Err("skill slash command must be 1–40 letters/numbers/hyphens".to_string());
    }
    Ok(slug)
}

#[tauri::command]
pub fn skills_list(app: tauri::AppHandle) -> Result<Vec<AgentSkill>, String> {
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare("SELECT id, slug, title, description, prompt_template, builtin, updated_at FROM agent_skills ORDER BY builtin ASC, slug ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(AgentSkill {
                id: r.get(0)?,
                slug: r.get(1)?,
                title: r.get(2)?,
                description: r.get(3)?,
                prompt_template: r.get(4)?,
                builtin: r.get::<_, i64>(5)? != 0,
                updated_at: r.get(6)?,
            })
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[tauri::command]
pub fn skills_save(app: tauri::AppHandle, input: SkillInput) -> Result<AgentSkill, String> {
    let slug = sanitize_slug(&input.slug)?;
    let title = input.title.trim().to_string();
    let prompt_template = input.prompt_template.trim().to_string();
    if title.is_empty() || prompt_template.is_empty() {
        return Err("title and prompt_template are required".to_string());
    }
    let conn = open_db(&app)?;
    let now = chrono::Utc::now().to_rfc3339();
    let id = input
        .id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    conn.execute(
        "INSERT INTO agent_skills (id, slug, title, description, prompt_template, builtin, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
         ON CONFLICT(id) DO UPDATE SET
            slug = excluded.slug,
            title = excluded.title,
            description = excluded.description,
            prompt_template = excluded.prompt_template,
            updated_at = excluded.updated_at",
        params![id, slug, title, input.description.trim(), prompt_template, now],
    )
    .map_err(|e| format!("failed to save skill (duplicate slash name?): {}", e))?;

    Ok(AgentSkill {
        id,
        slug,
        title,
        description: input.description.trim().to_string(),
        prompt_template,
        builtin: false,
        updated_at: now,
    })
}

#[tauri::command]
pub fn skills_delete(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let conn = open_db(&app)?;
    conn.execute("DELETE FROM agent_skills WHERE id = ?1", params![id])
        .map_err(|e| e.to_string())?;
    Ok(())
}
