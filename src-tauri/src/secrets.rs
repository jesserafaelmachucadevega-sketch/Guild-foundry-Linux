// SPDX-License-Identifier: Apache-2.0
// Phase 2 — Secure credential storage via the OS keyring (Linux Secret Service).
//
// Master spec section 11: API keys are NEVER stored in SQLite, localStorage,
// source files, or logs. They live in the platform credential store, are
// encrypted at rest by the Secret Service, are masked in the UI, and are never
// returned to the frontend (only presence is reported via `has_key`).
//
// keyring 3 has no enumeration API, so a small `keyring_keys` index table in
// the app SQLite database tracks which keys were stored through these
// commands. `secret_list_keys` cross-checks the index against the real store
// and prunes stale entries.

use std::path::PathBuf;
use tauri::Manager;

/// Service name shared by every keyring entry written or read by this app
/// (providers, MCP OAuth tokens/bearer tokens, MCP secret env/headers, etc.).
pub(crate) const KEYRING_SERVICE: &str = "guild-foundry-ai";

/// Locate the application SQLite database (same file db.rs manages).
pub(crate) fn db_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("guild-foundry-ai.db"))
}

fn keyring_entry(key: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYRING_SERVICE, key).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("No such secret service")
            || msg.contains("not provided by any")
            || msg.contains("org.freedesktop.secrets")
        {
            format!(
                "Keyring unavailable: {}. Install gnome-keyring or kwallet and ensure a Secret Service daemon is running.",
                msg
            )
        } else {
            msg
        }
    })
}

fn ensure_index(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS keyring_keys (
            name TEXT PRIMARY KEY
        )",
    )
}

/// Non-command helper for other backend modules: read a secret without
/// exposing it to the frontend.
pub(crate) fn keyring_get(key: &str) -> Option<String> {
    keyring_entry(key).ok()?.get_password().ok()
}

/// Non-command helper for other backend modules (MCP tokens/secret headers):
/// store a secret in the OS keyring under the shared app service.
pub(crate) fn keyring_set(key: &str, value: &str) -> Result<(), String> {
    let k = validate_key(key)?;
    if value.is_empty() {
        return Err("refused: empty secret value".to_string());
    }
    keyring_entry(k)?
        .set_password(value)
        .map_err(|e| e.to_string())
}

/// Non-command helper: remove a secret from the OS keyring (missing = ok).
pub(crate) fn keyring_del(key: &str) {
    if let Ok(k) = validate_key(key) {
        if let Ok(entry) = keyring_entry(k) {
            let _ = entry.delete_credential();
        }
    }
}

fn validate_key(key: &str) -> Result<&str, String> {
    let k = key.trim();
    if k.is_empty() {
        return Err("refused: empty secret key".to_string());
    }
    if k.len() > 256 {
        return Err("refused: secret key too long".to_string());
    }
    Ok(k)
}

/// Store (or rotate) a secret in the OS keyring. Values are never logged.
#[tauri::command]
pub fn secret_set(app: tauri::AppHandle, key: String, value: String) -> Result<(), String> {
    let k = validate_key(&key)?.to_string();
    if value.is_empty() {
        return Err("refused: empty secret value".to_string());
    }
    // Value goes only to the keyring entry; never into SQLite or logs.
    keyring_entry(&k)?.set_password(&value).map_err(|e| e.to_string())?;
    // Verify the write actually landed. The Secret Service can report success
    // while the collection never retains the item (observed on this machine:
    // the index said "saved", the store said "No matching entry", and the
    // user only found out at Connect time). Fail loudly instead.
    match keyring_entry(&k)?.get_password() {
        Ok(read_back) if read_back == value => {}
        Ok(_) => {
            return Err(
                "the keyring stored a different value than what was sent — the save did NOT stick; try again"
                    .to_string(),
            )
        }
        Err(e) => {
            return Err(format!(
                "the keyring accepted the key but could not read it back ({}); the save did NOT stick — try again, and if it keeps happening check that gnome-keyring is running and unlocked",
                e
            ))
        }
    }
    let conn =
        rusqlite::Connection::open(db_path(&app)?).map_err(|e| e.to_string())?;
    ensure_index(&conn).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR REPLACE INTO keyring_keys (name) VALUES (?1)",
        rusqlite::params![k],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Fetch a secret. Backend-only: used by provider auth / media / MCP.
/// Deliberately NOT a `#[tauri::command]` — the frontend must never receive
/// raw secret values (it uses `secret_list_keys` for presence checks and
/// `secret_set`/`secret_delete` for writes).
pub fn secret_get(key: String) -> Result<Option<String>, String> {
    let k = validate_key(&key)?.to_string();
    Ok(keyring_get(&k))
}

/// Delete a secret from the OS keyring and drop it from the index.
#[tauri::command]
pub fn secret_delete(app: tauri::AppHandle, key: String) -> Result<(), String> {
    let k = validate_key(&key)?.to_string();
    match keyring_entry(&k)?.delete_credential() {
        Ok(()) => {}
        // Deleting a missing credential is not an error.
        Err(e) => {
            let msg = e.to_string();
            if !msg.contains("not found")
                && !msg.contains("No such")
                && !msg.contains("does not exist")
            {
                return Err(msg);
            }
        }
    }
    let conn =
        rusqlite::Connection::open(db_path(&app)?).map_err(|e| e.to_string())?;
    ensure_index(&conn).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM keyring_keys WHERE name = ?1", rusqlite::params![k])
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// List key names present in the keyring (names only — never values).
/// Stale index rows (entry deleted outside this app) are pruned.
#[tauri::command]
pub fn secret_list_keys(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let conn =
        rusqlite::Connection::open(db_path(&app)?).map_err(|e| e.to_string())?;
    ensure_index(&conn).map_err(|e| e.to_string())?;
    let names: Vec<String> = conn
        .prepare("SELECT name FROM keyring_keys ORDER BY name")
        .map_err(|e| e.to_string())?
        .query_map([], |row| row.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<String>, _>>()
        .map_err(|e| e.to_string())?;
    let mut live = Vec::with_capacity(names.len());
    for name in names {
        if keyring_get(&name).is_some() {
            live.push(name);
        } else {
            let _ = conn.execute(
                "DELETE FROM keyring_keys WHERE name = ?1",
                rusqlite::params![name],
            );
        }
    }
    Ok(live)
}
