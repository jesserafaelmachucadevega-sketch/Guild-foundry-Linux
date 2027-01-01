// SPDX-License-Identifier: Apache-2.0
// Phase 2 — Provider abstraction layer, handshake, model catalog, streaming chat.
//
// Master spec sections 10-14: providers are never hard-coded into the UI; all
// privileged work (HTTP, credentials, streaming) happens here in Rust. The
// frontend talks to these commands only through the frozen contracts in
// src/lib/providers.ts and src/lib/chat.ts.
//
// IPC key contract: Tauri 2 looks up each command argument's JS key as the
// camelCase form of the Rust parameter name UNLESS the command opts into
// `#[tauri::command(rename_all = "snake_case")]` (used here to match the
// snake_case TS contracts). `provider_upsert` instead takes a single
// `ProviderUpsertPayload` struct nested under the `payload` key whose fields
// are camelCase via `#[serde(rename_all = "camelCase")]`.
//
// Supported kinds: openai, openai-compatible, anthropic, google, openrouter,
// ollama, custom. Streaming parses real SSE / NDJSON per provider family.
// Pricing is NEVER inferred from a model name — only explicit signals
// (OpenRouter `:free` suffix or zero pricing fields) mark a model free.
//
// NOTE: this module cannot be compile-checked in this environment (no Rust
// toolchain); it is written carefully but is NOT VERIFIED — see
// .integration/phase-2.md.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::Emitter;

// ---------------------------------------------------------------------------
// Diagnostics counters (Phase 11 reads these).
// ---------------------------------------------------------------------------

pub(crate) static TOKENS_IN: AtomicU64 = AtomicU64::new(0);
pub(crate) static TOKENS_OUT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn record_tokens(prompt: u64, completion: u64) {
    TOKENS_IN.fetch_add(prompt, Ordering::Relaxed);
    TOKENS_OUT.fetch_add(completion, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// Shared state.
// ---------------------------------------------------------------------------

static HTTP: OnceLock<reqwest::Client> = OnceLock::new();

fn http() -> &'static reqwest::Client {
    HTTP.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent("guild-foundry-ai/0.2 (+https://guildfoundry.ai)")
            .build()
            .expect("failed to build HTTP client")
    })
}

/// Stream cancellation flags, keyed by stream_id.
static CANCEL: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();

fn cancel_map() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    CANCEL.get_or_init(|| Mutex::new(HashMap::new()))
}

// ---------------------------------------------------------------------------
// Wire types (must match src/lib/providers.ts / src/lib/chat.ts exactly).
// ---------------------------------------------------------------------------

/// camelCase wire contract for `provider_upsert`.
///
/// The frontend (`upsertProvider` in src/lib/providers.ts) sends a camelCase
/// object nested under the `payload` invoke key; `rename_all` maps the Rust
/// snake_case fields to/from it (`base_url` <-> `baseUrl`). Optional fields
/// carry `#[serde(default)]` so the JS side may omit them entirely (JSON drops
/// `undefined` values) instead of sending explicit nulls. `deny_unknown_fields`
/// turns a stale snake_case key into an immediate, explicit error instead of
/// silently dropping it and failing later with a confusing default-URL error.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderUpsertPayload {
    /// Existing provider id to update; omitted/empty creates a new provider.
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    /// One of `KNOWN_KINDS`; validated in the handler.
    pub kind: String,
    /// Empty/omitted falls back to the kind's default base URL.
    #[serde(default)]
    pub base_url: Option<String>,
    /// Empty/omitted falls back to the kind's default models path.
    #[serde(default)]
    pub models_path: Option<String>,
    /// Only used to (re)store the key in the OS keyring; never returned.
    #[serde(default)]
    pub api_key: Option<String>,
}

#[derive(Serialize)]
pub struct ProviderSummary {
    id: String,
    name: String,
    kind: String,
    base_url: String,
    models_path: String,
    has_key: bool,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error_detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_check_at: Option<i64>,
}

#[derive(Serialize)]
pub struct ModelInfo {
    /// Stable row key, `"<provider_id>:<model_id>"`. Used for favorites,
    /// hiding and sorting. NOT the name to send to the provider.
    id: String,
    /// The provider-side model identifier (e.g. `gpt-4o`). This is what must
    /// be sent as `model_id` on chat/agent calls.
    model_id: String,
    name: String,
    provider_id: String,
    pricing_verified: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_length: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_tools: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_vision: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    supports_reasoning: Option<bool>,
}

#[derive(Serialize)]
struct Capabilities {
    tool_calling: bool,
    vision: bool,
    structured_output: bool,
}

#[derive(Serialize)]
pub struct HandshakeReport {
    provider_id: String,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    raw_code: String,
    layman: String,
    detail: String,
    latency_ms: u64,
    models_found: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    capabilities: Option<Capabilities>,
}

#[derive(Serialize)]
pub struct RouterSuggestion {
    provider_id: String,
    model_id: String,
    reason: String,
}

#[derive(Serialize)]
pub struct CompleteResult {
    content: String,
    latency_ms: u64,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    pub mime_type: String,
    pub base64: String,
}

#[derive(Deserialize, Clone)]
pub struct ChatMsg {
    role: String,
    content: String,
    #[serde(default)]
    images: Option<Vec<ImageAttachment>>,
}

impl ChatMsg {
    /// Constructor for non-command callers (e.g. the LAN mobile companion).
    pub fn new(role: &str, content: &str) -> Self {
        Self {
            role: role.to_string(),
            content: content.to_string(),
            images: None,
        }
    }
}

/// Native tool schema sent to providers that support structured tool calling.
#[derive(Deserialize, Serialize, Clone)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

/// Structured tool call returned by a provider during streaming.
#[derive(Serialize, Clone, Debug)]
pub struct StreamToolCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
}

/// camelCase: these keys come from the TypeScript ChatParams contract.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ChatParams {
    system_prompt: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    reasoning_effort: Option<String>,
    top_p: Option<f32>,
    top_k: Option<u32>,
    seed: Option<u64>,
    presence_penalty: Option<f32>,
    frequency_penalty: Option<f32>,
    stop: Option<Vec<String>>,
    #[serde(default)]
    tools: Option<Vec<ToolSpec>>,
}

#[derive(Serialize)]
struct ChunkPayload {
    stream_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    delta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_delta: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<StreamToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    done: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completion_tokens: Option<u64>,
}

fn emit_chunk(app: &tauri::AppHandle, p: &ChunkPayload) {
    let _ = app.emit("provider://chat-chunk", p);
}

// ---------------------------------------------------------------------------
// Internal types.
// ---------------------------------------------------------------------------

struct ProviderCfg {
    id: String,
    kind: String,
    base_url: String,
    models_path: String,
}

/// Normalized model parsed from a provider's model listing.
#[derive(Debug)]
struct RawModel {
    id: String,
    name: String,
    context_length: Option<u64>,
    pricing: &'static str, // "free" | "paid" | "unknown"
    tools: bool,
    vision: bool,
    reasoning: bool,
    structured: bool,
}

const KNOWN_KINDS: &[&str] = &[
    "openai",
    "openai-compatible",
    "azure-openai",
    "anthropic",
    "google",
    "openrouter",
    "ollama",
    "gguf",
    "command-code",
    "custom",
];

fn is_loopback_host(host: &str) -> bool {
    matches!(
        host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "0.0.0.0"
    )
}

fn is_loopback_url(base: &str) -> bool {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .map(|h| is_loopback_host(&h))
        .unwrap_or(false)
}

fn anthropic_base(base: &str) -> &str {
    let b = base.trim_end_matches('/');
    b.strip_suffix("/v1").unwrap_or(b)
}

fn default_base_url(kind: &str) -> &'static str {
    match kind {
        "openai" => "https://api.openai.com/v1",
        "anthropic" => "https://api.anthropic.com",
        "google" => "https://generativelanguage.googleapis.com/v1beta",
        "openrouter" => "https://openrouter.ai/api/v1",
        "ollama" => "http://localhost:11434",
        "command-code" => crate::commandcode::BASE_URL,
        _ => "",
    }
}

fn default_models_path(kind: &str) -> &'static str {
    match kind {
        "anthropic" => "/v1/models",
        "ollama" => "/api/tags",
        "command-code" => "",
        _ => "/models",
    }
}

/// True for version-looking path segments such as `v1`, `v1beta`, `v2alpha1`.
fn is_version_segment(seg: &str) -> bool {
    let s = seg.to_ascii_lowercase();
    let Some(rest) = s.strip_prefix('v') else {
        return false;
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    !digits.is_empty()
}

/// Remove a pasted full-endpoint suffix so a complete API URL can be used as a
/// base URL (e.g. `.../v1/chat/completions` -> `.../v1`, `.../api/tags` -> root).
fn strip_endpoint_suffix(segs: &mut Vec<String>) {
    let last: Vec<&str> = segs.iter().map(|s| s.as_str()).collect();
    let tail: &[&str] = match last.as_slice() {
        [.., "chat", "completions"] => &["chat", "completions"],
        [.., "api", "tags"] => &["api", "tags"],
        [.., "api", "chat"] => &["api", "chat"],
        [.., "chat", "completions", _] => &[],
        [.., "completions"] => &["completions"],
        [.., "messages"] => &["messages"],
        [.., "models"] => &["models"],
        [.., "tags"] => &["tags"],
        [.., "chat"] => &["chat"],
        _ => &[],
    };
    for _ in 0..tail.len() {
        let _ = segs.pop();
    }
}

/// Normalize and validate a provider base URL:
/// - trims whitespace, adds a scheme when the user omitted one (http for
///   loopback/local servers, https everywhere else)
/// - rejects schemes other than http/https
/// - collapses duplicate slashes and removes trailing slashes
/// - removes pasted endpoint suffixes (`/models`, `/chat/completions`, ...)
/// - preserves query strings (e.g. `api-version=...`) and drops fragments
/// - fills in the API root (`/v1`) for well-known hosts that require it
///
/// Returns the normalized URL without a trailing slash (unless it has a query).
fn normalize_base_url(raw: &str, kind: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("base_url is required".to_string());
    }
    let mut candidate = trimmed.to_string();
    if !candidate.contains("://") {
        let host_port = candidate.split('/').next().unwrap_or("");
        let host_only = host_port
            .rsplit_once(':')
            .map(|(h, p)| {
                if p.chars().all(|c| c.is_ascii_digit()) { h } else { host_port }
            })
            .unwrap_or(host_port);
        let scheme = if is_loopback_host(host_only) { "http" } else { "https" };
        candidate = format!("{}://{}", scheme, candidate);
    }
    let mut url = reqwest::Url::parse(&candidate)
        .map_err(|e| format!("'{}' is not a valid URL: {}", trimmed, e))?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(format!(
                "unsupported URL scheme '{}' — use http:// or https://",
                other
            ))
        }
    }
    if url.host_str().map(|h| h.trim().is_empty()).unwrap_or(true) {
        return Err(format!("'{}' has no host", trimmed));
    }
    url.set_fragment(None);
    // Never keep embedded credentials in a stored/displayed base URL.
    let _ = url.set_username("");
    let _ = url.set_password(None);

    let mut segs: Vec<String> = url
        .path_segments()
        .map(|ps| {
            ps.filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    // Collapse accidental duplicate consecutive segments (e.g. /v1/v1).
    segs.dedup();
    strip_endpoint_suffix(&mut segs);

    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if segs.is_empty() {
        if kind == "openai" && (host.ends_with("api.openai.com") || host == "openai.com") {
            segs.push("v1".to_string());
        } else if kind == "openrouter" && host.ends_with("openrouter.ai") {
            segs.push("api".to_string());
            segs.push("v1".to_string());
        } else if kind == "google" && host.ends_with("generativelanguage.googleapis.com") {
            segs.push("v1beta".to_string());
        }
    }
    let path = if segs.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", segs.join("/"))
    };
    url.set_path(&path);

    let mut out = url.to_string();
    // Strip a lone trailing slash while preserving any `?query`.
    if let Some(qi) = out.find('?') {
        let (p, q) = out.split_at(qi);
        out = format!("{}{}", p.trim_end_matches('/'), q);
    } else {
        out = out.trim_end_matches('/').to_string();
    }
    Ok(out)
}

/// Normalize a models path: ensure one leading slash, collapse `//`, apply
/// provider-specific rules (Anthropic's API always lives under `/v1`).
fn normalize_models_path(kind: &str, raw: &str) -> String {
    let mut p = raw.trim().to_string();
    if p.is_empty() {
        return default_models_path(kind).to_string();
    }
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    while p.contains("//") {
        p = p.replace("//", "/");
    }
    if kind == "anthropic" && !p.starts_with("/v1/") {
        if p == "/models" {
            p = "/v1/models".to_string();
        } else if let Some(rest) = p.strip_prefix("/models?") {
            p = format!("/v1/models?{}", rest);
        }
    }
    p
}

fn normalize_provider_endpoints(
    kind: &str,
    base_url: &str,
    models_path: &str,
) -> Result<(String, String), String> {
    let base = normalize_base_url(base_url, kind)?;
    let path = normalize_models_path(kind, models_path);
    if !path.starts_with('/') {
        return Err(format!("models_path '{}' must start with '/'", models_path));
    }
    Ok((base, path))
}

fn provider_key_name(id: &str) -> String {
    format!("gfa-provider:{}", id)
}

