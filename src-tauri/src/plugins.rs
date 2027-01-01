// SPDX-License-Identifier: Apache-2.0
// Plugins, Skills & Marketplaces (DSH-style declarative plugin system).
//
// Storage layout (all inside the app data directory, user-restricted):
//   plugins/marketplaces.json   marketplace source list (plain JSON, 0600)
//   plugins/registry.json       installed plugin/skill records + enabled flags
//   plugins/skills/<id>/SKILL.md                  standalone installed skills
//   plugins/installed/<id>/plugin.json + files    plugin bundles
//   config/mcp_servers.json     unified MCP server config (no secrets, 0600)
//
// Secrets never live in these JSON files: OAuth tokens / bearer tokens / env
// & header secrets stay in the OS keyring (see secrets.rs / mcp.rs).

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Private filesystem helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn chmod(path: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("could not set permissions on {}: {}", path.display(), e))
}

#[cfg(not(unix))]
fn chmod(_path: &Path, _mode: u32) -> Result<(), String> {
    Ok(())
}

/// Create a directory (and parents) restricted to the current user (0700).
pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    if path.exists() {
        if !path.is_dir() {
            return Err(format!("{} exists and is not a directory", path.display()));
        }
    } else {
        fs::create_dir_all(path)
            .map_err(|e| format!("could not create {}: {}", path.display(), e))?;
    }
    chmod(path, 0o700)
}

/// Atomically write a file restricted to the current user (0600).
pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("file")
    ));
    {
        let mut opts = fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("could not write {}: {}", tmp.display(), e))?;
        f.write_all(bytes)
            .map_err(|e| format!("could not write {}: {}", tmp.display(), e))?;
        f.sync_all().ok();
    }
    chmod(&tmp, 0o600)?;
    fs::rename(&tmp, path)
        .map_err(|e| format!("could not finalize {}: {}", path.display(), e))?;
    chmod(path, 0o600)
}

fn read_json<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("invalid JSON in {}: {}", path.display(), e))
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("could not serialize JSON: {}", e))?;
    write_private_file(path, &bytes)
}

pub(crate) fn app_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn db_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(app_data_dir(app)?.join("guild-foundry-ai.db"))
}

fn plugins_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let root = app_data_dir(app)?.join("plugins");
    ensure_private_dir(&root)?;
    Ok(root)
}

fn skills_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let root = plugins_root(app)?.join("skills");
    ensure_private_dir(&root)?;
    Ok(root)
}

fn installed_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let root = plugins_root(app)?.join("installed");
    ensure_private_dir(&root)?;
    Ok(root)
}

fn marketplaces_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(plugins_root(app)?.join("marketplaces.json"))
}

fn registry_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    Ok(plugins_root(app)?.join("registry.json"))
}

/// Unified MCP config file (plain JSON, no secrets).
pub(crate) fn mcp_config_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let dir = app_data_dir(app)?.join("config");
    ensure_private_dir(&dir)?;
    Ok(dir.join("mcp_servers.json"))
}

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MarketplaceSource {
    pub id: String,
    pub name: String,
    pub url: String,
}

#[derive(Deserialize)]
pub struct MarketplaceSourceInput {
    pub name: String,
    pub url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct MarketplacesFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sources: Vec<MarketplaceSource>,
}

#[derive(Serialize, Clone, Debug)]
pub struct MarketplaceEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub kind: String,
    pub source: String,
    pub homepage: String,
    pub tags: Vec<String>,
    pub source_id: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PluginMcpServer {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_auth")]
    pub auth_type: String,
    #[serde(default)]
    pub oauth_scopes: String,
    #[serde(default)]
    pub oauth_client_id: String,
    #[serde(default)]
    pub oauth_authorization_url: String,
    #[serde(default)]
    pub oauth_token_url: String,
    #[serde(default)]
    pub oauth_redirect_uri: String,
}

