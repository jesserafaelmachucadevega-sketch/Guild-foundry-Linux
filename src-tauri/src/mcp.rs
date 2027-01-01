// SPDX-License-Identifier: Apache-2.0
// Phase 7 — MCP Client Gateway + Permission Center (Rust backend).
//
// The MCP gateway lives in Rust (master spec section 35): a hand-rolled
// JSON-RPC 2.0 client over reqwest supporting Streamable HTTP, legacy
// HTTP+SSE transports, and stdio child processes. Bearer tokens and OAuth
// 2.1 + PKCE. Discovered tools are normalized into the Phase 1 `tools`
// registry table.
//
// stdio children are pooled and reused across calls (warm sessions) — see
// `stdio_checkout` / `stdio_return` and the tests at the bottom of this file.
//
// Schema note: reuses Phase 1 tables `mcp_servers`, `tools`, `permissions`
// from db.rs (db.rs is never edited). Phase 7-only fields live in two additive
// tables created lazily here:
//   mcp_server_meta(server_id PK, auth_type, oauth_*, allowed_tools, denied_tools, bearer_present)
//   mcp_tool_meta(tool_name PK, input_schema, output_schema, permission_requirements, audit_policy)
// Global (non-agent) permission levels reuse `permissions` with the sentinel
// key (agent_id = '', tool = '*').

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rand::Rng;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::Manager;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const OAUTH_STATE_PREFIX: &str = "gfa-mcp-oauth:";
const OAUTH_TOKEN_PREFIX: &str = "gfa-mcp-token:";
const BEARER_TOKEN_PREFIX: &str = "gfa-mcp-bearer:";
const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:18793/oauth/callback";
/// Protocol revisions this client can speak, newest first. The handshake
/// announces the newest entry and adopts whatever the server answers with as
/// long as it is on this list (MCP revision negotiation); anything else is a
/// hard error rather than a silent mismatch.
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = [
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];
/// The version we announce: the newest one we support.
const PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];
const CLIENT_NAME: &str = "guild-foundry-ai";
const CLIENT_VERSION: &str = "0.1.0";
/// Deadline for one JSON-RPC request (send + response headers + body). Applied
/// per request, NOT via `reqwest`'s `.timeout()`: that covers the whole
/// streamed body and would abort any tool call that runs longer than the
/// deadline — exactly the legitimate case for expensive MCP tools.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
/// How long an open SSE stream may sit idle before we give up waiting for the
/// next event. Deliberately generous: sampling/roots/list progress and slow
/// tool calls both legitimately take minutes.
const SSE_IDLE_DEADLINE: Duration = Duration::from_secs(120);
/// Hard cap on tools/list pagination (nextCursor), so a server that never
/// stops sending cursors cannot loop forever.
const MAX_TOOL_PAGES: usize = 50;

const PERM_DOMAINS: [&str; 13] = [
    "filesystem",
    "network",
    "shell",
    "git",
    "mcp",
    "browser",
    "credentials",
    "external_apis",
    "telephony",
    "media",
    "interaction",
    "desktop",
    "sandbox",
];
const PERM_LEVELS: [&str; 5] = [
    "always_allow",
    "ask_every_time",
    "allow_project",
    "allow_session",
    "deny",
];
const DEFAULT_PERM_LEVEL: &str = "ask_every_time"; // secure default: least privilege

// ---------------------------------------------------------------------------
// Database helpers (same DB file as db.rs; additive Phase 7 tables only)
// ---------------------------------------------------------------------------

fn db_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("guild-foundry-ai.db"))
}

/// Version stamp for the additive Phase 7 tables. `PRAGMA user_version` is
/// unused by db.rs/build.rs (they use `schema_migrations`), so it is free to
/// use here as a cheap "tables already exist" marker: without it every open
/// re-ran four `execute_batch` statements.
const PHASE7_SCHEMA_VERSION: i64 = 2;

fn ensure_phase7_schema(conn: &Connection) -> Result<(), String> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    if version >= PHASE7_SCHEMA_VERSION {
        return Ok(());
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_server_meta (
            server_id               TEXT PRIMARY KEY,
            auth_type               TEXT NOT NULL DEFAULT 'none',
            oauth_client_id         TEXT NOT NULL DEFAULT '',
            oauth_authorization_url TEXT NOT NULL DEFAULT '',
            oauth_token_url         TEXT NOT NULL DEFAULT '',
            oauth_scopes            TEXT NOT NULL DEFAULT '',
            oauth_redirect_uri      TEXT NOT NULL DEFAULT '',
            allowed_tools           TEXT NOT NULL DEFAULT '[]',
            denied_tools            TEXT NOT NULL DEFAULT '[]',
            bearer_present          INTEGER NOT NULL DEFAULT 0,
            command                 TEXT NOT NULL DEFAULT '',
            args                    TEXT NOT NULL DEFAULT '[]',
            env                     TEXT NOT NULL DEFAULT '{}',
            headers                 TEXT NOT NULL DEFAULT '{}'
        );
        CREATE TABLE IF NOT EXISTS mcp_tool_meta (
            tool_name               TEXT PRIMARY KEY,
            input_schema            TEXT NOT NULL DEFAULT '{}',
            output_schema           TEXT NOT NULL DEFAULT '{}',
            permission_requirements TEXT NOT NULL DEFAULT '[]',
            audit_policy            TEXT NOT NULL DEFAULT 'always'
        );",
    )
    .map_err(|e| e.to_string())?;
    // Additive column: the always-ask flag used to live *inside* the
    // permission_requirements list (mixed in with requirement ids).
    let has_always_ask: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('mcp_tool_meta') WHERE name = 'always_ask'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if has_always_ask == 0 {
        conn.execute_batch(
            "ALTER TABLE mcp_tool_meta ADD COLUMN always_ask INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(|e| e.to_string())?;
        // Backfill rows written before the split, then leave the (now
        // redundant) legacy marker in place — readers accept either form
        // until the tool is re-discovered and rewritten.
        let _ = conn.execute(
            "UPDATE mcp_tool_meta SET always_ask = 1 WHERE permission_requirements LIKE ?1",
            ["%\"ask_every_time\"%"],
        );
    }
    // stdio transport + custom headers columns (v2, additive).
    for (col, ddl) in [
        ("command", "ALTER TABLE mcp_server_meta ADD COLUMN command TEXT NOT NULL DEFAULT '';"),
        ("args", "ALTER TABLE mcp_server_meta ADD COLUMN args TEXT NOT NULL DEFAULT '[]';"),
        ("env", "ALTER TABLE mcp_server_meta ADD COLUMN env TEXT NOT NULL DEFAULT '{}';"),
        ("headers", "ALTER TABLE mcp_server_meta ADD COLUMN headers TEXT NOT NULL DEFAULT '{}';"),
    ] {
        let has: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('mcp_server_meta') WHERE name = ?1",
                [col],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has == 0 {
            conn.execute_batch(ddl).map_err(|e| e.to_string())?;
        }
    }
    // Stamp the schema version only after every additive migration succeeded —
    // a crash midway must not leave an old shape marked as current.
    conn.execute_batch(&format!("PRAGMA user_version = {};", PHASE7_SCHEMA_VERSION))
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let conn = Connection::open(db_path(app)?).map_err(|e| e.to_string())?;
    // Other modules (db.rs, providers.rs, tools.rs) open this same file, so a
    // brief contention window is normal: block for a moment instead of
    // failing with SQLITE_BUSY. Both pragmas are idempotent.
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    // `journal_mode` returns a row, so it is read rather than batch-executed.
    let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
    ensure_phase7_schema(&conn)?;
    ensure_permissions_temporal_schema(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

// ---------------------------------------------------------------------------
// Keyring helpers (keyring crate; same service Phase 2 secret_* must use)
// ---------------------------------------------------------------------------

/// MCP keyring helpers delegate to secrets.rs so every credential in the app
/// uses the same OS keyring service and keyring-unavailable diagnostics.
fn kr_set(key: &str, value: &str) -> Result<(), String> {
    crate::secrets::keyring_set(key, value)
}

fn kr_get(key: &str) -> Option<String> {
    crate::secrets::keyring_get(key)
}

fn kr_del(key: &str) {
    crate::secrets::keyring_del(key);
}

// ---------------------------------------------------------------------------
// Small utilities
// ---------------------------------------------------------------------------

/// Percent-encode for query strings (no extra deps).
fn pct(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    to_hex(&h.finalize())
}

/// Parse a stored JSON array-of-strings column. FAILS CLOSED: an unparseable
/// value returns Err so callers refuse to proceed (never "treat as empty",
/// which would silently turn a server's `allowed_tools`/`denied_tools` policy
/// into "no restrictions"). Only empty/whitespace is Ok(vec![]).
fn json_string_list(s: &str) -> Result<Vec<String>, String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str::<Vec<String>>(trimmed)
        .map_err(|e| format!("expected a JSON array of strings: {} (got '{}')", e, trimmed))
}

// ---------------------------------------------------------------------------
// Server model (mcp_servers + mcp_server_meta)
// ---------------------------------------------------------------------------

struct ServerRow {
    id: String,
    name: String,
    transport: String,
    url: String,
    enabled: bool,
}

/// Per-server configuration. NOTE: the `mcp_server_meta.bearer_present` column
/// is intentionally NOT read here (nor anywhere): a stale flag would claim a
/// credential exists when the keyring entry was cleared. Presence is resolved
/// at read time from the keyring (see `bearer_present_for`).
struct ServerMeta {
    auth_type: String,
    oauth_client_id: String,
    oauth_authorization_url: String,
    oauth_token_url: String,
    oauth_scopes: String,
    oauth_redirect_uri: String,
    allowed_tools: Vec<String>,
    denied_tools: Vec<String>,
    command: String,
    args: Vec<String>,
    env: Vec<(String, String)>,
    headers: Vec<(String, String)>,
}

fn string_map_to_pairs(raw: &str) -> Vec<(String, String)> {
    serde_json::from_str::<std::collections::HashMap<String, String>>(raw)
        .map(|m| {
            let mut v: Vec<(String, String)> = m.into_iter().collect();
            v.sort();
            v
        })
        .unwrap_or_default()
}

/// True when this server has a bearer credential stored in the keyring.
fn bearer_present_for(server_id: &str) -> bool {
    kr_get(&format!("{}{}", BEARER_TOKEN_PREFIX, server_id)).is_some()
        || kr_get(&format!("{}{}", OAUTH_TOKEN_PREFIX, server_id)).is_some()
}

fn load_server(app: &tauri::AppHandle, server_id: &str) -> Result<(ServerRow, ServerMeta), String> {
    let conn = open_db(app).map_err(|e| format!("failed to open the database: {}", e))?;
    let row = conn
        .query_row(
            "SELECT id, name, transport, url, enabled FROM mcp_servers WHERE id = ?1",
            [server_id],
            |r| {
                Ok(ServerRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    transport: r.get(2)?,
                    url: r.get(3)?,
                    enabled: r.get::<_, i64>(4)? != 0,
                })
            },
        )
        .map_err(|e| format!("failed to load MCP server {}: {}", server_id, e))?;
    let meta = match conn
        .query_row(
            "SELECT auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
                    oauth_scopes, oauth_redirect_uri, allowed_tools, denied_tools,
                    COALESCE(command,''), COALESCE(args,'[]'), COALESCE(env,'{}'), COALESCE(headers,'{}')
             FROM mcp_server_meta WHERE server_id = ?1",
            [server_id],
            |r| {
                let allowed: String = r.get(6)?;
                let denied: String = r.get(7)?;
                let args_raw: String = r.get(9)?;
                let env_raw: String = r.get(10)?;
                let headers_raw: String = r.get(11)?;
                let allowed_tools = json_string_list(&allowed).map_err(sql_err)?;
                let denied_tools = json_string_list(&denied).map_err(sql_err)?;
                let args = json_string_list(&args_raw).map_err(sql_err)?;
                Ok(ServerMeta {
                    auth_type: r.get(0)?,
                    oauth_client_id: r.get(1)?,
                    oauth_authorization_url: r.get(2)?,
                    oauth_token_url: r.get(3)?,
                    oauth_scopes: r.get(4)?,
                    oauth_redirect_uri: r.get(5)?,
                    allowed_tools,
                    denied_tools,
                    command: r.get(8)?,
                    args,
                    env: string_map_to_pairs(&env_raw),
                    headers: string_map_to_pairs(&headers_raw),
                })
            },
        ) {
        Ok(m) => m,
        Err(rusqlite::Error::QueryReturnedNoRows) => ServerMeta {
            auth_type: "none".to_string(),
            oauth_client_id: String::new(),
            oauth_authorization_url: String::new(),
            oauth_token_url: String::new(),
            oauth_scopes: String::new(),
            oauth_redirect_uri: String::new(),
            allowed_tools: Vec::new(),
            denied_tools: Vec::new(),
            command: String::new(),
            args: Vec::new(),
            env: Vec::new(),
            headers: Vec::new(),
        },
        Err(e) => {
            return Err(format!(
                "failed to load MCP server {} metadata: {}",
                server_id, e
            ))
        }
    };
    Ok((row, meta))
}

/// Wrap a message as a rusqlite error so `?` works inside `query_row` closures.
fn sql_err(msg: String) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(msg)))
}

// ---------------------------------------------------------------------------
// Unified plain-text MCP config (mcp_servers.json, 0600, no secrets)
// ---------------------------------------------------------------------------

pub(crate) const COMPOSIO_MCP_URL: &str = "https://connect.composio.dev/mcp";
pub(crate) const COMPOSIO_SERVER_ID: &str = "composio-connect";
const COMPOSIO_DEFAULT_SCOPES: &str = "openid profile email offline_access";
const SECRET_ENV_PREFIX: &str = "gfa-mcp-env:";
const SECRET_HEADER_PREFIX: &str = "gfa-mcp-hdr:";

fn default_cfg_transport() -> String {
    "streamable_http".to_string()
}
fn default_cfg_auth() -> String {
    "none".to_string()
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct McpConfigOAuth {
    #[serde(default)]
    client_id: String,
    #[serde(default)]
    authorization_url: String,
    #[serde(default)]
    token_url: String,
    #[serde(default)]
    scopes: String,
    #[serde(default)]
    redirect_uri: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct McpConfigServer {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default = "default_cfg_transport")]
    transport: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default = "default_cfg_auth")]
    auth_type: String,
    #[serde(default)]
    oauth: McpConfigOAuth,
    #[serde(default)]
    allowed_tools: Vec<String>,
    #[serde(default)]
    denied_tools: Vec<String>,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    headers: HashMap<String, String>,
    /// Names only — values live in the OS keyring (never in this file).
    #[serde(default)]
    secret_env_keys: Vec<String>,
    #[serde(default)]
    secret_header_keys: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct McpConfigFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    servers: Vec<McpConfigServer>,
}

/// Key names that must never have their value written to plain JSON.
pub(crate) fn is_secret_name(name: &str) -> bool {
    let compact: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "apikey",
        "authorization",
        "credential",
        "privatekey",
        "bearer",
    ]
    .iter()
    .any(|needle| compact.contains(needle))
}

