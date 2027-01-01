// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Local Document Vault (Offline RAG Knowledge Base).
//
// Lets users point Guild Foundry at any folder of PDFs, Markdown/Obsidian
// notes, LibreOffice docs, DOCX/XLSX/PPTX, or plain text files. Documents are
// extracted using `integrations::document::extract_text`, split into
// overlapping chunks with source/chunk provenance, optionally embedded offline
// via `gguf::embed_text`, and queried with hybrid cosine + keyword/TF scoring.
// Works out of the box immediately even without an embedding model loaded.

use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::HashSet;
use std::path::PathBuf;
use tauri::Manager;
use uuid::Uuid;
use walkdir::WalkDir;

const MAX_FILES_PER_FOLDER: usize = 600;
const CHUNK_CHARS: usize = 1200;
const CHUNK_OVERLAP: usize = 180;
const SUPPORTED_EXTS: &[&str] = &[
    "md", "markdown", "txt", "pdf", "docx", "odt", "xlsx", "ods", "pptx", "odp", "csv", "tsv",
    "json", "yaml", "yml", "toml", "html", "htm", "rtf", "rs", "ts", "tsx", "js", "py", "go",
    "java", "c", "cpp", "h", "sql",
];

#[derive(Debug, Clone, Serialize)]
pub struct RagCollection {
    pub id: String,
    pub name: String,
    pub folder_path: String,
    pub file_count: i64,
    pub chunk_count: i64,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RagHit {
    pub collection_id: String,
    pub collection_name: String,
    pub file_path: String,
    pub file_name: String,
    pub chunk_index: i64,
    pub citation: String,
    pub snippet: String,
    pub score: f64,
    pub semantic: bool,
}

fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let conn = Connection::open(dir.join("guild-foundry-ai.db")).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS rag_collections (
            id          TEXT PRIMARY KEY,
            name        TEXT NOT NULL,
            folder_path TEXT NOT NULL UNIQUE,
            file_count  INTEGER NOT NULL DEFAULT 0,
            chunk_count INTEGER NOT NULL DEFAULT 0,
            updated_at  TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS rag_chunks (
            id            TEXT PRIMARY KEY,
            collection_id TEXT NOT NULL,
            file_path     TEXT NOT NULL,
            file_name     TEXT NOT NULL,
            chunk_index   INTEGER NOT NULL,
            content       TEXT NOT NULL,
            embedding     BLOB,
            embed_model   TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_rag_chunks_col ON rag_chunks(collection_id);",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

fn chunk_text(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let step = CHUNK_CHARS.saturating_sub(CHUNK_OVERLAP).max(200);
    while start < chars.len() {
        let end = (start + CHUNK_CHARS).min(chars.len());
        let slice: String = chars[start..end].iter().collect();
        let trimmed = slice.trim();
        if !trimmed.is_empty() {
            chunks.push(trimmed.to_string());
        }
        if end >= chars.len() {
            break;
        }
        start += step;
    }
    chunks
}

fn encode_f32s(v: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len() * 4);
    for f in v {
        out.extend_from_slice(&f.to_le_bytes());
    }
    out
}

fn decode_f32s(bytes: &[u8]) -> Vec<f32> {
    if bytes.len() % 4 != 0 {
        return Vec::new();
    }
    bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    if a.is_empty() || a.len() != b.len() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let xf = *x as f64;
        let yf = *y as f64;
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    if na <= 0.0 || nb <= 0.0 {
        0.0
    } else {
        dot / (na.sqrt() * nb.sqrt())
    }
}

fn configured_embed_model(app: &tauri::AppHandle) -> Option<String> {
    crate::settings::settings_get(app.clone(), "memory.embed_model".to_string())
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty() && std::path::Path::new(s).is_file())
}

fn is_skipped_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "node_modules" | "target" | ".venv" | "venv" | "__pycache__" | "dist" | "build" | ".gf"
    )
}