fn default_transport() -> String {
    "streamable_http".to_string()
}
fn default_auth() -> String {
    "none".to_string()
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PluginSkillRef {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct PluginManifest {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub skills: Vec<PluginSkillRef>,
    #[serde(default, alias = "mcpServers")]
    pub mcp_servers: Vec<PluginMcpServer>,
}

/// Reject plugin manifests that ship secret-looking env/header values in plain
/// JSON. Secrets must be entered in the app so they land in the OS keyring.
fn validate_manifest_no_secrets(manifest: &PluginManifest) -> Result<(), String> {
    for (idx, server) in manifest.mcp_servers.iter().enumerate() {
        let label = if server.name.trim().is_empty() {
            format!("server #{}", idx + 1)
        } else {
            server.name.clone()
        };
        for (kind, map) in [("env", &server.env), ("headers", &server.headers)] {
            for (k, v) in map {
                if crate::mcp::is_secret_name(k) && !v.trim().is_empty() {
                    return Err(format!(
                        "plugin manifest embeds a secret value for {} key '{}' on MCP server '{}'; remove it from the manifest and enter it in the app (stored in the OS keyring, never in plain JSON)",
                        kind, k, label
                    ));
                }
            }
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct InstalledPlugin {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub author: String,
    pub kind: String, // plugin | skill
    pub source: String,
    pub homepage: String,
    pub enabled: bool,
    pub installed_at: String,
    pub updated_at: String,
    pub skills: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Vec<PluginMcpServer>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
struct RegistryFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    plugins: Vec<InstalledPlugin>,
}

#[derive(Serialize, Clone, Debug)]
pub struct SkillDoc {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub body: String,
}

// ---------------------------------------------------------------------------
// Registry helpers
// ---------------------------------------------------------------------------

fn load_registry(app: &tauri::AppHandle) -> Result<RegistryFile, String> {
    let path = registry_path(app)?;
    Ok(read_json::<RegistryFile>(&path)?.unwrap_or(RegistryFile {
        version: 1,
        plugins: Vec::new(),
    }))
}

fn save_registry(app: &tauri::AppHandle, reg: &RegistryFile) -> Result<(), String> {
    let path = registry_path(app)?;
    let mut out = reg.clone();
    out.version = 1;
    write_json(&path, &out)
}

fn load_marketplaces(app: &tauri::AppHandle) -> Result<MarketplacesFile, String> {
    let path = marketplaces_path(app)?;
    Ok(read_json::<MarketplacesFile>(&path)?.unwrap_or(MarketplacesFile {
        version: 1,
        sources: Vec::new(),
    }))
}

fn save_marketplaces(app: &tauri::AppHandle, file: &MarketplacesFile) -> Result<(), String> {
    let path = marketplaces_path(app)?;
    let mut out = file.clone();
    out.version = 1;
    write_json(&path, &out)
}

// ---------------------------------------------------------------------------
// SKILL.md parsing + slug helpers
// ---------------------------------------------------------------------------

pub(crate) fn sanitize_id(raw: &str) -> Result<String, String> {
    if raw.contains("..") || raw.contains('\\') || raw.trim().starts_with('/') {
        return Err(format!(
            "invalid id '{}': path traversal components are not allowed",
            raw
        ));
    }
    let id: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let id = id.trim_matches(|c| c == '-' || c == '.').to_string();
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        return Err(format!(
            "invalid id '{}': use 1–64 letters, numbers, hyphens or underscores",
            raw
        ));
    }
    Ok(id)
}

fn strip_yaml_quotes(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"'))
            || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

/// Parse a standard `SKILL.md` (YAML-style frontmatter + markdown body).
pub fn parse_skill_md(content: &str, fallback_id: &str) -> Result<SkillDoc, String> {
    let content = content.trim_start_matches('\u{feff}');
    let lines: Vec<&str> = content.lines().collect();
    let mut name = String::new();
    let mut description = String::new();
    let mut slug_hint = String::new();
    let mut body_start = 0usize;
    if lines.first().map(|l| l.trim() == "---").unwrap_or(false) {
        if let Some(end_rel) = lines[1..].iter().position(|l| l.trim() == "---") {
            let end = end_rel + 1;
            for line in &lines[1..end] {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = strip_yaml_quotes(v);
                    match key.as_str() {
                        "name" => {
                            if name.is_empty() {
                                name = val;
                            }
                        }
                        "description" => description = val,
                        "slug" | "id" => slug_hint = val,
                        _ => {}
                    }
                }
            }
            body_start = end + 1;
        }
    }
    let body = lines
        .get(body_start..)
        .map(|l| l.join("\n"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let raw_name = if !name.trim().is_empty() {
        name.trim().to_string()
    } else {
        fallback_id.to_string()
    };
    let slug_source = if !slug_hint.trim().is_empty() {
        slug_hint.trim().to_string()
    } else if !name.trim().is_empty() {
        name.trim().to_string()
    } else {
        fallback_id.to_string()
    };
    let slug = sanitize_id(&slug_source)?;
    let body = if body.is_empty() {
        description.trim().to_string()
    } else {
        body
    };
    if body.is_empty() {
        return Err(format!(
            "skill '{}' has no markdown body or description to use as a prompt",
            raw_name
        ));
    }
    Ok(SkillDoc {
        slug,
        name: raw_name,
        description: description.trim().to_string(),
        body,
    })
}

// ---------------------------------------------------------------------------
// Network / local source helpers
// ---------------------------------------------------------------------------

fn http_client(timeout_secs: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .connect_timeout(std::time::Duration::from_secs(15))
        .user_agent("guild-foundry-ai/0.2 (+https://guildfoundry.ai)")
        .build()
        .map_err(|e| e.to_string())
}

fn is_http(source: &str) -> bool {
    let s = source.trim().to_ascii_lowercase();
    s.starts_with("http://") || s.starts_with("https://")
}

fn local_path(source: &str) -> PathBuf {
    let s = source.trim();
    let stripped = s.strip_prefix("file://").unwrap_or(s);
    if let Some(rest) = stripped.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(stripped)
}

async fn fetch_text(source: &str) -> Result<String, String> {
    if is_http(source) {
        let client = http_client(30)?;
        let resp = client
            .get(source)
            .send()
            .await
            .map_err(|e| format!("could not fetch {}: {}", source, e))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!(
                "GET {} returned HTTP {}: {}",
                source,
                status.as_u16(),
                text.chars().take(200).collect::<String>()
            ));
        }
        Ok(text)
    } else {
        let path = local_path(source);
        fs::read_to_string(&path)
            .map_err(|e| format!("could not read {}: {}", path.display(), e))
    }
}

async fn fetch_bytes(source: &str) -> Result<Vec<u8>, String> {
    if is_http(source) {
        let client = http_client(60)?;
        let resp = client
            .get(source)
            .send()
            .await
            .map_err(|e| format!("could not fetch {}: {}", source, e))?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(format!(
                "GET {} returned HTTP {}: {}",
                source,
                status.as_u16(),
                body.chars().take(200).collect::<String>()
            ));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("could not read {}: {}", source, e))?;
        if bytes.len() > 50 * 1024 * 1024 {
            return Err(format!(
                "{} is larger than the 50 MB plugin limit",
                source
            ));
        }
        Ok(bytes.to_vec())
    } else {
        let path = local_path(source);
        let meta = fs::metadata(&path)
            .map_err(|e| format!("could not read {}: {}", path.display(), e))?;
        if meta.len() > 50 * 1024 * 1024 {
            return Err(format!(
                "{} is larger than the 50 MB plugin limit",
                path.display()
            ));
        }
        fs::read(&path).map_err(|e| format!("could not read {}: {}", path.display(), e))
    }
}

fn resolve_relative_source(base: &str, source: &str) -> String {
    let s = source.trim();
    if s.is_empty() || is_http(s) || s.starts_with("file://") || Path::new(s).is_absolute() {
        return s.to_string();
    }
    if is_http(base) {
        if let Ok(base_url) = reqwest::Url::parse(base) {
            if let Ok(joined) = base_url.join(s) {
                return joined.to_string();
            }
        }
    }
    let base_path = local_path(base);
    let dir = if base_path.is_dir() {
        base_path
    } else {
        base_path.parent().map(|p| p.to_path_buf()).unwrap_or_default()
    };
    dir.join(s).to_string_lossy().to_string()
}

// ---------------------------------------------------------------------------
// Marketplace browsing
// ---------------------------------------------------------------------------

fn infer_kind(kind_hint: Option<&str>, source: &str, is_plugin_manifest: bool) -> String {
    if let Some(k) = kind_hint.map(|s| s.trim().to_ascii_lowercase()) {
        if !k.is_empty() {
            return k;
        }
    }
    let lower = source.to_ascii_lowercase();
    if lower.ends_with(".md") {
        "skill".to_string()
    } else if is_plugin_manifest
        || lower.ends_with(".zip")
        || lower.ends_with(".json")
        || lower.ends_with('/')
    {
        "plugin".to_string()
    } else {
        "skill".to_string()
    }
}

fn str_field(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
    }
    String::new()
}

fn string_vec(v: &serde_json::Value, keys: &[&str]) -> Vec<String> {
    for k in keys {
        if let Some(arr) = v.get(*k).and_then(|x| x.as_array()) {
            return arr
                .iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect();
        }
    }
    Vec::new()
}

fn entries_from_marketplace_json(
    body: &serde_json::Value,
    base: &str,
    source_id: &str,
) -> Vec<MarketplaceEntry> {
    let mut raw_entries: Vec<serde_json::Value> = Vec::new();
    if let Some(arr) = body.as_array() {
        raw_entries.extend(arr.iter().cloned());
    } else {
        for key in ["plugins", "skills", "items", "entries"] {
            if let Some(arr) = body.get(key).and_then(|v| v.as_array()) {
                for item in arr {
                    let mut item = item.clone();
                    if key == "skills" && item.get("kind").is_none() {
                        item["kind"] = serde_json::Value::String("skill".to_string());
                    }
                    raw_entries.push(item);
                }
            }
        }
    }
    let mut out = Vec::new();
    for item in raw_entries {
        let name = str_field(&item, &["name", "title", "id"]);
        let id_raw = str_field(&item, &["id", "slug", "name"]);
        let id = sanitize_id(if id_raw.is_empty() { &name } else { &id_raw })
            .unwrap_or_else(|_| "entry".to_string());
        if name.is_empty() && id == "entry" {
            continue;
        }
        let raw_source = str_field(
            &item,
            &["source", "download", "url", "manifest", "source_url", "sourceUrl"],
        );
        let is_manifest = item.get("skills").is_some() && raw_source.is_empty();
        let source = if raw_source.is_empty() {
            raw_source
        } else {
            resolve_relative_source(base, &raw_source)
        };
        let kind = infer_kind(
            item.get("kind").and_then(|v| v.as_str()),
            &source,
            is_manifest,
        );
        let version_raw = str_field(&item, &["version"]);
        let version = if version_raw.trim().is_empty() {
            "1.0.0".to_string()
        } else {
            version_raw
        };
        out.push(MarketplaceEntry {
            id,
            name: if name.is_empty() {
                str_field(&item, &["id"])
            } else {
                name
            },
            version,
            description: str_field(&item, &["description", "summary"]),
            author: str_field(&item, &["author", "publisher"]),
            kind,
            source,
            homepage: str_field(&item, &["homepage", "repository"]),
            tags: string_vec(&item, &["tags", "categories"]),
            source_id: source_id.to_string(),
        });
    }
    out
}

fn scan_local_marketplace_dir(dir: &Path, source_id: &str) -> Result<Vec<MarketplaceEntry>, String> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let walker = walkdir::WalkDir::new(dir).max_depth(3).into_iter();
    for entry in walker.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if fname == "plugin.json" || fname == "manifest.json" {
            let text = match fs::read_to_string(path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let manifest: PluginManifest = match serde_json::from_str(&text) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let dir_path = path.parent().unwrap_or(dir);
            let raw_id = manifest
                .id
                .clone()
                .or_else(|| manifest.name.clone())
                .unwrap_or_else(|| {
                    dir_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("plugin")
                        .to_string()
                });
            let id = sanitize_id(&raw_id)?;
            out.push(MarketplaceEntry {
                id,
                name: manifest
                    .name
                    .clone()
                    .unwrap_or_else(|| raw_id.clone()),
                version: manifest.version.unwrap_or_else(|| "1.0.0".to_string()),
                description: manifest.description.unwrap_or_default(),
                author: manifest.author.unwrap_or_default(),
                kind: "plugin".to_string(),
                source: dir_path.to_string_lossy().to_string(),
                homepage: manifest.homepage.unwrap_or_default(),
                tags: Vec::new(),
                source_id: source_id.to_string(),
            });
        } else if fname.eq_ignore_ascii_case("SKILL.md") {
            let text = match fs::read_to_string(path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let fallback = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("skill");
            let doc = match parse_skill_md(&text, fallback) {
                Ok(d) => d,
                Err(_) => continue,
            };
            out.push(MarketplaceEntry {
                id: doc.slug.clone(),
                name: doc.name.clone(),
                version: "1.0.0".to_string(),
                description: doc.description.clone(),
                author: String::new(),
                kind: "skill".to_string(),
                source: path.to_string_lossy().to_string(),
                homepage: String::new(),
                tags: Vec::new(),
                source_id: source_id.to_string(),
            });
        }
    }
    Ok(out)
}

async fn load_marketplace_entries(
    source: &MarketplaceSource,
) -> Result<Vec<MarketplaceEntry>, String> {
    if !is_http(&source.url) && !source.url.starts_with("file://") {
        let path = local_path(&source.url);
        if path.is_dir() {
            return scan_local_marketplace_dir(&path, &source.id);
        }
    }
    let text = fetch_text(&source.url).await?;
    let body: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
        format!(
            "marketplace {} did not return valid JSON ({}): {}",
            source.url,
            e,
            text.chars().take(160).collect::<String>()
        )
    })?;
    Ok(entries_from_marketplace_json(&body, &source.url, &source.id))
}