/// Split a user-supplied env/header map into keyring-stored secrets + a
/// sanitized map (secret values replaced by an empty string marker). Existing
/// keyring entries are preserved when the form sends an empty value and
/// removed when the key is deleted from the map.
fn sanitize_secret_map(
    server_id: &str,
    prefix: &str,
    input: &HashMap<String, String>,
    existing: &HashMap<String, String>,
) -> Result<HashMap<String, String>, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    for (k, v) in input {
        if is_secret_name(k) {
            let key = format!("{}{}:{}", prefix, server_id, k);
            if !v.trim().is_empty() {
                kr_set(&key, v)?;
            }
            if !v.trim().is_empty() || kr_get(&key).is_some() || existing.contains_key(k) {
                out.insert(k.clone(), String::new());
            }
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    for k in existing.keys() {
        if is_secret_name(k) && !out.contains_key(k) {
            kr_del(&format!("{}{}:{}", prefix, server_id, k));
        }
    }
    Ok(out)
}

/// Resolve sanitized env/headers back into real values for client creation.
fn resolve_secret_map(
    server_id: &str,
    prefix: &str,
    pairs: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in pairs {
        if is_secret_name(k) && v.trim().is_empty() {
            if let Some(secret) = kr_get(&format!("{}{}:{}", prefix, server_id, k)) {
                out.push((k.clone(), secret));
            }
        } else {
            out.push((k.clone(), v.clone()));
        }
    }
    out
}

fn maps_to_json(map: &HashMap<String, String>) -> String {
    serde_json::to_string(map).unwrap_or_else(|_| "{}".to_string())
}

/// Write the human-inspectable JSON config from the database. Only non-secret
/// values are emitted; secret keys are listed by name and their values remain
/// in the keyring.
pub(crate) fn write_mcp_config_from_db(app: &tauri::AppHandle) -> Result<(), String> {
    let conn = open_db(app)?;
    let mut stmt = conn
        .prepare("SELECT id, name, transport, COALESCE(url,''), enabled FROM mcp_servers ORDER BY name")
        .map_err(|e| e.to_string())?;
    let rows: Vec<(String, String, String, String, bool)> = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut servers = Vec::new();
    for (id, name, transport, url, enabled) in rows {
        let meta = conn
            .query_row(
                "SELECT auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
                        oauth_scopes, oauth_redirect_uri, allowed_tools, denied_tools,
                        COALESCE(command,''), COALESCE(args,'[]'), COALESCE(env,'{}'), COALESCE(headers,'{}')
                 FROM mcp_server_meta WHERE server_id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, String>(11)?,
                    ))
                },
            )
            .unwrap_or_else(|_| {
                (
                    "none".to_string(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    "[]".to_string(),
                    "[]".to_string(),
                    String::new(),
                    "[]".to_string(),
                    "{}".to_string(),
                    "{}".to_string(),
                )
            });
        let (
            auth_type,
            client_id,
            auth_url,
            token_url,
            scopes,
            redirect_uri,
            allowed_raw,
            denied_raw,
            command,
            args_raw,
            env_raw,
            headers_raw,
        ) = meta;
        let mut env: HashMap<String, String> =
            serde_json::from_str(&env_raw).unwrap_or_default();
        let mut headers: HashMap<String, String> =
            serde_json::from_str(&headers_raw).unwrap_or_default();
        let mut secret_env_keys = Vec::new();
        let mut secret_header_keys = Vec::new();
        for (k, v) in env.iter_mut() {
            if is_secret_name(k) {
                v.clear();
                secret_env_keys.push(k.clone());
            }
        }
        for (k, v) in headers.iter_mut() {
            if is_secret_name(k) {
                v.clear();
                secret_header_keys.push(k.clone());
            }
        }
        secret_env_keys.sort();
        secret_header_keys.sort();
        servers.push(McpConfigServer {
            id,
            name,
            transport,
            url,
            enabled,
            auth_type,
            oauth: McpConfigOAuth {
                client_id,
                authorization_url: auth_url,
                token_url,
                scopes,
                redirect_uri,
            },
            allowed_tools: json_string_list(&allowed_raw).unwrap_or_default(),
            denied_tools: json_string_list(&denied_raw).unwrap_or_default(),
            command,
            args: json_string_list(&args_raw).unwrap_or_default(),
            env,
            headers,
            secret_env_keys,
            secret_header_keys,
        });
    }
    let file = McpConfigFile { version: 1, servers };
    let bytes = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
    let path = crate::plugins::mcp_config_path(app)?;
    crate::plugins::write_private_file(&path, &bytes)
}

