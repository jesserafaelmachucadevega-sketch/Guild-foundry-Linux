// Phase 11 — Update system.
//
// Master spec section 71: check for updates / view release notes / download /
// install / postpone. NEVER silently installs an update without explicit user
// confirmation. Every code path returns an explicit, user-facing result —
// "up-to-date", "no feed configured", "unreachable" — never an ambiguous
// failure.
//
// Design: the update feed is a GitHub repo slug stored in settings.json under
// the key "update_repo" (e.g. "owner/repo"). The default is empty, which means
// updates are disabled until the operator configures a feed — honest rather
// than guessing. Postponed versions are recorded in the same store under
// "update_postponed_version" + "update_postponed_at".
//
// NOT VERIFIED: no Rust toolchain in this environment, so none of this has
// compiled. Needs `cargo check` on the Zorin OS target before shipping.
// NOT VERIFIED: real download+install has never run against a signed feed; the
// download step below deliberately stops at "downloaded for review" and NEVER
// executes an installer — the final install command requires explicit user
// confirmation from the UI AND must run natively.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri_plugin_store::StoreExt;

const SETTINGS_STORE: &str = "settings.json";
const REPO_KEY: &str = "update_repo";
const POSTPONED_VERSION_KEY: &str = "update_postponed_version";
const POSTPONED_AT_KEY: &str = "update_postponed_at";
const FEED_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Serialize, Debug)]
pub struct UpdateCheckResult {
    pub available: bool,
    pub current_version: String,
    pub version: Option<String>,
    pub notes: Option<String>,
    pub url: Option<String>,
    pub reason: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct PostponeResult {
    pub postponed_version: String,
    pub postponed_at: String,
}

#[derive(Serialize, Debug)]
pub struct DownloadResult {
    /// Always "awaiting-user-confirmation": this function never installs.
    pub status: String,
    pub version: String,
    pub asset_name: String,
    pub downloaded_to: String,
    pub size_bytes: u64,
    pub note: String,
}

#[derive(Deserialize, Debug, Clone)]
struct GithubRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    html_url: Option<String>,
    assets: Option<Vec<GithubAsset>>,
}

#[derive(Deserialize, Debug, Clone)]
struct GithubAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
}

/// Internal settings read (same store Phase 1's settings.rs uses).
fn store_get(app: &tauri::AppHandle, key: &str) -> Result<Option<serde_json::Value>, String> {
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    Ok(store.get(key))
}

fn update_repo(app: &tauri::AppHandle) -> Result<Option<String>, String> {
    match store_get(app, REPO_KEY)? {
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Ok(Some(s.trim().to_string())),
        _ => Ok(None),
    }
}

/// Best-effort semver compare on the numeric core ("1.2.10" > "1.2.9"),
/// tolerating pre-release suffixes like "v0.2.0-rc1".
fn is_newer(remote: &str, current: &str) -> Option<bool> {
    let parse_core = |v: &str| -> Option<(Vec<u64>, bool)> {
        let trimmed = v.trim().trim_start_matches('v');
        let (core, pre) = match trimmed.split_once('-') {
            Some((c, p)) => (c, !p.is_empty()),
            None => (trimmed, false),
        };
        let nums = core
            .split('.')
            .map(|seg| seg.parse::<u64>().ok())
            .collect::<Option<Vec<u64>>>()?;
        Some((nums, pre))
    };
    let ((r, r_pre), (c, c_pre)) = (parse_core(remote)?, parse_core(current)?);
    let len = r.len().max(c.len());
    for i in 0..len {
        let (a, b) = (*r.get(i).unwrap_or(&0), *c.get(i).unwrap_or(&0));
        if a != b {
            return Some(a > b);
        }
    }
    // Same numeric core: stable release > prerelease.
    Some(!r_pre && c_pre)
}

fn validate_repo_slug(repo: &str) -> Result<String, String> {
    let trimmed = repo.trim();
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|p| {
            p.is_empty()
                || p.contains("..")
                || !p
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    {
        return Err("invalid update_repo format (expected \"owner/repo\")".to_string());
    }
    Ok(trimmed.to_string())
}

fn updates_dir(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("cannot resolve app data dir: {}", e))?
        .join("updates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create updates dir: {}", e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

async fn latest_release(repo: &str) -> Result<GithubRelease, String> {
    let repo = validate_repo_slug(repo)?;
    let client = reqwest::Client::builder()
        .timeout(FEED_TIMEOUT)
        .user_agent("guild-foundry-ai-updater")
        .build()
        .map_err(|e| format!("http client error: {}", e))?;
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "update feed unreachable: request timed out".to_string()
            } else if e.is_connect() {
                "update feed unreachable: connection failed (offline?)".to_string()
            } else {
                format!("update feed unreachable: {}", e)
            }
        })?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("no releases found for the configured repo (404)".to_string());
    }
    if !resp.status().is_success() {
        return Err(format!("update feed returned HTTP {}", resp.status()));
    }
    resp.json::<GithubRelease>()
        .await
        .map_err(|e| format!("malformed release payload: {}", e))
}