#[tauri::command]
pub fn plugin_marketplace_list(app: tauri::AppHandle) -> Result<Vec<MarketplaceSource>, String> {
    Ok(load_marketplaces(&app)?.sources)
}

#[tauri::command]
pub fn plugin_marketplace_add(
    app: tauri::AppHandle,
    input: MarketplaceSourceInput,
) -> Result<MarketplaceSource, String> {
    let name = input.name.trim().to_string();
    let url = input.url.trim().to_string();
    if name.is_empty() {
        return Err("marketplace name is required".to_string());
    }
    if url.is_empty() {
        return Err("marketplace URL (or local JSON/directory path) is required".to_string());
    }
    if is_http(&url) {
        reqwest::Url::parse(&url)
            .map_err(|e| format!("invalid marketplace URL '{}': {}", url, e))?;
    } else {
        let path = local_path(&url);
        if !path.exists() {
            return Err(format!("marketplace path does not exist: {}", path.display()));
        }
    }
    let mut file = load_marketplaces(&app)?;
    if file.sources.iter().any(|s| s.url == url) {
        return Err("a marketplace source with that URL already exists".to_string());
    }
    let source = MarketplaceSource {
        id: uuid::Uuid::new_v4().simple().to_string(),
        name,
        url,
    };
    file.sources.push(source.clone());
    save_marketplaces(&app, &file)?;
    Ok(source)
}