/// Keyring secret for the first enabled provider that speaks OpenRouter's API
/// (kind 'openrouter', or an openrouter.ai base URL). The media module uses
/// this so image generation reuses the provider key the user already stored
/// instead of asking for a second one.
pub(crate) fn openrouter_provider_key(app: &tauri::AppHandle) -> Option<String> {
    let conn = open_db(app).ok()?;
    let id: String = conn
        .query_row(
            "SELECT id FROM providers
             WHERE enabled = 1 AND (kind = 'openrouter' OR base_url LIKE '%openrouter.ai%')
             ORDER BY (kind = 'openrouter') DESC, name ASC
             LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok()?;
    crate::secrets::keyring_get(&provider_key_name(&id))
}

// ---------------------------------------------------------------------------
// Database helpers (reuse db.rs tables; additive columns only).
// ---------------------------------------------------------------------------

pub(crate) fn open_db(app: &tauri::AppHandle) -> Result<Connection, String> {
    let conn =
        Connection::open(crate::secrets::db_path(app)?).map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(std::time::Duration::from_secs(5));
    ensure_provider_columns(&conn).map_err(|e| e.to_string())?;
    Ok(conn)
}

/// Phase 1's `providers` table predates `models_path`/status tracking.
/// These columns are added lazily and additively — never destructively.
fn ensure_provider_columns(conn: &Connection) -> rusqlite::Result<()> {
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(providers)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    let add = |name: &str, ddl: &str| -> rusqlite::Result<()> {
        if !cols.iter().any(|c| c == name) {
            conn.execute_batch(&format!("ALTER TABLE providers ADD COLUMN {}", ddl))?;
        }
        Ok(())
    };
    add("models_path", "models_path TEXT NOT NULL DEFAULT ''")?;
    add("status", "status TEXT NOT NULL DEFAULT 'idle'")?;
    add("last_error_code", "last_error_code TEXT")?;
    add("last_error_detail", "last_error_detail TEXT")?;
    add("last_error_url", "last_error_url TEXT")?;
    add("last_check_at", "last_check_at INTEGER")?;
    Ok(())
}

fn load_provider(app: &tauri::AppHandle, id: &str) -> Result<ProviderCfg, String> {
    let conn = open_db(app)?;
    let (id, kind, base_raw, path_raw): (String, String, String, String) = conn
        .query_row(
            "SELECT id, kind, base_url, COALESCE(models_path,'') FROM providers WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(|_| format!("unknown provider: {}", id))?;
    // Normalize legacy rows on read too, so previously saved URLs (trailing
    // slashes, duplicated /v1, pasted full endpoints) heal without re-saving.
    let (base_url, models_path) =
        if kind == "command-code" || kind == "gguf" {
            (base_raw, path_raw)
        } else {
            let base = normalize_base_url(&base_raw, &kind).unwrap_or(base_raw);
            let path = normalize_models_path(&kind, &path_raw);
            (base, path)
        };
    Ok(ProviderCfg {
        id,
        kind,
        base_url,
        models_path,
    })
}

/// Join a base URL and a path robustly:
/// - handles trailing/leading slashes and duplicate slashes
/// - avoids duplicating a shared version segment (`/v1` + `/v1/models`)
/// - keeps query parameters from both base and path, and drops fragments
fn join_url(base: &str, path: &str) -> String {
    let trimmed_base = base.trim();
    let raw_path = path.trim();
    let fallback = || {
        let p = if raw_path.is_empty() {
            String::new()
        } else if raw_path.starts_with('/') {
            raw_path.to_string()
        } else {
            format!("/{}", raw_path)
        };
        format!("{}{}", trimmed_base.trim_end_matches('/'), p)
    };
    let Ok(mut url) = reqwest::Url::parse(trimmed_base) else {
        return fallback();
    };
    if raw_path.starts_with("http://") || raw_path.starts_with("https://") {
        return raw_path.to_string();
    }
    let (path_part, query_part, frag_part) = {
        let (before_frag, frag) = match raw_path.split_once('#') {
            Some((a, b)) => (a, Some(b)),
            None => (raw_path, None),
        };
        let (p, q) = match before_frag.split_once('?') {
            Some((a, b)) => (a, Some(b)),
            None => (before_frag, None),
        };
        (p, q, frag)
    };

    let mut combined: Vec<String> = url
        .path_segments()
        .map(|ps| {
            ps.filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut path_segs: Vec<String> = path_part
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    // Dedupe a shared version segment at the join boundary, e.g.
    // base `.../v1` + path `/v1/models` -> `.../v1/models`.
    if let (Some(last), Some(first)) = (combined.last(), path_segs.first()) {
        if last == first && is_version_segment(last) {
            path_segs.remove(0);
        }
    }
    combined.extend(path_segs);
    let joined_path = if combined.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", combined.join("/"))
    };
    url.set_path(&joined_path);

    if let Some(q) = query_part.filter(|q| !q.is_empty()) {
        let next_q = match url.query() {
            Some(existing) if !existing.is_empty() => format!("{}&{}", existing, q),
            _ => q.to_string(),
        };
        url.set_query(Some(&next_q));
    }
    if let Some(f) = frag_part {
        url.set_fragment(Some(f));
    } else {
        url.set_fragment(None);
    }
    url.to_string()
}

fn with_query(base: &str, pairs: &[(&str, &str)]) -> Result<String, String> {
    let mut url =
        reqwest::Url::parse(base).map_err(|e| format!("invalid URL '{}': {}", display_url(base), e))?;
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    Ok(url.to_string())
}

/// URL safe to show in the UI and error messages: credentials, fragments and
/// sensitive query values (key/token/secret/auth/signature) are removed.
fn display_url(raw: &str) -> String {
    if let Ok(mut url) = reqwest::Url::parse(raw) {
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_fragment(None);
        if url.query().is_some() {
            let pairs: Vec<(String, String)> = url
                .query_pairs()
                .map(|(k, v)| {
                    let kl = k.to_ascii_lowercase();
                    let sensitive = [
                        "key", "token", "secret", "password", "passwd", "auth", "sig",
                        "signature",
                    ]
                    .iter()
                    .any(|s| kl.contains(s));
                    (
                        k.into_owned(),
                        if sensitive {
                            "[REDACTED]".to_string()
                        } else {
                            v.into_owned()
                        },
                    )
                })
                .collect();
            url.set_query(None);
            let mut q = url.query_pairs_mut();
            for (k, v) in pairs {
                q.append_pair(&k, &v);
            }
        }
        url.to_string()
    } else {
        crate::security::scrub_secrets(raw)
    }
}

fn body_excerpt(body: &str, max: usize) -> String {
    let cleaned = crate::security::scrub_secrets(body);
    let flat = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        flat
    } else {
        let mut out: String = flat.chars().take(max).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Error mapping: ALWAYS a raw code + a layman explanation.
// ---------------------------------------------------------------------------

/// Extract the most specific message the server itself provided.
fn server_message(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    // OpenAI-style {"error":{"message":"..."}} / Google {"error":{"message":...}}
    if let Some(m) = v.pointer("/error/message").and_then(|x| x.as_str()) {
        if !m.is_empty() {
            return Some(m.to_string());
        }
    }
    // Anthropic {"type":"error","error":{"type":"...","message":"..."}} /
    // Ollama {"error":"..."}
    if let Some(m) = v.pointer("/error").and_then(|x| x.as_str()) {
        if !m.is_empty() {
            return Some(m.to_string());
        }
    }
    if let Some(m) = v.get("message").and_then(|x| x.as_str()) {
        if !m.is_empty() {
            return Some(m.to_string());
        }
    }
    None
}

/// (raw_code, layman, detail) for an HTTP failure. The detail always carries
/// the HTTP status, the exact normalized request URL (secrets redacted), the
/// server's own message when present, and a scrubbed response-body excerpt.
fn http_error(status: u16, body: &str, method: &str, url: &str) -> (String, String, String) {
    let layman = match status {
        400 => "Bad Request",
        401 => "API Key Incorrect",
        402 => "Out of Funds",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        429 => "Rate Limit Exceeded",
        500 | 502 | 503 => "Server Down",
        504 => "Gateway Timeout",
        _ => "Request Failed",
    };
    let disp = display_url(url);
    let excerpt = body_excerpt(body, 300);
    let detail = match server_message(body) {
        Some(msg) => {
            let msg = crate::security::scrub_secrets(&msg);
            if excerpt.is_empty() || excerpt.contains(msg.trim()) {
                format!("{} {} → HTTP {}: {}", method, disp, status, msg)
            } else {
                format!(
                    "{} {} → HTTP {}: {} — body: {}",
                    method, disp, status, msg, excerpt
                )
            }
        }
        None if !excerpt.is_empty() => {
            format!("{} {} → HTTP {} — body: {}", method, disp, status, excerpt)
        }
        None => format!("{} {} → HTTP {} (empty response body)", method, disp, status),
    };
    (status.to_string(), layman.to_string(), detail)
}

type ErrorTriple = (String, String, String);
type HandshakeHeaders = Vec<(&'static str, String)>;

/// Headers for the handshake (models listing) request, per provider family.
fn handshake_auth_headers(
    kind: &str,
    key: Option<&str>,
    base_url: &str,
) -> Result<HandshakeHeaders, ErrorTriple> {
    let missing = || {
        (
            "NO_KEY".to_string(),
            "API Key Missing".to_string(),
            "Add an API key for this provider before connecting.".to_string(),
        )
    };
    let k = key.map(|s| s.trim()).filter(|s| !s.is_empty());
    match kind {
        "anthropic" => {
            let k = k.ok_or_else(missing)?;
            Ok(vec![
                ("x-api-key", k.to_string()),
                ("anthropic-version", "2023-06-01".to_string()),
            ])
        }
        "google" => {
            // Google reserves Authorization: Bearer for OAuth2; the API key
            // belongs in x-goog-api-key (never in the URL query string).
            let k = k.ok_or_else(missing)?;
            Ok(vec![("x-goog-api-key", k.to_string())])
        }
        "azure-openai" => {
            let k = k.ok_or_else(missing)?;
            Ok(vec![("api-key", k.to_string())])
        }
        "ollama" => Ok(vec![]),
        _ => {
            // Local OpenAI-compatible servers (LM Studio, Jan, llama.cpp, vLLM)
            // do not require an API key when hosted on loopback.
            if let Some(k) = k {
                Ok(vec![("Authorization", format!("Bearer {}", k))])
            } else if is_loopback_url(base_url) {
                Ok(vec![])
            } else {
                Err(missing())
            }
        }
    }
}

/// Validate + parse a 2xx handshake response body. A 200 response that is not
/// JSON, or JSON in an unexpected shape, is an explicit error — never a silent
/// "connected with 0 models".
fn parse_handshake_body(
    kind: &str,
    method: &str,
    url: &str,
    status: u16,
    body_text: &str,
) -> Result<(Vec<RawModel>, serde_json::Value), (String, String, String)> {
    let disp = display_url(url);
    if body_text.trim().is_empty() {
        return Err((
            "BAD_RESPONSE".to_string(),
            "Empty response from provider".to_string(),
            format!(
                "{} {} returned HTTP {} with an empty body.",
                method, disp, status
            ),
        ));
    }
    let json: serde_json::Value = serde_json::from_str(body_text).map_err(|e| {
        (
            "BAD_JSON".to_string(),
            "Invalid response from provider".to_string(),
            format!(
                "{} {} returned HTTP {} but the body was not valid JSON ({}). Body: {}",
                method,
                disp,
                status,
                e,
                body_excerpt(body_text, 200)
            ),
        )
    })?;
    if json.get("error").is_some() && json.get("data").is_none() && json.get("models").is_none() {
        let msg = server_message(body_text)
            .map(|m| crate::security::scrub_secrets(&m))
            .unwrap_or_else(|| body_excerpt(body_text, 200));
        return Err((
            "PROVIDER_ERROR".to_string(),
            "Provider returned an error".to_string(),
            format!("{} {} → HTTP {}: {}", method, disp, status, msg),
        ));
    }
    match parse_models_checked(kind, &json) {
        Ok(models) => Ok((models, json)),
        Err(e) => Err((
            "BAD_RESPONSE".to_string(),
            "Unexpected response from provider".to_string(),
            format!(
                "{} {} returned HTTP {} but the model list could not be parsed: {}. Body: {}",
                method,
                disp,
                status,
                e,
                body_excerpt(body_text, 200)
            ),
        )),
    }
}

/// (raw_code, layman, detail) for a transport-level failure.
fn net_error(e: &reqwest::Error) -> (String, String, String) {
    let msg = e.to_string();
    let lower = msg.to_lowercase();
    let (raw, layman) = if e.is_timeout() {
        ("ETIMEOUT", "Request timed out")
    } else if e.is_connect() {
        if lower.contains("dns") || lower.contains("failed to lookup") || lower.contains("name resolution") {
            ("DNS_ERROR", "Could not resolve the server address")
        } else if lower.contains("refused") {
            ("CONNECTION_REFUSED", "Server refused the connection")
        } else {
            ("CONNECTION_FAILED", "Could not reach the server")
        }
    } else if lower.contains("tls") || lower.contains("certificate") {
        ("TLS_ERROR", "Secure connection failed")
    } else {
        ("NETWORK_ERROR", "Network request failed")
    };
    let detail: String = crate::security::scrub_secrets(&msg).chars().take(300).collect();
    (raw.to_string(), layman.to_string(), detail)
}

fn err_text(raw: &str, layman: &str, detail: &str) -> String {
    if detail.is_empty() || detail == layman {
        format!("{} [{}]", layman, raw)
    } else {
        format!("{} [{}]: {}", layman, raw, detail)
    }
}

// ---------------------------------------------------------------------------
// Provider commands.
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn providers_any_connected(app: tauri::AppHandle) -> Result<bool, String> {
    let conn = open_db(&app)?;
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM providers WHERE status = 'connected'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(n > 0)
}

/// Make sure the built-in local GGUF provider row exists.
pub(crate) fn ensure_gguf_provider(app: &tauri::AppHandle) -> Result<(), String> {
    let conn = open_db(app)?;
    ensure_provider_columns(&conn).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR IGNORE INTO providers (id, name, kind, base_url, models_path, enabled)
         VALUES (?1, 'Local GGUF files', 'gguf', '', '', 1)",
        [crate::gguf::PROVIDER_ID],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// True when the user cancelled this stream — checked by in-process backends
/// (GGUF) between decoded tokens.
pub(crate) fn is_stream_cancelled(stream_id: &str) -> bool {
    cancel_map()
        .lock()
        .ok()
        .and_then(|m| {
            m.get(stream_id)
                .map(|f| f.load(Ordering::Relaxed))
        })
        .unwrap_or(false)
}

#[tauri::command]
pub fn provider_list(app: tauri::AppHandle) -> Result<Vec<ProviderSummary>, String> {
    let _ = ensure_gguf_provider(&app);
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, name, kind, base_url, COALESCE(models_path,''), \
             COALESCE(status,'idle'), last_error_code, last_error_detail, last_error_url, last_check_at \
             FROM providers ORDER BY name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<i64>>(9)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let (
            id,
            name,
            kind,
            base_url,
            models_path,
            status,
            last_error_code,
            last_error_detail,
            last_error_url,
            last_check_at,
        ) = r.map_err(|e| e.to_string())?;
        let has_key = crate::secrets::keyring_get(&provider_key_name(&id)).is_some();
        let (base_url, models_path) = if kind == "command-code" || kind == "gguf" {
            (base_url, models_path)
        } else {
            (
                normalize_base_url(&base_url, &kind).unwrap_or(base_url),
                normalize_models_path(&kind, &models_path),
            )
        };
        out.push(ProviderSummary {
            id,
            name,
            kind,
            base_url,
            models_path,
            has_key,
            status,
            last_error_code,
            last_error_detail,
            last_error_url,
            last_check_at,
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn provider_upsert(
    app: tauri::AppHandle,
    payload: ProviderUpsertPayload,
) -> Result<ProviderSummary, String> {
    let ProviderUpsertPayload {
        id,
        name,
        kind,
        base_url,
        models_path,
        api_key,
    } = payload;
    if !KNOWN_KINDS.contains(&kind.as_str()) {
        return Err(format!("unknown provider kind: {}", kind));
    }
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err("provider name is required".to_string());
    }
    let mut base_url = base_url.unwrap_or_default().trim().to_string();
    let mut models_path = models_path.unwrap_or_default().trim().to_string();

    if kind == crate::commandcode::PROVIDER_KIND {
        // CLI-backed kind: there is no endpoint to poll, so URL and models-path
        // rules do not apply. `base_url` keeps a scheme-only marker so the row
        // stays well-formed for the shared provider UI.
        base_url = default_base_url(&kind).to_string();
        models_path = String::new();
    } else if kind == "gguf" {
        base_url.clear();
        models_path.clear();
    } else {
        if base_url.is_empty() {
            base_url = default_base_url(&kind).to_string();
        }
        if base_url.is_empty() {
            return Err("base_url is required for this provider kind".to_string());
        }
        let (norm_base, norm_path) = normalize_provider_endpoints(&kind, &base_url, &models_path)
            .map_err(|e| format!("invalid base_url '{}': {}", base_url, e))?;
        base_url = norm_base;
        models_path = norm_path;
    }

    let id = match id {
        Some(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => uuid::Uuid::new_v4().to_string(),
    };

    let conn = open_db(&app)?;
    conn.execute(
        "INSERT INTO providers (id, name, kind, base_url, models_path, status, enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, 'idle', 1)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name, kind = excluded.kind,
           base_url = excluded.base_url, models_path = excluded.models_path,
           status = 'idle', last_error_code = NULL, last_error_detail = NULL,
           last_error_url = NULL, last_check_at = NULL",
        params![id, name, kind, base_url, models_path],
    )
    .map_err(|e| e.to_string())?;

    // Store/rotate the key in the OS keyring; the key is never returned.
    if let Some(k) = api_key {
        if !k.is_empty() {
            crate::secrets::secret_set(app.clone(), provider_key_name(&id), k)?;
        }
    }

    let has_key = crate::secrets::keyring_get(&provider_key_name(&id)).is_some();
    let (status, last_error_code, last_error_detail, last_error_url, last_check_at): (
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<i64>,
    ) = conn
        .query_row(
            "SELECT COALESCE(status,'idle'), last_error_code, last_error_detail, last_error_url, last_check_at FROM providers WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .map_err(|e| e.to_string())?;
    Ok(ProviderSummary {
        id,
        name,
        kind,
        base_url,
        models_path,
        has_key,
        status,
        last_error_code,
        last_error_detail,
        last_error_url,
        last_check_at,
    })
}

// The TS contract in src/lib/providers.ts sends snake_case keys
// (`provider_id`); Tauri 2 would otherwise look up `providerId`.
#[tauri::command(rename_all = "snake_case")]
pub fn provider_delete(app: tauri::AppHandle, provider_id: String) -> Result<(), String> {
    // Ensure it exists first so deletes of unknown ids fail loudly.
    load_provider(&app, &provider_id)?;
    let conn = open_db(&app)?;
    conn.execute("DELETE FROM models WHERE provider_id = ?1", params![provider_id])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM providers WHERE id = ?1", params![provider_id])
        .map_err(|e| e.to_string())?;
    let _ = crate::secrets::secret_delete(app, provider_key_name(&provider_id));
    Ok(())
}

// ---------------------------------------------------------------------------
// Handshake.
// ---------------------------------------------------------------------------

fn models_endpoint_url(cfg: &ProviderCfg) -> Result<String, (String, String, String)> {
    let base_for_join = if cfg.kind == "anthropic" {
        anthropic_base(&cfg.base_url)
    } else {
        cfg.base_url.as_str()
    };
    let models_url = join_url(base_for_join, &cfg.models_path);
    let finalized = if cfg.kind == "google" {
        with_query(&models_url, &[("pageSize", "100")])
    } else {
        reqwest::Url::parse(&models_url)
            .map(|u| u.to_string())
            .map_err(|e| e.to_string())
    };
    finalized.map_err(|e| {
        (
            "BAD_URL".to_string(),
            "Invalid endpoint URL".to_string(),
            format!(
                "Could not build the handshake URL from base '{}' + path '{}': {}",
                display_url(&cfg.base_url),
                cfg.models_path,
                e
            ),
        )
    })
}

/// Fetch + parse + store the model catalog. Updates provider status.
/// Returns the parsed models on success, or (raw_code, layman, detail) on failure.
async fn fetch_and_store_models(
    app: &tauri::AppHandle,
    cfg: &ProviderCfg,
) -> Result<Vec<RawModel>, (String, String, String)> {
    let key = crate::secrets::keyring_get(&provider_key_name(&cfg.id));
    let (base, path) = normalize_provider_endpoints(&cfg.kind, &cfg.base_url, &cfg.models_path)
        .map_err(|e| ("BAD_URL".to_string(), "Invalid endpoint URL".to_string(), e))?;
    let cfg = ProviderCfg {
        id: cfg.id.clone(),
        kind: cfg.kind.clone(),
        base_url: base,
        models_path: path,
    };
    let base_models_url = models_endpoint_url(&cfg)?;
    let auth = handshake_auth_headers(&cfg.kind, key.as_deref(), &cfg.base_url)?;

    let mut all_models: Vec<RawModel> = Vec::new();
    let mut next_page_token: Option<String> = None;
    let max_pages = if cfg.kind == "google" { 5 } else { 1 };

    for _ in 0..max_pages {
        let req_url = if let Some(pt) = next_page_token.as_deref() {
            with_query(&base_models_url, &[("pageToken", pt)])
                .map_err(|e| ("BAD_URL".to_string(), "Invalid endpoint URL".to_string(), e))?
        } else {
            base_models_url.clone()
        };

        let mut req = http().get(&req_url);
        for (name, value) in &auth {
            req = req.header(*name, value);
        }

        let resp = tokio::time::timeout(Duration::from_secs(30), req.send())
            .await
            .map_err(|_| {
                (
                    "ETIMEOUT".to_string(),
                    "Request timed out".to_string(),
                    format!(
                        "GET {} did not answer within 30 seconds.",
                        display_url(&req_url)
                    ),
                )
            })?
            .map_err(|e| {
                let (raw, layman, detail) = net_error(&e);
                (
                    raw,
                    layman,
                    format!("GET {} failed: {}", display_url(&req_url), detail),
                )
            })?;

        let status = resp.status();
        let body_text = tokio::time::timeout(Duration::from_secs(30), resp.text())
            .await
            .map_err(|_| {
                (
                    "ETIMEOUT".to_string(),
                    "Request timed out".to_string(),
                    format!(
                        "Timed out reading the response body from GET {}.",
                        display_url(&req_url)
                    ),
                )
            })?
            .map_err(|e| {
                let (raw, layman, detail) = net_error(&e);
                (
                    raw,
                    layman,
                    format!(
                        "Could not read the response body from GET {}: {}",
                        display_url(&req_url),
                        detail
                    ),
                )
            })?;
        if !status.is_success() {
            return Err(http_error(status.as_u16(), &body_text, "GET", &req_url));
        }
        let (models, body) =
            parse_handshake_body(&cfg.kind, "GET", &req_url, status.as_u16(), &body_text)?;
        all_models.extend(models);
        next_page_token = if cfg.kind == "google" {
            body.get("nextPageToken")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        } else {
            None
        };
        if next_page_token.is_none() {
            break;
        }
    }

    store_models(app, &cfg, &all_models).map_err(|e| {
        (
            "DB_ERROR".to_string(),
            "Could not save the model catalog".to_string(),
            e,
        )
    })?;
    Ok(all_models)
}

fn mark_status(
    app: &tauri::AppHandle,
    cfg: &ProviderCfg,
    ok: bool,
    raw_code: Option<&str>,
    detail: Option<&str>,
    url: Option<&str>,
) -> Result<(), String> {
    let conn = open_db(app)?;
    let now = chrono::Utc::now().timestamp_millis();
    if ok {
        conn.execute(
            "UPDATE providers SET status='connected', last_error_code=NULL, last_error_detail=NULL, \
             last_error_url=NULL, last_check_at=?1 WHERE id=?2",
            params![now, cfg.id],
        )
    } else {
        conn.execute(
            "UPDATE providers SET status='error', last_error_code=?1, last_error_detail=?2, \
             last_error_url=?3, last_check_at=?4 WHERE id=?5",
            params![raw_code, detail, url, now, cfg.id],
        )
    }
    .map_err(|e| e.to_string())?;
    Ok(())
}

// The TS contract in src/lib/providers.ts sends snake_case keys
// (`provider_id`); Tauri 2 would otherwise look up `providerId`.
#[tauri::command(rename_all = "snake_case")]
pub async fn provider_handshake(
    app: tauri::AppHandle,
    provider_id: String,
) -> Result<HandshakeReport, String> {
    let started = Instant::now();
    let cfg = load_provider(&app, &provider_id)?;

    // Local GGUF files: no endpoint, no key — verify the file list instead.
    if cfg.kind == "gguf" {
        let n = crate::gguf::sync_models(&app).unwrap_or(0);
        let _ = mark_status(&app, &cfg, true, None, None, None);
        return Ok(HandshakeReport {
            provider_id: cfg.id,
            ok: true,
            http_status: None,
            raw_code: "LOCAL".to_string(),
            layman: "Ready (local files)".to_string(),
            detail: format!(
                "{} GGUF file(s) available — inference runs in-process, no server required.",
                n
            ),
            latency_ms: started.elapsed().as_millis() as u64,
            models_found: n,
            request_url: None,
            capabilities: Some(Capabilities {
                tool_calling: true,
                vision: false,
                structured_output: false,
            }),
        });
    }

    // Command Code CLI: no endpoint — verify the binary and refresh its catalog.
    if cfg.kind == crate::commandcode::PROVIDER_KIND {
        let version =
            crate::commandcode::version().unwrap_or_else(|| "Command Code CLI".to_string());
        return match sync_commandcode_models(&app, &cfg) {
            Ok(n) => {
                let _ = mark_status(&app, &cfg, true, None, None, None);
                Ok(HandshakeReport {
                    provider_id: cfg.id,
                    ok: true,
                    http_status: None,
                    raw_code: "CLI".to_string(),
                    layman: "Ready (Command Code CLI)".to_string(),
                    detail: format!(
                        "{} · {} model{} listed. Coding only: every request sends a full coding-agent context (~15k input tokens minimum).",
                        version,
                        n,
                        if n == 1 { "" } else { "s" }
                    ),
                    latency_ms: started.elapsed().as_millis() as u64,
                    models_found: n,
                    request_url: None,
                    capabilities: Some(Capabilities {
                        tool_calling: true,
                        vision: false,
                        structured_output: false,
                    }),
                })
            }
            Err(e) => {
                let _ = mark_status(&app, &cfg, false, Some("CLI"), Some(&e), None);
                Ok(HandshakeReport {
                    provider_id: cfg.id,
                    ok: false,
                    http_status: None,
                    raw_code: "CLI".to_string(),
                    layman: "Command Code CLI not ready".to_string(),
                    detail: e,
                    latency_ms: started.elapsed().as_millis() as u64,
                    models_found: 0,
                    request_url: None,
                    capabilities: None,
                })
            }
        };
    }

    // Step 1: validate & normalize configuration before any network use.
    if !KNOWN_KINDS.contains(&cfg.kind.as_str()) {
        return Err(format!("unknown provider kind: {}", cfg.kind));
    }
    let latency = || started.elapsed().as_millis() as u64;
    let cfg = match normalize_provider_endpoints(&cfg.kind, &cfg.base_url, &cfg.models_path) {
        Ok((base, path)) => ProviderCfg {
            base_url: base,
            models_path: path,
            ..cfg
        },
        Err(e) => {
            let detail = format!(
                "Endpoint configuration is invalid: {}. Check the Endpoint URL and Models path.",
                e
            );
            let _ = mark_status(&app, &cfg, false, Some("BAD_URL"), Some(&detail), None);
            return Ok(HandshakeReport {
                provider_id: cfg.id.clone(),
                ok: false,
                http_status: None,
                raw_code: "BAD_URL".to_string(),
                layman: "Invalid endpoint URL".to_string(),
                detail,
                latency_ms: latency(),
                models_found: 0,
                request_url: None,
                capabilities: None,
            });
        }
    };
    let preview_url = models_endpoint_url(&cfg)
        .ok()
        .map(|u| display_url(&u));

    // Steps 2-3: verify endpoint + retrieve models. Steps 4-9: parse
    // capabilities, context limits, pricing from the listing.
    match fetch_and_store_models(&app, &cfg).await {
        Ok(models) => {
            let _ = mark_status(&app, &cfg, true, None, None, None);
            let capabilities = Capabilities {
                tool_calling: models.iter().any(|m| m.tools),
                vision: models.iter().any(|m| m.vision),
                structured_output: models.iter().any(|m| m.structured),
            };
            Ok(HandshakeReport {
                provider_id: cfg.id,
                ok: true,
                http_status: Some(200),
                raw_code: "200".to_string(),
                layman: "Connected".to_string(),
                detail: format!(
                    "Endpoint verified: GET {}. {} model{} cataloged.",
                    preview_url.as_deref().unwrap_or("(unknown URL)"),
                    models.len(),
                    if models.len() == 1 { "" } else { "s" }
                ),
                latency_ms: latency(),
                models_found: models.len(),
                request_url: preview_url,
                capabilities: Some(capabilities),
            })
        }
        Err((raw, layman, detail)) => {
            let _ = mark_status(
                &app,
                &cfg,
                false,
                Some(&raw),
                Some(&detail),
                preview_url.as_deref(),
            );
            let http_status: Option<u16> = raw.parse().ok();
            Ok(HandshakeReport {
                provider_id: cfg.id,
                ok: false,
                http_status,
                raw_code: raw,
                layman,
                detail,
                latency_ms: latency(),
                models_found: 0,
                request_url: preview_url,
                capabilities: None,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Model catalog parsing + storage.
// ---------------------------------------------------------------------------

/// Pricing comes ONLY from explicit signals — never from a model name.
fn openrouter_pricing(id: &str, obj: &serde_json::Value) -> &'static str {
    if id.ends_with(":free") {
        return "free";
    }
    let pricing = &obj["pricing"];
    if pricing.is_object() {
        let zero = |v: &serde_json::Value| {
            v.as_str()
                .and_then(|s| s.trim().parse::<f64>().ok())
                .map(|f| f == 0.0)
                .unwrap_or(false)
                || v.as_f64().map(|f| f == 0.0).unwrap_or(false)
        };
        let fields = ["prompt", "completion", "request", "image"];
        let present: Vec<&serde_json::Value> =
            fields.iter().filter_map(|f| pricing.get(*f)).collect();
        if !present.is_empty() {
            if present.iter().all(|v| zero(v)) {
                return "free";
            }
            return "paid";
        }
    }
    "unknown"
}

fn str_in(arr: &serde_json::Value, needle: &str) -> bool {
    arr.as_array().map(|a| {
        a.iter().any(|v| {
            v.as_str()
                .map(|s| s.eq_ignore_ascii_case(needle))
                .unwrap_or(false)
        })
    })
    .unwrap_or(false)
}

fn model_list_shape_error(body: &serde_json::Value, expected: &str) -> String {
    let keys: Vec<String> = body
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_default();
    if keys.is_empty() {
        format!("expected {}, got a non-object JSON value", expected)
    } else {
        format!("expected {}, got JSON keys [{}]", expected, keys.join(", "))
    }
}

/// Validate the response shape, then normalize the model list. A 2xx response
/// in an unexpected shape is an error instead of silently reporting 0 models.
fn parse_models_checked(kind: &str, body: &serde_json::Value) -> Result<Vec<RawModel>, String> {
    match kind {
        "anthropic" => {
            body.get("data").and_then(|v| v.as_array()).ok_or_else(|| {
                model_list_shape_error(body, "an object with a `data` array (Anthropic format)")
            })?;
        }
        "google" => {
            body.get("models").and_then(|v| v.as_array()).ok_or_else(|| {
                model_list_shape_error(body, "an object with a `models` array (Gemini format)")
            })?;
        }
        "ollama" => {
            body.get("models").and_then(|v| v.as_array()).ok_or_else(|| {
                model_list_shape_error(body, "an object with a `models` array (Ollama format)")
            })?;
        }
        _ => {
            let arr = body
                .get("data")
                .and_then(|v| v.as_array())
                .or_else(|| body.as_array())
                .or_else(|| body.get("models").and_then(|v| v.as_array()));
            if arr.is_none() {
                return Err(model_list_shape_error(
                    body,
                    "a `data` array (OpenAI format), a `models` array, or a bare array",
                ));
            }
        }
    }
    Ok(parse_models(kind, body))
}

fn parse_models(kind: &str, body: &serde_json::Value) -> Vec<RawModel> {
    let mut out = Vec::new();
    match kind {
        "anthropic" => {
            if let Some(arr) = body.get("data").and_then(|v| v.as_array()) {
                for m in arr {
                    let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let lower = id.to_ascii_lowercase();
                    out.push(RawModel {
                        id: id.to_string(),
                        name: m
                            .get("display_name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(id)
                            .to_string(),
                        context_length: None,
                        pricing: "paid",
                        tools: true,
                        vision: true,
                        reasoning: lower.contains("claude-3-7")
                            || lower.contains("claude-4")
                            || lower.contains("claude-5")
                            || lower.contains("opus")
                            || lower.contains("sonnet"),
                        structured: true,
                    });
                }
            }
        }
        "google" => {
            if let Some(arr) = body.get("models").and_then(|v| v.as_array()) {
                for m in arr {
                    // Only catalog models that support generateContent (skip embeddings/AQA).
                    if let Some(methods) = m.get("supportedGenerationMethods") {
                        if !str_in(methods, "generateContent") {
                            continue;
                        }
                    }
                    let raw = m.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let id = raw.strip_prefix("models/").unwrap_or(raw);
                    if id.is_empty() {
                        continue;
                    }
                    let lower = id.to_ascii_lowercase();
                    out.push(RawModel {
                        id: id.to_string(),
                        name: m
                            .get("displayName")
                            .and_then(|v| v.as_str())
                            .unwrap_or(id)
                            .to_string(),
                        context_length: m
                            .get("inputTokenLimit")
                            .and_then(|v| v.as_u64()),
                        pricing: "unknown",
                        tools: lower.contains("gemini"),
                        vision: lower.contains("gemini"),
                        reasoning: lower.contains("thinking")
                            || lower.contains("2.5")
                            || lower.contains("3.")
                            || lower.contains("4-"),
                        structured: lower.contains("gemini"),
                    });
                }
            }
        }
        "ollama" => {
            if let Some(arr) = body.get("models").and_then(|v| v.as_array()) {
                for m in arr {
                    let id = m.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    out.push(RawModel {
                        id: id.to_string(),
                        name: m
                            .get("model")
                            .and_then(|v| v.as_str())
                            .unwrap_or(id)
                            .to_string(),
                        context_length: None,
                        pricing: "free", // local models have no per-token cost
                        tools: true,
                        vision: false,
                        reasoning: false,
                        structured: false,
                    });
                }
            }
        }
        _ => {
            // OpenAI-compatible listing: supports standard `{"data": [...]}`
            // AND bare root arrays `[...]` (Together AI native REST format).
            let arr_opt = body
                .get("data")
                .and_then(|v| v.as_array())
                .or_else(|| body.as_array())
                .or_else(|| body.get("models").and_then(|v| v.as_array()));
            if let Some(arr) = arr_opt {
                for m in arr {
                    let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    if id.is_empty() {
                        continue;
                    }
                    let is_openrouter = kind == "openrouter";
                    let pricing = if is_openrouter {
                        openrouter_pricing(id, m)
                    } else {
                        "unknown"
                    };
                    let supported = m.get("supported_parameters").unwrap_or(&serde_json::Value::Null);
                    let input_mods = m
                        .pointer("/architecture/input_modalities")
                        .unwrap_or(&serde_json::Value::Null);
                    let vision = is_openrouter
                        && (str_in(input_mods, "image")
                            || m.pointer("/architecture/modality")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_ascii_lowercase().contains("image"))
                                .unwrap_or(false));
                    let reasoning = is_openrouter
                        && (str_in(supported, "reasoning")
                            || str_in(supported, "include_reasoning"));
                    out.push(RawModel {
                        id: id.to_string(),
                        name: m
                            .get("name")
                            .or_else(|| m.get("display_name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or(id)
                            .to_string(),
                        context_length: m
                            .get("context_length")
                            .and_then(|v| v.as_u64())
                            .or_else(|| m.get("context_window").and_then(|v| v.as_u64())),
                        pricing,
                        tools: if is_openrouter {
                            str_in(supported, "tools")
                        } else {
                            true
                        },
                        vision,
                        reasoning,
                        structured: is_openrouter
                            && (str_in(supported, "response_format")
                                || str_in(supported, "structured_outputs")),
                    });
                }
            }
        }
    }
    out
}

fn store_models(
    app: &tauri::AppHandle,
    cfg: &ProviderCfg,
    models: &[RawModel],
) -> Result<(), String> {
    let mut conn = open_db(app)?;
    // Preserve user favorites and hidden flags across handshakes/refreshes.
    let mut saved_flags: HashMap<String, (i64, i64)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, favorite, hidden FROM models WHERE provider_id = ?1",
    ) {
        if let Ok(rows) = stmt.query_map(params![cfg.id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            for row in rows.flatten() {
                saved_flags.insert(row.0, (row.1, row.2));
            }
        }
    }
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM models WHERE provider_id = ?1", params![cfg.id])
        .map_err(|e| e.to_string())?;
    for m in models {
        let row_id = format!("{}:{}", cfg.id, m.id);
        let (fav, hid) = saved_flags.get(&row_id).copied().unwrap_or((0, 0));
        let caps = serde_json::json!({
            "tools": m.tools,
            "vision": m.vision,
            "reasoning": m.reasoning,
            "structured": m.structured,
            "source": "provider_metadata",
        })
        .to_string();
        tx.execute(
            "INSERT OR REPLACE INTO models
             (id, provider_id, model_id, display_name, pricing_class, context_window, capabilities, favorite, hidden)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row_id,
                cfg.id,
                m.id,
                m.name,
                m.pricing,
                m.context_length.map(|v| v as i64),
                caps,
                fav,
                hid,
            ],
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// Refresh a CLI provider's catalog from `cmd --list-models`. The CLI knows
/// which models the signed-in account can actually use, so it is the source of
/// truth — nothing is invented here.
fn sync_commandcode_models(app: &tauri::AppHandle, cfg: &ProviderCfg) -> Result<usize, String> {
    let models = crate::commandcode::list_models()?;
    let raw: Vec<RawModel> = models
        .into_iter()
        .map(|(id, desc)| {
            let name = if desc.is_empty() {
                id.clone()
            } else {
                format!("{} — {}", id, desc)
            };
            RawModel {
                id,
                name,
                context_length: None,
                pricing: "unknown",
                // Command Code drives tools itself; in this app the model still
                // produces tool calls that our own loop executes.
                tools: true,
                vision: false,
                reasoning: false,
                structured: false,
            }
        })
        .collect();
    let n = raw.len();
    store_models(app, cfg, &raw)?;
    Ok(n)
}

fn row_to_model_info(
    id: String,
    model_id: String,
    display_name: String,
    provider_id: String,
    pricing_class: String,
    context_window: Option<i64>,
    capabilities: String,
) -> ModelInfo {
    let caps: serde_json::Value =
        serde_json::from_str(&capabilities).unwrap_or(serde_json::json!({}));
    let flag = |k: &str| caps.get(k).and_then(|v| v.as_bool());
    ModelInfo {
        id,
        model_id,
        name: display_name,
        provider_id,
        pricing_verified: pricing_class,
        context_length: context_window.map(|v| v as u64),
        supports_tools: flag("tools"),
        supports_vision: flag("vision"),
        supports_reasoning: flag("reasoning"),
    }
}

// The TS contract in src/lib/providers.ts sends snake_case keys
// (`provider_id`); Tauri 2 would otherwise look up `providerId`.
#[tauri::command(rename_all = "snake_case")]
pub fn provider_list_models(
    app: tauri::AppHandle,
    provider_id: String,
) -> Result<Vec<ModelInfo>, String> {
    let cfg = load_provider(&app, &provider_id)?;
    if cfg.kind == "gguf" {
        let _ = crate::gguf::sync_models(&app);
    } else if cfg.kind == crate::commandcode::PROVIDER_KIND {
        let _ = sync_commandcode_models(&app, &cfg);
    }
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT id, model_id, display_name, provider_id, pricing_class, context_window, capabilities
             FROM models WHERE provider_id = ?1 ORDER BY display_name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![provider_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<i64>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for r in rows {
        let (id, model_id, display_name, pid, pricing, ctx, caps) =
            r.map_err(|e| e.to_string())?;
        out.push(row_to_model_info(
            id,
            model_id,
            display_name,
            pid,
            pricing,
            ctx,
            caps,
        ));
    }
    Ok(out)
}

// The TS contract in src/lib/providers.ts sends snake_case keys
// (`provider_id`); Tauri 2 would otherwise look up `providerId`.
#[tauri::command(rename_all = "snake_case")]
pub async fn provider_refresh_models(
    app: tauri::AppHandle,
    provider_id: String,
) -> Result<Vec<ModelInfo>, String> {
    let cfg = load_provider(&app, &provider_id)?;
    if cfg.kind == "gguf" {
        let _ = crate::gguf::sync_models(&app);
        let _ = mark_status(&app, &cfg, true, None, None, None);
        return provider_list_models(app, provider_id);
    }
    if cfg.kind == crate::commandcode::PROVIDER_KIND {
        let app2 = app.clone();
        let pid = provider_id.clone();
        let res = tauri::async_runtime::spawn_blocking(move || {
            let cfg2 = load_provider(&app2, &pid)?;
            sync_commandcode_models(&app2, &cfg2)?;
            let _ = mark_status(&app2, &cfg2, true, None, None, None);
            Ok::<(), String>(())
        })
        .await
        .map_err(|e| e.to_string())?;
        res?;
        return provider_list_models(app, provider_id);
    }
    match fetch_and_store_models(&app, &cfg).await {
        Ok(_) => {
            let _ = mark_status(&app, &cfg, true, None, None, None);
            provider_list_models(app, provider_id)
        }
        Err((raw, layman, detail)) => {
            let preview_url = models_endpoint_url(&cfg).ok().map(|u| display_url(&u));
            let _ = mark_status(
                &app,
                &cfg,
                false,
                Some(&raw),
                Some(&detail),
                preview_url.as_deref(),
            );
            Err(err_text(&raw, &layman, &detail))
        }
    }
}

// ---------------------------------------------------------------------------
// Chat: request building per provider family.
// ---------------------------------------------------------------------------

/// Hardcoded communication contract appended to EVERY model call's system
/// prompt — every provider, every caller (agent, coding agent, conference,
/// builder, mobile companion). It cannot be disabled from a prompt editor.
///
/// The tool-call carve-out is deliberate: this app uses prompt-based tool
/// calling, so the fenced tool format must stay available — but it is
/// machinery, never part of what the model says to the user.
const COMMS_CONTRACT: &str = "COMMUNICATION CONTRACT (applies to every reply):\n\
Speak in plain, natural prose. Never put JSON, schemas, code, machine tags, template markers, or tool-internal syntax in your visible reply — not even fragments, not even as an example. Two exceptions only: (1) the exact tool-call format your tool instructions define, which is how you use tools and is never shown to the user; (2) quoting code, commands, config, or data when the user asked to see it or the conversation is specifically about code. If you catch yourself about to print anything machine-formatted, describe it in words instead.";

/// Append the contract once; idempotent against prompts that already carry it.
fn with_comms_contract(system: &mut String) {
    if !system.contains("COMMUNICATION CONTRACT") {
        if !system.trim().is_empty() {
            system.push_str("\n\n");
        }
        system.push_str(COMMS_CONTRACT);
    }
}

fn comms_contract_owned() -> String {
    COMMS_CONTRACT.to_string()
}

/// Flatten a chat request into (role, content) pairs with the system prompt
/// first — the shape the in-process GGUF engine expects.
fn chat_messages_with_system(messages: &[ChatMsg], params: &ChatParams) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(sys) = params.system_prompt.as_deref() {
        if !sys.trim().is_empty() {
            out.push(("system".to_string(), sys.to_string()));
        }
    }
    for m in messages {
        if m.role == "system" {
            // Merge multiple system turns into one leading system message.
            match out.first_mut() {
                Some((role, content)) if role == "system" => {
                    content.push_str("\n\n");
                    content.push_str(&m.content);
                }
                _ => out.push(("system".to_string(), m.content.clone())),
            }
        } else {
            out.push((m.role.clone(), m.content.clone()));
        }
    }
    // Every call carries the communication contract, even with no system
    // prompt at all.
    match out.first_mut() {
        Some((role, content)) if role == "system" => with_comms_contract(content),
        _ => out.insert(0, ("system".to_string(), comms_contract_owned())),
    }
    out
}

/// Flatten a conversation into the single prompt a headless Command Code run
/// takes. The CLI brings its own coding-agent system prompt; ours travels as
/// leading context, so the communication contract still governs the answer.
fn commandcode_prompt(messages: &[ChatMsg], params: &ChatParams) -> String {
    let mut out = String::new();
    for (role, content) in chat_messages_with_system(messages, params) {
        let body = content.trim();
        if body.is_empty() {
            continue;
        }
        match role.as_str() {
            "system" => {
                out.push_str(body);
                out.push_str("\n\n---\n\n");
            }
            "assistant" => {
                out.push_str("Assistant: ");
                out.push_str(body);
                out.push_str("\n\n");
            }
            _ => {
                out.push_str("User: ");
                out.push_str(body);
                out.push_str("\n\n");
            }
        }
    }
    out.push_str("Answer the final user message above.");
    out
}

/// Command Code answers in one piece. A turn-limited run is marked as partial
/// so a truncated answer is never presented as if it were whole.
fn commandcode_text(run: &crate::commandcode::HeadlessRun) -> String {
    if run.partial {
        format!(
            "⚠ Command Code stopped at its turn limit, so this is a partial answer:\n\n{}",
            run.text
        )
    } else {
        run.text.clone()
    }
}

/// `Some(model)` only when one is actually chosen — a blank selection means
/// "use whatever model the user configured for Command Code".
fn commandcode_model(model_id: &str) -> Option<String> {
    let m = model_id.trim();
    if m.is_empty() {
        None
    } else {
        Some(m.to_string())
    }
}

struct ChatTarget {
    url: String,
    headers: Vec<(String, String)>,
    body: serde_json::Value,
}

fn openai_messages(messages: &[ChatMsg], params: &ChatParams) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    if let Some(sys) = params.system_prompt.as_deref() {
        if !sys.trim().is_empty() {
            let mut sys = sys.to_string();
            with_comms_contract(&mut sys);
            out.push(serde_json::json!({"role": "system", "content": sys}));
        }
    }
    for m in messages {
        if m.role == "system" {
            // Merge system turns so the contract lands exactly once, first.
            if let Some(first) = out.first_mut() {
                if first.get("role").and_then(|r| r.as_str()) == Some("system") {
                    let merged = format!(
                        "{}\n\n{}",
                        first.get("content").and_then(|c| c.as_str()).unwrap_or(""),
                        m.content
                    );
                    let mut merged = merged;
                    with_comms_contract(&mut merged);
                    first["content"] = serde_json::json!(merged);
                    continue;
                }
            }
            let mut sys = m.content.clone();
            with_comms_contract(&mut sys);
            out.push(serde_json::json!({"role": "system", "content": sys}));
            continue;
        }
        let has_imgs = m.images.as_ref().map(|v| !v.is_empty()).unwrap_or(false);
        if has_imgs {
            let mut parts: Vec<serde_json::Value> = Vec::new();
            if !m.content.is_empty() {
                parts.push(serde_json::json!({"type": "text", "text": m.content}));
            }
            if let Some(imgs) = m.images.as_ref() {
                for img in imgs {
                    parts.push(serde_json::json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{};base64,{}", img.mime_type, img.base64)
                        }
                    }));
                }
            }
            out.push(serde_json::json!({"role": m.role, "content": parts}));
        } else {
            out.push(serde_json::json!({"role": m.role, "content": m.content}));
        }
    }
    if out.is_empty()
        || out
            .first()
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
            != Some("system")
    {
        out.insert(0, serde_json::json!({"role": "system", "content": comms_contract_owned()}));
    }
    out
}

fn ollama_messages(messages: &[ChatMsg], params: &ChatParams) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut sys = params.system_prompt.clone().unwrap_or_default();
    for m in messages {
        if m.role == "system" {
            if !sys.is_empty() {
                sys.push_str("\n\n");
            }
            sys.push_str(&m.content);
        }
    }
    with_comms_contract(&mut sys);
    out.push(serde_json::json!({"role": "system", "content": sys}));
    for m in messages {
        if m.role == "system" {
            continue;
        }
        let mut msg = serde_json::json!({"role": m.role, "content": m.content});
        if let Some(imgs) = m.images.as_ref().filter(|v| !v.is_empty()) {
            let b64s: Vec<&str> = imgs.iter().map(|i| i.base64.as_str()).collect();
            msg["images"] = serde_json::json!(b64s);
        }
        out.push(msg);
    }
    out
}

fn uses_max_completion_tokens(model_id: &str) -> bool {
    let m = model_id.to_ascii_lowercase();
    let tail = m.rsplit('/').next().unwrap_or(&m);
    tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4")
        || tail.starts_with("gpt-5")
        || tail.starts_with("gpt-6")
}

fn build_chat_target(
    cfg: &ProviderCfg,
    key: Option<&str>,
    model_id: &str,
    messages: &[ChatMsg],
    params: &ChatParams,
    stream: bool,
) -> Result<ChatTarget, String> {
    let no_key = || {
        (
            "NO_KEY".to_string(),
            "API Key Missing".to_string(),
            "Add an API key for this provider before chatting.".to_string(),
        )
    };
    match cfg.kind.as_str() {
        "anthropic" => {
            let k = key.ok_or_else(|| err_text(&no_key().0, &no_key().1, &no_key().2))?;
            let mut system_parts: Vec<String> = Vec::new();
            if let Some(s) = params.system_prompt.as_deref() {
                if !s.trim().is_empty() {
                    system_parts.push(s.to_string());
                }
            }
            let mut msgs: Vec<serde_json::Value> = Vec::new();
            for m in messages {
                if m.role == "system" {
                    system_parts.push(m.content.clone());
                    continue;
                }
                let role = if m.role == "assistant" { "assistant" } else { "user" };
                let has_imgs = m.images.as_ref().map(|v| !v.is_empty()).unwrap_or(false);
                if m.content.trim().is_empty() && !has_imgs {
                    continue;
                }
                let mut blocks: Vec<serde_json::Value> = Vec::new();
                if let Some(imgs) = m.images.as_ref() {
                    for img in imgs {
                        blocks.push(serde_json::json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": img.mime_type,
                                "data": img.base64
                            }
                        }));
                    }
                }
                if !m.content.trim().is_empty() {
                    blocks.push(serde_json::json!({"type": "text", "text": m.content}));
                }
                // Merge consecutive same-role messages (Anthropic rejects adjacent identical roles).
                if let Some(prev) = msgs.last_mut() {
                    if prev.get("role").and_then(|r| r.as_str()) == Some(role) {
                        if let Some(arr) = prev.get_mut("content").and_then(|c| c.as_array_mut()) {
                            arr.extend(blocks);
                            continue;
                        }
                    }
                }
                msgs.push(serde_json::json!({"role": role, "content": blocks}));
            }
            if msgs.is_empty() {
                msgs.push(serde_json::json!({"role": "user", "content": [{"type": "text", "text": "Hello"}]}));
            }
            let mut body = serde_json::json!({
                "model": model_id,
                "max_tokens": params.max_tokens.unwrap_or(4096),
                "messages": msgs,
                "stream": stream,
            });
            let mut joined = system_parts.join("\n\n");
            with_comms_contract(&mut joined);
            body["system"] = serde_json::json!([{
                "type": "text",
                "text": joined,
                "cache_control": {"type": "ephemeral"}
            }]);
            // Prompt caching breakpoint on last text block if non-empty.
            if let Some(last_blocks) = body["messages"]
                .as_array_mut()
                .and_then(|a| a.last_mut())
                .and_then(|m| m.get_mut("content"))
                .and_then(|c| c.as_array_mut())
            {
                if let Some(last_text) = last_blocks.iter_mut().rev().find(|b| {
                    b.get("type").and_then(|t| t.as_str()) == Some("text")
                        && !b.get("text").and_then(|t| t.as_str()).unwrap_or("").is_empty()
                }) {
                    last_text["cache_control"] = serde_json::json!({"type": "ephemeral"});
                }
            }
            if let Some(tools) = params.tools.as_ref().filter(|t| !t.is_empty()) {
                let defs: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "name": t.name,
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect();
                body["tools"] = serde_json::json!(defs);
            }
            // Newer Claude models reject sending both temperature and top_p.
            if let Some(t) = params.temperature {
                body["temperature"] = serde_json::json!(t);
            } else if let Some(p) = params.top_p {
                body["top_p"] = serde_json::json!(p);
            }
            if let Some(k) = params.top_k {
                body["top_k"] = serde_json::json!(k);
            }
            if let Some(stop) = params.stop.as_ref() {
                if !stop.is_empty() {
                    body["stop_sequences"] = serde_json::json!(stop);
                }
            }
            Ok(ChatTarget {
                url: join_url(anthropic_base(&cfg.base_url), "/v1/messages"),
                headers: vec![
                    ("x-api-key".to_string(), k.to_string()),
                    ("anthropic-version".to_string(), "2023-06-01".to_string()),
                ],
                body,
            })
        }
        "google" => {
            let k = key.ok_or_else(|| {
                let (r, l, d) = no_key();
                err_text(&r, &l, &d)
            })?;
            let model = model_id.strip_prefix("models/").unwrap_or(model_id);
            let mut contents = Vec::new();
            let mut system_parts: Vec<String> = Vec::new();
            if let Some(s) = params.system_prompt.as_deref() {
                if !s.trim().is_empty() {
                    system_parts.push(s.to_string());
                }
            }
            for m in messages {
                if m.role == "system" {
                    system_parts.push(m.content.clone());
                    continue;
                }
                let role = if m.role == "assistant" { "model" } else { "user" };
                let mut parts: Vec<serde_json::Value> = Vec::new();
                if !m.content.is_empty() {
                    parts.push(serde_json::json!({"text": m.content}));
                }
                if let Some(imgs) = m.images.as_ref() {
                    for img in imgs {
                        parts.push(serde_json::json!({
                            "inline_data": {
                                "mime_type": img.mime_type,
                                "data": img.base64
                            }
                        }));
                    }
                }
                if parts.is_empty() {
                    continue;
                }
                contents.push(serde_json::json!({"role": role, "parts": parts}));
            }
            let mut body = serde_json::json!({ "contents": contents });
            {
                let mut joined = system_parts.join("\n\n");
                with_comms_contract(&mut joined);
                body["system_instruction"] =
                    serde_json::json!({"parts": [{"text": joined}]});
            }
            if let Some(tools) = params.tools.as_ref().filter(|t| !t.is_empty()) {
                let decls: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        })
                    })
                    .collect();
                body["tools"] = serde_json::json!([{ "functionDeclarations": decls }]);
            }
            let mut gen = serde_json::json!({});
            if let Some(t) = params.temperature {
                gen["temperature"] = serde_json::json!(t);
            }
            if let Some(n) = params.max_tokens {
                gen["maxOutputTokens"] = serde_json::json!(n);
            }
            if let Some(p) = params.top_p {
                gen["topP"] = serde_json::json!(p);
            }
            if let Some(k) = params.top_k {
                gen["topK"] = serde_json::json!(k);
            }
            if let Some(s) = params.seed {
                gen["seed"] = serde_json::json!(s);
            }
            if let Some(stop) = params.stop.as_ref() {
                if !stop.is_empty() {
                    gen["stopSequences"] = serde_json::json!(stop);
                }
            }
            body["generationConfig"] = gen;
            let (suffix, extra): (&str, &[(&str, &str)]) = if stream {
                (":streamGenerateContent", &[("alt", "sse")])
            } else {
                (":generateContent", &[])
            };
            let base_endpoint = join_url(
                &cfg.base_url,
                &format!("/models/{}{}", model, suffix),
            );
            let url = if extra.is_empty() {
                base_endpoint
            } else {
                with_query(&base_endpoint, extra)?
            };
            Ok(ChatTarget {
                url,
                headers: vec![("x-goog-api-key".to_string(), k.to_string())],
                body,
            })
        }
        "ollama" => {
            let mut options = serde_json::json!({});
            if let Some(t) = params.temperature {
                options["temperature"] = serde_json::json!(t);
            }
            if let Some(n) = params.max_tokens {
                options["num_predict"] = serde_json::json!(n);
            }
            if let Some(p) = params.top_p {
                options["top_p"] = serde_json::json!(p);
            }
            if let Some(k) = params.top_k {
                options["top_k"] = serde_json::json!(k);
            }
            if let Some(s) = params.seed {
                options["seed"] = serde_json::json!(s);
            }
            if let Some(pp) = params.presence_penalty {
                options["presence_penalty"] = serde_json::json!(pp);
            }
            if let Some(fp) = params.frequency_penalty {
                options["frequency_penalty"] = serde_json::json!(fp);
            }
            if let Some(stop) = params.stop.as_ref() {
                if !stop.is_empty() {
                    options["stop"] = serde_json::json!(stop);
                }
            }
            let mut body = serde_json::json!({
                "model": model_id,
                "messages": ollama_messages(messages, params),
                "stream": stream,
                "options": options,
            });
            if let Some(tools) = params.tools.as_ref().filter(|t| !t.is_empty()) {
                let defs: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();
                body["tools"] = serde_json::json!(defs);
            }
            Ok(ChatTarget {
                url: join_url(&cfg.base_url, "/api/chat"),
                headers: vec![],
                body,
            })
        }
        _ => {
            // openai, openai-compatible, azure-openai, openrouter, custom
            let mut headers: Vec<(String, String)> = Vec::new();
            if cfg.kind == "azure-openai" {
                let k = key.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                    let (r, l, d) = no_key();
                    err_text(&r, &l, &d)
                })?;
                headers.push(("api-key".to_string(), k.to_string()));
            } else if let Some(k) = key.filter(|s| !s.trim().is_empty()) {
                headers.push(("Authorization".to_string(), format!("Bearer {}", k)));
            } else if !is_loopback_url(&cfg.base_url) {
                let (r, l, d) = no_key();
                return Err(err_text(&r, &l, &d));
            }
            if cfg.kind == "openrouter" {
                headers.push(("HTTP-Referer".to_string(), "https://guildfoundry.ai".to_string()));
                headers.push(("X-Title".to_string(), "Guild Foundry AI".to_string()));
            }
            let mut body = serde_json::json!({
                "model": model_id,
                "messages": openai_messages(messages, params),
                "stream": stream,
            });
            if let Some(tools) = params.tools.as_ref().filter(|t| !t.is_empty()) {
                let defs: Vec<serde_json::Value> = tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect();
                body["tools"] = serde_json::json!(defs);
            }
            if let Some(t) = params.temperature {
                body["temperature"] = serde_json::json!(t);
            }
            if let Some(n) = params.max_tokens {
                if cfg.kind == "openai" && uses_max_completion_tokens(model_id) {
                    body["max_completion_tokens"] = serde_json::json!(n);
                } else {
                    body["max_tokens"] = serde_json::json!(n);
                }
            }
            if let Some(p) = params.top_p {
                body["top_p"] = serde_json::json!(p);
            }
            if let Some(s) = params.seed {
                body["seed"] = serde_json::json!(s);
            }
            if let Some(pp) = params.presence_penalty {
                body["presence_penalty"] = serde_json::json!(pp);
            }
            if let Some(fp) = params.frequency_penalty {
                body["frequency_penalty"] = serde_json::json!(fp);
            }
            if let Some(stop) = params.stop.as_ref() {
                if !stop.is_empty() {
                    body["stop"] = serde_json::json!(stop);
                }
            }
            if cfg.kind == "openai" || cfg.kind == "openrouter" {
                if let Some(e) = params.reasoning_effort.as_deref() {
                    body["reasoning_effort"] = serde_json::json!(e);
                }
            }
            if stream && matches!(cfg.kind.as_str(), "openai" | "openrouter" | "azure-openai") {
                body["stream_options"] = serde_json::json!({"include_usage": true});
            }
            Ok(ChatTarget {
                url: join_url(&cfg.base_url, "/chat/completions"),
                headers,
                body,
            })
        }
    }
}

fn send_chat(target: &ChatTarget) -> reqwest::RequestBuilder {
    let mut req = http().post(&target.url).json(&target.body);
    for (k, v) in &target.headers {
        req = req.header(k, v);
    }
    req
}

/// Parse a non-streaming completion into (text, prompt_tokens, completion_tokens).
fn parse_complete(kind: &str, body: &serde_json::Value) -> Result<(String, u64, u64), String> {
    if let Some(err) = body.get("error") {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .or_else(|| err.as_str())
            .unwrap_or("provider returned an error");
        return Err(msg.to_string());
    }
    match kind {
        "anthropic" => {
            let mut text = String::new();
            if let Some(blocks) = body.get("content").and_then(|v| v.as_array()) {
                for b in blocks {
                    if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                            text.push_str(t);
                        }
                    }
                }
            }
            let pt = body.pointer("/usage/input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            let ct = body.pointer("/usage/output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            Ok((text, pt, ct))
        }
        "google" => {
            let mut text = String::new();
            if let Some(parts) = body
                .pointer("/candidates/0/content/parts")
                .and_then(|v| v.as_array())
            {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        text.push_str(t);
                    }
                }
            }
            let pt = body.pointer("/usageMetadata/promptTokenCount").and_then(|v| v.as_u64()).unwrap_or(0);
            let ct = body.pointer("/usageMetadata/candidatesTokenCount").and_then(|v| v.as_u64()).unwrap_or(0);
            Ok((text, pt, ct))
        }
        "ollama" => {
            let text = body
                .pointer("/message/content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pt = body.get("prompt_eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let ct = body.get("eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
            Ok((text, pt, ct))
        }
        _ => {
            let text = body
                .pointer("/choices/0/message/content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let pt = body.pointer("/usage/prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            let ct = body.pointer("/usage/completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
            Ok((text, pt, ct))
        }
    }
}

// The TS contract in src/lib/chat.ts sends snake_case keys
// (`provider_id`, `model_id`, `stream_id`); Tauri 2 would otherwise look up
// camelCase keys. `params` is a ChatParams struct — serde renames ITS fields.
#[tauri::command(rename_all = "snake_case")]
pub async fn provider_chat_complete(
    app: tauri::AppHandle,
    provider_id: String,
    model_id: String,
    messages: Vec<ChatMsg>,
    params: ChatParams,
) -> Result<CompleteResult, String> {
    let started = Instant::now();
    // Rate limit + daily quota guard: fail fast before spending a request.
    // Applies to free models only; paid models bypass.
    crate::ratelimit::acquire(&app, &provider_id, &model_id).await?;
    let cfg = load_provider(&app, &provider_id)?;

    // Local GGUF files: run in-process, no HTTP.
    if cfg.kind == "gguf" {
        let msgs = chat_messages_with_system(&messages, &params);
        let gp = crate::gguf::GenParams::from_chat(
            params.temperature,
            params.top_p,
            params.top_k,
            params.seed,
            params.max_tokens,
            params.stop.clone(),
        );
        let app2 = app.clone();
        let mid = model_id.clone();
        let text = tauri::async_runtime::spawn_blocking(move || {
            crate::gguf::generate_complete(&app2, &mid, &msgs, &gp)
        })
        .await
        .map_err(|e| e.to_string())??;
        return Ok(CompleteResult {
            content: text,
            latency_ms: started.elapsed().as_millis() as u64,
        });
    }

    // Command Code CLI: one blocking headless run. The answer arrives whole at
    // the end — there is no token stream to relay — and its real usage numbers
    // go into the ledger exactly like any HTTP provider's.
    if cfg.kind == crate::commandcode::PROVIDER_KIND {
        let prompt = commandcode_prompt(&messages, &params);
        let model = commandcode_model(&model_id);
        let run = tauri::async_runtime::spawn_blocking(move || {
            crate::commandcode::run_headless(&prompt, model.as_deref(), None)
        })
        .await
        .map_err(|e| e.to_string())??;
        record_tokens(run.prompt_tokens, run.completion_tokens);
        crate::cost::record(
            &app,
            &provider_id,
            &model_id,
            run.prompt_tokens,
            run.completion_tokens,
        );
        return Ok(CompleteResult {
            content: commandcode_text(&run),
            latency_ms: started.elapsed().as_millis() as u64,
        });
    }

    let key = crate::secrets::keyring_get(&provider_key_name(&cfg.id));
    let target = build_chat_target(&cfg, key.as_deref(), &model_id, &messages, &params, false)?;
    let resp = tokio::time::timeout(Duration::from_secs(180), send_chat(&target).send())
        .await
        .map_err(|_| "Request timed out [ETIMEOUT]: the model did not answer within 3 minutes.".to_string())?
        .map_err(|e| {
            let (raw, layman, detail) = net_error(&e);
            err_text(&raw, &layman, &detail)
        })?;
    let status = resp.status();
    if !status.is_success() {
        // Read the error body as text: failure payloads are not always JSON.
        let body = resp.text().await.unwrap_or_default();
        let (raw, layman, detail) = http_error(status.as_u16(), &body, "POST", &target.url);
        return Err(err_text(&raw, &layman, &detail));
    }
    let body: serde_json::Value = resp.json().await.map_err(|e| {
        let (raw, layman, detail) = net_error(&e);
        err_text(&raw, &layman, &detail)
    })?;
    let (content, pt, ct) = parse_complete(&cfg.kind, &body)?;
    record_tokens(pt, ct);
    crate::cost::record(&app, &provider_id, &model_id, pt, ct);
    Ok(CompleteResult {
        content,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

// ---------------------------------------------------------------------------
// Streaming.
// ---------------------------------------------------------------------------

#[derive(PartialEq, Clone, Copy)]
enum StreamKind {
    OpenAI,
    Anthropic,
    Google,
    Ollama,
}

fn stream_kind(kind: &str) -> StreamKind {
    match kind {
        "anthropic" => StreamKind::Anthropic,
        "google" => StreamKind::Google,
        "ollama" => StreamKind::Ollama,
        _ => StreamKind::OpenAI,
    }
}

#[derive(Default)]
struct PendingToolCall {
    id: String,
    name: String,
    args_buf: String,
}

struct StreamState {
    kind: StreamKind,
    prompt_tokens: u64,
    completion_tokens: u64,
    finished: bool,
    pending_tools: std::collections::BTreeMap<usize, PendingToolCall>,
    ready_tools: Vec<StreamToolCall>,
    anthropic_cur_tool: Option<usize>,
}

impl StreamState {
    fn take_tool_calls(&mut self) -> Vec<StreamToolCall> {
        let mut out = std::mem::take(&mut self.ready_tools);
        for (idx, p) in std::mem::take(&mut self.pending_tools) {
            if p.name.is_empty() {
                continue;
            }
            let args = serde_json::from_str::<serde_json::Value>(&p.args_buf)
                .unwrap_or_else(|_| serde_json::json!({}));
            out.push(StreamToolCall {
                id: if p.id.is_empty() { format!("call_{}", idx) } else { p.id },
                name: p.name,
                arguments: args,
            });
        }
        out
    }
}

struct PayloadDelta {
    text: Option<String>,
    reasoning: Option<String>,
}

fn sse_error_text(obj: &serde_json::Value) -> String {
    // OpenAI-style {"error": {...}} or Anthropic {"type":"error","error":{...}}
    let msg = obj
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .or_else(|| obj.pointer("/error").and_then(|v| v.as_str()))
        .or_else(|| obj.get("message").and_then(|v| v.as_str()))
        .unwrap_or("provider stream error");
    msg.to_string()
}

/// Handle one decoded SSE/NDJSON payload. Captures text delta, reasoning delta,
/// native tool calls, and token usage (without dropping trailing usage chunks).
fn handle_payload(state: &mut StreamState, data: &str) -> Result<PayloadDelta, String> {
    let obj: serde_json::Value =
        serde_json::from_str(data).map_err(|e| format!("unparseable stream payload: {}", e))?;
    match state.kind {
        StreamKind::OpenAI => {
            if obj.get("error").is_some() {
                return Err(sse_error_text(&obj));
            }
            if let Some(u) = obj.get("usage") {
                state.prompt_tokens = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(state.prompt_tokens);
                state.completion_tokens = u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(state.completion_tokens);
            }
            let delta = obj
                .pointer("/choices/0/delta/content")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let reasoning = obj
                .pointer("/choices/0/delta/reasoning_content")
                .or_else(|| obj.pointer("/choices/0/delta/reasoning"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if let Some(tcs) = obj
                .pointer("/choices/0/delta/tool_calls")
                .and_then(|v| v.as_array())
            {
                for tc in tcs {
                    let idx = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let entry = state.pending_tools.entry(idx).or_default();
                    if let Some(id) = tc.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        entry.id = id.to_string();
                    }
                    if let Some(n) = tc.pointer("/function/name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                        entry.name = n.to_string();
                    }
                    if let Some(a) = tc.pointer("/function/arguments").and_then(|v| v.as_str()) {
                        entry.args_buf.push_str(a);
                    }
                }
            }
            // Do NOT set state.finished on finish_reason: OpenAI/OpenRouter send
            // the `usage` chunk AFTER finish_reason (before `[DONE]`).
            Ok(PayloadDelta { text: delta, reasoning })
        }
        StreamKind::Anthropic => {
            let t = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match t {
                "error" => Err(sse_error_text(&obj)),
                "message_start" => {
                    state.prompt_tokens = obj
                        .pointer("/message/usage/input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    Ok(PayloadDelta { text: None, reasoning: None })
                }
                "content_block_start" => {
                    if obj.pointer("/content_block/type").and_then(|v| v.as_str()) == Some("tool_use") {
                        let idx = obj.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                        let id = obj.pointer("/content_block/id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let name = obj.pointer("/content_block/name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        state.pending_tools.insert(idx, PendingToolCall { id, name, args_buf: String::new() });
                        state.anthropic_cur_tool = Some(idx);
                    }
                    Ok(PayloadDelta { text: None, reasoning: None })
                }
                "content_block_delta" => {
                    let dt = obj.pointer("/delta/type").and_then(|v| v.as_str()).unwrap_or("");
                    match dt {
                        "text_delta" => {
                            let text = obj.pointer("/delta/text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                            Ok(PayloadDelta { text, reasoning: None })
                        }
                        "thinking_delta" => {
                            let r = obj.pointer("/delta/thinking").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(|s| s.to_string());
                            Ok(PayloadDelta { text: None, reasoning: r })
                        }
                        "input_json_delta" => {
                            let idx = obj.get("index").and_then(|v| v.as_u64()).map(|u| u as usize).or(state.anthropic_cur_tool).unwrap_or(0);
                            if let Some(frag) = obj.pointer("/delta/partial_json").and_then(|v| v.as_str()) {
                                state.pending_tools.entry(idx).or_default().args_buf.push_str(frag);
                            }
                            Ok(PayloadDelta { text: None, reasoning: None })
                        }
                        _ => Ok(PayloadDelta { text: None, reasoning: None }),
                    }
                }
                "content_block_stop" => {
                    state.anthropic_cur_tool = None;
                    Ok(PayloadDelta { text: None, reasoning: None })
                }
                "message_delta" => {
                    state.completion_tokens = obj
                        .pointer("/usage/output_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(state.completion_tokens);
                    Ok(PayloadDelta { text: None, reasoning: None })
                }
                "message_stop" => {
                    state.finished = true;
                    Ok(PayloadDelta { text: None, reasoning: None })
                }
                _ => Ok(PayloadDelta { text: None, reasoning: None }),
            }
        }
        StreamKind::Google => {
            if obj.get("error").is_some() {
                return Err(sse_error_text(&obj));
            }
            let mut text = String::new();
            let mut reasoning = String::new();
            if let Some(parts) = obj.pointer("/candidates/0/content/parts").and_then(|v| v.as_array()) {
                for p in parts {
                    if let Some(fc) = p.get("functionCall") {
                        let name = fc.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                        if !name.is_empty() {
                            let args = fc.get("args").cloned().unwrap_or_else(|| serde_json::json!({}));
                            let id = format!("gemini_{}", state.ready_tools.len());
                            state.ready_tools.push(StreamToolCall { id, name, arguments: args });
                        }
                    } else if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        if p.get("thought").and_then(|b| b.as_bool()).unwrap_or(false) {
                            reasoning.push_str(t);
                        } else {
                            text.push_str(t);
                        }
                    }
                }
            }
            state.prompt_tokens = obj.pointer("/usageMetadata/promptTokenCount").and_then(|v| v.as_u64()).unwrap_or(state.prompt_tokens);
            state.completion_tokens = obj.pointer("/usageMetadata/candidatesTokenCount").and_then(|v| v.as_u64()).unwrap_or(state.completion_tokens);
            Ok(PayloadDelta {
                text: if text.is_empty() { None } else { Some(text) },
                reasoning: if reasoning.is_empty() { None } else { Some(reasoning) },
            })
        }
        StreamKind::Ollama => {
            if let Some(e) = obj.get("error").and_then(|v| v.as_str()) {
                return Err(e.to_string());
            }
            let text = obj
                .pointer("/message/content")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let reasoning = obj
                .pointer("/message/thinking")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            if let Some(tcs) = obj.pointer("/message/tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let name = tc.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !name.is_empty() {
                        let args = tc.pointer("/function/arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                        let id = format!("ollama_{}", state.ready_tools.len());
                        state.ready_tools.push(StreamToolCall { id, name, arguments: args });
                    }
                }
            }
            if obj.get("done").and_then(|v| v.as_bool()).unwrap_or(false) {
                state.prompt_tokens = obj.get("prompt_eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
                state.completion_tokens = obj.get("eval_count").and_then(|v| v.as_u64()).unwrap_or(0);
                state.finished = true;
            }
            Ok(PayloadDelta { text, reasoning })
        }
    }
}

async fn run_stream(
    app: tauri::AppHandle,
    stream_id: &str,
    cfg: &ProviderCfg,
    model_id: &str,
    messages: &[ChatMsg],
    params: &ChatParams,
    cancel: &Arc<AtomicBool>,
) -> Result<(), String> {
    let started = Instant::now();
    // Local GGUF files: run in-process on the blocking pool, same events.
    if cfg.kind == "gguf" {
        let msgs = chat_messages_with_system(messages, params);
        let gp = crate::gguf::GenParams::from_chat(
            params.temperature,
            params.top_p,
            params.top_k,
            params.seed,
            params.max_tokens,
            params.stop.clone(),
        );
        let app2 = app.clone();
        let sid = stream_id.to_string();
        let mid = model_id.to_string();
        let result = tauri::async_runtime::spawn_blocking(move || {
            crate::gguf::stream_generate(&app2, &sid, &mid, &msgs, &gp)
        })
        .await
        .map_err(|e| e.to_string())?;
        // Local models are free, but their token counts belong in the ledger + diagnostics.
        if let Ok((pt, ct)) = &result {
            record_tokens(*pt, *ct);
            crate::cost::record(&app, &cfg.id, model_id, *pt, *ct);
        }
        return result.map(|_| ());
    }

    // Command Code CLI: one blocking headless run on the blocking pool.
    if cfg.kind == crate::commandcode::PROVIDER_KIND {
        let prompt = commandcode_prompt(messages, params);
        let model = commandcode_model(model_id);
        let cancel_flag = cancel.clone();
        let run = tauri::async_runtime::spawn_blocking(move || {
            crate::commandcode::run_headless(&prompt, model.as_deref(), Some(&cancel_flag))
        })
        .await
        .map_err(|e| e.to_string())??;
        record_tokens(run.prompt_tokens, run.completion_tokens);
        crate::cost::record(
            &app,
            &cfg.id,
            model_id,
            run.prompt_tokens,
            run.completion_tokens,
        );
        emit_chunk(
            &app,
            &ChunkPayload {
                stream_id: stream_id.to_string(),
                delta: Some(commandcode_text(&run)),
                reasoning_delta: None,
                tool_calls: None,
                done: None,
                error: None,
                latency_ms: None,
                prompt_tokens: None,
                completion_tokens: None,
            },
        );
        emit_chunk(
            &app,
            &ChunkPayload {
                stream_id: stream_id.to_string(),
                delta: None,
                reasoning_delta: None,
                tool_calls: None,
                done: Some(true),
                error: None,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                prompt_tokens: Some(run.prompt_tokens),
                completion_tokens: Some(run.completion_tokens),
            },
        );
        return Ok(());
    }
    let key = crate::secrets::keyring_get(&provider_key_name(&cfg.id));
    let target = build_chat_target(cfg, key.as_deref(), model_id, messages, params, true)?;

    let mut resp = tokio::time::timeout(Duration::from_secs(60), send_chat(&target).send())
        .await
        .map_err(|_| "Request timed out [ETIMEOUT]: provider did not answer within 60 seconds.".to_string())?
        .map_err(|e| {
            let (raw, layman, detail) = net_error(&e);
            err_text(&raw, &layman, &detail)
        })?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        let (raw, layman, detail) = http_error(status.as_u16(), &body, "POST", &target.url);
        return Err(err_text(&raw, &layman, &detail));
    }

    let kind = stream_kind(&cfg.kind);
    let mut state = StreamState {
        kind,
        prompt_tokens: 0,
        completion_tokens: 0,
        finished: false,
        pending_tools: std::collections::BTreeMap::new(),
        ready_tools: Vec::new(),
        anthropic_cur_tool: None,
    };
    // Accumulate raw bytes so multi-byte UTF-8 characters split across TCP
    // packets are never corrupted before a newline boundary arrives.
    let mut raw_buf: Vec<u8> = Vec::new();

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Stream cancelled [CANCELLED]".to_string());
        }
        match tokio::time::timeout(Duration::from_secs(120), resp.chunk()).await {
            Ok(Ok(Some(bytes))) => {
                raw_buf.extend_from_slice(&bytes);
                while let Some(pos) = raw_buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = raw_buf.drain(..=pos).collect();
                    let line = String::from_utf8_lossy(&line_bytes)
                        .trim_end_matches(['\r', '\n'])
                        .to_string();
                    if cancel.load(Ordering::Relaxed) {
                        return Err("Stream cancelled [CANCELLED]".to_string());
                    }
                    let t = line.trim();
                    if t.is_empty() || t.starts_with(':') {
                        continue;
                    }
                    let payload: Option<&str> = match state.kind {
                        StreamKind::Ollama => Some(t),
                        _ => t.strip_prefix("data:").map(|s| s.trim()),
                    };
                    let data = match payload {
                        Some(d) => d,
                        None => continue,
                    };
                    if data == "[DONE]" {
                        state.finished = true;
                        break;
                    }
                    match handle_payload(&mut state, data) {
                        Ok(d) => {
                            if d.text.is_some() || d.reasoning.is_some() {
                                emit_chunk(
                                    &app,
                                    &ChunkPayload {
                                        stream_id: stream_id.to_string(),
                                        delta: d.text,
                                        reasoning_delta: d.reasoning,
                                        tool_calls: None,
                                        done: None,
                                        error: None,
                                        latency_ms: None,
                                        prompt_tokens: None,
                                        completion_tokens: None,
                                    },
                                );
                            }
                        }
                        Err(e) => return Err(e),
                    }
                    if state.finished {
                        break;
                    }
                }
                if state.finished {
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                let (raw, layman, detail) = net_error(&e);
                return Err(err_text(&raw, &layman, &detail));
            }
            Err(_) => {
                return Err(
                    "provider stream stalled: no data for 120 s [STALLED]".to_string()
                );
            }
        }
    }

    let tool_calls = state.take_tool_calls();
    record_tokens(state.prompt_tokens, state.completion_tokens);
    crate::cost::record(
        &app,
        &cfg.id,
        model_id,
        state.prompt_tokens,
        state.completion_tokens,
    );
    emit_chunk(
        &app,
        &ChunkPayload {
            stream_id: stream_id.to_string(),
            delta: None,
            reasoning_delta: None,
            tool_calls: if tool_calls.is_empty() { None } else { Some(tool_calls) },
            done: Some(true),
            error: None,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            prompt_tokens: Some(state.prompt_tokens),
            completion_tokens: Some(state.completion_tokens),
        },
    );
    Ok(())
}

// The TS contract in src/lib/chat.ts sends snake_case keys
// (`stream_id`, `provider_id`, `model_id`); Tauri 2 would otherwise look up
// camelCase keys. `params` is a ChatParams struct — serde renames ITS fields.
#[tauri::command(rename_all = "snake_case")]
pub fn provider_chat_stream(
    app: tauri::AppHandle,
    stream_id: String,
    provider_id: String,
    model_id: String,
    messages: Vec<ChatMsg>,
    params: ChatParams,
) -> Result<(), String> {
    let cfg = load_provider(&app, &provider_id)?;
    let flag = Arc::new(AtomicBool::new(false));
    cancel_map()
        .lock()
        .map_err(|e| e.to_string())?
        .insert(stream_id.clone(), Arc::clone(&flag));
    // The command returns immediately; the stream runs on the async runtime and
    // reports through the `provider://chat-chunk` event.
    tauri::async_runtime::spawn(async move {
        // Rate limit + daily quota guard before any network call.
        // Applies to free models only; paid models bypass.
        if let Err(e) = crate::ratelimit::acquire(&app, &provider_id, &model_id).await {
            emit_chunk(
                &app,
                &ChunkPayload {
                    stream_id: stream_id.clone(),
                    delta: None,
                    reasoning_delta: None,
                    tool_calls: None,
                    done: None,
                    error: Some(e),
                    latency_ms: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                },
            );
            if let Ok(mut map) = cancel_map().lock() {
                map.remove(&stream_id);
            }
            return;
        }
        let res = run_stream(app.clone(), &stream_id, &cfg, &model_id, &messages, &params, &flag).await;
        if let Ok(mut map) = cancel_map().lock() {
            map.remove(&stream_id);
        }
        if let Err(e) = res {
            emit_chunk(
                &app,
                &ChunkPayload {
                    stream_id: stream_id.clone(),
                    delta: None,
                    reasoning_delta: None,
                    tool_calls: None,
                    done: None,
                    error: Some(e),
                    latency_ms: None,
                    prompt_tokens: None,
                    completion_tokens: None,
                },
            );
        }
    });
    Ok(())
}

// The TS contract in src/lib/chat.ts sends snake_case keys
// (`stream_id`); Tauri 2 would otherwise look up `streamId`.
#[tauri::command(rename_all = "snake_case")]
pub fn provider_chat_cancel(stream_id: String) -> Result<(), String> {
    if let Ok(map) = cancel_map().lock() {
        if let Some(flag) = map.get(&stream_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Model router (spec section 14). Disable-able; always explains its choice.
// ---------------------------------------------------------------------------

fn get_setting<T: serde::de::DeserializeOwned>(app: &tauri::AppHandle, key: &str) -> Option<T> {
    use tauri_plugin_store::StoreExt;
    let store = app.store("settings.json").ok()?;
    let v = store.get(key)?;
    serde_json::from_value(v).ok()
}

struct Candidate {
    model_id: String,
    name: String,
    provider_id: String,
    provider_name: String,
    pricing: String,
    context_length: Option<u64>,
    tools: bool,
    vision: bool,
    reasoning: bool,
}

fn pricing_rank(p: &str) -> u8 {
    match p {
        "free" => 0,
        "unknown" => 1,
        _ => 2,
    }
}

#[tauri::command]
pub fn provider_router_suggest(
    app: tauri::AppHandle,
    task: String,
) -> Result<RouterSuggestion, String> {
    let enabled: bool = get_setting(&app, "router.enabled").unwrap_or(true);
    if !enabled {
        let def: Option<serde_json::Value> = get_setting(&app, "router.default");
        if let Some(d) = def {
            let provider_id = d.get("provider_id").and_then(|v| v.as_str()).unwrap_or("");
            let model_id = d.get("model_id").and_then(|v| v.as_str()).unwrap_or("");
            if !provider_id.is_empty() && !model_id.is_empty() {
                return Ok(RouterSuggestion {
                    provider_id: provider_id.to_string(),
                    model_id: model_id.to_string(),
                    reason: "Automatic routing is off — using your configured default model.".to_string(),
                });
            }
        }
        return Err(
            "Automatic routing is disabled and no default model is configured.".to_string(),
        );
    }

    let hidden: Vec<String> = get_setting(&app, "models.hidden").unwrap_or_default();
    let conn = open_db(&app)?;
    let mut stmt = conn
        .prepare(
            "SELECT m.id, m.model_id, m.display_name, m.provider_id, p.name,
                    m.pricing_class, m.context_window, m.capabilities
             FROM models m JOIN providers p ON p.id = m.provider_id
             WHERE p.status = 'connected' ORDER BY p.name, m.display_name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, Option<i64>>(6)?,
                row.get::<_, String>(7)?,
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut cands: Vec<Candidate> = Vec::new();
    for r in rows {
        let (row_id, model_id, name, provider_id, provider_name, pricing, ctx, caps) =
            r.map_err(|e| e.to_string())?;
        if hidden.iter().any(|h| h == &row_id) {
            continue;
        }
        let caps_v: serde_json::Value =
            serde_json::from_str(&caps).unwrap_or(serde_json::json!({}));
        let flag = |k: &str| caps_v.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        cands.push(Candidate {
            model_id,
            name,
            provider_id,
            provider_name,
            pricing,
            context_length: ctx.map(|v| v as u64),
            tools: flag("tools"),
            vision: flag("vision"),
            reasoning: flag("reasoning"),
        });
    }
    if cands.is_empty() {
        return Err("No connected providers with cataloged models. Connect a provider first.".to_string());
    }

    // Task signals (plain keyword matching over the user's own description).
    let t = task.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    let wants_vision = has(&["image", "photo", "picture", "screenshot", "vision", "diagram", "ocr", "describe this"]);
    let wants_reason = has(&["reason", "math", "proof", "logic", "plan", "strategy", "step-by-step", "step by step", "complex", "think", "analyze"]);
    let wants_long = has(&["long", "large", "document", "codebase", "repo", "repository", "whole file", "book", "paper", "transcript"]);
    let wants_code = has(&["code", "debug", "refactor", "function", "python", "typescript", "javascript", "rust", "compile", "test"]);

    // Hard filters for signaled hard requirements; relax if nothing survives.
    let mut pool: Vec<&Candidate> = cands.iter().collect();
    let filtered: Vec<&Candidate> = pool
        .iter()
        .filter(|c| (!wants_vision || c.vision) && (!wants_reason || c.reasoning))
        .copied()
        .collect();
    if !filtered.is_empty() {
        pool = filtered;
    }

    pool.sort_by(|a, b| {
        let score = |c: &Candidate| -> (u8, i64, i64) {
            let mut match_pts: i64 = 0;
            if wants_vision && c.vision {
                match_pts += 40;
            }
            if wants_reason && c.reasoning {
                match_pts += 30;
            }
            if wants_long {
                if let Some(ctx) = c.context_length {
                    match_pts += (ctx.min(1_000_000) / 10_000) as i64;
                }
            }
            if wants_code && c.tools {
                match_pts += 10;
            }
            (
                pricing_rank(&c.pricing),
                -match_pts,
                -(c.context_length.unwrap_or(0) as i64),
            )
        };
        score(a).cmp(&score(b))
    });

    let best = pool[0];
    let mut why: Vec<String> = Vec::new();
    match best.pricing.as_str() {
        "free" => why.push("it is VERIFIED FREE".to_string()),
        "paid" => why.push("it is a verified paid model".to_string()),
        _ => why.push("its pricing is unverified".to_string()),
    }
    if wants_vision && best.vision {
        why.push("it supports vision".to_string());
    }
    if wants_reason && best.reasoning {
        why.push("it supports reasoning".to_string());
    }
    if wants_long {
        if let Some(ctx) = best.context_length {
            why.push(format!("it offers a {}k context window", ctx / 1000));
        }
    }
    if wants_code && best.tools {
        why.push("it supports tool calling".to_string());
    }
    why.push(format!("it is on a connected provider ({})", best.provider_name));

    Ok(RouterSuggestion {
        provider_id: best.provider_id.clone(),
        model_id: best.model_id.clone(),
        reason: format!("Selected '{}' because {}.", best.name, why.join(", ")),
    })
}

// ---------------------------------------------------------------------------
// Tests: IPC wire contract for the provider commands.
//
// These exercise the REAL Tauri IPC path (tauri::test mock runtime + the
// macro-generated argument lookup), not just plain serde — so a contract
// regression fails `cargo test` exactly the way it fails in the running app.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Exactly what src/lib/providers.ts `upsertProvider()` sends: the payload
    /// object nested under the `payload` key (the Rust struct arg name), with
    /// fields in camelCase per `#[serde(rename_all = "camelCase")]`.
    /// 127.0.0.1:1 is used so the handshake test gets an instant, offline
    /// connection-refused without any real network dependency.
    const FRONTEND_UPSERT_JSON: &str = r#"{
        "payload": {
            "id": "ipc-selftest-provider",
            "name": "IPC Self Test",
            "kind": "openai-compatible",
            "baseUrl": "http://127.0.0.1:1",
            "modelsPath": "/models"
        }
    }"#;

    #[test]
    fn payload_struct_accepts_frontend_camelcase() {
        let p: ProviderUpsertPayload = serde_json::from_str(
            r#"{"id":"p1","name":"N","kind":"custom",
                "baseUrl":"https://x.test/v1","modelsPath":"/models","apiKey":"k"}"#,
        )
        .expect("frontend camelCase payload must deserialize");
        assert_eq!(p.id.as_deref(), Some("p1"));
        assert_eq!(p.name, "N");
        assert_eq!(p.kind, "custom");
        assert_eq!(p.base_url.as_deref(), Some("https://x.test/v1"));
        assert_eq!(p.models_path.as_deref(), Some("/models"));
        assert_eq!(p.api_key.as_deref(), Some("k"));
    }

    #[test]
    fn payload_optional_fields_may_be_omitted() {
        // JSON.stringify drops `undefined` values, so "omitted" is the normal
        // JS encoding for the optional fields — serde defaults fill them in.
        let p: ProviderUpsertPayload =
            serde_json::from_str(r#"{"name":"N","kind":"ollama"}"#).unwrap();
        assert!(p.id.is_none());
        assert!(p.base_url.is_none());
        assert!(p.models_path.is_none());
        assert!(p.api_key.is_none());
    }

    #[test]
    fn payload_rejects_stale_snake_case_fields() {
        // Regression guard for commit 9268613, which sent flat snake_case
        // keys (base_url/models_path/api_key): Tauri looks up camelCase, so
        // those keys never matched and every provider save failed.
        // deny_unknown_fields makes the drift an explicit error.
        let err = serde_json::from_str::<ProviderUpsertPayload>(
            r#"{"name":"N","kind":"custom","base_url":"https://x.test","models_path":"/models","api_key":"k"}"#,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("unknown field `base_url`"),
            "stale snake_case keys must be rejected explicitly, got: {msg}"
        );
    }

    // ---- Wire-level tests through the real macro-generated handler ----
    //
    // The real commands hardcode `tauri::AppHandle` (= AppHandle<Wry>), which
    // the MockRuntime harness cannot inject, so the wire contract is verified
    // with SIGNATURE-IDENTICAL mirror commands: same argument names, same
    // `rename_all`, same payload struct. The `#[tauri::command]` macro
    // generates the argument key lookup purely from the signature, so the
    // mirrors exercise exactly the code path the real commands use.

    /// Mirrors `provider_upsert(app, payload: ProviderUpsertPayload)` minus
    /// the AppHandle (injected types never come from the JS payload).
    #[tauri::command]
    fn wire_mirror_upsert(payload: ProviderUpsertPayload) -> Result<String, String> {
        // Echo the deserialized fields so the test can prove they landed.
        Ok(format!(
            "{}|{}|{}|{}",
            payload.name,
            payload.kind,
            payload.base_url.as_deref().unwrap_or("<default>"),
            payload.models_path.as_deref().unwrap_or("<default>"),
        ))
    }

    /// Mirrors `provider_handshake(..., provider_id)` WITH the snake_case fix.
    #[tauri::command(rename_all = "snake_case")]
    fn wire_mirror_handshake_fixed(provider_id: String) -> Result<String, String> {
        Ok(provider_id)
    }

    /// Mirrors `provider_handshake(..., provider_id)` WITHOUT the fix — this
    /// is literally what the app did before: Tauri then looks up `providerId`,
    /// not `provider_id`.
    #[tauri::command]
    fn wire_mirror_handshake_broken(provider_id: String) -> Result<String, String> {
        Ok(provider_id)
    }

    fn mock_webview() -> tauri::WebviewWindow<tauri::test::MockRuntime> {
        let app = tauri::test::mock_builder()
            .invoke_handler(tauri::generate_handler![
                wire_mirror_upsert,
                wire_mirror_handshake_fixed,
                wire_mirror_handshake_broken,
            ])
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        tauri::WebviewWindowBuilder::new(app.handle(), "main", Default::default())
            .build()
            .unwrap()
    }

    fn invoke(
        webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
        cmd: &str,
        body: serde_json::Value,
    ) -> Result<String, String> {
        tauri::test::get_ipc_response(
            webview,
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "tauri://localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .map(|res| match res {
            tauri::ipc::InvokeResponseBody::Json(s) => {
                // Responses are JSON documents; our mirrors return plain strings.
                serde_json::from_str::<String>(&s).unwrap_or(s)
            }
            other => panic!("{cmd}: unexpected response body: {other:?}"),
        })
        .map_err(|e| e.to_string())
    }

    #[test]
    fn upsert_frontend_payload_deserializes_over_the_wire() {
        let webview = mock_webview();
        let body: serde_json::Value = serde_json::from_str(FRONTEND_UPSERT_JSON).unwrap();
        let echoed = invoke(&webview, "wire_mirror_upsert", body)
            .expect("frontend payload must pass deserialization");
        assert_eq!(echoed, "IPC Self Test|openai-compatible|http://127.0.0.1:1|/models");
    }

    #[test]
    fn upsert_legacy_flat_snake_case_shape_is_rejected() {
        // The pre-fix TS sent flat snake_case keys. Tauri looks up the
        // camelCase form of each Rust arg name, so the command failed with
        // "missing required key" BEFORE any handler code ran — this is the
        // runtime failure users hit when saving a provider.
        let webview = mock_webview();
        let err = invoke(
            &webview,
            "wire_mirror_upsert",
            serde_json::json!({
                "id": "x", "name": "x", "kind": "custom",
                "base_url": "https://x.test", "models_path": "/models", "api_key": "k"
            }),
        )
        .expect_err("legacy flat snake_case shape must be rejected");
        assert!(
            err.contains("missing required key"),
            "expected an arg-key lookup failure, got: {err}"
        );
    }

    #[test]
    fn upsert_snake_case_fields_inside_payload_are_rejected() {
        let webview = mock_webview();
        let err = invoke(
            &webview,
            "wire_mirror_upsert",
            serde_json::json!({"payload": {
                "name": "x", "kind": "custom",
                "base_url": "https://x.test", "models_path": "/models", "api_key": "k"
            }}),
        )
        .expect_err("snake_case struct fields must be rejected");
        // serde reports one unknown field at a time (any of base_url/
        // models_path/api_key); any of them proves the contract is enforced.
        assert!(
            err.contains("unknown field"),
            "deny_unknown_fields must reject stale snake_case keys, got: {err}"
        );
        assert!(
            err.contains("baseUrl") && err.contains("apiKey"),
            "error must list the expected camelCase fields, got: {err}"
        );
    }

    #[test]
    fn handshake_snake_case_key_works_with_rename_all() {
        // The "Connect" path: providers.ts sends { provider_id }. With
        // rename_all = "snake_case" the mirror receives it.
        let webview = mock_webview();
        let echoed = invoke(
            &webview,
            "wire_mirror_handshake_fixed",
            serde_json::json!({"provider_id": "abc-123"}),
        )
        .expect("snake_case provider_id must reach the handler");
        assert_eq!(echoed, "abc-123");
    }

    #[test]
    fn handshake_snake_case_key_fails_without_rename_all() {
        // Reproduces the original app bug end-to-end: WITHOUT rename_all the
        // same { provider_id } payload is rejected because Tauri looks up
        // `providerId` — the "Connect" button failed before any Rust code ran.
        let webview = mock_webview();
        let err = invoke(
            &webview,
            "wire_mirror_handshake_broken",
            serde_json::json!({"provider_id": "abc-123"}),
        )
        .expect_err("without rename_all the snake_case key must not match");
        assert!(
            err.contains("providerId"),
            "Tauri should look up camelCase providerId, got: {err}"
        );
    }
}

#[cfg(test)]
mod endpoint_handshake_tests {
    use super::*;

    #[test]
    fn normalize_base_url_handles_trailing_slashes_and_scheme() {
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/", "openai").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1", "openai").unwrap(),
            "https://api.openai.com/v1"
        );
        // Missing scheme: https for remote hosts, http for loopback servers.
        assert_eq!(
            normalize_base_url("api.openai.com/v1", "openai-compatible").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("localhost:11434", "ollama").unwrap(),
            "http://localhost:11434"
        );
        assert_eq!(
            normalize_base_url("127.0.0.1:1234/v1", "openai-compatible").unwrap(),
            "http://127.0.0.1:1234/v1"
        );
    }

    #[test]
    fn normalize_base_url_strips_pasted_endpoint_suffixes() {
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/chat/completions", "openai").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.openai.com/v1/models", "openai").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://api.anthropic.com/v1/messages", "anthropic").unwrap(),
            "https://api.anthropic.com/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:11434/api/tags", "ollama").unwrap(),
            "http://localhost:11434"
        );
    }

    #[test]
    fn normalize_base_url_fills_missing_v1_for_well_known_hosts() {
        assert_eq!(
            normalize_base_url("https://api.openai.com", "openai").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("https://openrouter.ai", "openrouter").unwrap(),
            "https://openrouter.ai/api/v1"
        );
        assert_eq!(
            normalize_base_url("https://generativelanguage.googleapis.com", "google").unwrap(),
            "https://generativelanguage.googleapis.com/v1beta"
        );
    }

    #[test]
    fn normalize_base_url_preserves_query_and_drops_fragments_and_userinfo() {
        assert_eq!(
            normalize_base_url(
                "https://user:pass@x.test/openai/v1/?api-version=2024#frag",
                "openai-compatible"
            )
            .unwrap(),
            "https://x.test/openai/v1?api-version=2024"
        );
    }

    #[test]
    fn normalize_base_url_rejects_unsupported_schemes() {
        let err = normalize_base_url("ftp://example.com/v1", "custom").unwrap_err();
        assert!(err.contains("unsupported URL scheme"), "got: {err}");
        let err = normalize_base_url("   ", "custom").unwrap_err();
        assert!(err.contains("required"), "got: {err}");
    }

    #[test]
    fn join_url_handles_slashes_and_dedupes_shared_version_segment() {
        assert_eq!(
            join_url("https://api.openai.com/v1/", "/models"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            join_url("https://api.openai.com/v1", "/v1/models"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            join_url("https://api.anthropic.com/v1", "/v1/models"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            join_url("https://x.test/openai/v1", "/v1/models"),
            "https://x.test/openai/v1/models"
        );
        assert_eq!(
            join_url("https://x.test/v1", "//models"),
            "https://x.test/v1/models"
        );
        assert_eq!(
            join_url("http://localhost:11434", "/api/chat"),
            "http://localhost:11434/api/chat"
        );
    }

    #[test]
    fn join_url_merges_query_parameters_from_base_and_path() {
        let joined = join_url(
            "https://x.test/openai/v1?api-version=2024-06-01",
            "/models?limit=100",
        );
        assert!(joined.contains("/openai/v1/models?"), "got: {joined}");
        assert!(joined.contains("api-version=2024-06-01"), "got: {joined}");
        assert!(joined.contains("limit=100"), "got: {joined}");
    }

    #[test]
    fn normalize_models_path_rules() {
        assert_eq!(normalize_models_path("openai", "models"), "/models");
        assert_eq!(normalize_models_path("openai", "//models"), "/models");
        assert_eq!(normalize_models_path("openai", ""), "/models");
        assert_eq!(normalize_models_path("ollama", ""), "/api/tags");
        assert_eq!(normalize_models_path("anthropic", "/models"), "/v1/models");
        assert_eq!(
            normalize_models_path("anthropic", "/v1/models"),
            "/v1/models"
        );
    }

    #[test]
    fn handshake_auth_headers_match_provider_families() {
        let anth = handshake_auth_headers("anthropic", Some("k1"), "https://api.anthropic.com").unwrap();
        assert!(anth.iter().any(|(n, v)| *n == "x-api-key" && v == "k1"));
        assert!(anth.iter().any(|(n, _)| *n == "anthropic-version"));

        let google = handshake_auth_headers("google", Some("k2"), "https://generativelanguage.googleapis.com/v1beta").unwrap();
        assert!(google.iter().any(|(n, v)| *n == "x-goog-api-key" && v == "k2"));
        assert!(!google.iter().any(|(n, _)| n.eq_ignore_ascii_case("authorization")));

        let azure = handshake_auth_headers("azure-openai", Some("k3"), "https://r.openai.azure.com/openai/v1").unwrap();
        assert!(azure.iter().any(|(n, v)| *n == "api-key" && v == "k3"));

        let openai = handshake_auth_headers("openai", Some("sk-test"), "https://api.openai.com/v1").unwrap();
        assert!(openai
            .iter()
            .any(|(n, v)| *n == "Authorization" && v == "Bearer sk-test"));

        // Loopback OpenAI-compatible servers work without a key.
        assert!(handshake_auth_headers("openai-compatible", None, "http://localhost:1234/v1")
            .unwrap()
            .is_empty());
        // Remote servers without a key fail with NO_KEY.
        let err = handshake_auth_headers("openai", None, "https://api.openai.com/v1").unwrap_err();
        assert_eq!(err.0, "NO_KEY");
        // Ollama never needs a key.
        assert!(handshake_auth_headers("ollama", None, "http://localhost:11434")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn handshake_parses_each_provider_family() {
        let url = "https://api.openai.com/v1/models";
        let (models, _) = parse_handshake_body(
            "openai",
            "GET",
            url,
            200,
            r#"{"object":"list","data":[{"id":"gpt-4o","name":"GPT-4o","context_length":128000}]}"#,
        )
        .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-4o");
        assert_eq!(models[0].context_length, Some(128000));

        let (models, _) = parse_handshake_body(
            "anthropic",
            "GET",
            "https://api.anthropic.com/v1/models",
            200,
            r#"{"data":[{"id":"claude-sonnet-4","display_name":"Claude Sonnet 4"}]}"#,
        )
        .unwrap();
        assert_eq!(models[0].id, "claude-sonnet-4");

        let (models, _) = parse_handshake_body(
            "google",
            "GET",
            "https://generativelanguage.googleapis.com/v1beta/models?pageSize=100",
            200,
            r#"{"models":[{"name":"models/gemini-2.5-pro","displayName":"Gemini 2.5 Pro","supportedGenerationMethods":["generateContent"]}]}"#,
        )
        .unwrap();
        assert_eq!(models[0].id, "gemini-2.5-pro");

        let (models, _) = parse_handshake_body(
            "ollama",
            "GET",
            "http://localhost:11434/api/tags",
            200,
            r#"{"models":[{"name":"llama3:8b","model":"llama3:8b"}]}"#,
        )
        .unwrap();
        assert_eq!(models[0].id, "llama3:8b");
    }

    #[test]
    fn handshake_rejects_unexpected_json_shape_instead_of_reporting_zero_models() {
        let url = "https://api.openai.com/v1/models";
        let (raw, _layman, detail) =
            parse_handshake_body("openai", "GET", url, 200, r#"{"object":"list"}"#).unwrap_err();
        assert_eq!(raw, "BAD_RESPONSE");
        assert!(detail.contains("https://api.openai.com/v1/models"), "got: {detail}");
        assert!(detail.contains("data"), "got: {detail}");
        assert!(detail.contains("object"), "got: {detail}");
    }

    #[test]
    fn handshake_rejects_non_json_body_with_excerpt() {
        let url = "https://api.openai.com/v1/models";
        let html = "<!doctype html><html><body>Cloudflare challenge</body></html>";
        let (raw, _layman, detail) =
            parse_handshake_body("openai", "GET", url, 200, html).unwrap_err();
        assert_eq!(raw, "BAD_JSON");
        assert!(detail.contains("https://api.openai.com/v1/models"), "got: {detail}");
        assert!(detail.contains("not valid JSON"), "got: {detail}");
        assert!(detail.contains("Cloudflare challenge"), "got: {detail}");
    }

    #[test]
    fn handshake_rejects_provider_error_object_and_empty_body() {
        let url = "https://api.openai.com/v1/models";
        let (raw, _layman, detail) = parse_handshake_body(
            "openai",
            "GET",
            url,
            200,
            r#"{"error":{"message":"model endpoint disabled"}}"#,
        )
        .unwrap_err();
        assert_eq!(raw, "PROVIDER_ERROR");
        assert!(detail.contains("model endpoint disabled"), "got: {detail}");

        let (raw, _layman, detail) =
            parse_handshake_body("openai", "GET", url, 200, "   ").unwrap_err();
        assert_eq!(raw, "BAD_RESPONSE");
        assert!(detail.contains("empty body"), "got: {detail}");
    }

    #[test]
    fn http_error_includes_status_body_excerpt_and_normalized_url() {
        let url = "https://x.test/v1/models?api_key=SUPERSECRET";
        let body = r#"{"error":{"message":"Incorrect API key provided"}}"#;
        let (raw, layman, detail) = http_error(401, body, "GET", url);
        assert_eq!(raw, "401");
        assert_eq!(layman, "API Key Incorrect");
        assert!(detail.contains("HTTP 401"), "got: {detail}");
        assert!(detail.contains("https://x.test/v1/models"), "got: {detail}");
        assert!(detail.contains("Incorrect API key provided"), "got: {detail}");
        assert!(!detail.contains("SUPERSECRET"), "secret leaked: {detail}");

        let (raw, layman, detail) =
            http_error(502, "<html>upstream down</html>", "GET", "https://x.test/v1/models");
        assert_eq!(raw, "502");
        assert_eq!(layman, "Server Down");
        assert!(detail.contains("upstream down"), "got: {detail}");
        assert!(detail.contains("https://x.test/v1/models"), "got: {detail}");
    }

    #[test]
    fn display_url_redacts_credentials_and_sensitive_query_values() {
        let shown = display_url("https://user:pass@x.test/v1?api_key=SECRET&token=abc&ok=1#frag");
        assert!(!shown.contains("user"), "got: {shown}");
        assert!(!shown.contains("pass"), "got: {shown}");
        assert!(!shown.contains("SECRET"), "got: {shown}");
        assert!(!shown.contains("abc"), "got: {shown}");
        assert!(!shown.contains("frag"), "got: {shown}");
        assert!(shown.contains("x.test/v1"), "got: {shown}");
        assert!(shown.contains("ok=1"), "got: {shown}");
    }
}

#[cfg(test)]
mod comms_contract_tests {
    use super::*;

    #[test]
    fn every_assembly_path_carries_the_contract_exactly_once() {
        let msgs = vec![ChatMsg::new("user", "hi")];

        // 1. Flattened path (in-process GGUF engine + any (role, content) consumer).
        let with_sys = ChatParams {
            system_prompt: Some("You are X.".to_string()),
            ..Default::default()
        };
        let flat = chat_messages_with_system(&msgs, &with_sys);
        assert_eq!(flat[0].0, "system");
        assert!(flat[0].1.contains("You are X."));
        assert!(flat[0].1.contains("COMMUNICATION CONTRACT"));

        // No system prompt at all still gets the contract, as the first turn.
        let flat_bare = chat_messages_with_system(&msgs, &ChatParams::default());
        assert_eq!(flat_bare[0].0, "system");
        assert!(flat_bare[0].1.contains("COMMUNICATION CONTRACT"));

        // 2. OpenAI-shaped path (openai / openai-compatible / openrouter / ollama).
        let openai = openai_messages(&msgs, &with_sys);
        assert_eq!(openai[0]["role"], "system");
        let sys = openai[0]["content"].as_str().unwrap_or("");
        assert!(sys.contains("You are X."));
        assert!(sys.contains("COMMUNICATION CONTRACT"));

        // 3. Idempotent — a prompt that already carries the contract is untouched.
        let pre = ChatParams {
            system_prompt: Some(format!("You are X.\n\n{}", COMMS_CONTRACT)),
            ..Default::default()
        };
        let flat_pre = chat_messages_with_system(&msgs, &pre);
        assert_eq!(flat_pre[0].1.matches("COMMUNICATION CONTRACT").count(), 1);
        let openai_pre = openai_messages(&msgs, &pre);
        let sys_pre = openai_pre[0]["content"].as_str().unwrap_or("");
        assert_eq!(sys_pre.matches("COMMUNICATION CONTRACT").count(), 1);
    }
}