fn index_folder_impl(
    app: &tauri::AppHandle,
    collection_id: &str,
    folder: &PathBuf,
) -> Result<(i64, i64), String> {
    let embed_model = configured_embed_model(app);
    let mut conn = open_db(app)?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute(
        "DELETE FROM rag_chunks WHERE collection_id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;

    let mut file_count = 0i64;
    let mut chunk_count = 0i64;

    let walker = WalkDir::new(folder)
        .max_depth(8)
        .into_iter()
        .filter_entry(|e| {
            if e.depth() == 0 {
                return true;
            }
            if e.file_type().is_dir() {
                let name = e.file_name().to_string_lossy();
                return !is_skipped_dir(&name);
            }
            true
        });

    for entry in walker.flatten() {
        if file_count as usize >= MAX_FILES_PER_FOLDER {
            break;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !SUPPORTED_EXTS.contains(&ext.as_str()) {
            continue;
        }
        if entry.metadata().map(|m| m.len()).unwrap_or(0) > 25 * 1024 * 1024 {
            continue;
        }

        let path_str = path.to_string_lossy().to_string();
        let extracted = match crate::integrations::document::extract_text(&path_str, Some(false)) {
            Ok(v) => v
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string(),
            Err(_) => continue,
        };
        let chunks = chunk_text(&extracted);
        if chunks.is_empty() {
            continue;
        }
        file_count += 1;
        let file_name = entry.file_name().to_string_lossy().to_string();

        for (idx, chunk) in chunks.into_iter().enumerate() {
            let (emb_blob, emb_model_str): (Option<Vec<u8>>, String) = match embed_model.as_deref() {
                Some(m) => match crate::gguf::embed_text(app, m, &chunk) {
                    Ok(vec) => (Some(encode_f32s(&vec)), m.to_string()),
                    Err(_) => (None, String::new()),
                },
                None => (None, String::new()),
            };
            tx.execute(
                "INSERT INTO rag_chunks (id, collection_id, file_path, file_name, chunk_index, content, embedding, embed_model)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    Uuid::new_v4().to_string(),
                    collection_id,
                    path_str,
                    file_name,
                    idx as i64,
                    chunk,
                    emb_blob,
                    emb_model_str,
                ],
            )
            .map_err(|e| e.to_string())?;
            chunk_count += 1;
        }
    }

    let now = chrono::Utc::now().to_rfc3339();
    tx.execute(
        "UPDATE rag_collections SET file_count = ?1, chunk_count = ?2, updated_at = ?3 WHERE id = ?4",
        params![file_count, chunk_count, now, collection_id],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok((file_count, chunk_count))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rag_add_folder(
    app: tauri::AppHandle,
    folder_path: String,
    name: Option<String>,
) -> Result<RagCollection, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = PathBuf::from(folder_path.trim());
        if !p.is_dir() {
            return Err(format!("folder does not exist: {}", folder_path));
        }
        let canon = p.canonicalize().map_err(|e| e.to_string())?;
        // Refuse system roots.
        let s = canon.to_string_lossy().to_string();
        if matches!(s.as_str(), "/" | "/etc" | "/proc" | "/sys" | "/usr" | "/var" | "/boot") {
            return Err("refusing to index a system root directory".to_string());
        }
        let label = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| {
                canon
                    .file_name()
                    .and_then(|f| f.to_str())
                    .unwrap_or("Documents")
                    .to_string()
            });

        let conn = open_db(&app)?;
        let now = chrono::Utc::now().to_rfc3339();
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM rag_collections WHERE folder_path = ?1",
                params![s],
                |r| r.get(0),
            )
            .ok();
        let id = match existing {
            Some(eid) => {
                conn.execute(
                    "UPDATE rag_collections SET name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![label, now, eid],
                )
                .map_err(|e| e.to_string())?;
                eid
            }
            None => {
                let nid = Uuid::new_v4().to_string();
                conn.execute(
                    "INSERT INTO rag_collections (id, name, folder_path, file_count, chunk_count, updated_at)
                     VALUES (?1, ?2, ?3, 0, 0, ?4)",
                    params![nid, label, s, now],
                )
                .map_err(|e| e.to_string())?;
                nid
            }
        };
        drop(conn);

        let (file_count, chunk_count) = index_folder_impl(&app, &id, &canon)?;
        Ok(RagCollection {
            id,
            name: label,
            folder_path: s,
            file_count,
            chunk_count,
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn rag_list_collections(app: tauri::AppHandle) -> Result<Vec<RagCollection>, String> {
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare("SELECT id, name, folder_path, file_count, chunk_count, updated_at FROM rag_collections ORDER BY updated_at DESC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok(RagCollection {
                id: r.get(0)?,
                name: r.get(1)?,
                folder_path: r.get(2)?,
                file_count: r.get(3)?,
                chunk_count: r.get(4)?,
                updated_at: r.get(5)?,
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
pub fn rag_remove_collection(app: tauri::AppHandle, collection_id: String) -> Result<(), String> {
    let conn = open_db(&app)?;
    conn.execute(
        "DELETE FROM rag_chunks WHERE collection_id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "DELETE FROM rag_collections WHERE id = ?1",
        params![collection_id],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rag_reindex(
    app: tauri::AppHandle,
    collection_id: String,
) -> Result<RagCollection, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = open_db(&app)?;
        let (name, folder_path): (String, String) = conn
            .query_row(
                "SELECT name, folder_path FROM rag_collections WHERE id = ?1",
                params![collection_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| format!("collection not found: {}", collection_id))?;
        drop(conn);
        let (file_count, chunk_count) =
            index_folder_impl(&app, &collection_id, &PathBuf::from(&folder_path))?;
        Ok(RagCollection {
            id: collection_id,
            name,
            folder_path,
            file_count,
            chunk_count,
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn search_sync(
    app: &tauri::AppHandle,
    query: &str,
    collection_id: Option<&str>,
    limit: usize,
) -> Result<Vec<RagHit>, String> {
    let q = query.trim();
    if q.len() < 2 {
        return Err("query must be at least 2 characters".to_string());
    }
    let limit = limit.clamp(1, 30);
    let q_lower = q.to_ascii_lowercase();
    let terms: Vec<String> = q_lower
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .filter(|t| t.len() >= 2)
        .map(|s| s.to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let embed_model = configured_embed_model(app);
    let q_emb: Option<Vec<f32>> = embed_model
        .as_deref()
        .and_then(|m| crate::gguf::embed_text(app, m, q).ok());

    let conn = open_db(app)?;
    let sql = if collection_id.is_some() {
        "SELECT c.collection_id, col.name, c.file_path, c.file_name, c.chunk_index, c.content, c.embedding, c.embed_model
         FROM rag_chunks c JOIN rag_collections col ON col.id = c.collection_id
         WHERE c.collection_id = ?1"
    } else {
        "SELECT c.collection_id, col.name, c.file_path, c.file_name, c.chunk_index, c.content, c.embedding, c.embed_model
         FROM rag_chunks c JOIN rag_collections col ON col.id = c.collection_id"
    };
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let mut scored: Vec<RagHit> = Vec::new();

    let mut push_row = |col_id: String,
                        col_name: String,
                        file_path: String,
                        file_name: String,
                        chunk_index: i64,
                        content: String,
                        emb_blob: Option<Vec<u8>>,
                        row_model: String| {
        let lower = content.to_ascii_lowercase();
        let mut kw_score = 0.0f64;
        if lower.contains(&q_lower) {
            kw_score += 2.0;
        }
        for t in &terms {
            if lower.contains(t.as_str()) {
                kw_score += 1.0;
            }
        }
        let norm_kw = if terms.is_empty() {
            kw_score
        } else {
            kw_score / (terms.len() as f64 + 1.0)
        };

        let mut sem_score = 0.0f64;
        let mut used_sem = false;
        if let (Some(qv), Some(em), Some(blob)) = (&q_emb, &embed_model, &emb_blob) {
            if row_model == *em {
                let rv = decode_f32s(blob);
                let cs = cosine(qv, &rv);
                if cs > 0.15 {
                    sem_score = cs;
                    used_sem = true;
                }
            }
        }

        let total = if used_sem {
            sem_score * 0.7 + norm_kw * 0.3
        } else {
            norm_kw
        };
        if total > 0.05 {
            let snippet: String = content.chars().take(420).collect();
            let citation = format!("[{}, chunk #{}]", file_name, chunk_index + 1);
            scored.push(RagHit {
                collection_id: col_id,
                collection_name: col_name,
                file_path,
                file_name,
                chunk_index,
                citation,
                snippet,
                score: (total * 1000.0).round() / 1000.0,
                semantic: used_sem,
            });
        }
    };

    if let Some(cid) = collection_id {
        let rows = stmt
            .query_map(params![cid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<Vec<u8>>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows.flatten() {
            push_row(r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7);
        }
    } else {
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<Vec<u8>>>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for r in rows.flatten() {
            push_row(r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7);
        }
    }

    scored.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored.truncate(limit);
    Ok(scored)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn rag_search(
    app: tauri::AppHandle,
    query: String,
    collection_id: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<RagHit>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        search_sync(&app, &query, collection_id.as_deref(), limit.unwrap_or(8))
    })
    .await
    .map_err(|e| e.to_string())?
}