#[tauri::command(rename_all = "snake_case")]
pub fn plugin_marketplace_remove(app: tauri::AppHandle, source_id: String) -> Result<(), String> {
    let mut file = load_marketplaces(&app)?;
    let before = file.sources.len();
    file.sources.retain(|s| s.id != source_id);
    if file.sources.len() == before {
        return Err(format!("marketplace source not found: {}", source_id));
    }
    save_marketplaces(&app, &file)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn plugin_marketplace_browse(
    app: tauri::AppHandle,
    source_id: String,
    query: Option<String>,
) -> Result<Vec<MarketplaceEntry>, String> {
    let file = load_marketplaces(&app)?;
    let source = file
        .sources
        .into_iter()
        .find(|s| s.id == source_id)
        .ok_or_else(|| format!("marketplace source not found: {}", source_id))?;
    let mut entries = load_marketplace_entries(&source).await?;
    if let Some(q) = query.as_deref().map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()) {
        entries.retain(|e| {
            e.id.to_ascii_lowercase().contains(&q)
                || e.name.to_ascii_lowercase().contains(&q)
                || e.description.to_ascii_lowercase().contains(&q)
                || e.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
        });
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Install / update / enable / disable / uninstall
// ---------------------------------------------------------------------------

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

async fn install_skill_source(
    app: &tauri::AppHandle,
    source: &str,
    id_hint: Option<&str>,
    name_hint: Option<&str>,
    version_hint: Option<&str>,
) -> Result<InstalledPlugin, String> {
    let resolved_source = if !is_http(source) && !source.starts_with("file://") {
        let path = local_path(source);
        if path.is_dir() {
            path.join("SKILL.md").to_string_lossy().to_string()
        } else {
            source.to_string()
        }
    } else {
        source.to_string()
    };
    let text = if let Some(inline) = source.strip_prefix("inline:") {
        inline.to_string()
    } else {
        fetch_text(&resolved_source).await?
    };
    let fallback = id_hint
        .or(name_hint)
        .unwrap_or_else(|| {
            Path::new(source.split('?').next().unwrap_or(source))
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("skill")
        })
        .to_string();
    let doc = parse_skill_md(&text, &fallback)?;
    let id = sanitize_id(id_hint.unwrap_or(&doc.slug))?;
    let dir = skills_root(app)?.join(&id);
    ensure_private_dir(&dir)?;
    write_private_file(&dir.join("SKILL.md"), text.as_bytes())?;
    let ts = now();
    Ok(InstalledPlugin {
        id,
        name: name_hint.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or(doc.name.clone()),
        version: version_hint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "1.0.0".to_string()),
        // source stays the original user-supplied source so updates work.
        description: doc.description,
        author: String::new(),
        kind: "skill".to_string(),
        source: source.to_string(),
        homepage: String::new(),
        enabled: true,
        installed_at: ts.clone(),
        updated_at: ts,
        skills: vec![doc.slug],
        mcp_servers: Vec::new(),
    })
}

async fn install_manifest_plugin(
    app: &tauri::AppHandle,
    source: &str,
    manifest: PluginManifest,
    id_hint: Option<&str>,
    source_label: &str,
) -> Result<InstalledPlugin, String> {
    validate_manifest_no_secrets(&manifest)?;
    let raw_id = id_hint
        .or(manifest.id.as_deref())
        .or(manifest.name.as_deref())
        .unwrap_or("plugin");
    let id = sanitize_id(raw_id)?;
    let dir = installed_root(app)?.join(&id);
    ensure_private_dir(&dir)?;
    let name = manifest
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| id.clone());
    let version = manifest
        .version
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "1.0.0".to_string());
    let description = manifest.description.clone().unwrap_or_default();
    let author = manifest.author.clone().unwrap_or_default();
    let homepage = manifest.homepage.clone().unwrap_or_default();

    save_manifest(&dir, &manifest)?;

    let mut skill_slugs: Vec<String> = Vec::new();
    for (idx, skill_ref) in manifest.skills.iter().enumerate() {
        let content = if let Some(c) = skill_ref.content.as_deref().filter(|s| !s.trim().is_empty()) {
            c.to_string()
        } else if let Some(u) = skill_ref.url.as_deref().filter(|s| !s.trim().is_empty()) {
            let resolved = resolve_relative_source(source_label, u);
            fetch_text(&resolved).await?
        } else {
            return Err(format!(
                "skill entry #{} in plugin '{}' has neither content nor url",
                idx + 1,
                id
            ));
        };
        let fallback = skill_ref
            .id
            .clone()
            .or(skill_ref.name.clone())
            .unwrap_or_else(|| format!("skill-{}", idx + 1));
        let doc = parse_skill_md(&content, &fallback)?;
        let slug = sanitize_id(skill_ref.id.as_deref().unwrap_or(&doc.slug))?;
        let sdir = dir.join("skills").join(&slug);
        ensure_private_dir(&sdir)?;
        write_private_file(&sdir.join("SKILL.md"), content.as_bytes())?;
        if !skill_slugs.contains(&slug) {
            skill_slugs.push(slug);
        }
    }
    // Discover bundled SKILL.md files (e.g. from a zip/local bundle).
    for doc_slug in discover_skill_slugs(&dir)? {
        if !skill_slugs.contains(&doc_slug) {
            skill_slugs.push(doc_slug);
        }
    }
    let ts = now();
    Ok(InstalledPlugin {
        id,
        name,
        version,
        description,
        author,
        kind: "plugin".to_string(),
        source: source.to_string(),
        homepage,
        enabled: true,
        installed_at: ts.clone(),
        updated_at: ts,
        skills: skill_slugs,
        mcp_servers: manifest.mcp_servers,
    })
}