/// Apply a parsed `mcp_servers.json` into the database (JSON is the source of
/// truth for server configuration; the DB stays a runtime cache for queries).
fn apply_mcp_config_to_db(conn: &Connection, file: &McpConfigFile) -> Result<(), String> {
    let keep_ids: std::collections::HashSet<String> = file
        .servers
        .iter()
        .map(|s| s.id.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut stmt = conn
        .prepare("SELECT id FROM mcp_servers")
        .map_err(|e| e.to_string())?;
    let db_ids: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    for id in db_ids {
        if !keep_ids.contains(&id) {
            let _ = conn.execute("DELETE FROM mcp_servers WHERE id = ?1", [&id]);
            let _ = conn.execute("DELETE FROM mcp_server_meta WHERE server_id = ?1", [&id]);
        }
    }
    for server in &file.servers {
        let id = server.id.trim();
        if id.is_empty() {
            continue;
        }
        let transport = match server.transport.as_str() {
            "stdio" => "stdio",
            "sse" => "sse",
            _ => "streamable_http",
        };
        let auth_type = match server.auth_type.as_str() {
            "bearer" => "bearer",
            "oauth" => "oauth",
            _ => "none",
        };
        let url = server.url.trim();
        conn.execute(
            "INSERT INTO mcp_servers (id, name, transport, url, enabled)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name, transport = excluded.transport,
               url = excluded.url, enabled = excluded.enabled",
            params![
                id,
                server.name.trim(),
                transport,
                url,
                server.enabled as i64
            ],
        )
        .map_err(|e| e.to_string())?;
        let allowed = serde_json::to_string(&server.allowed_tools).unwrap_or_else(|_| "[]".to_string());
        let denied = serde_json::to_string(&server.denied_tools).unwrap_or_else(|_| "[]".to_string());
        let args = serde_json::to_string(&server.args).unwrap_or_else(|_| "[]".to_string());
        // Move any secret-looking values from the JSON file into the keyring
        // before storing them in the DB/runtime config.
        let mut env_map = server.env.clone();
        for (k, v) in env_map.iter_mut() {
            if is_secret_name(k) && !v.trim().is_empty() {
                kr_set(&format!("{}{}:{}", SECRET_ENV_PREFIX, id, k), v)?;
                v.clear();
            }
        }
        let mut headers_map = server.headers.clone();
        for (k, v) in headers_map.iter_mut() {
            if is_secret_name(k) && !v.trim().is_empty() {
                kr_set(&format!("{}{}:{}", SECRET_HEADER_PREFIX, id, k), v)?;
                v.clear();
            }
        }
        conn.execute(
            "INSERT INTO mcp_server_meta
                (server_id, auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
                 oauth_scopes, oauth_redirect_uri, allowed_tools, denied_tools, bearer_present,
                 command, args, env, headers)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13)
             ON CONFLICT(server_id) DO UPDATE SET
                auth_type = excluded.auth_type,
                oauth_client_id = excluded.oauth_client_id,
                oauth_authorization_url = excluded.oauth_authorization_url,
                oauth_token_url = excluded.oauth_token_url,
                oauth_scopes = excluded.oauth_scopes,
                oauth_redirect_uri = excluded.oauth_redirect_uri,
                allowed_tools = excluded.allowed_tools,
                denied_tools = excluded.denied_tools,
                command = excluded.command,
                args = excluded.args,
                env = excluded.env,
                headers = excluded.headers",
            params![
                id,
                auth_type,
                server.oauth.client_id,
                server.oauth.authorization_url,
                server.oauth.token_url,
                server.oauth.scopes,
                server.oauth.redirect_uri,
                allowed,
                denied,
                server.command.clone(),
                args,
                maps_to_json(&env_map),
                maps_to_json(&headers_map),
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Load `mcp_servers.json` into the DB on startup, or export the current DB
/// config into JSON if the file does not exist yet.
pub fn sync_config_on_startup(app: &tauri::AppHandle) -> Result<(), String> {
    let path = crate::plugins::mcp_config_path(app)?;
    if path.exists() {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
        if !text.trim().is_empty() {
            let file: McpConfigFile = serde_json::from_str(&text)
                .map_err(|e| format!("invalid MCP config {}: {}", path.display(), e))?;
            let conn = open_db(app)?;
            apply_mcp_config_to_db(&conn, &file)?;
        }
    }
    write_mcp_config_from_db(app)
}

#[derive(Debug, Serialize)]
pub struct McpConfigInfo {
    pub path: String,
    pub server_count: usize,
}

#[tauri::command]
pub fn mcp_config_info(app: tauri::AppHandle) -> Result<McpConfigInfo, String> {
    let path = crate::plugins::mcp_config_path(&app)?;
    let conn = open_db(&app)?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM mcp_servers", [], |r| r.get(0))
        .unwrap_or(0);
    Ok(McpConfigInfo {
        path: path.to_string_lossy().to_string(),
        server_count: count as usize,
    })
}

/// Reconcile plugin-declared MCP server presets. Plugin-owned server ids are
/// namespaced `plugin:<plugin_id>:<slug>` and removed when the plugin is
/// disabled/uninstalled.
pub(crate) fn plugin_server_sync(
    app: &tauri::AppHandle,
    plugin_id: &str,
    presets: &[crate::plugins::PluginMcpServer],
    enabled: bool,
) -> Result<(), String> {
    let conn = open_db(app)?;
    let prefix = format!("plugin:{}:", plugin_id);
    let like = format!("{}%", prefix);
    if let Ok(mut stmt) = conn.prepare("SELECT id FROM mcp_servers WHERE id LIKE ?1") {
        if let Ok(rows) = stmt.query_map([&like], |r| r.get::<_, String>(0)) {
            for old_id in rows.flatten() {
                stdio_evict(&old_id);
            }
        }
    }
    let _ = conn.execute(
        "DELETE FROM mcp_tool_meta WHERE tool_name IN (SELECT name FROM tools WHERE mcp_server LIKE ?1)",
        params![like],
    );
    let _ = conn.execute("DELETE FROM tools WHERE mcp_server LIKE ?1", params![like]);
    let _ = conn.execute("DELETE FROM mcp_server_meta WHERE server_id LIKE ?1", params![like]);
    let _ = conn.execute("DELETE FROM mcp_servers WHERE id LIKE ?1", params![like]);
    if enabled {
        for (idx, p) in presets.iter().enumerate() {
            let raw_name = if p.name.trim().is_empty() {
                format!("server-{}", idx + 1)
            } else {
                p.name.trim().to_string()
            };
            let slug = crate::plugins::sanitize_id(&raw_name)
                .unwrap_or_else(|_| format!("server-{}", idx + 1));
            let id = format!("{}{}", prefix, slug);
            let transport = match p.transport.as_str() {
                "stdio" => "stdio",
                "sse" => "sse",
                _ => "streamable_http",
            };
            if transport == "stdio" {
                if p.command.trim().is_empty() {
                    return Err(format!(
                        "plugin '{}' MCP server '{}' is missing a command",
                        plugin_id, raw_name
                    ));
                }
            } else if !(p.url.starts_with("http://") || p.url.starts_with("https://")) {
                return Err(format!(
                    "plugin '{}' MCP server '{}' needs an http(s) URL",
                    plugin_id, raw_name
                ));
            }
            let auth_type = match p.auth_type.as_str() {
                "bearer" => "bearer",
                "oauth" => "oauth",
                _ => "none",
            };
            conn.execute(
                "INSERT INTO mcp_servers (id, name, transport, url, enabled) VALUES (?1, ?2, ?3, ?4, 1)",
                params![id, raw_name, transport, p.url.trim()],
            )
            .map_err(|e| e.to_string())?;
            let empty_existing = HashMap::new();
            let env_clean =
                sanitize_secret_map(&id, SECRET_ENV_PREFIX, &p.env, &empty_existing)?;
            let headers_clean =
                sanitize_secret_map(&id, SECRET_HEADER_PREFIX, &p.headers, &empty_existing)?;
            conn.execute(
                "INSERT INTO mcp_server_meta
                    (server_id, auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
                     oauth_scopes, oauth_redirect_uri, allowed_tools, denied_tools, bearer_present,
                     command, args, env, headers)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, '[]', '[]', 0, ?8, ?9, ?10, ?11)
                 ON CONFLICT(server_id) DO UPDATE SET
                    auth_type = excluded.auth_type,
                    oauth_client_id = excluded.oauth_client_id,
                    oauth_authorization_url = excluded.oauth_authorization_url,
                    oauth_token_url = excluded.oauth_token_url,
                    oauth_scopes = excluded.oauth_scopes,
                    oauth_redirect_uri = excluded.oauth_redirect_uri,
                    command = excluded.command,
                    args = excluded.args,
                    env = excluded.env,
                    headers = excluded.headers",
                params![
                    id,
                    auth_type,
                    p.oauth_client_id,
                    p.oauth_authorization_url,
                    p.oauth_token_url,
                    p.oauth_scopes,
                    p.oauth_redirect_uri,
                    p.command.trim().to_string(),
                    serde_json::to_string(&p.args).unwrap_or_else(|_| "[]".to_string()),
                    maps_to_json(&env_clean),
                    maps_to_json(&headers_clean),
                ],
            )
            .map_err(|e| e.to_string())?;
            stdio_evict(&id);
        }
    }
    write_mcp_config_from_db(app)
}

fn validate_server_input(input: &McpServerInput) -> Result<(), String> {
    if input.name.trim().is_empty() {
        return Err("server name is required".to_string());
    }
    if !matches!(input.transport.as_str(), "streamable_http" | "sse" | "stdio") {
        return Err("transport must be streamable_http, sse, or stdio".to_string());
    }
    if input.transport == "stdio" {
        if input.command.as_deref().unwrap_or("").trim().is_empty() {
            return Err("stdio servers need a command to run (e.g. npx)".to_string());
        }
    } else if !(input.url.starts_with("http://") || input.url.starts_with("https://")) {
        return Err("url must start with http:// or https://".to_string());
    }
    if !matches!(input.auth_type.as_str(), "none" | "bearer" | "oauth") {
        return Err("auth_type must be none, bearer, or oauth".to_string());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Permission helpers (global domain levels; sentinel agent_id='' / tool='*')
// ---------------------------------------------------------------------------

fn perm_get_level(conn: &Connection, domain: &str) -> String {
    conn.query_row(
        "SELECT mode FROM permissions WHERE agent_id = '' AND tool = '*' AND domain = ?1",
        [domain],
        |r| r.get::<_, String>(0),
    )
    .unwrap_or_else(|_| DEFAULT_PERM_LEVEL.to_string())
}

fn validate_perm(domain: &str, level: &str) -> Result<(), String> {
    if !PERM_DOMAINS.contains(&domain) {
        return Err(format!("unknown permission domain: {}", domain));
    }
    if !PERM_LEVELS.contains(&level) {
        return Err(format!("unknown permission level: {}", level));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MCP wire client: JSON-RPC 2.0 over Streamable HTTP or legacy HTTP+SSE
// ---------------------------------------------------------------------------

struct StdioSession {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::Mutex<std::sync::mpsc::Receiver<Value>>,
}

impl StdioSession {
    fn spawn(command: &str, args: &[String], env: &[(String, String)]) -> Result<Self, String> {
        use std::io::{BufRead, BufReader};
        let mut cmd = std::process::Command::new(command);
        cmd.args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "failed to start '{}': {} (is it installed and on PATH?)",
                command, e
            )
        })?;
        let stdin = child.stdin.take().ok_or("failed to open server stdin")?;
        let stdout = child.stdout.take().ok_or("failed to open server stdout")?;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(l) if !l.trim().is_empty() => {
                        // Servers sometimes print banners; only JSON lines count.
                        if let Ok(v) = serde_json::from_str::<Value>(&l) {
                            let _ = tx.send(v);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            rx: std::sync::Mutex::new(rx),
        })
    }

    fn write_line(&mut self, payload: &Value) -> Result<(), String> {
        use std::io::Write;
        let mut line = payload.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .map_err(|e| format!("failed to write to the MCP server: {}", e))?;
        self.stdin.flush().map_err(|e| e.to_string())
    }

    fn read_until(&self, want_id: u64, timeout: Duration) -> Result<Value, String> {
        let deadline = std::time::Instant::now() + timeout;
        let rx = self.rx.lock().map_err(|e| e.to_string())?;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for the MCP server response".to_string());
            }
            match rx.recv_timeout(remaining) {
                Ok(v) => {
                    if v.get("id").and_then(|i| i.as_u64()) == Some(want_id) {
                        return Ok(v);
                    }
                }
                Err(_) => {
                    return Err(
                        "the MCP server closed its output before responding".to_string()
                    )
                }
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ---------------------------------------------------------------------------
// Warm stdio sessions
//
// Spawning an npx/uvx MCP server costs ~1-2 s, so children are pooled per
// server. A session is checked OUT for the duration of a call and returned on
// success — never shared between concurrent calls, so two callers can't
// interleave one child's pipes. A pooled session has already completed a
// handshake, so warm clients skip re-initializing.
// ---------------------------------------------------------------------------

const STDIO_IDLE: Duration = Duration::from_secs(600);
const STDIO_POOL_MAX: usize = 4;

struct PooledStdio {
    session: StdioSession,
    fingerprint: String,
    last_used: Instant,
    /// Handshake result captured while the child ran; replayed on reuse.
    info: Option<(Value, String)>,
}

fn stdio_pool() -> &'static std::sync::Mutex<HashMap<String, Vec<PooledStdio>>> {
    static POOL: std::sync::OnceLock<std::sync::Mutex<HashMap<String, Vec<PooledStdio>>>> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn stdio_fingerprint(command: &str, args: &[String], env: &[(String, String)]) -> String {
    let mut s = String::from(command);
    for a in args {
        s.push('\u{1}');
        s.push_str(a);
    }
    for (k, v) in env {
        s.push('\u{2}');
        s.push_str(k);
        s.push('=');
        s.push_str(v);
    }
    s
}

type StdioCheckoutResult = (StdioSession, String, Option<(Value, String)>);

/// Take a warm session for this server when the command line still matches,
/// else spawn. Returns (session, fingerprint, handshake-info) — info is
/// `Some` for pooled children (already initialized). Also reaps sessions idle
/// longer than STDIO_IDLE.
fn stdio_checkout(
    server_id: &str,
    command: &str,
    args: &[String],
    env: &[(String, String)],
) -> Result<StdioCheckoutResult, String> {
    let fingerprint = stdio_fingerprint(command, args, env);
    {
        let mut pool = stdio_pool().lock().map_err(|e| e.to_string())?;
        let now = Instant::now();
        for list in pool.values_mut() {
            list.retain(|p| now.duration_since(p.last_used) < STDIO_IDLE);
        }
        if let Some(list) = pool.get_mut(server_id) {
            while let Some(mut p) = list.pop() {
                if p.fingerprint == fingerprint && p.session.is_alive() {
                    return Ok((p.session, fingerprint, p.info));
                }
                // stale config or dead child: dropped here (drop kills it)
            }
        }
    }
    Ok((StdioSession::spawn(command, args, env)?, fingerprint, None))
}

/// Give a healthy session back for reuse. The pool is capped so pathological
/// concurrency cannot accumulate unbounded children.
fn stdio_return(
    server_id: &str,
    fingerprint: String,
    session: StdioSession,
    info: Option<(Value, String)>,
) {
    if let Ok(mut pool) = stdio_pool().lock() {
        let list = pool.entry(server_id.to_string()).or_default();
        if list.len() < STDIO_POOL_MAX {
            list.push(PooledStdio {
                session,
                fingerprint,
                last_used: Instant::now(),
                info,
            });
        }
        // over the cap: `session` is dropped here (child killed)
    }
}

/// Evict and kill any warm stdio child processes belonging to `server_id`.
pub fn stdio_evict(server_id: &str) {
    if let Ok(mut pool) = stdio_pool().lock() {
        pool.remove(server_id);
    }
}

/// Kill every pooled child. Called on app exit so no process outlives the app.
pub fn stdio_shutdown() {
    if let Ok(mut pool) = stdio_pool().lock() {
        pool.clear();
    }
}

struct McpClient {
    http: reqwest::Client,
    url: String,
    transport: String,
    bearer: Option<String>,
    headers: Vec<(String, String)>,
    session_id: Option<String>,
    protocol_version: Option<String>,
    legacy_endpoint: Option<String>,
    legacy_sse: Option<SseReader>,
    next_id: u64,
    stdio: Option<StdioSession>,
    stdio_server_id: Option<String>,
    stdio_fingerprint: Option<String>,
    /// Handshake result carried with a pooled session (skips re-initialize).
    stdio_info: Option<(Value, String)>,
}

impl McpClient {
    fn new(
        url: String,
        transport: String,
        bearer: Option<String>,
        headers: Vec<(String, String)>,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            http,
            url,
            transport,
            bearer,
            headers,
            session_id: None,
            protocol_version: None,
            legacy_endpoint: None,
            legacy_sse: None,
            next_id: 0,
            stdio: None,
            stdio_server_id: None,
            stdio_fingerprint: None,
            stdio_info: None,
        })
    }

    /// stdio transport: the server is a local process speaking JSON-RPC over
    /// stdin/stdout (one JSON message per line). Reuses a warm pooled child
    /// when the command line is unchanged — spawning npx/uvx costs seconds.
    fn new_stdio(
        server_id: &str,
        command: &str,
        args: Vec<String>,
        env: Vec<(String, String)>,
        headers: Vec<(String, String)>,
    ) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .build()
            .map_err(|e| e.to_string())?;
        let (session, fingerprint, info) = stdio_checkout(server_id, command, &args, &env)?;
        Ok(Self {
            http,
            url: String::new(),
            transport: "stdio".to_string(),
            bearer: None,
            headers,
            session_id: None,
            protocol_version: info.as_ref().map(|(_, p)| p.clone()),
            legacy_endpoint: None,
            legacy_sse: None,
            next_id: 0,
            stdio: Some(session),
            stdio_server_id: Some(server_id.to_string()),
            stdio_fingerprint: Some(fingerprint),
            stdio_info: info,
        })
    }

    /// Handshake data already attached to this client (present when the
    /// session came from the warm pool, or after `handshake()` ran).
    fn handshake_info(&self) -> Option<(Value, String)> {
        self.stdio_info.clone()
    }

    /// Return a healthy child to the pool for the next call; a failed
    /// interaction drops it (killed) so the next call respawns clean.
    fn recycle_stdio(&mut self, healthy: bool) {
        if let (Some(id), Some(fp), Some(session)) = (
            self.stdio_server_id.take(),
            self.stdio_fingerprint.take(),
            self.stdio.take(),
        ) {
            if healthy {
                stdio_return(&id, fp, session, self.stdio_info.take());
            }
        }
    }

    fn apply_auth(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(t) = &self.bearer {
            req = req.bearer_auth(t);
        }
        for (k, v) in &self.headers {
            // `.json()` already sets Content-Type, and reqwest APPENDS headers,
            // so a second copy makes strict servers reject the call outright
            // (Context7 answers 415 "Content-Type must be application/json").
            // Custom headers are honoured for everything except this one.
            if k.eq_ignore_ascii_case("content-type") {
                continue;
            }
            req = req.header(k.as_str(), v.as_str());
        }
        req
    }

    /// POST one JSON-RPC payload to the streamable endpoint: accepts both
    /// response shapes, applies auth, negotiated MCP-Protocol-Version, and
    /// session headers, and lets `.json()` set Content-Type exactly once.
    fn post_rpc(&self, url: &str, payload: &Value) -> reqwest::RequestBuilder {
        let req = self
            .http
            .post(url)
            .header("Accept", "application/json, text/event-stream")
            .json(payload);
        let mut req = self.apply_auth(req);
        if let Some(s) = &self.session_id {
            req = req.header("Mcp-Session-Id", s);
        }
        if let Some(pv) = &self.protocol_version {
            req = req.header("MCP-Protocol-Version", pv);
        }
        req
    }

    /// Full request/response JSON-RPC call. Returns the `result` value.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let id = self.next_id;
        let payload = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if let Some(stdio) = self.stdio.as_mut() {
            stdio.write_line(&payload)?;
            let raw = stdio.read_until(id, SSE_IDLE_DEADLINE)?;
            if let Some(err) = raw.get("error") {
                return Err(format!("MCP error: {}", err));
            }
            return raw
                .get("result")
                .cloned()
                .ok_or_else(|| "MCP response had no result".to_string());
        }
        let raw = if self.transport == "sse" {
            self.rpc_legacy_sse(&payload, id, true)
                .await?
                .ok_or_else(|| "MCP server gave no response".to_string())?
        } else {
            self.rpc_streamable(&payload, id).await?
        };
        if let Some(err) = raw.get("error") {
            return Err(format!("MCP error: {}", err));
        }
        raw.get("result")
            .cloned()
            .ok_or_else(|| "MCP response had no result".to_string())
    }

    /// JSON-RPC notification (no id, no response expected).
    async fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        let payload = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        if let Some(stdio) = self.stdio.as_mut() {
            stdio.write_line(&payload)?;
            return Ok(());
        }
        if self.transport == "sse" {
            self.rpc_legacy_sse(&payload, 0, false).await?;
        } else {
            let resp = tokio::time::timeout(
                REQUEST_DEADLINE,
                self.post_rpc(&self.url, &payload).send(),
            )
            .await
            .map_err(|_| "MCP notify timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() && resp.status().as_u16() != 202 {
                return Err(format!("MCP notify failed: HTTP {}", resp.status()));
            }
        }
        Ok(())
    }

    /// Streamable HTTP: single POST; response is JSON or an SSE stream.
    async fn rpc_streamable(&mut self, payload: &Value, want_id: u64) -> Result<Value, String> {
        let resp = tokio::time::timeout(
            REQUEST_DEADLINE,
            self.post_rpc(&self.url, payload).send(),
        )
        .await
        .map_err(|_| "MCP request timed out".to_string())?
        .map_err(|e| e.to_string())?;
        let status = resp.status();
        if let Some(s) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
        {
            self.session_id = Some(s.to_string());
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let head: String = body.chars().take(300).collect();
            return Err(format!("MCP HTTP {}: {}", status, head));
        }
        let ctype = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if ctype.contains("text/event-stream") {
            let mut reader = SseReader::new(resp);
            let deadline = SSE_IDLE_DEADLINE;
            loop {
                match reader.next_event(deadline).await? {
                    Some((_etype, data)) => {
                        if data.trim() == "[DONE]" {
                            continue;
                        }
                        if let Ok(v) = serde_json::from_str::<Value>(&data) {
                            if v.get("id").and_then(|i| i.as_u64()) == Some(want_id) {
                                return Ok(v);
                            }
                        }
                    }
                    None => return Err("MCP SSE stream closed without a response".to_string()),
                }
            }
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        if v.get("id").and_then(|i| i.as_u64()) == Some(want_id) {
            Ok(v)
        } else {
            Err("MCP response id mismatch".to_string())
        }
    }

    /// Legacy HTTP+SSE (2024-11-05): opens one persistent GET SSE stream per
    /// client session, caches the `endpoint` URL, and reuses that SSE channel
    /// across `initialize` -> `notifications/initialized` -> `tools/list`/`call`.
    async fn rpc_legacy_sse(
        &mut self,
        payload: &Value,
        want_id: u64,
        expect_response: bool,
    ) -> Result<Option<Value>, String> {
        let deadline = SSE_IDLE_DEADLINE;
        if self.legacy_sse.is_none() || self.legacy_endpoint.is_none() {
            let mut req = self.http.get(&self.url).header("Accept", "text/event-stream");
            req = self.apply_auth(req);
            let resp = tokio::time::timeout(REQUEST_DEADLINE, req.send())
                .await
                .map_err(|_| "MCP SSE handshake timed out".to_string())?
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return Err(format!("MCP SSE handshake failed: HTTP {}", resp.status()));
            }
            let mut reader = SseReader::new(resp);
            let endpoint: String = loop {
                match reader.next_event(deadline).await? {
                    Some((etype, data)) if etype == "endpoint" => break data.trim().to_string(),
                    Some(_) => continue,
                    None => return Err("MCP SSE stream closed before endpoint event".to_string()),
                }
            };
            if endpoint.is_empty() {
                return Err("MCP server sent an empty endpoint".to_string());
            }
            let endpoint_url = resolve_url(&self.url, &endpoint)?;
            self.legacy_endpoint = Some(endpoint_url);
            self.legacy_sse = Some(reader);
        }
        let endpoint_url = self.legacy_endpoint.clone().unwrap();
        let preq = self.http.post(&endpoint_url).json(payload);
        let preq = self.apply_auth(preq);
        let presp = tokio::time::timeout(REQUEST_DEADLINE, preq.send())
            .await
            .map_err(|_| "MCP POST timed out".to_string())?
            .map_err(|e| e.to_string())?;
        if !presp.status().is_success() && presp.status().as_u16() != 202 {
            let status = presp.status();
            let body = presp.text().await.unwrap_or_default();
            let head: String = body.chars().take(300).collect();
            return Err(format!("MCP POST {}: {}", status, head));
        }
        if !expect_response {
            return Ok(None);
        }
        let reader = self
            .legacy_sse
            .as_mut()
            .ok_or_else(|| "MCP SSE stream closed".to_string())?;
        loop {
            match reader.next_event(deadline).await? {
                Some((etype, data)) => {
                    if etype != "message" || data.trim() == "[DONE]" {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(&data) {
                        if v.get("id").and_then(|i| i.as_u64()) == Some(want_id) {
                            return Ok(Some(v));
                        }
                    }
                }
                None => {
                    // The mutable borrow of `self.legacy_sse` is still active
                    // here; this client is short-lived, so just report the
                    // closed stream instead of resetting the field in place.
                    return Err("MCP SSE stream closed without a response".to_string());
                }
            }
        }
    }

    /// initialize -> notifications/initialized. Returns (server_info, protocol_version).
    async fn handshake(&mut self) -> Result<(Value, String), String> {
        let result = self
            .call(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": CLIENT_NAME, "version": CLIENT_VERSION }
                }),
            )
            .await?;
        let server_info = result.get("serverInfo").cloned().unwrap_or(json!({}));
        let protocol = result
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let valid_date_rev = protocol.len() == 10
            && protocol.as_bytes()[4] == b'-'
            && protocol.as_bytes()[7] == b'-'
            && protocol.chars().filter(|c| *c != '-').all(|c| c.is_ascii_digit());
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&protocol.as_str()) && !valid_date_rev {
            return Err(format!(
                "unsupported MCP protocol version '{}' (supported: {})",
                protocol,
                SUPPORTED_PROTOCOL_VERSIONS.join(", ")
            ));
        }
        self.protocol_version = Some(protocol.clone());
        let _ = self.notify("notifications/initialized", json!({})).await;
        self.stdio_info = Some((server_info.clone(), protocol.clone()));
        Ok((server_info, protocol))
    }
}