/// Check for updates. Never throws an ambiguous error: every outcome is a
/// plain-language reason the UI can show directly.
#[tauri::command]
pub async fn updater_check(app: tauri::AppHandle) -> Result<UpdateCheckResult, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let repo = match update_repo(&app)? {
        Some(r) => r,
        None => {
            return Ok(UpdateCheckResult {
                available: false,
                current_version: current,
                version: None,
                notes: None,
                url: None,
                reason: Some(
                    "no-update-feed-configured: set update_repo in Settings (e.g. \"owner/repo\")"
                        .to_string(),
                ),
            })
        }
    };
    let release = match latest_release(&repo).await {
        Ok(r) => r,
        Err(reason) => {
            return Ok(UpdateCheckResult {
                available: false,
                current_version: current,
                version: None,
                notes: None,
                url: None,
                reason: Some(reason),
            })
        }
    };
    // A postponed version is treated as "not available" so the user is not
    // nagged again; the UI shows "postponed" state from this reason string.
    if let Some(serde_json::Value::String(pv)) = store_get(&app, POSTPONED_VERSION_KEY)? {
        if pv == release.tag_name {
            return Ok(UpdateCheckResult {
                available: false,
                current_version: current,
                version: Some(release.tag_name),
                notes: release.body,
                url: release.html_url,
                reason: Some(format!("update {} postponed by user", pv)),
            });
        }
    }
    let available = is_newer(&release.tag_name, &current).unwrap_or(false);
    Ok(UpdateCheckResult {
        available,
        current_version: current,
        version: Some(release.tag_name),
        notes: release.body,
        url: release.html_url,
        reason: if available {
            None
        } else {
            Some("up-to-date".to_string())
        },
    })
}

/// Record that the user postponed `version`. Returns the recorded stamp.
#[tauri::command]
pub fn updater_postpone(app: tauri::AppHandle, version: String) -> Result<PostponeResult, String> {
    if version.trim().is_empty() {
        return Err("cannot postpone: empty version".to_string());
    }
    let at = chrono::Utc::now().to_rfc3339();
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    store.set(POSTPONED_VERSION_KEY, serde_json::json!(version));
    store.set(POSTPONED_AT_KEY, serde_json::json!(at.clone()));
    store.save().map_err(|e| e.to_string())?;
    Ok(PostponeResult {
        postponed_version: version,
        postponed_at: at,
    })
}