fn save_manifest(dir: &Path, manifest: &PluginManifest) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| format!("could not serialize plugin manifest: {}", e))?;
    write_private_file(&dir.join("plugin.json"), &bytes)
}

fn discover_skill_slugs(dir: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(dir).max_depth(4).into_iter().flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.eq_ignore_ascii_case("SKILL.md"))
                .unwrap_or(false)
        {
            if let Ok(text) = fs::read_to_string(path) {
                let fallback = path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("skill");
                if let Ok(doc) = parse_skill_md(&text, fallback) {
                    out.push(doc.slug);
                }
            }
        }
    }
    Ok(out)
}

fn copy_dir_safe(src: &Path, dst: &Path) -> Result<(), String> {
    ensure_private_dir(dst)?;
    for entry in fs::read_dir(src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_safe(&p, &target)?;
        } else if ft.is_file() {
            let bytes = fs::read(&p)
                .map_err(|e| format!("could not read {}: {}", p.display(), e))?;
            write_private_file(&target, &bytes)?;
        }
    }
    Ok(())
}

fn extract_zip_plugin(
    app: &tauri::AppHandle,
    bytes: Vec<u8>,
    id_hint: Option<&str>,
    source_label: &str,
) -> Result<InstalledPlugin, String> {
    use std::io::Cursor;
    let cursor = Cursor::new(bytes);
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| format!("invalid plugin zip: {}", e))?;
    let mut manifest: Option<PluginManifest> = None;
    let mut manifest_name: Option<String> = None;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = file.name().to_string();
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("plugin.json") || lower.ends_with("manifest.json") {
            let mut text = String::new();
            use std::io::Read;
            file.read_to_string(&mut text).map_err(|e| e.to_string())?;
            if let Ok(m) = serde_json::from_str::<PluginManifest>(&text) {
                manifest = Some(m);
                manifest_name = Some(name);
                break;
            }
        }
    }
    let manifest = manifest.ok_or_else(|| {
        "plugin zip does not contain a valid plugin.json or manifest.json at its root".to_string()
    })?;
    validate_manifest_no_secrets(&manifest)?;
    let manifest_name = manifest_name.unwrap_or_default();
    let raw_id = id_hint
        .or(manifest.id.as_deref())
        .or(manifest.name.as_deref())
        .unwrap_or("plugin");
    let id = sanitize_id(raw_id)?;
    let dir = installed_root(app)?.join(&id);
    if dir.exists() {
        let _ = fs::remove_dir_all(&dir);
    }
    ensure_private_dir(&dir)?;
    // Re-open archive to extract every entry safely (no traversal).
    let cursor = Cursor::new(archive.into_inner().into_inner());
    let mut archive = zip::ZipArchive::new(cursor)
        .map_err(|e| format!("invalid plugin zip: {}", e))?;
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).map_err(|e| e.to_string())?;
        let raw_name = file.name().to_string();
        if raw_name.contains("..") || raw_name.starts_with('/') || raw_name.starts_with('\\') {
            return Err(format!("refusing unsafe path in plugin zip: {}", raw_name));
        }
        let rel = Path::new(&raw_name);
        if raw_name.ends_with('/') {
            ensure_private_dir(&dir.join(rel))?;
            continue;
        }
        total += file.size();
        if total > 50 * 1024 * 1024 {
            return Err("plugin zip expands beyond the 50 MB limit".to_string());
        }
        let mut data = Vec::new();
        use std::io::Read;
        file.read_to_end(&mut data).map_err(|e| e.to_string())?;
        let target = dir.join(rel);
        // Ensure the entry stays inside the install directory.
        let canon_parent = target
            .parent()
            .map(|p| {
                ensure_private_dir(p)?;
                p.canonicalize().map_err(|e| e.to_string())
            })
            .transpose()?;
        if let Some(parent) = canon_parent {
            let root_canon = dir.canonicalize().map_err(|e| e.to_string())?;
            if !parent.starts_with(&root_canon) {
                return Err(format!("refusing path outside plugin dir: {}", raw_name));
            }
        }
        write_private_file(&target, &data)?;
    }
    // Normalize the manifest file name to plugin.json for update/readback.
    if !manifest_name.is_empty() && manifest_name != "plugin.json" {
        save_manifest(&dir, &manifest)?;
    }
    let manifest = if manifest_name == "plugin.json" || manifest_name.is_empty() {
        let text = fs::read_to_string(dir.join(&manifest_name))
            .or_else(|_| fs::read_to_string(dir.join("plugin.json")))
            .unwrap_or_default();
        serde_json::from_str::<PluginManifest>(&text).unwrap_or(manifest)
    } else {
        manifest
    };
    let mut record = InstalledPlugin {
        id: id.clone(),
        name: manifest
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id.clone()),
        version: manifest
            .version
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "1.0.0".to_string()),
        description: manifest.description.clone().unwrap_or_default(),
        author: manifest.author.clone().unwrap_or_default(),
        kind: "plugin".to_string(),
        source: source_label.to_string(),
        homepage: manifest.homepage.clone().unwrap_or_default(),
        enabled: true,
        installed_at: now(),
        updated_at: now(),
        skills: discover_skill_slugs(&dir)?,
        mcp_servers: manifest.mcp_servers,
    };
    record.updated_at = now();
    Ok(record)
}

