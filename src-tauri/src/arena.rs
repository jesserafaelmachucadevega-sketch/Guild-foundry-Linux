// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Personal Blind Model Arena & Benchmark Leaderboard.
//
// Records real head-to-head Conference Room winners in SQLite and computes
// per-model win rate, wins, matches, and blind-mode win counts.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tauri::Manager;
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize)]
pub struct ArenaParticipantInput {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArenaLeaderRow {
    pub provider_id: String,
    pub model_id: String,
    pub wins: i64,
    pub matches: i64,
    pub win_rate: f64,
    pub blind_wins: i64,
}

fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let conn = Connection::open(dir.join("guild-foundry-ai.db")).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS arena_matches (
            id                TEXT PRIMARY KEY,
            topic             TEXT NOT NULL,
            winner_provider   TEXT NOT NULL,
            winner_model      TEXT NOT NULL,
            participants_json TEXT NOT NULL,
            blind_mode        INTEGER NOT NULL DEFAULT 0,
            created_at        TEXT NOT NULL
        );",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

#[tauri::command(rename_all = "snake_case")]
pub fn arena_record_match(
    app: tauri::AppHandle,
    topic: String,
    winner_provider: String,
    winner_model: String,
    participants: Vec<ArenaParticipantInput>,
    blind_mode: bool,
) -> Result<String, String> {
    if winner_model.trim().is_empty() {
        return Err("winner_model is required".to_string());
    }
    let conn = open_db(&app)?;
    let id = Uuid::new_v4().to_string();
    let p_val: Vec<serde_json::Value> = participants
        .into_iter()
        .map(|p| serde_json::json!({ "provider_id": p.provider_id, "model_id": p.model_id }))
        .collect();
    let p_json = serde_json::to_string(&p_val).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO arena_matches (id, topic, winner_provider, winner_model, participants_json, blind_mode, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            id,
            topic.chars().take(240).collect::<String>(),
            winner_provider.trim(),
            winner_model.trim(),
            p_json,
            if blind_mode { 1i64 } else { 0i64 },
            chrono::Utc::now().to_rfc3339(),
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(id)
}

#[tauri::command]
pub fn arena_leaderboard(app: tauri::AppHandle) -> Result<Vec<ArenaLeaderRow>, String> {
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare("SELECT winner_provider, winner_model, participants_json, blind_mode FROM arena_matches")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut stats: HashMap<(String, String), (i64, i64, i64)> = HashMap::new();
    for r in rows.flatten() {
        let (wp, wm, p_json, blind) = r;
        let parts: Vec<serde_json::Value> = serde_json::from_str(&p_json).unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for p in parts {
            let pid = p.get("provider_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let mid = p.get("model_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if mid.is_empty() || !seen.insert((pid.clone(), mid.clone())) {
                continue;
            }
            let entry = stats.entry((pid, mid)).or_insert((0, 0, 0));
            entry.1 += 1;
        }
        let w_key = (wp.clone(), wm.clone());
        let w_entry = stats.entry(w_key.clone()).or_insert((0, 0, 0));
        w_entry.0 += 1;
        if !seen.contains(&w_key) {
            w_entry.1 += 1;
        }
        if blind {
            w_entry.2 += 1;
        }
    }

    let mut list: Vec<ArenaLeaderRow> = stats
        .into_iter()
        .map(|((provider_id, model_id), (wins, matches, blind_wins))| ArenaLeaderRow {
            provider_id,
            model_id,
            wins,
            matches,
            win_rate: if matches > 0 {
                ((wins as f64 / matches as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            },
            blind_wins,
        })
        .collect();
    list.sort_by(|a, b| {
        b.wins
            .cmp(&a.wins)
            .then_with(|| b.win_rate.partial_cmp(&a.win_rate).unwrap_or(std::cmp::Ordering::Equal))
    });
    Ok(list)
}

#[tauri::command]
pub fn arena_clear(app: tauri::AppHandle) -> Result<(), String> {
    let conn = open_db(&app)?;
    conn.execute("DELETE FROM arena_matches", [])
        .map_err(|e| e.to_string())?;
    Ok(())
}