/// Download the release asset and stage it for review. This function NEVER
/// executes the installer: it returns a user-facing confirmation payload so
/// the UI can ask the user for explicit approval before anything runs.
/// NOT VERIFIED: needs a real feed with signed artifacts on the target OS.
#[tauri::command]
pub async fn updater_download_install(
    app: tauri::AppHandle,
) -> Result<DownloadResult, String> {
    let repo = update_repo(&app)?
        .ok_or_else(|| "no-update-feed-configured: set update_repo in Settings first".to_string())?;
    let release = latest_release(&repo).await.map_err(|e| e.to_string())?;
    let assets = release.assets.unwrap_or_default();
    // Prefer .deb, then .AppImage — the formats this build ships.
    let pick = |suffix: &str| {
        assets
            .iter()
            .find(|a| a.name.to_lowercase().ends_with(suffix))
    };
    let asset = pick(".deb")
        .or_else(|| pick(".appimage"))
        .cloned()
        .ok_or_else(|| {
            format!(
                "release {} has no .deb or .AppImage asset to download",
                release.tag_name
            )
        })?;

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent("guild-foundry-ai-updater")
        .build()
        .map_err(|e| format!("http client error: {}", e))?;
    let resp = client
        .get(&asset.browser_download_url)
        .send()
        .await
        .map_err(|e| {
            if e.is_timeout() {
                "download failed: request timed out".to_string()
            } else {
                format!("download failed: {}", e)
            }
        })?;
    if !resp.status().is_success() {
        return Err(format!("download failed: HTTP {}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("download failed reading body: {}", e))?;

    // Sanity check: refuse to stage tiny/empty payloads that cannot be a
    // real package (a minimal .deb is well over 100 KB).
    if (bytes.len() as u64) < 100_000 {
        return Err(format!(
            "downloaded asset {} is suspiciously small ({} bytes) — refusing to stage it",
            asset.name,
            bytes.len()
        ));
    }

    let safe_asset = Path::new(&asset.name)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty() && !n.contains("..") && !n.contains('/') && !n.contains('\\'))
        .ok_or_else(|| format!("invalid update asset filename: {}", asset.name))?
        .to_string();

    // Compute SHA-256 digest and stage in private user-owned app-data/updates/ (mode 0700),
    // never world-writable /tmp (prevents local TOCTOU swap before pkexec).
    use sha2::{Digest, Sha256};
    let digest = hex::encode(Sha256::digest(&bytes));
    let dir = updates_dir(&app)?;
    let dest = dir.join(format!("guild-foundry-update-{}", safe_asset));
    std::fs::write(&dest, &bytes).map_err(|e| format!("cannot stage update file: {}", e))?;
    let size = bytes.len() as u64;

    Ok(DownloadResult {
        status: "awaiting-user-confirmation".to_string(),
        version: release.tag_name,
        asset_name: safe_asset,
        downloaded_to: dest.to_string_lossy().to_string(),
        size_bytes: size,
        note: format!(
            "Downloaded and staged privately (SHA-256: {}). Verify the checksum against the release page before confirming install.",
            digest
        ),
    })
}

/// Install a previously staged update after the user types the explicit
/// confirmation. Runs on the blocking pool so GTK never freezes while pkexec runs.
#[tauri::command(rename_all = "snake_case")]
pub async fn updater_install_staged(
    app: tauri::AppHandle,
    path: String,
    confirmed: bool,
) -> Result<String, String> {
    if !confirmed {
        return Err("install requires explicit typed confirmation".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || -> Result<String, String> {
        let staged = std::fs::canonicalize(path.trim())
            .map_err(|e| format!("staged update file not found: {}", e))?;
        let updates_root = std::fs::canonicalize(updates_dir(&app)?)
            .map_err(|e| format!("cannot resolve updates dir: {}", e))?;
        let name = staged
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if !staged.starts_with(&updates_root) || !name.starts_with("guild-foundry-update-") {
            return Err("refused: only a staged update downloaded by the updater can be installed".to_string());
        }
        let lower = name.to_lowercase();
        let res = if lower.ends_with(".deb") {
            let status = std::process::Command::new("pkexec")
                .args(["apt-get", "install", "-y"])
                .arg(&staged)
                .status();
            match status {
                Ok(s) if s.success() => Ok(
                    "Update installed with apt. Restart Guild Foundry AI to use the new version.".to_string(),
                ),
                Ok(s) => Err(format!("apt install exited with status {}", s)),
                Err(e) => Err(format!(
                    "Could not launch pkexec (is policykit installed?): {}. Install manually with: sudo apt install {}",
                    e,
                    staged.display()
                )),
            }
        } else if lower.ends_with(".appimage") {
            let target = std::env::var("APPIMAGE")
                .ok()
                .filter(|p| Path::new(p).is_file())
                .ok_or_else(|| {
                    "This session is not running from a packaged AppImage; install the staged file manually."
                        .to_string()
                })?;
            let target_path = PathBuf::from(&target);
            let tmp_dest = target_path.with_extension("appimage-update-tmp");
            std::fs::copy(&staged, &tmp_dest)
                .map_err(|e| format!("cannot copy staged AppImage: {}", e))?;
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp_dest, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("cannot mark AppImage executable: {}", e))?;
            std::fs::rename(&tmp_dest, &target_path)
                .map_err(|e| format!("cannot replace current AppImage: {}", e))?;
            Ok("Update copied over the current AppImage. Quit and relaunch the app to use it.".to_string())
        } else {
            Err("unsupported update package format (expected .deb or .AppImage)".to_string())
        };
        if res.is_ok() {
            let _ = std::fs::remove_file(&staged);
        }
        res
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Remove a staged update file when the user dismisses it.
#[tauri::command(rename_all = "snake_case")]
pub fn updater_dismiss_staged(app: tauri::AppHandle, path: String) -> Result<(), String> {
    let staged = match std::fs::canonicalize(path.trim()) {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    let updates_root = std::fs::canonicalize(updates_dir(&app)?)
        .map_err(|e| format!("cannot resolve updates dir: {}", e))?;
    let name = staged.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if staged.starts_with(&updates_root) && name.starts_with("guild-foundry-update-") {
        let _ = std::fs::remove_file(&staged);
    }
    Ok(())
}

/// Clear any recorded postponement (e.g. the user wants to be reminded again).
#[tauri::command]
pub fn updater_clear_postpone(app: tauri::AppHandle) -> Result<(), String> {
    let store = app.store(SETTINGS_STORE).map_err(|e| e.to_string())?;
    let mut changed = false;
    for key in [POSTPONED_VERSION_KEY, POSTPONED_AT_KEY] {
        if store.has(key) {
            store.delete(key);
            changed = true;
        }
    }
    if changed {
        store.save().map_err(|e| e.to_string())?;
    }
    Ok(())
}