async fn install_from_source(
    app: &tauri::AppHandle,
    source: &str,
    kind_hint: Option<&str>,
    id_hint: Option<&str>,
    name_hint: Option<&str>,
    version_hint: Option<&str>,
) -> Result<InstalledPlugin, String> {
    let source = source.trim();
    if source.is_empty() {
        return Err("install source (URL or local path) is required".to_string());
    }
    let lower = source.to_ascii_lowercase();
    let hinted_kind = kind_hint
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if hinted_kind == "skill" || lower.ends_with(".md") {
        return install_skill_source(app, source, id_hint, name_hint, version_hint).await;
    }
    if !is_http(source) && !source.starts_with("file://") {
        let path = local_path(source);
        if path.is_dir() {
            let manifest_path = ["plugin.json", "manifest.json"]
                .iter()
                .map(|n| path.join(n))
                .find(|p| p.is_file());
            if let Some(mp) = manifest_path {
                let text = fs::read_to_string(&mp)
                    .map_err(|e| format!("could not read {}: {}", mp.display(), e))?;
                let manifest: PluginManifest = serde_json::from_str(&text)
                    .map_err(|e| format!("invalid plugin manifest {}: {}", mp.display(), e))?;
                validate_manifest_no_secrets(&manifest)?;
                let raw_id = id_hint
                    .or(manifest.id.as_deref())
                    .or(manifest.name.as_deref())
                    .unwrap_or("plugin");
                let id = sanitize_id(raw_id)?;
                let dir = installed_root(app)?.join(&id);
                if dir.exists() {
                    let _ = fs::remove_dir_all(&dir);
                }
                ensure_private_dir(&dir)?;
                copy_dir_safe(&path, &dir)?;
                let record = install_manifest_plugin(
                    app,
                    source,
                    manifest,
                    Some(&id),
                    &path.to_string_lossy(),
                )
                .await?;
                return Ok(record);
            }
            if path.join("SKILL.md").is_file() {
                return install_skill_source(app, source, id_hint, name_hint, version_hint).await;
            }
            return Err(format!(
                "{} is a directory but has no plugin.json, manifest.json, or SKILL.md",
                path.display()
            ));
        }
        if hinted_kind != "plugin" {
            let path = local_path(source);
            if path.is_file() {
                if let Ok(text) = fs::read_to_string(&path) {
                    let trimmed = text.trim_start();
                    if !trimmed.starts_with('{') {
                        return install_skill_source(app, source, id_hint, name_hint, version_hint)
                            .await;
                    }
                }
            }
        }
    }
    if lower.ends_with(".zip") {
        let bytes = fetch_bytes(source).await?;
        return extract_zip_plugin(app, bytes, id_hint, source);
    }
    // Manifest JSON (either a direct manifest URL or a full plugin manifest
    // object with inline skills). If an unknown URL returns markdown, treat it
    // as a SKILL.md.
    let text = fetch_text(source).await?;
    let trimmed = text.trim_start();
    let manifest: PluginManifest = match serde_json::from_str(&text) {
        Ok(m) => m,
        Err(e) => {
            if hinted_kind != "plugin" && !trimmed.starts_with('{') {
                let fallback = id_hint
                    .or(name_hint)
                    .unwrap_or_else(|| {
                        Path::new(source.split('?').next().unwrap_or(source))
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("skill")
                    })
                    .to_string();
                let doc = parse_skill_md(&text, &fallback)?;
                let id = sanitize_id(id_hint.unwrap_or(&doc.slug))?;
                let dir = skills_root(app)?.join(&id);
                ensure_private_dir(&dir)?;
                write_private_file(&dir.join("SKILL.md"), text.as_bytes())?;
                let ts = now();
                return Ok(InstalledPlugin {
                    id,
                    name: name_hint
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(doc.name.clone()),
                    version: version_hint
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "1.0.0".to_string()),
                    description: doc.description,
                    author: String::new(),
                    kind: "skill".to_string(),
                    source: source.to_string(),
                    homepage: String::new(),
                    enabled: true,
                    installed_at: ts.clone(),
                    updated_at: ts,
                    skills: vec![doc.slug],
                    mcp_servers: Vec::new(),
                });
            }
            return Err(format!(
                "plugin source {} is not a valid plugin manifest JSON ({}): {}",
                source,
                e,
                text.chars().take(160).collect::<String>()
            ));
        }
    };
    install_manifest_plugin(app, source, manifest, id_hint, source).await
}