/// Incremental SSE event reader over a reqwest streaming response.
struct SseReader {
    resp: reqwest::Response,
    buf: String,
}

impl SseReader {
    fn new(resp: reqwest::Response) -> Self {
        Self { resp, buf: String::new() }
    }

    /// Returns the next `(event_type, data)` pair, or None on clean EOF.
    async fn next_event(&mut self, timeout: Duration) -> Result<Option<(String, String)>, String> {
        loop {
            if let Some(pos) = self.buf.find("\n\n") {
                let raw = self.buf[..pos].to_string();
                self.buf = self.buf[pos + 2..].to_string();
                return Ok(Some(parse_sse_event(&raw)));
            }
            let chunk = tokio::time::timeout(timeout, self.resp.chunk())
                .await
                .map_err(|_| "timed out waiting for MCP SSE event".to_string())?
                .map_err(|e| e.to_string())?;
            match chunk {
                Some(bytes) => self.buf.push_str(&String::from_utf8_lossy(&bytes)),
                None => {
                    let rest = self.buf.trim().to_string();
                    self.buf.clear();
                    if rest.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(parse_sse_event(&rest)));
                }
            }
        }
    }
}

fn parse_sse_event(raw: &str) -> (String, String) {
    let mut etype = "message".to_string();
    let mut data_lines: Vec<String> = Vec::new();
    for line in raw.lines() {
        if line.starts_with(':') {
            continue; // comment / keep-alive
        } else if let Some(v) = line.strip_prefix("event:") {
            etype = v.trim().to_string();
        } else if let Some(v) = line.strip_prefix("data:") {
            data_lines.push(v.strip_prefix(' ').unwrap_or(v).to_string());
        }
    }
    (etype, data_lines.join("\n"))
}

fn resolve_url(base: &str, endpoint: &str) -> Result<String, String> {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        return Ok(endpoint.to_string());
    }
    let base_url = reqwest::Url::parse(base).map_err(|e| e.to_string())?;
    base_url.join(endpoint).map(|u| u.to_string()).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Auth resolution + client construction
// ---------------------------------------------------------------------------

/// Resolve the credential for a server: explicit Bearer <redacted> first, then OAuth token.
fn resolve_bearer(server_id: &str, meta: &ServerMeta) -> Option<String> {
    match meta.auth_type.as_str() {
        "oauth" => oauth_access_token(server_id).or_else(|| kr_get(&format!("{}{}", BEARER_TOKEN_PREFIX, server_id))),
        "bearer" => kr_get(&format!("{}{}", BEARER_TOKEN_PREFIX, server_id)),
        _ => oauth_access_token(server_id).or_else(|| kr_get(&format!("{}{}", BEARER_TOKEN_PREFIX, server_id))),
    }
}

fn oauth_access_token(server_id: &str) -> Option<String> {
    let raw = kr_get(&format!("{}{}", OAUTH_TOKEN_PREFIX, server_id))?;
    let v: Value = serde_json::from_str(&raw).ok()?;
    v.get("access_token").and_then(|t| t.as_str()).map(|s| s.to_string())
}

/// Build a client, refreshing an expired OAuth access token first when the
/// server stores a refresh token. A failed refresh surfaces honestly instead
/// of sending a known-expired bearer.
async fn build_mcp_client(
    row: &ServerRow,
    meta: &ServerMeta,
) -> Result<McpClient, String> {
    if meta.auth_type == "oauth"
        && !meta.oauth_token_url.trim().is_empty()
        && !meta.oauth_client_id.trim().is_empty()
    {
        let key = format!("{}{}", OAUTH_TOKEN_PREFIX, row.id);
        if let Some(raw) = kr_get(&key) {
            if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                let exp = v.get("expires_at").and_then(|x| x.as_i64());
                let needs_refresh = exp
                    .map(|e| e <= chrono::Utc::now().timestamp() + 60)
                    .unwrap_or(false);
                if needs_refresh {
                    let rt = v.get("refresh_token").and_then(|x| x.as_str());
                    if let Some(refresh_token) = rt {
                        let http = reqwest::Client::builder()
                            .timeout(Duration::from_secs(20))
                            .build()
                            .map_err(|e| e.to_string())?;
                        let resp = http
                            .post(&meta.oauth_token_url)
                            .form(&[
                                ("grant_type", "refresh_token"),
                                ("refresh_token", refresh_token),
                                ("client_id", meta.oauth_client_id.as_str()),
                                ("resource", row.url.as_str()),
                            ])
                            .send()
                            .await
                            .map_err(|e| format!("OAuth refresh request failed: {}", e))?;
                        let body: Value = resp
                            .json()
                            .await
                            .map_err(|e| format!("OAuth refresh response invalid: {}", e))?;
                        if let Some(err) = body.get("error") {
                            let desc = body
                                .get("error_description")
                                .and_then(|x| x.as_str())
                                .unwrap_or("");
                            return Err(format!("OAuth token refresh failed: {} {}", err, desc)
                                .trim()
                                .to_string());
                        }
                        if let Some(access) = body.get("access_token").and_then(|x| x.as_str()) {
                            let expires_in = body.get("expires_in").and_then(|x| x.as_i64());
                            let refresh_next = body
                                .get("refresh_token")
                                .and_then(|x| x.as_str())
                                .or(Some(refresh_token));
                            let stored = json!({
                                "access_token": access,
                                "refresh_token": refresh_next,
                                "token_type": body.get("token_type").and_then(|x| x.as_str()).unwrap_or("Bearer"),
                                "expires_at": expires_in.map(|s| chrono::Utc::now().timestamp() + s),
                            });
                            kr_set(
                                &key,
                                &serde_json::to_string(&stored).map_err(|e| e.to_string())?,
                            )?;
                        } else {
                            return Err("OAuth refresh returned no access_token — re-authenticate".to_string());
                        }
                    } else {
                        return Err(format!(
                            "OAuth access token for '{}' expired and no refresh token is stored — re-authenticate",
                            row.name
                        ));
                    }
                }
            }
        }
    }
    build_client(row, meta)
}

fn build_client(row: &ServerRow, meta: &ServerMeta) -> Result<McpClient, String> {
    if !row.enabled {
        return Err("MCP server is disabled".to_string());
    }
    let env = resolve_secret_map(&row.id, SECRET_ENV_PREFIX, &meta.env);
    let headers = resolve_secret_map(&row.id, SECRET_HEADER_PREFIX, &meta.headers);
    if row.transport == "stdio" {
        if meta.command.trim().is_empty() {
            return Err("stdio server has no command configured".to_string());
        }
        return McpClient::new_stdio(
            &row.id,
            meta.command.trim(),
            meta.args.clone(),
            env,
            headers,
        );
    }
    McpClient::new(
        row.url.clone(),
        row.transport.clone(),
        resolve_bearer(&row.id, meta),
        headers,
    )
}

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct McpServerInput {
    pub name: String,
    pub transport: String, // streamable_http | sse | stdio
    pub url: String,
    pub auth_type: String, // none | bearer | oauth
    pub oauth_client_id: Option<String>,
    pub oauth_authorization_url: Option<String>,
    pub oauth_token_url: Option<String>,
    pub oauth_scopes: Option<String>,
    pub oauth_redirect_uri: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
    pub bearer_present: Option<bool>,
    /// stdio transport: the executable to launch (e.g. "npx").
    pub command: Option<String>,
    /// stdio transport: arguments passed to the command.
    pub args: Option<Vec<String>>,
    /// stdio transport: extra environment variables for the child process.
    pub env: Option<std::collections::HashMap<String, String>>,
    /// HTTP transports: extra headers sent with every request (e.g. header
    /// API keys). Stored in the app database — use the bearer field for
    /// secrets that belong in the OS keychain.
    pub headers: Option<std::collections::HashMap<String, String>>,
}

#[derive(Debug, Serialize)]
pub struct McpServerView {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub url: String,
    pub enabled: bool,
    pub auth_type: String,
    pub bearer_present: bool,
    pub oauth_configured: bool,
    pub oauth_connected: bool,
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,
    pub tool_count: i64,
    pub command: String,
    pub args: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
    pub headers: std::collections::HashMap<String, String>,
    /// Key names whose values live in the OS keyring instead of the config.
    pub secret_env_keys: Vec<String>,
    pub secret_header_keys: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct McpTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub tool_count: usize,
    pub server_name: String,
    pub protocol_version: String,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub risk_class: String,
    pub enabled: bool,
    pub server_id: String,
    pub server_name: String,
}