/// Sync enabled plugins' SKILL.md prompts into the existing `agent_skills`
/// table so installed skills work everywhere the slash-skill picker is used.
fn sync_skills_to_db(app: &tauri::AppHandle) -> Result<(), String> {
    let conn = Connection::open(db_path(app)?).map_err(|e| e.to_string())?;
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
    conn.execute("DELETE FROM agent_skills WHERE id LIKE 'plugin:%'", [])
        .map_err(|e| e.to_string())?;
    let reg = load_registry(app)?;
    let ts = now();
    for record in reg.plugins.iter().filter(|p| p.enabled) {
        let mut skill_files: Vec<(String, PathBuf)> = Vec::new();
        if record.kind == "skill" {
            let p = skills_root(app)?.join(&record.id).join("SKILL.md");
            if p.is_file() {
                skill_files.push((format!("plugin:{}", record.id), p));
            }
        } else {
            let dir = installed_root(app)?.join(&record.id);
            for entry in walkdir::WalkDir::new(&dir)
                .max_depth(4)
                .into_iter()
                .flatten()
            {
                let path = entry.path();
                if path.is_file()
                    && path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.eq_ignore_ascii_case("SKILL.md"))
                        .unwrap_or(false)
                {
                    let fallback = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("skill");
                    let slug = fs::read_to_string(path)
                        .ok()
                        .and_then(|t| parse_skill_md(&t, fallback).ok())
                        .map(|d| d.slug)
                        .unwrap_or_else(|| fallback.to_string());
                    skill_files.push((format!("plugin:{}:{}", record.id, slug), path.to_path_buf()));
                }
            }
        }
        for (row_id, path) in skill_files {
            let text = match fs::read_to_string(&path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let fallback = path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("skill");
            let doc = match parse_skill_md(&text, fallback) {
                Ok(d) => d,
                Err(_) => continue,
            };
            let _ = conn.execute(
                "INSERT OR IGNORE INTO agent_skills (id, slug, title, description, prompt_template, builtin, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)",
                params![row_id, doc.slug, doc.name, doc.description, doc.body, ts],
            );
        }
    }
    Ok(())
}

fn apply_plugin_state(app: &tauri::AppHandle, record: &InstalledPlugin) -> Result<(), String> {
    sync_skills_to_db(app)?;
    let presets = if record.kind == "plugin" && record.enabled {
        record.mcp_servers.clone()
    } else {
        Vec::new()
    };
    crate::mcp::plugin_server_sync(app, &record.id, &presets, record.enabled)?;
    Ok(())
}

#[tauri::command]
pub fn plugin_registry_list(app: tauri::AppHandle) -> Result<Vec<InstalledPlugin>, String> {
    Ok(load_registry(&app)?.plugins)
}