#[derive(Debug, Serialize)]
pub struct McpConnectResult {
    pub ok: bool,
    pub server_name: String,
    pub protocol_version: String,
    pub latency_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct McpCallAudit {
    pub at: String,
    pub server_id: String,
    pub tool: String,
    pub args_sha256: String,
    pub decision: String, // allowed | denied | approval_required
    pub policy: String,   // permission level that decided
}

#[derive(Debug, Serialize)]
pub struct McpCallResult {
    pub ok: bool,
    pub result: Value,
    pub is_error: bool,
    pub latency_ms: u64,
    pub approval_required: bool,
    pub audit: McpCallAudit,
}

#[derive(Debug, Serialize)]
pub struct OAuthStart {
    pub auth_url: String,
    pub state: String,
}

#[derive(Debug, Serialize)]
pub struct OAuthCallbackResult {
    pub ok: bool,
    pub expires_in: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct OAuthRevokeResult {
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Serialize)]
pub struct PermEntry {
    pub domain: String,
    pub level: String,
}

#[derive(Debug, Serialize)]
pub struct RegistryTool {
    pub name: String,
    pub description: String,
    pub provider: Option<String>,
    pub mcp_server: Option<String>,
    pub risk_class: String,
    pub enabled: bool,
    pub input_schema: Value,
    pub output_schema: Value,
    pub permission_requirements: Vec<String>,
    pub audit_policy: String,
}

// ---------------------------------------------------------------------------
// Server management commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn mcp_server_add(app: tauri::AppHandle, input: McpServerInput) -> Result<String, String> {
    validate_server_input(&input)?;
    let conn = open_db(&app)?;
    let id = uuid::Uuid::new_v4().simple().to_string();
    conn.execute(
        "INSERT INTO mcp_servers (id, name, transport, url, enabled) VALUES (?1, ?2, ?3, ?4, 1)",
        params![id, input.name.trim(), input.transport, input.url.trim()],
    )
    .map_err(|e| e.to_string())?;
    upsert_meta(&conn, &id, &input)?;
    write_mcp_config_from_db(&app)?;
    Ok(id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_server_update(
    app: tauri::AppHandle,
    server_id: String,
    input: McpServerInput,
) -> Result<(), String> {
    validate_server_input(&input)?;
    let conn = open_db(&app)?;
    let changed = conn
        .execute(
            "UPDATE mcp_servers SET name = ?1, transport = ?2, url = ?3 WHERE id = ?4",
            params![input.name.trim(), input.transport, input.url.trim(), server_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("MCP server not found: {}", server_id));
    }
    upsert_meta(&conn, &server_id, &input)?;
    // Evict any warm stdio process so updated command/args/env take effect cleanly.
    stdio_evict(&server_id);
    write_mcp_config_from_db(&app)?;
    Ok(())
}

fn upsert_meta(conn: &Connection, server_id: &str, input: &McpServerInput) -> Result<(), String> {
    // Preserve existing OAuth config when the edit form sends empty strings:
    // the list view intentionally omits OAuth secrets, so a plain
    // name/URL edit must not wipe the stored OAuth client config.
    let existing: Option<(String, String, String, String, String)> = conn
        .query_row(
            "SELECT oauth_client_id, oauth_authorization_url, oauth_token_url, oauth_scopes, oauth_redirect_uri
             FROM mcp_server_meta WHERE server_id = ?1",
            params![server_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .ok();
    let keep = |new_val: Option<&String>, old_val: Option<String>| -> String {
        match new_val {
            Some(v) if !v.trim().is_empty() => v.clone(),
            _ => old_val.unwrap_or_default(),
        }
    };
    let oauth_client_id = keep(input.oauth_client_id.as_ref(), existing.clone().map(|e| e.0));
    let oauth_authorization_url = keep(input.oauth_authorization_url.as_ref(), existing.clone().map(|e| e.1));
    let oauth_token_url = keep(input.oauth_token_url.as_ref(), existing.clone().map(|e| e.2));
    let oauth_scopes = keep(input.oauth_scopes.as_ref(), existing.clone().map(|e| e.3));
    let oauth_redirect_uri = keep(input.oauth_redirect_uri.as_ref(), existing.map(|e| e.4));
    // Split env/header values into keyring secrets and sanitized JSON-free
    // fields. Empty secret values preserve an existing keyring entry; removed
    // keys delete their keyring entry.
    let old_env: HashMap<String, String> = conn
        .query_row(
            "SELECT COALESCE(env,'{}') FROM mcp_server_meta WHERE server_id = ?1",
            params![server_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let old_headers: HashMap<String, String> = conn
        .query_row(
            "SELECT COALESCE(headers,'{}') FROM mcp_server_meta WHERE server_id = ?1",
            params![server_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let env_clean = sanitize_secret_map(
        server_id,
        SECRET_ENV_PREFIX,
        &input.env.clone().unwrap_or_default(),
        &old_env,
    )?;
    let headers_clean = sanitize_secret_map(
        server_id,
        SECRET_HEADER_PREFIX,
        &input.headers.clone().unwrap_or_default(),
        &old_headers,
    )?;
    conn.execute(
        "INSERT INTO mcp_server_meta
            (server_id, auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
             oauth_scopes, oauth_redirect_uri, allowed_tools, denied_tools, bearer_present,
             command, args, env, headers)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(server_id) DO UPDATE SET
            auth_type = excluded.auth_type,
            oauth_client_id = excluded.oauth_client_id,
            oauth_authorization_url = excluded.oauth_authorization_url,
            oauth_token_url = excluded.oauth_token_url,
            oauth_scopes = excluded.oauth_scopes,
            oauth_redirect_uri = excluded.oauth_redirect_uri,
            allowed_tools = excluded.allowed_tools,
            denied_tools = excluded.denied_tools,
            bearer_present = excluded.bearer_present,
            command = excluded.command,
            args = excluded.args,
            env = excluded.env,
            headers = excluded.headers",
        params![
            server_id,
            input.auth_type,
            oauth_client_id,
            oauth_authorization_url,
            oauth_token_url,
            oauth_scopes,
            oauth_redirect_uri,
            serde_json::to_string(input.allowed_tools.as_ref().unwrap_or(&Vec::new()))
                .unwrap_or_else(|_| "[]".to_string()),
            serde_json::to_string(input.denied_tools.as_ref().unwrap_or(&Vec::new()))
                .unwrap_or_else(|_| "[]".to_string()),
            input.bearer_present.unwrap_or(false) as i64,
            input.command.clone().unwrap_or_default().trim().to_string(),
            serde_json::to_string(input.args.as_deref().unwrap_or(&[]))
                .unwrap_or_else(|_| "[]".to_string()),
            maps_to_json(&env_clean),
            maps_to_json(&headers_clean),
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_server_remove(app: tauri::AppHandle, server_id: String) -> Result<(), String> {
    let conn = open_db(&app)?;
    // Collect stored secret env/header key names before deleting the meta row so
    // their keyring entries are removed too.
    let (env_raw, headers_raw): (String, String) = conn
        .query_row(
            "SELECT COALESCE(env,'{}'), COALESCE(headers,'{}') FROM mcp_server_meta WHERE server_id = ?1",
            [server_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap_or_default();
    // Drop the server's discovered tools and their metadata too; otherwise the
    // tool registry keeps listing orphaned tools from a removed server.
    conn.execute(
        "DELETE FROM mcp_tool_meta WHERE tool_name IN (SELECT name FROM tools WHERE mcp_server = ?1)",
        [server_id.as_str()],
    )
    .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM tools WHERE mcp_server = ?1", [server_id.as_str()])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM mcp_servers WHERE id = ?1", [server_id.as_str()])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM mcp_server_meta WHERE server_id = ?1", [server_id.as_str()])
        .map_err(|e| e.to_string())?;
    // Drop any credentials and kill any warm stdio subprocess so nothing leaks.
    stdio_evict(&server_id);
    kr_del(&format!("{}{}", BEARER_TOKEN_PREFIX, server_id));
    kr_del(&format!("{}{}", OAUTH_TOKEN_PREFIX, server_id));
    for (prefix, raw) in [
        (SECRET_ENV_PREFIX, env_raw),
        (SECRET_HEADER_PREFIX, headers_raw),
    ] {
        if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) {
            for k in map.keys().filter(|k| is_secret_name(k)) {
                kr_del(&format!("{}{}:{}", prefix, server_id, k));
            }
        }
    }
    write_mcp_config_from_db(&app)?;
    Ok(())
}

#[tauri::command]
pub async fn mcp_server_list(app: tauri::AppHandle) -> Result<Vec<McpServerView>, String> {
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare("SELECT id, name, transport, url, enabled FROM mcp_servers ORDER BY name")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)? != 0,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, transport, url, enabled) = row.map_err(|e| e.to_string())?;
        let meta = conn
            .query_row(
                "SELECT auth_type, oauth_client_id, oauth_authorization_url, oauth_token_url,
                        allowed_tools, denied_tools, bearer_present
                 FROM mcp_server_meta WHERE server_id = ?1",
                [&id],
                |r| {
                    let allowed: String = r.get(4)?;
                    let denied: String = r.get(5)?;
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        json_string_list(&allowed),
                        json_string_list(&denied),
                        r.get::<_, i64>(6)? != 0,
                    ))
                },
            )
            .unwrap_or((
                "none".to_string(),
                String::new(),
                String::new(),
                String::new(),
                Ok(Vec::new()),
                Ok(Vec::new()),
                false,
            ));
        let (auth_type, client_id, auth_url, token_url, allowed, denied, _bearer_present) = meta;
        // Presence is resolved from the keyring so OAuth sign-ins and cleared
        // tokens are reflected immediately.
        let bearer_present = bearer_present_for(&id);
        let allowed = allowed.unwrap_or_default();
        let denied = denied.unwrap_or_default();
        let tool_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tools WHERE mcp_server = ?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let (stdio_command, stdio_args, stdio_env, stdio_headers) = conn
            .query_row(
                "SELECT COALESCE(command,''), COALESCE(args,'[]'), COALESCE(env,'{}'), COALESCE(headers,'{}')
                 FROM mcp_server_meta WHERE server_id = ?1",
                [&id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .unwrap_or((
                String::new(),
                "[]".to_string(),
                "{}".to_string(),
                "{}".to_string(),
            ));
        let env_map: HashMap<String, String> =
            serde_json::from_str(&stdio_env).unwrap_or_default();
        let headers_map: HashMap<String, String> =
            serde_json::from_str(&stdio_headers).unwrap_or_default();
        let mut secret_env_keys: Vec<String> = env_map
            .keys()
            .filter(|k| is_secret_name(k))
            .cloned()
            .collect();
        let mut secret_header_keys: Vec<String> = headers_map
            .keys()
            .filter(|k| is_secret_name(k))
            .cloned()
            .collect();
        secret_env_keys.sort();
        secret_header_keys.sort();
        out.push(McpServerView {
            id: id.clone(),
            name,
            transport,
            url,
            enabled,
            auth_type: auth_type.clone(),
            bearer_present,
            oauth_configured: !client_id.is_empty() && !auth_url.is_empty() && !token_url.is_empty(),
            oauth_connected: kr_get(&format!("{}{}", OAUTH_TOKEN_PREFIX, id)).is_some(),
            allowed_tools: allowed,
            denied_tools: denied,
            tool_count,
            command: stdio_command,
            args: json_string_list(&stdio_args).unwrap_or_default(),
            env: env_map,
            headers: headers_map,
            secret_env_keys,
            secret_header_keys,
        });
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_server_enable(app: tauri::AppHandle, server_id: String) -> Result<(), String> {
    set_enabled(&app, &server_id, true)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_server_disable(app: tauri::AppHandle, server_id: String) -> Result<(), String> {
    stdio_evict(&server_id);
    set_enabled(&app, &server_id, false)
}

/// Disconnect a running MCP server (evicts/kills pooled stdio subprocesses).
#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_disconnect(server_id: String) -> Result<(), String> {
    stdio_evict(&server_id);
    Ok(())
}

fn set_enabled(app: &tauri::AppHandle, server_id: &str, enabled: bool) -> Result<(), String> {
    let conn = open_db(app)?;
    let changed = conn
        .execute(
            "UPDATE mcp_servers SET enabled = ?1 WHERE id = ?2",
            params![enabled as i64, server_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("MCP server not found: {}", server_id));
    }
    write_mcp_config_from_db(app)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tool discovery, registry normalization, test/connect
// ---------------------------------------------------------------------------

/// Classify MCP tool risk from its annotations (spec section 37).
fn classify_risk(tool: &Value) -> String {
    let ann = tool.get("annotations");
    let flag = |k: &str| ann.and_then(|a| a.get(k)).and_then(|v| v.as_bool()).unwrap_or(false);
    if flag("destructiveHint") {
        "high".to_string()
    } else if flag("readOnlyHint") {
        "low".to_string()
    } else {
        "moderate".to_string()
    }
}

fn tool_from_json(server_id: &str, server_name: &str, t: &Value, enabled: bool) -> McpToolInfo {
    McpToolInfo {
        name: t.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        description: t.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        input_schema: t.get("inputSchema").cloned().unwrap_or(json!({})),
        output_schema: t.get("outputSchema").cloned().unwrap_or(json!({})),
        risk_class: classify_risk(t),
        enabled,
        server_id: server_id.to_string(),
        server_name: server_name.to_string(),
    }
}

/// Normalize discovered tools into the Phase 1 `tools` registry table plus
/// Phase 7 `mcp_tool_meta` (schemas, permission requirements, audit policy).
fn upsert_registry(conn: &Connection, server_id: &str, tools: &[McpToolInfo]) -> Result<(), String> {
    for t in tools {
        conn.execute(
            "INSERT INTO tools (name, description, provider, mcp_server, risk_class, enabled)
             VALUES (?1, ?2, NULL, ?3, ?4, ?5)
             ON CONFLICT(name) DO UPDATE SET
                description = excluded.description,
                mcp_server = excluded.mcp_server,
                risk_class = excluded.risk_class",
            params![t.name, t.description, server_id, t.risk_class, t.enabled as i64],
        )
        .map_err(|e| e.to_string())?;
        let reqs = permission_requirements_for(&t.risk_class);
        conn.execute(
            "INSERT INTO mcp_tool_meta (tool_name, input_schema, output_schema, permission_requirements, audit_policy)
             VALUES (?1, ?2, ?3, ?4, 'always')
             ON CONFLICT(tool_name) DO UPDATE SET
                input_schema = excluded.input_schema,
                output_schema = excluded.output_schema,
                permission_requirements = excluded.permission_requirements",
            params![
                t.name,
                serde_json::to_string(&t.input_schema).unwrap_or_else(|_| "{}".to_string()),
                serde_json::to_string(&t.output_schema).unwrap_or_else(|_| "{}".to_string()),
                serde_json::to_string(&reqs).unwrap_or_else(|_| "[]".to_string()),
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn permission_requirements_for(risk_class: &str) -> Vec<String> {
    match risk_class {
        "high" => vec!["mcp:execute".to_string(), "ask_every_time".to_string()],
        "moderate" => vec!["mcp:execute".to_string()],
        _ => vec!["mcp:read".to_string()],
    }
}

fn enabled_map(conn: &Connection) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT name, enabled FROM tools WHERE mcp_server IS NOT NULL") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))) {
            for row in rows.flatten() {
                map.insert(row.0, row.1);
            }
        }
    }
    map
}

async fn discover_tools(
    row: &ServerRow,
    meta: &ServerMeta,
) -> Result<(Vec<McpToolInfo>, Value, String, u64), String> {
    let started = Instant::now();
    let mut client = build_mcp_client(row, meta).await?;
    let (server_info, protocol) = match client.handshake_info() {
        Some(info) => info,
        None => client.handshake().await?,
    };
    // Paginate: servers return a `nextCursor` until the listing is complete.
    let mut all: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_TOOL_PAGES {
        let params = match &cursor {
            Some(c) => json!({ "cursor": c }),
            None => json!({}),
        };
        let result = client.call("tools/list", params).await?;
        if let Some(arr) = result.get("tools").and_then(|v| v.as_array()) {
            all.extend(arr.iter().cloned());
        }
        cursor = result
            .get("nextCursor")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            .map(|c| c.to_string());
        if cursor.is_none() {
            break;
        }
    }
    let latency_ms = started.elapsed().as_millis() as u64;
    let tools: Vec<McpToolInfo> = all
        .iter()
        .map(|t| tool_from_json(&row.id, &row.name, t, true)) // enabled resolved from registry by caller
        .collect();
    // Everything above succeeded — keep the child warm for the next call.
    client.recycle_stdio(true);
    Ok((tools, server_info, protocol, latency_ms))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_connect(app: tauri::AppHandle, server_id: String) -> Result<McpConnectResult, String> {
    let (row, meta) = load_server(&app, &server_id)?;
    let started = Instant::now();
    let mut client = build_mcp_client(&row, &meta).await?;
    let protocol = match client.handshake_info() {
        Some((_info, protocol)) => protocol,
        None => client.handshake().await?.1,
    };
    // Connect is the natural warm-up point: keep the child for tool calls.
    client.recycle_stdio(true);
    Ok(McpConnectResult {
        ok: true,
        server_name: row.name,
        protocol_version: protocol,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_server_test(app: tauri::AppHandle, server_id: String) -> Result<McpTestResult, String> {
    let (row, meta) = load_server(&app, &server_id)?;
    let started = Instant::now();
    let outcome: Result<(usize, String), String> = async {
        let (tools, _info, protocol, _lat) = discover_tools(&row, &meta).await?;
        Ok((tools.len(), protocol))
    }
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    match outcome {
        Ok((tool_count, protocol_version)) => Ok(McpTestResult {
            ok: true,
            latency_ms,
            tool_count,
            server_name: row.name,
            protocol_version,
            error: None,
        }),
        Err(e) => Ok(McpTestResult {
            ok: false,
            latency_ms,
            tool_count: 0,
            server_name: row.name,
            protocol_version: String::new(),
            error: Some(e),
        }),
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_list_tools(app: tauri::AppHandle, server_id: String) -> Result<Vec<McpToolInfo>, String> {
    let (row, meta) = load_server(&app, &server_id)?;
    let (mut tools, _info, _protocol, _lat) = discover_tools(&row, &meta).await?;
    let conn = open_db(&app)?;
    let emap = enabled_map(&conn);
    for t in tools.iter_mut() {
        if let Some(e) = emap.get(&t.name) {
            t.enabled = *e;
        }
    }
    upsert_registry(&conn, &row.id, &tools)?;
    Ok(tools)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_list_resources(app: tauri::AppHandle, server_id: String) -> Result<Value, String> {
    let (row, meta) = load_server(&app, &server_id)?;
    let mut client = build_mcp_client(&row, &meta).await?;
    if client.handshake_info().is_none() {
        let _ = client.handshake().await?;
    }
    let result = client.call("resources/list", json!({})).await;
    let healthy = result.is_ok();
    client.recycle_stdio(healthy);
    result
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_list_prompts(app: tauri::AppHandle, server_id: String) -> Result<Value, String> {
    let (row, meta) = load_server(&app, &server_id)?;
    let mut client = build_mcp_client(&row, &meta).await?;
    if client.handshake_info().is_none() {
        let _ = client.handshake().await?;
    }
    let result = client.call("prompts/list", json!({})).await;
    let healthy = result.is_ok();
    client.recycle_stdio(healthy);
    result
}

// ---------------------------------------------------------------------------
// Tool registry (read-only view + enabled toggle)
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn mcp_tool_registry_list(app: tauri::AppHandle) -> Result<Vec<RegistryTool>, String> {
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT t.name, t.description, t.provider, t.mcp_server, t.risk_class, t.enabled,
                    m.input_schema, m.output_schema, m.permission_requirements, m.audit_policy
             FROM tools t LEFT JOIN mcp_tool_meta m ON m.tool_name = t.name
             WHERE t.mcp_server IS NOT NULL
             ORDER BY t.mcp_server, t.name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, i64>(5)? != 0,
                r.get::<_, Option<String>>(6)?.unwrap_or_else(|| "{}".to_string()),
                r.get::<_, Option<String>>(7)?.unwrap_or_else(|| "{}".to_string()),
                r.get::<_, Option<String>>(8)?.unwrap_or_else(|| "[]".to_string()),
                r.get::<_, Option<String>>(9)?.unwrap_or_else(|| "always".to_string()),
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        let (name, description, provider, mcp_server, risk_class, enabled, input_schema, output_schema, reqs, audit_policy) =
            row.map_err(|e| e.to_string())?;
        out.push(RegistryTool {
            name,
            description,
            provider,
            mcp_server,
            risk_class,
            enabled,
            input_schema: serde_json::from_str(&input_schema).unwrap_or(json!({})),
            output_schema: serde_json::from_str(&output_schema).unwrap_or(json!({})),
            permission_requirements: serde_json::from_str(&reqs).unwrap_or_default(),
            audit_policy,
        });
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_tool_set_enabled(app: tauri::AppHandle, tool_name: String, enabled: bool) -> Result<(), String> {
    let conn = open_db(&app)?;
    let changed = conn
        .execute(
            "UPDATE tools SET enabled = ?1 WHERE name = ?2",
            params![enabled as i64, tool_name],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("tool not found: {}", tool_name));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// mcp_call_tool — permission boundary + global policy enforcement
// ---------------------------------------------------------------------------

fn audit_entry(server_id: &str, tool: &str, args_json: &str, decision: &str, policy: &str) -> McpCallAudit {
    McpCallAudit {
        at: chrono::Utc::now().to_rfc3339(),
        server_id: server_id.to_string(),
        tool: tool.to_string(),
        args_sha256: sha256_hex(args_json),
        decision: decision.to_string(),
        policy: policy.to_string(),
    }
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_call_tool(
    app: tauri::AppHandle,
    server_id: String,
    tool_name: String,
    args_json: String,
) -> Result<McpCallResult, String> {
    let started = Instant::now();
    let latency = || started.elapsed().as_millis() as u64;
    let (row, meta) = load_server(&app, &server_id)?;

    // 1. Per-server permission boundary (master spec section 36).
    if meta.denied_tools.iter().any(|t| t == &tool_name) {
        let audit = audit_entry(&server_id, &tool_name, &args_json, "denied", "server:denied_tools");
        return Ok(McpCallResult {
            ok: false,
            result: json!({ "error": "tool is denied by this server's permission boundary" }),
            is_error: true,
            latency_ms: latency(),
            approval_required: false,
            audit,
        });
    }
    if !meta.allowed_tools.is_empty() && !meta.allowed_tools.iter().any(|t| t == &tool_name) {
        let audit = audit_entry(&server_id, &tool_name, &args_json, "denied", "server:allowed_tools");
        return Ok(McpCallResult {
            ok: false,
            result: json!({ "error": "tool is not in this server's allowed-tools boundary" }),
            is_error: true,
            latency_ms: latency(),
            approval_required: false,
            audit,
        });
    }

    // 2. Global + temporal MCP permission policy (respects perm_grant & scheduler).
    let level = {
        let conn = open_db(&app)?;
        let tool_enabled: Option<i64> = conn
            .query_row(
                "SELECT enabled FROM tools WHERE name = ?1 AND mcp_server = ?2",
                params![tool_name.as_str(), server_id.as_str()],
                |r| r.get(0),
            )
            .ok();
        if tool_enabled == Some(0) {
            let audit = audit_entry(&server_id, &tool_name, &args_json, "denied", "tool:disabled");
            return Ok(McpCallResult {
                ok: false,
                result: json!({ "error": "tool is disabled in the tool registry" }),
                is_error: true,
                latency_ms: latency(),
                approval_required: false,
                audit,
            });
        }
        perm_get_effective_level(&conn, "", &tool_name, "mcp")
    };
    if level == "deny" {
        let audit = audit_entry(&server_id, &tool_name, &args_json, "denied", "domain:mcp=deny");
        return Ok(McpCallResult {
            ok: false,
            result: json!({ "error": "MCP tool calls are denied by the permission center" }),
            is_error: true,
            latency_ms: latency(),
            approval_required: false,
            audit,
        });
    }
    if level == "ask_every_time" {
        let audit = audit_entry(&server_id, &tool_name, &args_json, "approval_required", "domain:mcp=ask_every_time");
        return Ok(McpCallResult {
            ok: false,
            result: json!({ "status": "approval_required" }),
            is_error: false,
            latency_ms: latency(),
            approval_required: true,
            audit,
        });
    }

    // 3. Execute. (Phase 9 owns the persistent audit log; the audit entry is
    //    returned in the result payload so the caller can record it.)
    let args: Value = serde_json::from_str(&args_json)
        .map_err(|e| format!("args_json is not valid JSON: {}", e))?;
    let mut client = build_mcp_client(&row, &meta).await?;
    if client.handshake_info().is_none() {
        let _ = client.handshake().await?;
    }
    let result = client
        .call("tools/call", json!({ "name": tool_name, "arguments": args }))
        .await;
    // Session-level health decides pooling: a tool-level error is still a
    // healthy protocol exchange and keeps the child warm for the next call.
    let healthy = result.is_ok();
    client.recycle_stdio(healthy);
    let audit = audit_entry(&server_id, &tool_name, &args_json, "allowed", &format!("domain:mcp={}", level));
    match result {
        Ok(v) => {
            let is_error = v.get("isError").and_then(|b| b.as_bool()).unwrap_or(false);
            Ok(McpCallResult {
                ok: !is_error,
                result: v,
                is_error,
                latency_ms: latency(),
                approval_required: false,
                audit,
            })
        }
        Err(e) => Ok(McpCallResult {
            ok: false,
            result: json!({ "error": e }),
            is_error: true,
            latency_ms: latency(),
            approval_required: false,
            audit,
        }),
    }
}

// ---------------------------------------------------------------------------
// OAuth 2.1 + PKCE (RFC 7636 / RFC 8414 style discovery)
// ---------------------------------------------------------------------------

fn redirect_uri_for(meta: &ServerMeta) -> String {
    if meta.oauth_redirect_uri.trim().is_empty() {
        DEFAULT_REDIRECT_URI.to_string()
    } else {
        meta.oauth_redirect_uri.trim().to_string()
    }
}

/// Try RFC 9728 Protected Resource Metadata first, then RFC 8414
/// Authorization Server Metadata against the MCP server origin.
async fn discover_oauth_metadata(server_url: &str) -> Option<Value> {
    let parsed = reqwest::Url::parse(server_url).ok()?;
    let host = parsed.host_str()?;
    let origin = format!(
        "{}://{}{}",
        parsed.scheme(),
        host,
        parsed.port().map(|p| format!(":{}", p)).unwrap_or_default()
    );
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;

    // Step 1: RFC 9728 Protected Resource Metadata (MCP 2025-06-18+ standard).
    // Try the path-suffixed form first, then the origin root.
    let path = parsed.path().trim_end_matches('/');
    let mut prm_urls = vec![format!("{}/.well-known/oauth-protected-resource", origin)];
    if !path.is_empty() && path != "/" {
        prm_urls.insert(
            0,
            format!("{}/.well-known/oauth-protected-resource{}", origin, path),
        );
    }
    let mut as_origin = origin.clone();
    for prm_url in prm_urls {
        if let Ok(resp) = http.get(&prm_url).send().await {
            if resp.status().is_success() {
                if let Ok(doc) = resp.json::<Value>().await {
                    if let Some(first_as) = doc
                        .get("authorization_servers")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|v| v.as_str())
                    {
                        as_origin = first_as.trim_end_matches('/').to_string();
                    }
                    break;
                }
            }
        }
    }

    // Step 2: RFC 8414 Authorization Server Metadata (and OIDC fallback).
    let well_known = format!("{}/.well-known/oauth-authorization-server", as_origin);
    let oidc_well_known = format!("{}/.well-known/openid-configuration", as_origin);
    for url in [well_known, oidc_well_known] {
        if let Ok(resp) = http.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(doc) = resp.json::<Value>().await {
                    return Some(doc);
                }
            }
        }
    }
    None
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let hex = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

type OAuthWaiter = tokio::sync::oneshot::Receiver<(String, String)>;

fn oauth_waiters() -> &'static std::sync::Mutex<HashMap<String, OAuthWaiter>> {
    static WAITERS: std::sync::OnceLock<std::sync::Mutex<HashMap<String, OAuthWaiter>>> =
        std::sync::OnceLock::new();
    WAITERS.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

/// Bind the OAuth redirect URI locally for one callback and register a waiter
/// keyed by `state`. Returns false when the redirect URI is not loopback or the
/// port cannot be bound (manual code paste still works).
async fn spawn_oauth_callback_listener(redirect_uri: &str, state: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(redirect_uri) else {
        return false;
    };
    let host = url.host_str().unwrap_or("");
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        return false;
    }
    let bind_host = if host == "localhost" { "127.0.0.1" } else { host };
    let port = url.port_or_known_default().unwrap_or(18793);
    let path = url.path().to_string();
    let addr = format!("{}:{}", bind_host, port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(_) => return false,
    };
    let (tx, rx) = tokio::sync::oneshot::channel::<(String, String)>();
    if let Ok(mut map) = oauth_waiters().lock() {
        map.insert(state.to_string(), rx);
    }
    let expected_path = path;
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let mut tx = tx;
        let mut result: Option<(String, String)> = None;
        loop {
            // `tx.closed()` resolves when the waiter is cancelled/removed so
            // the loopback listener releases its port immediately.
            let accept = tokio::select! {
                _ = tx.closed() => break,
                res = tokio::time::timeout_at(deadline, listener.accept()) => res,
            };
            let Ok(Ok((mut stream, _addr))) = accept else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf)).await {
                Ok(Ok(n)) => n,
                _ => 0,
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let target = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("");
            let (req_path, query) = target.split_once('?').unwrap_or((target, ""));
            if req_path != expected_path {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                continue;
            }
            let mut code = String::new();
            let mut returned_state = String::new();
            let mut error = String::new();
            for kv in query.split('&') {
                if kv.is_empty() {
                    continue;
                }
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                let val = pct_decode(v);
                match k {
                    "code" => code = val,
                    "state" => returned_state = val,
                    "error" => error = val,
                    "error_description" if error.is_empty() => error = val,
                    _ => {}
                }
            }
            let ok_page = error.is_empty() && !code.is_empty();
            let (status, message) = if ok_page {
                (
                    "200 OK",
                    "Authorization complete — you can close this tab and return to Guild Foundry AI."
                        .to_string(),
                )
            } else {
                (
                    "400 Bad Request",
                    format!(
                        "Authorization failed: {}. You can close this tab.",
                        if error.is_empty() {
                            "missing authorization code".to_string()
                        } else {
                            error.clone()
                        }
                    ),
                )
            };
            let html = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>Guild Foundry AI</title></head><body><p>{}</p></body></html>",
                message
            );
            let resp = format!(
                "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                status,
                html.len(),
                html
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            result = Some((
                returned_state,
                if error.is_empty() {
                    code
                } else {
                    format!("\u{0}error:{}", error)
                },
            ));
            break;
        }
        if let Some(r) = result {
            let _ = tx.send(r);
        }
    });
    true
}

/// Launch an http(s) URL in the user's desktop browser.
#[tauri::command]
pub fn open_external_url(url: String) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(url.trim()).map_err(|e| format!("invalid URL '{}': {}", url, e))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs can be opened".to_string());
    }
    let target = parsed.to_string();
    #[cfg(target_os = "linux")]
    {
        let attempts: [(&str, Vec<String>); 2] = [
            ("xdg-open", vec![target.clone()]),
            ("gio", vec!["open".to_string(), target.clone()]),
        ];
        let mut errors = Vec::new();
        for (cmd, args) in attempts {
            match std::process::Command::new(cmd)
                .args(&args)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(_) => return Ok(()),
                Err(e) => errors.push(format!("{}: {}", cmd, e)),
            }
        }
        Err(format!(
            "could not launch a browser ({}). Open this URL manually: {}",
            errors.join("; "),
            target
        ))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err(format!(
            "automatic browser launch is not supported on this system; open this URL manually: {}",
            target
        ))
    }
}

/// RFC 7591 Dynamic Client Registration for remote MCP servers that support it.
async fn dynamic_client_register(reg_endpoint: &str, redirect_uri: &str) -> Option<String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .ok()?;
    let resp = http
        .post(reg_endpoint)
        .json(&json!({
            "client_name": "Guild Foundry AI",
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.json::<Value>().await.ok()?;
    body.get("client_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_oauth_start(app: tauri::AppHandle, server_id: String) -> Result<OAuthStart, String> {
    start_oauth_flow(&app, &server_id).await
}

async fn start_oauth_flow(app: &tauri::AppHandle, server_id: &str) -> Result<OAuthStart, String> {
    let (row, meta) = load_server(app, server_id)?;
    if meta.auth_type != "oauth" {
        return Err("server is not configured for OAuth".to_string());
    }
    let redirect = redirect_uri_for(&meta);
    let mut auth_url = meta.oauth_authorization_url.clone();
    let mut token_url = meta.oauth_token_url.clone();
    let mut client_id = meta.oauth_client_id.clone();
    let mut discovered_changed = false;

    if auth_url.is_empty() || token_url.is_empty() || client_id.is_empty() {
        if let Some(doc) = discover_oauth_metadata(&row.url).await {
            if auth_url.is_empty() {
                if let Some(s) = doc.get("authorization_endpoint").and_then(|v| v.as_str()) {
                    auth_url = s.to_string();
                    discovered_changed = true;
                }
            }
            if token_url.is_empty() {
                if let Some(s) = doc.get("token_endpoint").and_then(|v| v.as_str()) {
                    token_url = s.to_string();
                    discovered_changed = true;
                }
            }
            if client_id.is_empty() {
                if let Some(reg) = doc.get("registration_endpoint").and_then(|v| v.as_str()) {
                    if let Some(cid) = dynamic_client_register(reg, &redirect).await {
                        client_id = cid;
                        discovered_changed = true;
                    }
                }
            }
        }
    }
    if client_id.is_empty() || auth_url.is_empty() || token_url.is_empty() {
        return Err("OAuth is not fully configured for this server (need client id, authorization and token endpoints). \
                    The server's OAuth metadata may not support dynamic client registration; add the endpoints manually."
            .to_string());
    }
    // Persist discovered endpoints/client_id so callback & refresh always find them.
    if discovered_changed {
        if let Ok(conn) = open_db(app) {
            let _ = conn.execute(
                "UPDATE mcp_server_meta
                 SET oauth_client_id = ?1, oauth_authorization_url = ?2, oauth_token_url = ?3
                 WHERE server_id = ?4",
                params![client_id, auth_url, token_url, server_id],
            );
        }
        let _ = write_mcp_config_from_db(app);
    }

    // PKCE: 64-char verifier, challenge = BASE64URL(SHA256(verifier)).
    let verifier: String = rand::thread_rng()
        .sample_iter(&rand::distributions::Alphanumeric)
        .take(64)
        .map(char::from)
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hasher.finalize());
    let state = uuid::Uuid::new_v4().simple().to_string();

    // Persist verifier + resolved token_url & client_id in keyring under state key.
    let payload = serde_json::to_string(&json!({
        "verifier": verifier,
        "server_id": server_id,
        "token_url": token_url,
        "client_id": client_id,
    }))
    .map_err(|e| e.to_string())?;
    kr_set(&format!("{}{}", OAUTH_STATE_PREFIX, state), &payload)?;

    let sep = if auth_url.contains('?') { '&' } else { '?' };
    let mut url = format!(
        "{}{}response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
        auth_url,
        sep,
        pct(&client_id),
        pct(&redirect),
        pct(&challenge),
        pct(&state),
    );
    if !meta.oauth_scopes.trim().is_empty() {
        url.push_str(&format!("&scope={}", pct(meta.oauth_scopes.trim())));
    }
    // RFC 8707 resource indicator: the MCP server the token is for.
    url.push_str(&format!("&resource={}", pct(&row.url)));
    // Best-effort loopback callback listener for the browser flow; when binding
    // fails the UI can still complete with a pasted code.
    let _ = spawn_oauth_callback_listener(&redirect, &state).await;
    Ok(OAuthStart { auth_url: url, state })
}

#[tauri::command]
pub async fn mcp_oauth_callback(
    app: tauri::AppHandle,
    state: String,
    code: String,
) -> Result<OAuthCallbackResult, String> {
    exchange_oauth_code(&app, &state, &code).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn mcp_oauth_cancel(state: String) -> Result<(), String> {
    let mut map = oauth_waiters()
        .lock()
        .map_err(|e| format!("OAuth waiters lock poisoned: {}", e))?;
    map.remove(&state);
    Ok(())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_oauth_wait(
    app: tauri::AppHandle,
    state: String,
    timeout_ms: Option<u64>,
) -> Result<OAuthCallbackResult, String> {
    let rx = {
        let mut map = oauth_waiters()
            .lock()
            .map_err(|e| format!("OAuth waiters lock poisoned: {}", e))?;
        map.remove(&state).ok_or_else(|| {
            "no local browser callback listener is active for this sign-in — paste the authorization code manually"
                .to_string()
        })?
    };
    let wait_ms = timeout_ms.unwrap_or(300_000).clamp(5_000, 600_000);
    let (returned_state, code_or_error) = tokio::time::timeout(
        Duration::from_millis(wait_ms),
        rx,
    )
    .await
    .map_err(|_| {
        "timed out waiting for browser authorization — finish sign-in in the browser and paste the code manually"
            .to_string()
    })?
    .map_err(|_| "the local OAuth callback listener stopped before receiving a response".to_string())?;
    if let Some(err) = code_or_error.strip_prefix('\u{0}') {
        return Err(format!(
            "authorization was denied or failed: {}",
            err.strip_prefix("error:").unwrap_or(err)
        ));
    }
    if !returned_state.is_empty() && returned_state != state {
        return Err("OAuth state mismatch — restart authentication".to_string());
    }
    exchange_oauth_code(&app, &state, &code_or_error).await
}

async fn exchange_oauth_code(
    app: &tauri::AppHandle,
    state: &str,
    code: &str,
) -> Result<OAuthCallbackResult, String> {
    let key = format!("{}{}", OAUTH_STATE_PREFIX, state);
    let raw = kr_get(&key).ok_or_else(|| "unknown or expired OAuth state — restart authentication".to_string())?;
    kr_del(&key); // single-use
    let saved: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    let verifier = saved.get("verifier").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let server_id = saved.get("server_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if verifier.is_empty() || server_id.is_empty() {
        return Err("corrupt OAuth state — restart authentication".to_string());
    }
    let (row, meta) = load_server(app, &server_id)?;
    let token_url = saved
        .get("token_url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(meta.oauth_token_url.as_str())
        .to_string();
    let client_id = saved
        .get("client_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(meta.oauth_client_id.as_str())
        .to_string();
    if token_url.is_empty() || client_id.is_empty() {
        return Err("OAuth token endpoint or client_id is missing — reconfigure server".to_string());
    }
    let redirect = redirect_uri_for(&meta);
    let http = reqwest::Client::builder().timeout(Duration::from_secs(20)).build().map_err(|e| e.to_string())?;
    let resp = http
        .post(&token_url)
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect.as_str()),
            ("client_id", client_id.as_str()),
            ("code_verifier", verifier.as_str()),
            ("resource", row.url.as_str()),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let raw_body = resp.text().await.unwrap_or_default();
    let body: Value = serde_json::from_str(&raw_body)
        .map_err(|_| format!("token endpoint returned HTTP {}: {}", status, raw_body.chars().take(200).collect::<String>()))?;
    if !status.is_success() || body.get("error").is_some() {
        let err = body.get("error").and_then(|v| v.as_str()).unwrap_or("http_error");
        let desc = body.get("error_description").and_then(|v| v.as_str()).unwrap_or("");
        return Err(format!("token exchange failed ({}): {} {}", status, err, desc).trim().to_string());
    }
    let access = body
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "token endpoint returned no access_token".to_string())?;
    let expires_in = body.get("expires_in").and_then(|v| v.as_i64());
    let stored = json!({
        "access_token": access,
        "refresh_token": body.get("refresh_token").and_then(|v| v.as_str()),
        "token_type": body.get("token_type").and_then(|v| v.as_str()).unwrap_or("Bearer"),
        "expires_at": expires_in.map(|s| chrono::Utc::now().timestamp() + s),
    });
    kr_set(
        &format!("{}{}", OAUTH_TOKEN_PREFIX, server_id),
        &serde_json::to_string(&stored).map_err(|e| e.to_string())?,
    )?;
    Ok(OAuthCallbackResult { ok: true, expires_in })
}

/// Result of one-click Composio Connect setup.
#[derive(Debug, Serialize)]
pub struct ComposioSetup {
    pub server_id: String,
    pub name: String,
    pub auth_url: Option<String>,
    pub state: Option<String>,
    pub oauth_connected: bool,
    pub already_connected: bool,
    pub message: String,
}

/// One-click pre-wired Composio Connect remote MCP: creates (or reuses) the
/// server config, then starts the real browser OAuth flow. Never marks the
/// server connected before a real token is stored in the keyring.
#[tauri::command]
pub async fn mcp_composio_setup(app: tauri::AppHandle) -> Result<ComposioSetup, String> {
    let conn = open_db(&app)?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT id FROM mcp_servers WHERE id = ?1 OR url = ?2 ORDER BY (id = ?1) DESC, name ASC LIMIT 1",
            params![COMPOSIO_SERVER_ID, COMPOSIO_MCP_URL],
            |r| r.get(0),
        )
        .ok();
    let id = match existing {
        Some(id) => {
            conn.execute(
                "UPDATE mcp_servers SET transport = 'streamable_http', url = ?1, enabled = 1 WHERE id = ?2",
                params![COMPOSIO_MCP_URL, id],
            )
            .map_err(|e| e.to_string())?;
            let meta_exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM mcp_server_meta WHERE server_id = ?1",
                    [&id],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if meta_exists == 0 {
                conn.execute(
                    "INSERT INTO mcp_server_meta (server_id, auth_type, oauth_scopes, oauth_redirect_uri) VALUES (?1, 'oauth', ?2, ?3)",
                    params![id, COMPOSIO_DEFAULT_SCOPES, DEFAULT_REDIRECT_URI],
                )
                .map_err(|e| e.to_string())?;
            } else {
                conn.execute(
                    "UPDATE mcp_server_meta SET auth_type = 'oauth', \
                     oauth_scopes = CASE WHEN TRIM(oauth_scopes) = '' THEN ?2 ELSE oauth_scopes END \
                     WHERE server_id = ?1",
                    params![id, COMPOSIO_DEFAULT_SCOPES],
                )
                .map_err(|e| e.to_string())?;
            }
            id
        }
        None => {
            conn.execute(
                "INSERT INTO mcp_servers (id, name, transport, url, enabled)
                 VALUES (?1, 'Composio Connect', 'streamable_http', ?2, 1)",
                params![COMPOSIO_SERVER_ID, COMPOSIO_MCP_URL],
            )
            .map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO mcp_server_meta (server_id, auth_type, oauth_scopes, oauth_redirect_uri)
                 VALUES (?1, 'oauth', ?2, ?3)",
                params![COMPOSIO_SERVER_ID, COMPOSIO_DEFAULT_SCOPES, DEFAULT_REDIRECT_URI],
            )
            .map_err(|e| e.to_string())?;
            COMPOSIO_SERVER_ID.to_string()
        }
    };
    write_mcp_config_from_db(&app)?;
    if kr_get(&format!("{}{}", OAUTH_TOKEN_PREFIX, id)).is_some() {
        return Ok(ComposioSetup {
            server_id: id,
            name: "Composio Connect".to_string(),
            auth_url: None,
            state: None,
            oauth_connected: true,
            already_connected: true,
            message: "Composio Connect is already authorized on this computer.".to_string(),
        });
    }
    let start = start_oauth_flow(&app, &id).await.map_err(|e| {
        format!(
            "Composio Connect was added to your MCP servers, but starting OAuth failed: {}. Click Authenticate on the server card, or add the OAuth endpoints manually.",
            e
        )
    })?;
    Ok(ComposioSetup {
        server_id: id,
        name: "Composio Connect".to_string(),
        auth_url: Some(start.auth_url),
        state: Some(start.state),
        oauth_connected: false,
        already_connected: false,
        message: "Authorize Composio in your browser to finish connecting.".to_string(),
    })
}

/// Normalized entry from the Official MCP Registry (`registry.modelcontextprotocol.io`).
#[derive(Debug, Serialize)]
pub struct RegistryServerCard {
    pub name: String,
    pub description: String,
    pub version: String,
    pub transport: String,
    pub url: String,
    pub command: String,
    pub args: Vec<String>,
    pub repository: String,
}

/// Browse / search the Official MCP Registry (`registry.modelcontextprotocol.io/v0/servers`).
#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_registry_search(query: Option<String>, limit: Option<u32>) -> Result<Vec<RegistryServerCard>, String> {
    let lim = limit.unwrap_or(25).clamp(1, 50);
    let mut url = format!("https://registry.modelcontextprotocol.io/v0/servers?limit={}", lim);
    if let Some(q) = query.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        url.push_str(&format!("&search={}", pct(q)));
    }
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("guild-foundry-ai/0.1.0")
        .build()
        .map_err(|e| e.to_string())?;
    let resp = http
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("could not reach Official MCP Registry: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Official MCP Registry returned HTTP {}", resp.status()));
    }
    let body: Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid registry JSON: {}", e))?;
    let items = body
        .get("servers")
        .and_then(|v| v.as_array())
        .or_else(|| body.as_array())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for item in items {
        let srv = item.get("server").unwrap_or(&item);
        let name = srv.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if name.is_empty() {
            continue;
        }
        let description = srv.get("description").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let version = srv.get("version").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let repository = srv
            .pointer("/repository/url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // Prefer remote Streamable HTTP endpoint if advertised, else npm/pypi stdio package.
        let mut transport = String::new();
        let mut endpoint = String::new();
        let mut command = String::new();
        let mut args: Vec<String> = Vec::new();
        if let Some(remotes) = srv.get("remotes").and_then(|v| v.as_array()) {
            if let Some(r) = remotes.first() {
                endpoint = r.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let rtype = r.get("type").and_then(|v| v.as_str()).unwrap_or("streamable-http");
                transport = if rtype.contains("sse") {
                    "sse".to_string()
                } else {
                    "streamable_http".to_string()
                };
            }
        }
        if endpoint.is_empty() {
            if let Some(pkgs) = srv.get("packages").and_then(|v| v.as_array()) {
                if let Some(pkg) = pkgs.first() {
                    let reg_type = pkg.get("registryType").or_else(|| pkg.get("registry_type")).and_then(|v| v.as_str()).unwrap_or("");
                    let ident = pkg.get("identifier").or_else(|| pkg.get("name")).and_then(|v| v.as_str()).unwrap_or("");
                    if !ident.is_empty() {
                        transport = "stdio".to_string();
                        if reg_type.eq_ignore_ascii_case("pypi") {
                            command = "uvx".to_string();
                            args = vec![ident.to_string()];
                        } else {
                            command = "npx".to_string();
                            args = vec!["-y".to_string(), ident.to_string()];
                        }
                    }
                }
            }
        }
        if transport.is_empty() {
            continue;
        }
        out.push(RegistryServerCard {
            name,
            description,
            version,
            transport,
            url: endpoint,
            command,
            args,
            repository,
        });
    }
    Ok(out)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn mcp_oauth_revoke(app: tauri::AppHandle, server_id: String) -> Result<OAuthRevokeResult, String> {
    let key = format!("{}{}", OAUTH_TOKEN_PREFIX, server_id);
    let raw = kr_get(&key);
    let mut detail = String::from("no token stored");
    if let Some(raw) = raw {
        let v: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
        let access = v.get("access_token").and_then(|t| t.as_str()).unwrap_or("").to_string();
        // Best-effort RFC 7009 revocation: prefer the revocation_endpoint from
        // well-known metadata, else try token_url with "token" -> "revoke".
        let (_row, meta) = load_server(&app, &server_id)?;
        let mut revoke_url: Option<String> = None;
        if let Some(doc) = discover_oauth_metadata(&_row.url).await {
            revoke_url = doc.get("revocation_endpoint").and_then(|e| e.as_str()).map(|s| s.to_string());
        }
        if revoke_url.is_none() && meta.oauth_token_url.contains("/token") {
            revoke_url = Some(meta.oauth_token_url.replacen("/token", "/revoke", 1));
        }
        if let (Some(url), true) = (revoke_url, !access.is_empty()) {
            let http = reqwest::Client::builder().timeout(Duration::from_secs(10)).build().map_err(|e| e.to_string())?;
            let resp = http
                .post(&url)
                .form(&[
                    ("token", access.as_str()),
                    ("token_type_hint", "access_token"),
                    ("client_id", meta.oauth_client_id.as_str()),
                ])
                .send()
                .await;
            detail = match resp {
                Ok(r) if r.status().is_success() => format!("server revocation accepted ({})", url),
                Ok(r) => format!("server revocation returned HTTP {}; local token cleared", r.status()),
                Err(e) => format!("server revocation unreachable ({}); local token cleared", e),
            };
        } else {
            detail = "no revocation endpoint known; local token cleared".to_string();
        }
        kr_del(&key);
    }
    Ok(OAuthRevokeResult { ok: true, detail })
}

// ---------------------------------------------------------------------------
// Permission Center commands
// ---------------------------------------------------------------------------

/// Permission grant with time-based expiration and revocation support.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionGrant {
    pub id: String,
    pub agent_id: String,
    pub domain: String,
    pub tool: String,
    pub level: String,           // always_allow | ask_every_time | allow_project | allow_session | deny
    pub granted_at: String,      // RFC3339
    pub expires_at: Option<String>, // RFC3339, None = forever
    pub revoked_at: Option<String>, // RFC3339, None = active
    pub metadata: Option<String>, // JSON for context (e.g., {"reason": "user approved for 1 hour"})
}

/// Time duration presets for permission grants.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantDuration {
    Once,       // Single use (auto-revokes after execution)
    Hour,       // 1 hour
    Day,        // 24 hours
    Week,       // 7 days
    Forever,    // No expiration
}

impl GrantDuration {
    fn to_duration(self) -> Option<chrono::Duration> {
        match self {
            GrantDuration::Once => None, // stored once=true in metadata; consumed by its first use
            GrantDuration::Hour => Some(chrono::Duration::hours(1)),
            GrantDuration::Day => Some(chrono::Duration::days(1)),
            GrantDuration::Week => Some(chrono::Duration::weeks(1)),
            GrantDuration::Forever => None,
        }
    }
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Ensure the time-based permissions table exists.
fn ensure_permissions_temporal_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS permissions_temporal (
            id          TEXT PRIMARY KEY,
            agent_id    TEXT NOT NULL DEFAULT '',
            tool        TEXT NOT NULL DEFAULT '*',
            domain      TEXT NOT NULL,
            level       TEXT NOT NULL,
            granted_at  TEXT NOT NULL,
            expires_at  TEXT,                    -- NULL = forever
            revoked_at  TEXT,                    -- NULL = active
            metadata    TEXT,                    -- JSON context
            CHECK (level IN ('always_allow','ask_every_time','allow_project','allow_session','deny'))
        );
        CREATE INDEX IF NOT EXISTS idx_perm_temporal_domain ON permissions_temporal(domain);
        CREATE INDEX IF NOT EXISTS idx_perm_temporal_expires ON permissions_temporal(expires_at);
        CREATE INDEX IF NOT EXISTS idx_perm_temporal_agent ON permissions_temporal(agent_id);
        CREATE INDEX IF NOT EXISTS idx_perm_temporal_active ON permissions_temporal(revoked_at)
            WHERE revoked_at IS NULL;",
    )?;
    Ok(())
}

/// Get the effective permission level for a domain/tool, considering temporal grants.
pub fn perm_get_effective_level(
    conn: &Connection,
    agent_id: &str,
    tool: &str,
    domain: &str,
) -> String {
    let now = now_rfc3339();
    // Check temporal grants first (most specific match wins)
    let stmt = conn
        .prepare(
            "SELECT level FROM permissions_temporal
             WHERE agent_id IN ('', ?1)
               AND tool IN ('*', ?2)
               AND domain = ?3
               AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?4)
             ORDER BY
               CASE WHEN tool = ?2 THEN 0 ELSE 1 END,      -- tool-specific first
               CASE WHEN agent_id = ?1 THEN 0 ELSE 1 END,  -- then agent-specific
               granted_at DESC
             LIMIT 1",
        )
        .ok();
    if let Some(mut stmt) = stmt {
        if let Ok(level) = stmt.query_row(
            [agent_id, tool, domain, &now],
            |r| r.get::<_, String>(0),
        ) {
            return level;
        }
    }
    // Fall back to legacy static permissions
    perm_get_level(conn, domain)
}

/// Consume one-shot grants after their first successful execution.
pub fn perm_consume_once(app: &tauri::AppHandle, agent_id: &str, tool: &str, domain: &str) {
    let Ok(conn) = open_db(app) else { return };
    let now = now_rfc3339();
    let _ = conn.execute(
        "UPDATE permissions_temporal SET revoked_at = ?1
         WHERE revoked_at IS NULL
           AND metadata LIKE '%\"once\":true%'
           AND (agent_id = '' OR agent_id = ?2)
           AND (tool = '*' OR tool = ?3)
           AND domain = ?4",
        params![now, agent_id, tool, domain],
    );
}

/// Grant a time-based permission.
#[tauri::command]
pub async fn perm_grant(
    app: tauri::AppHandle,
    domain: String,
    tool: Option<String>,
    level: String,
    duration: GrantDuration,
    metadata: Option<String>,
) -> Result<PermissionGrant, String> {
    // Validate domain and level
    if !PERM_DOMAINS.contains(&domain.as_str()) {
        return Err(format!("unknown permission domain: {}", domain));
    }
    if !PERM_LEVELS.contains(&level.as_str()) {
        return Err(format!("unknown permission level: {}", level));
    }
    // Validate tool if provided
    if let Some(ref t) = tool {
        if t.trim().is_empty() {
            return Err("tool cannot be empty".to_string());
        }
    }

    let conn = open_db(&app)?;
    ensure_permissions_temporal_schema(&conn).map_err(|e| e.to_string())?;

    let grant_id = uuid::Uuid::new_v4().to_string();
    let granted_at = now_rfc3339();
    let expires_at = duration.to_duration().map(|d| {
        (chrono::Utc::now() + d).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    });

    // One-shot grants are marked in metadata and revoked after their first
    // successful use (see `perm_consume_once`).
    let mut metadata_value: Value = metadata
        .as_deref()
        .and_then(|m| serde_json::from_str::<Value>(m).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    if matches!(duration, GrantDuration::Once) {
        metadata_value["once"] = json!(true);
    }
    let metadata_str = if metadata_value
        .as_object()
        .map(|o| o.is_empty())
        .unwrap_or(true)
    {
        None
    } else {
        Some(metadata_value.to_string())
    };

    let tool = tool.unwrap_or_else(|| "*".to_string());
    let agent_id = String::new(); // Global grants for now; can extend to agent-specific later

    conn.execute(
        "INSERT INTO permissions_temporal
            (id, agent_id, tool, domain, level, granted_at, expires_at, metadata)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            grant_id,
            agent_id,
            tool,
            domain,
            level,
            granted_at,
            expires_at,
            metadata_str,
        ],
    )
    .map_err(|e| e.to_string())?;

    Ok(PermissionGrant {
        id: grant_id,
        agent_id,
        domain,
        tool,
        level,
        granted_at,
        expires_at,
        revoked_at: None,
        metadata,
    })
}

/// Revoke a permission grant by ID.
#[tauri::command(rename_all = "snake_case")]
pub async fn perm_revoke(app: tauri::AppHandle, grant_id: String) -> Result<(), String> {
    let conn = open_db(&app)?;
    let revoked_at = now_rfc3339();
    let changed = conn
        .execute(
            "UPDATE permissions_temporal SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
            params![revoked_at, grant_id],
        )
        .map_err(|e| e.to_string())?;
    if changed == 0 {
        return Err(format!("grant not found or already revoked: {}", grant_id));
    }
    Ok(())
}

/// List all active permission grants (optionally filtered by domain).
#[tauri::command]
pub async fn perm_list_grants(
    app: tauri::AppHandle,
    domain: Option<String>,
) -> Result<Vec<PermissionGrant>, String> {
    let conn = open_db(&app)?;
    ensure_permissions_temporal_schema(&conn).map_err(|e| e.to_string())?;

    let now = now_rfc3339();
    let (sql, params): (String, Vec<&dyn rusqlite::ToSql>) = if let Some(ref d) = domain {
        (
            "SELECT id, agent_id, tool, domain, level, granted_at, expires_at, revoked_at, metadata
             FROM permissions_temporal
             WHERE domain = ?1
               AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?2)
             ORDER BY granted_at DESC".to_string(),
            vec![d as &dyn rusqlite::ToSql, &now],
        )
    } else {
        (
            "SELECT id, agent_id, tool, domain, level, granted_at, expires_at, revoked_at, metadata
             FROM permissions_temporal
             WHERE revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > ?1)
             ORDER BY granted_at DESC".to_string(),
            vec![&now as &dyn rusqlite::ToSql],
        )
    };

    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params), |r| {
            Ok(PermissionGrant {
                id: r.get(0)?,
                agent_id: r.get(1)?,
                tool: r.get(2)?,
                domain: r.get(3)?,
                level: r.get(4)?,
                granted_at: r.get(5)?,
                expires_at: r.get(6)?,
                revoked_at: r.get(7)?,
                metadata: r.get(8)?,
            })
        })
        .map_err(|e| e.to_string())?;

    let mut grants = Vec::new();
    for row in rows {
        grants.push(row.map_err(|e| e.to_string())?);
    }
    Ok(grants)
}

/// Get effective permission level (considering temporal grants).
#[tauri::command(rename_all = "snake_case")]
pub async fn perm_get_effective(
    app: tauri::AppHandle,
    domain: String,
    tool: Option<String>,
    agent_id: Option<String>,
) -> Result<String, String> {
    if !PERM_DOMAINS.contains(&domain.as_str()) {
        return Err(format!("unknown permission domain: {}", domain));
    }
    let conn = open_db(&app)?;
    ensure_permissions_temporal_schema(&conn).map_err(|e| e.to_string())?;
    let tool = tool.unwrap_or_else(|| "*".to_string());
    let agent = agent_id.unwrap_or_default();
    Ok(perm_get_effective_level(&conn, &agent, &tool, &domain))
}

/// Clean up expired grants (call periodically or on startup).
#[tauri::command]
pub async fn perm_cleanup_expired(app: tauri::AppHandle) -> Result<usize, String> {
    let conn = open_db(&app)?;
    let now = now_rfc3339();
    let deleted = conn
        .execute(
            "DELETE FROM permissions_temporal
             WHERE expires_at IS NOT NULL
               AND expires_at <= ?1
               AND revoked_at IS NULL",
            params![now],
        )
        .map_err(|e| e.to_string())?;
    Ok(deleted)
}

// Legacy perm_get/perm_set/perm_list kept for backward compatibility

#[tauri::command]
pub async fn perm_get(app: tauri::AppHandle, domain: String) -> Result<String, String> {
    validate_perm(&domain, DEFAULT_PERM_LEVEL)?;
    let conn = open_db(&app)?;
    Ok(perm_get_effective_level(&conn, "", "*", &domain))
}

#[tauri::command]
pub async fn perm_set(app: tauri::AppHandle, domain: String, level: String) -> Result<(), String> {
    validate_perm(&domain, &level)?;
    let conn = open_db(&app)?;
    conn.execute(
        "INSERT INTO permissions (agent_id, tool, domain, mode) VALUES ('', '*', ?1, ?2)
         ON CONFLICT(agent_id, tool, domain) DO UPDATE SET mode = excluded.mode",
        params![domain, level],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn perm_list(app: tauri::AppHandle) -> Result<Vec<PermEntry>, String> {
    let conn = open_db(&app)?;
    Ok(PERM_DOMAINS
        .iter()
        .map(|d| PermEntry {
            domain: d.to_string(),
            level: perm_get_effective_level(&conn, "", "*", d),
        })
        .collect())
}

#[cfg(test)]
mod http_header_tests {
    use super::*;

    /// reqwest APPENDS headers, and `.json()` already sets Content-Type — so
    /// setting it a second time sends the header twice and strict MCP servers
    /// answer 415 ("Content-Type must be application/json", Context7's own
    /// text, reproduced against the live endpoint). This locks in that our
    /// streamable POST carries exactly one, even when a saved custom header
    /// tries to add another.
    #[test]
    fn streamable_post_sends_one_content_type() {
        let client = McpClient::new(
            "https://example.invalid/mcp".to_string(),
            "streamable_http".to_string(),
            Some("token".to_string()),
            vec![("Content-Type".to_string(), "application/json".to_string())],
        )
        .expect("client builds");
        let req = client
            .post_rpc(
                &client.url,
                &json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" }),
            )
            .build()
            .expect("request builds");
        let count = req
            .headers()
            .get_all(reqwest::header::CONTENT_TYPE)
            .iter()
            .count();
        assert_eq!(count, 1, "a duplicated Content-Type gets a 415 from strict servers");
        assert_eq!(
            req.headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        assert!(req.headers().get(reqwest::header::ACCEPT).is_some());
    }
}

#[cfg(test)]
mod stdio_pool_tests {
    use super::*;

    /// A tiny MCP-ish stdio server: answers every request with its own PID so
    /// tests can prove a child was reused (same PID) or replaced (new PID).
    fn fake_server_args() -> Vec<String> {
        let script = r#"
import sys, json, os
for line in sys.stdin:
    try:
        m = json.loads(line)
    except Exception:
        continue
    if "id" in m:
        print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"pid": os.getpid(), "method": m.get("method")}}), flush=True)
"#;
        vec!["-c".to_string(), script.to_string()]
    }

    fn ping_pid(session: &mut StdioSession) -> u64 {
        session
            .write_line(&json!({ "jsonrpc": "2.0", "id": 7, "method": "ping", "params": {} }))
            .expect("write");
        let resp = session.read_until(7, Duration::from_secs(20)).expect("read");
        resp.get("result")
            .and_then(|r| r.get("pid"))
            .and_then(|p| p.as_u64())
            .expect("pid in response")
    }

    #[test]
    fn pooled_session_is_reused_and_dead_children_are_replaced() {
        let args = fake_server_args();
        let (mut first, fp, info) =
            stdio_checkout("test-server", "python3", &args, &[]).expect("first checkout");
        assert!(info.is_none(), "first checkout must spawn a fresh child");
        let pid1 = ping_pid(&mut first);
        stdio_return(
            "test-server",
            fp,
            first,
            Some((json!({ "serverInfo": {} }), "2025-06-18".to_string())),
        );

        let (mut second, fp2, info) =
            stdio_checkout("test-server", "python3", &args, &[]).expect("second checkout");
        assert!(
            info.is_some(),
            "second checkout must reuse the pooled child (handshake info carried over)"
        );
        let pid2 = ping_pid(&mut second);
        assert_eq!(pid1, pid2, "the pooled child must be the same process");

        // Simulate a crashed server: kill the child, hand it back as if the
        // call had succeeded, then verify the pool notices the corpse.
        second.child.kill().expect("kill child");
        let _ = second.child.wait();
        stdio_return("test-server", fp2, second, None);

        let (mut third, _fp3, info) =
            stdio_checkout("test-server", "python3", &args, &[]).expect("third checkout");
        assert!(info.is_none(), "a dead pooled child must be discarded");
        let pid3 = ping_pid(&mut third);
        assert_ne!(pid2, pid3, "a fresh child must have been spawned");
    }

    #[test]
    fn changed_command_line_never_reuses_a_stale_child() {
        let args = fake_server_args();
        let (mut s, fp, _info) =
            stdio_checkout("fp-server", "python3", &args, &[]).expect("first checkout");
        let pid1 = ping_pid(&mut s);
        stdio_return("fp-server", fp, s, None);

        let mut other_args = fake_server_args();
        other_args[1].push_str("\n# different configuration\n");
        let (mut fresh, _fp2, info) =
            stdio_checkout("fp-server", "python3", &other_args, &[]).expect("second checkout");
        assert!(info.is_none(), "a changed command line must not reuse the old child");
        assert_ne!(pid1, ping_pid(&mut fresh), "new command line = new process");
    }

    #[test]
    fn secret_key_detection_covers_tokens_keys_and_passwords() {
        for k in [
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "client_secret",
            "DB_PASSWORD",
            "Authorization",
            "X-Api-Key",
        ] {
            assert!(is_secret_name(k), "{k} should be treated as secret");
        }
        for k in ["PATH", "NODE_ENV", "LOG_LEVEL", "HTTP_REFERER"] {
            assert!(!is_secret_name(k), "{k} should stay in plain config");
        }
    }

    #[test]
    fn pct_decode_handles_callback_query_values() {
        assert_eq!(pct_decode("abc%2Fdef%3D1"), "abc/def=1");
        assert_eq!(pct_decode("hello+world"), "hello world");
        assert_eq!(pct_decode("bad%ZZ"), "bad%ZZ");
    }

    #[test]
    fn mcp_config_json_roundtrips_and_stores_no_secret_values() {
        let raw = r#"{
            "version": 1,
            "servers": [{
                "id": "local-1",
                "name": "Local Tools",
                "transport": "stdio",
                "enabled": true,
                "auth_type": "none",
                "command": "npx",
                "args": ["-y", "server"],
                "env": {"PLAIN": "visible", "API_TOKEN": ""},
                "headers": {},
                "secret_env_keys": ["API_TOKEN"],
                "secret_header_keys": []
            }, {
                "id": "web-1",
                "name": "Remote Tools",
                "transport": "streamable_http",
                "url": "https://example.com/mcp",
                "enabled": false,
                "auth_type": "oauth",
                "oauth": {"client_id": "cid", "authorization_url": "https://auth.test/a", "token_url": "https://auth.test/t"},
                "allowed_tools": ["a"],
                "denied_tools": ["b"]
            }]
        }"#;
        let file: McpConfigFile = serde_json::from_str(raw).unwrap();
        assert_eq!(file.servers.len(), 2);
        assert_eq!(file.servers[0].env.get("API_TOKEN").map(|s| s.as_str()), Some(""));

        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE mcp_servers (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, transport TEXT NOT NULL,
                url TEXT, enabled INTEGER NOT NULL DEFAULT 1
            );",
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE mcp_server_meta (
                server_id TEXT PRIMARY KEY, auth_type TEXT NOT NULL DEFAULT 'none',
                oauth_client_id TEXT NOT NULL DEFAULT '', oauth_authorization_url TEXT NOT NULL DEFAULT '',
                oauth_token_url TEXT NOT NULL DEFAULT '', oauth_scopes TEXT NOT NULL DEFAULT '',
                oauth_redirect_uri TEXT NOT NULL DEFAULT '', allowed_tools TEXT NOT NULL DEFAULT '[]',
                denied_tools TEXT NOT NULL DEFAULT '[]', bearer_present INTEGER NOT NULL DEFAULT 0,
                command TEXT NOT NULL DEFAULT '', args TEXT NOT NULL DEFAULT '[]',
                env TEXT NOT NULL DEFAULT '{}', headers TEXT NOT NULL DEFAULT '{}'
            );",
        )
        .unwrap();
        apply_mcp_config_to_db(&conn, &file).unwrap();
        let (name, enabled): (String, i64) = conn
            .query_row("SELECT name, enabled FROM mcp_servers WHERE id = 'web-1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(name, "Remote Tools");
        assert_eq!(enabled, 0);
        let (auth, env): (String, String) = conn
            .query_row(
                "SELECT m.auth_type, m.env FROM mcp_server_meta m WHERE m.server_id = 'local-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(auth, "none");
        assert!(env.contains("visible"));
        assert!(!env.contains("sk-live"));
    }
}