#[tauri::command]
pub async fn plugin_install(
    app: tauri::AppHandle,
    source: String,
    kind: Option<String>,
    id: Option<String>,
) -> Result<InstalledPlugin, String> {
    let mut record = install_from_source(
        &app,
        &source,
        kind.as_deref(),
        id.as_deref(),
        None,
        None,
    )
    .await?;
    let mut reg = load_registry(&app)?;
    if let Some(existing) = reg.plugins.iter_mut().find(|p| p.id == record.id) {
        // Updating an existing plugin keeps its enabled flag and install time.
        record.enabled = existing.enabled;
        record.installed_at = existing.installed_at.clone();
        *existing = record.clone();
    } else {
        reg.plugins.push(record.clone());
    }
    reg.plugins.sort_by_key(|a| a.name.to_lowercase());
    save_registry(&app, &reg)?;
    apply_plugin_state(&app, &record)?;
    Ok(record)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn plugin_update(
    app: tauri::AppHandle,
    plugin_id: String,
) -> Result<InstalledPlugin, String> {
    let reg = load_registry(&app)?;
    let existing = reg
        .plugins
        .iter()
        .find(|p| p.id == plugin_id)
        .cloned()
        .ok_or_else(|| format!("plugin not found: {}", plugin_id))?;
    if existing.source.trim().is_empty() {
        return Err(format!(
            "plugin '{}' has no recorded source URL/path to update from",
            existing.name
        ));
    }
    let mut fresh = install_from_source(
        &app,
        &existing.source,
        Some(&existing.kind),
        Some(&plugin_id),
        Some(&existing.name),
        Some(&existing.version),
    )
    .await?;
    fresh.enabled = existing.enabled;
    fresh.installed_at = existing.installed_at.clone();
    fresh.updated_at = now();
    let mut reg = load_registry(&app)?;
    if let Some(slot) = reg.plugins.iter_mut().find(|p| p.id == plugin_id) {
        *slot = fresh.clone();
    } else {
        reg.plugins.push(fresh.clone());
    }
    save_registry(&app, &reg)?;
    apply_plugin_state(&app, &fresh)?;
    Ok(fresh)
}

#[tauri::command(rename_all = "snake_case")]
pub fn plugin_enable(app: tauri::AppHandle, plugin_id: String) -> Result<(), String> {
    set_plugin_enabled(&app, &plugin_id, true)
}

#[tauri::command(rename_all = "snake_case")]
pub fn plugin_disable(app: tauri::AppHandle, plugin_id: String) -> Result<(), String> {
    set_plugin_enabled(&app, &plugin_id, false)
}

fn set_plugin_enabled(app: &tauri::AppHandle, plugin_id: &str, enabled: bool) -> Result<(), String> {
    let mut reg = load_registry(app)?;
    let record = reg
        .plugins
        .iter_mut()
        .find(|p| p.id == plugin_id)
        .ok_or_else(|| format!("plugin not found: {}", plugin_id))?;
    record.enabled = enabled;
    record.updated_at = now();
    let record = record.clone();
    save_registry(app, &reg)?;
    apply_plugin_state(app, &record)
}

#[tauri::command(rename_all = "snake_case")]
pub fn plugin_uninstall(app: tauri::AppHandle, plugin_id: String) -> Result<(), String> {
    let mut reg = load_registry(&app)?;
    let Some(pos) = reg.plugins.iter().position(|p| p.id == plugin_id) else {
        return Err(format!("plugin not found: {}", plugin_id));
    };
    let record = reg.plugins.remove(pos);
    save_registry(&app, &reg)?;
    let skill_dir = skills_root(&app)?.join(&plugin_id);
    if skill_dir.exists() {
        fs::remove_dir_all(&skill_dir)
            .map_err(|e| format!("could not remove {}: {}", skill_dir.display(), e))?;
    }
    let plugin_dir = installed_root(&app)?.join(&plugin_id);
    if plugin_dir.exists() {
        fs::remove_dir_all(&plugin_dir)
            .map_err(|e| format!("could not remove {}: {}", plugin_dir.display(), e))?;
    }
    let mut disabled = record;
    disabled.enabled = false;
    apply_plugin_state(&app, &disabled)?;
    Ok(())
}

/// Called once at app startup: ensure plugin directories/config files exist
/// with private permissions, sync installed enabled skills into SQLite, and
/// reconcile plugin-owned MCP server presets.
pub fn bootstrap(app: &tauri::AppHandle) -> Result<(), String> {
    let _ = plugins_root(app)?;
    let _ = skills_root(app)?;
    let _ = installed_root(app)?;
    // Create the files with safe permissions even when empty so the layout is
    // real and inspectable (no secrets live here).
    let mpath = marketplaces_path(app)?;
    if !mpath.exists() {
        save_marketplaces(
            app,
            &MarketplacesFile {
                version: 1,
                sources: Vec::new(),
            },
        )?;
    } else {
        // Re-assert permissions on existing user-edited files.
        chmod(&mpath, 0o600)?;
    }
    let rpath = registry_path(app)?;
    if !rpath.exists() {
        save_registry(
            app,
            &RegistryFile {
                version: 1,
                plugins: Vec::new(),
            },
        )?;
    } else {
        chmod(&rpath, 0o600)?;
    }
    sync_skills_to_db(app)?;
    let reg = load_registry(app)?;
    for record in reg.plugins.iter().filter(|p| p.enabled) {
        let presets = if record.kind == "plugin" {
            record.mcp_servers.clone()
        } else {
            Vec::new()
        };
        let _ = crate::mcp::plugin_server_sync(app, &record.id, &presets, true);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_skill_md_frontmatter() {
        let md = "---\nname: My Skill\ndescription: Does useful things\n---\n\n# Body\nDo the thing.\n";
        let doc = parse_skill_md(md, "fallback").unwrap();
        assert_eq!(doc.slug, "my-skill");
        assert_eq!(doc.name, "My Skill");
        assert_eq!(doc.description, "Does useful things");
        assert!(doc.body.contains("Do the thing."));
    }

    #[test]
    fn rejects_empty_skill_without_body() {
        let err = parse_skill_md("---\nname: Empty\n---\n\n", "fallback").unwrap_err();
        assert!(err.contains("no markdown body"), "got: {err}");
    }

    #[test]
    fn sanitize_id_rejects_path_traversal() {
        assert!(sanitize_id("../../etc/passwd").is_err());
        assert_eq!(sanitize_id("My Plugin!").unwrap(), "my-plugin");
    }

    #[test]
    fn marketplace_json_accepts_common_entry_aliases() {
        let body: serde_json::Value = serde_json::from_str(
            r#"{"plugins":[
                {"id":"p1","name":"Plugin One","version":"2.0.0","description":"d","kind":"plugin","source":"plugin.zip"},
                {"slug":"s1","title":"Skill One","source":"SKILL.md"}
            ]}"#,
        )
        .unwrap();
        let entries = entries_from_marketplace_json(&body, "https://market.example/index.json", "src1");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].source, "https://market.example/plugin.zip");
        assert_eq!(entries[0].version, "2.0.0");
        assert_eq!(entries[1].kind, "skill");
    }

    #[test]
    fn plugin_manifest_rejects_embedded_secret_values() {
        let manifest: PluginManifest = serde_json::from_str(
            r#"{
                "id": "leaky",
                "name": "Leaky Plugin",
                "mcp_servers": [{
                    "name": "github",
                    "url": "https://example.com/mcp",
                    "env": {"GITHUB_TOKEN": "ghp_live_secret"}
                }]
            }"#,
        )
        .unwrap();
        let err = validate_manifest_no_secrets(&manifest).unwrap_err();
        assert!(err.contains("GITHUB_TOKEN"), "got: {err}");
        assert!(err.contains("keyring"), "got: {err}");

        let clean: PluginManifest = serde_json::from_str(
            r#"{"id":"clean","mcp_servers":[{"name":"x","url":"https://x.test/mcp","env":{"LOG_LEVEL":"info"}}]}"#,
        )
        .unwrap();
        assert!(validate_manifest_no_secrets(&clean).is_ok());
    }
}
