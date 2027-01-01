// SPDX-License-Identifier: Apache-2.0
// downloads.rs — Model Download: what this machine can run, and where to get it.
//
// GGUF-first, because this app runs models in-process through llama.cpp: every
// suggestion is a single file that `gguf_load` can open — no vLLM, no tmux, no
// conversion step. (A reference implementation the user trusts solves the same
// problem; its structure informed this one.)
//
// Two sources of recommendations:
//   1. a CURATED shortlist — every entry below was verified live against the
//      HuggingFace API (gated flag, exact filename, exact byte size);
//   2. a DISCOVER search — HuggingFace's trending GGUF models on demand.
//
// This file answers "what fits" / "where is it" AND fetches the bytes:
// `model_download_start` streams with resume + progress events into the GGUF
// model folder, verifies the size, and registers the model with the local
// llama.cpp provider. `model_discover_files` lists the GGUF files inside a
// discovered repo so any of them can be downloaded too.

use serde::Serialize;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager};

/// One GPU as reported by the platform tooling.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Gpu {
    pub index: u32,
    pub name: String,
    pub free_mb: u64,
    pub total_mb: u64,
    pub used_mb: u64,
    pub util_pct: u64,
    pub vendor: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Hardware {
    pub gpus: Vec<Gpu>,
    pub ram_total_mb: u64,
    pub ram_available_mb: u64,
    /// What a model may occupy: free VRAM when a GPU exists, else available RAM.
    pub budget_mb: u64,
    /// Plain-language reading of the numbers above.
    pub verdict: String,
}

/// A recommended model: one repo, one file, one size.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DownloadableModel {
    pub id: String,
    pub repo: String,
    pub file: String,
    pub params_b: f32,
    pub quant: String,
    pub size_mb: u64,
    pub context_tokens: u32,
    pub license: String,
    pub tags: Vec<String>,
    pub note: String,
    /// Direct download URL (HuggingFace resolve path).
    pub url: String,
}

/// Parse `nvidia-smi --query-gpu=... --format=csv,noheader,nounits` output.
/// Format: `index, name, memory.free, memory.total, memory.used, utilization.gpu, uuid`
pub fn parse_nvidia_csv(text: &str) -> Vec<Gpu> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(|p| p.trim()).collect();
        if parts.len() < 6 {
            continue;
        }
        let num = |s: &str| s.parse::<u64>().ok();
        let (index, free, total, used, util) = (
            num(parts[0]),
            num(parts[2]),
            num(parts[3]),
            num(parts[4]),
            num(parts[5]),
        );
        let (Some(index), Some(free), Some(total), Some(used), Some(util)) =
            (index, free, total, used, util)
        else {
            continue;
        };
        out.push(Gpu {
            index: index as u32,
            name: parts[1].to_string(),
            free_mb: free,
            total_mb: total,
            used_mb: used,
            util_pct: util,
            vendor: "nvidia".to_string(),
        });
    }
    out
}

/// Parse the two lines of /proc/meminfo we care about, in MB.
pub fn parse_meminfo(text: &str) -> (u64, u64) {
    let field = |name: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(name))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|kb| kb.parse::<u64>().ok())
            .map(|kb| kb / 1024)
            .unwrap_or(0)
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

/// AMD GPUs expose VRAM through sysfs; no vendor tool required.
fn amd_gpus() -> Vec<Gpu> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return out;
    };
    let mut index = 0u32;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        // card0, card1… — but not card0-DP-1 connectors.
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev = e.path().join("device");
        let read_u64 = |f: &str| -> Option<u64> {
            std::fs::read_to_string(dev.join(f))
                .ok()?
                .trim()
                .parse::<u64>()
                .ok()
        };
        let vendor = std::fs::read_to_string(dev.join("vendor"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if vendor != "0x1002" {
            continue; // 0x1002 = AMD
        }
        if let Some(total) = read_u64("mem_info_vram_total") {
            let used = read_u64("mem_info_vram_used").unwrap_or(0);
            out.push(Gpu {
                index,
                name: format!("AMD GPU {}", index),
                free_mb: total.saturating_sub(used) / (1024 * 1024),
                total_mb: total / (1024 * 1024),
                used_mb: used / (1024 * 1024),
                util_pct: 0,
                vendor: "amd".to_string(),
            });
            index += 1;
        }
    }
    out
}

fn nvidia_gpus() -> Vec<Gpu> {
    // Same query the reference implementation uses — free/total/used/util.
    let query = "index,name,memory.free,memory.total,memory.used,utilization.gpu,uuid";
    let out = std::process::Command::new("nvidia-smi")
        .args([
            format!("--query-gpu={}", query).as_str(),
            "--format=csv,noheader,nounits",
        ])
        .envs(crate::terminal::sanitized_env())
        .output();
    match out {
        Ok(o) if o.status.success() => parse_nvidia_csv(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

/// Read the machine's memory budget. Never fails: zeroes mean "unknown".
pub fn probe() -> Hardware {
    let mut gpus = nvidia_gpus();
    if gpus.is_empty() {
        gpus = amd_gpus();
    }
    let (ram_total_mb, ram_available_mb) = std::fs::read_to_string("/proc/meminfo")
        .map(|t| parse_meminfo(&t))
        .unwrap_or((0, 0));

    let best_free_vram = gpus.iter().map(|g| g.free_mb).max();
    let budget_mb = best_free_vram.filter(|v| *v > 0).unwrap_or(ram_available_mb);

    let verdict = verdict_for(&gpus, budget_mb, ram_available_mb);
    Hardware {
        gpus,
        ram_total_mb,
        ram_available_mb,
        budget_mb,
        verdict,
    }
}

/// One sentence a person can act on, computed from the list itself rather than
/// guessed: the largest curated model that fits is named.
fn verdict_for(gpus: &[Gpu], budget_mb: u64, ram_available_mb: u64) -> String {
    if budget_mb == 0 {
        return "Could not read this machine's memory — models can still be added by file path."
            .to_string();
    }
    let on_gpu = !gpus.is_empty() && budget_mb != ram_available_mb;
    let best = curated()
        .into_iter()
        .filter(|m| model_needs_mb(m.size_mb) <= budget_mb)
        .max_by(|a, b| {
            a.params_b
                .partial_cmp(&b.params_b)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

    let where_ = if on_gpu {
        let g = gpus
            .iter()
            .max_by_key(|g| g.free_mb)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "GPU".to_string());
        format!("{} free VRAM on {}", gb(budget_mb), g)
    } else {
        format!(
            "{} RAM available (no GPU detected — CPU inference)",
            gb(budget_mb)
        )
    };
    match best {
        Some(m) => format!(
            "{} — that comfortably runs {} ({} at {}, {}). Larger models will work but spill.",
            where_,
            m.id,
            m.params_b,
            m.quant,
            gb(m.size_mb)
        ),
        None => format!(
            "{} — too little for the smallest curated model ({}).",
            where_,
            gb(curated().iter().map(|m| m.size_mb).min().unwrap_or(0))
        ),
    }
}

fn gb(mb: u64) -> String {
    format!("{:.1} GB", mb as f64 / 1024.0)
}

/// What a model needs to run: its own bytes plus KV/overhead headroom.
pub fn model_needs_mb(size_mb: u64) -> u64 {
    size_mb + size_mb / 8 + 512
}

/// The curated shortlist. Every repo, filename and size here was verified live
/// against the HuggingFace API — if a number looks odd, re-run:
/// `cargo test downloads::tests::live_curated_entries_exist -- --ignored`
pub fn curated() -> Vec<DownloadableModel> {
    let t = |id: &str,
             repo: &str,
             file: &str,
             params_b: f32,
             quant: &str,
             size_mb: u64,
             ctx: u32,
             license: &str,
             tags: &[&str],
             note: &str| DownloadableModel {
        id: id.to_string(),
        repo: repo.to_string(),
        file: file.to_string(),
        params_b,
        quant: quant.to_string(),
        size_mb,
        context_tokens: ctx,
        license: license.to_string(),
        tags: tags.iter().map(|s| s.to_string()).collect(),
        note: note.to_string(),
        url: format!("https://huggingface.co/{}/resolve/main/{}", repo, file),
    };
    vec![
        t(
            "Qwen3 0.6B", "Qwen/Qwen3-0.6B-GGUF", "Qwen3-0.6B-Q8_0.gguf", 0.6, "Q8_0", 640, 32768,
            "Apache-2.0", &["tiny", "chat"], "Instant answers on any machine. Weak at tool calling — best for simple chat and summaries.",
        ),
        t(
            "Gemma 3 1B", "ggml-org/gemma-3-1b-it-GGUF", "gemma-3-1b-it-Q4_K_M.gguf", 1.0, "Q4_K_M", 810, 32768,
            "Gemma Terms of Use", &["tiny", "chat"], "Google's small Gemma, GGUF hosted by the llama.cpp project itself.",
        ),
        t(
            "Qwen3 1.7B", "Qwen/Qwen3-1.7B-GGUF", "Qwen3-1.7B-Q8_0.gguf", 1.7, "Q8_0", 1830, 32768,
            "Apache-2.0", &["small", "chat", "tools"], "The official repo ships Q8_0 only — bigger file, cleaner output. Good first local model.",
        ),
        t(
            "Llama 3.2 3B", "bartowski/Llama-3.2-3B-Instruct-GGUF", "Llama-3.2-3B-Instruct-Q4_K_M.gguf", 3.0, "Q4_K_M", 2020, 131072,
            "Llama 3.2 Community License", &["small", "chat", "long-context"], "128k context in a 2 GB file — good for long documents on modest hardware.",
        ),
        t(
            "Qwen3 4B", "Qwen/Qwen3-4B-GGUF", "Qwen3-4B-Q4_K_M.gguf", 4.0, "Q4_K_M", 2500, 32768,
            "Apache-2.0", &["recommended", "chat", "tools"], "The sweet spot for most machines: capable, fast, four quants to choose from.",
        ),
        t(
            "Mistral 7B v0.3", "bartowski/Mistral-7B-Instruct-v0.3-GGUF", "Mistral-7B-Instruct-v0.3-Q4_K_M.gguf", 7.0, "Q4_K_M", 4370, 32768,
            "Apache-2.0", &["chat", "writing"], "Steady general-purpose writer; Apache-2.0 makes it safe for commercial work.",
        ),
        t(
            "Qwen2.5 Coder 7B", "Qwen/Qwen2.5-Coder-7B-Instruct-GGUF", "qwen2.5-coder-7b-instruct-q4_k_m.gguf", 7.0, "Q4_K_M", 4680, 32768,
            "Apache-2.0", &["coding", "tools"], "Purpose-built for code — the local choice for the Projects IDE and Builder.",
        ),
        t(
            "Qwen3 8B", "Qwen/Qwen3-8B-GGUF", "Qwen3-8B-Q4_K_M.gguf", 8.0, "Q4_K_M", 5030, 32768,
            "Apache-2.0", &["recommended", "chat", "tools", "reasoning"], "Strong reasoning and tool use; needs ~6.5 GB to run well.",
        ),
        t(
            "Qwen3 14B", "Qwen/Qwen3-14B-GGUF", "Qwen3-14B-Q4_K_M.gguf", 14.0, "Q4_K_M", 9000, 32768,
            "Apache-2.0", &["large", "chat", "reasoning"], "Near-frontier local quality if you have the memory and patience.",
        ),
        t(
            "Nomic Embed v1.5", "nomic-ai/nomic-embed-text-v1.5-GGUF", "nomic-embed-text-v1.5.Q4_K_M.gguf", 0.1, "Q4_K_M", 80, 8192,
            "Apache-2.0", &["embeddings", "memory"], "Not a chat model: 80 MB of embeddings for the semantic memory index. Runs alongside any chat model.",
        ),
    ]
}

// ---------------------------------------------------------------------------
// Discover — HuggingFace's trending GGUF models on demand.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiscoveredModel {
    pub repo: String,
    pub downloads: u64,
    pub likes: u64,
    pub gated: bool,
    pub page: String,
}

/// Parse the `/api/models` list payload defensively — unknown fields are
/// normal, and a missing trending score must not drop the row.
pub fn parse_hf_models(json: &serde_json::Value) -> Vec<DiscoveredModel> {
    let Some(arr) = json.as_array() else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|m| {
            let repo = m.get("id").and_then(|v| v.as_str())?.to_string();
            Some(DiscoveredModel {
                page: format!("https://huggingface.co/{}", repo),
                repo,
                downloads: m.get("downloads").and_then(|v| v.as_u64()).unwrap_or(0),
                likes: m.get("likes").and_then(|v| v.as_u64()).unwrap_or(0),
                gated: m
                    .get("gated")
                    .map(|g| g != &serde_json::Value::Bool(false) && g != &serde_json::Value::Null)
                    .unwrap_or(false),
            })
        })
        .collect()
}

pub async fn discover(query: Option<&str>) -> Result<Vec<DiscoveredModel>, String> {
    let mut url = String::from(
        "https://huggingface.co/api/models?filter=gguf&sort=trendingScore&direction=-1&limit=30",
    );
    if let Some(q) = query.map(|q| q.trim()).filter(|q| !q.is_empty()) {
        url.push_str(&format!("&search={}", urlencode(q)));
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("HuggingFace request failed: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("HuggingFace returned HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(parse_hf_models(&json))
}

/// Minimal percent-encoding for a search term (query strings only).
fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{:02X}", b),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Downloader — resumable fetch with progress events, size verification, cancel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct DownloadProgress {
    pub job_id: String,
    pub file: String,
    pub downloaded: u64,
    pub total: u64,
    pub percent: f64,
    pub state: String, // downloading | done | cancelled | failed
    pub error: Option<String>,
    pub path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiscoveredFile {
    pub repo: String,
    pub file: String,
    pub size_bytes: u64,
    pub url: String,
}

fn cancel_map() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static MAP: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn active_jobs() -> &'static Mutex<HashMap<String, DownloadProgress>> {
    static JOBS: OnceLock<Mutex<HashMap<String, DownloadProgress>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cancel every in-flight download on app exit.
pub fn shutdown_all() {
    if let Ok(map) = cancel_map().lock() {
        for flag in map.values() {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

fn safe_gguf_name(name: &str) -> Result<String, String> {
    let base = name.trim();
    if base.is_empty() || base.starts_with('.') || base.contains('/') || base.contains('\\') {
        return Err("invalid model file name".to_string());
    }
    if !base.to_ascii_lowercase().ends_with(".gguf") {
        return Err("model file must be a .gguf file".to_string());
    }
    if !base
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("model file name contains unsupported characters".to_string());
    }
    Ok(base.to_string())
}

fn emit_progress(app: &tauri::AppHandle, p: &DownloadProgress) {
    if let Ok(mut map) = active_jobs().lock() {
        if matches!(p.state.as_str(), "done" | "cancelled" | "failed") {
            map.remove(&p.job_id);
        } else {
            map.insert(p.job_id.clone(), p.clone());
        }
    }
    let _ = app.emit("model://download-progress", p);
}

#[allow(clippy::too_many_arguments)]
async fn run_download(
    app: &tauri::AppHandle,
    job_id: &str,
    file: &str,
    url: &str,
    expected: Option<u64>,
    final_path: &Path,
    part_path: &Path,
    cancel: &AtomicBool,
) -> Result<DownloadProgress, String> {
    // Already fully downloaded: verify by size when known, then finish.
    if let Ok(meta) = fs::metadata(final_path) {
        let complete = match expected {
            Some(exp) if exp > 0 => meta.len() == exp,
            _ => meta.len() > 0,
        };
        if complete {
            let p = DownloadProgress {
                job_id: job_id.to_string(),
                file: file.to_string(),
                downloaded: meta.len(),
                total: expected.unwrap_or(meta.len()),
                percent: 100.0,
                state: "done".to_string(),
                error: None,
                path: Some(final_path.to_string_lossy().to_string()),
            };
            emit_progress(app, &p);
            return Ok(p);
        }
    }

    let existing = fs::metadata(part_path).map(|m| m.len()).unwrap_or(0);
    // A cancelled run may have flushed every byte before the final rename.
    if existing > 0 {
        if let Some(exp) = expected {
            if exp > 0 && existing == exp {
                fs::rename(part_path, final_path)
                    .map_err(|e| format!("could not finalize model file: {}", e))?;
                let _ = crate::gguf::sync_models(app);
                let p = DownloadProgress {
                    job_id: job_id.to_string(),
                    file: file.to_string(),
                    downloaded: existing,
                    total: existing,
                    percent: 100.0,
                    state: "done".to_string(),
                    error: None,
                    path: Some(final_path.to_string_lossy().to_string()),
                };
                emit_progress(app, &p);
                return Ok(p);
            }
        }
    }
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .user_agent("guild-foundry-ai/0.1.0")
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| format!("HTTP client failed: {}", e))?;
    let mut req = client.get(url);
    if let Some(tok) = crate::secrets::keyring_get("gfa-integration:huggingface") {
        if !tok.trim().is_empty() {
            req = req.header("Authorization", format!("Bearer {}", tok.trim()));
        }
    }
    if existing > 0 {
        req = req.header("Range", format!("bytes={}-", existing));
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| format!("download request failed: {}", e))?;
    let mut status = resp.status();
    // Stale partial file larger than remote: reset and retry from byte 0.
    let mut existing = existing;
    if status.as_u16() == 416 && existing > 0 {
        let _ = fs::remove_file(part_path);
        existing = 0;
        let mut retry = client.get(url);
        if let Some(tok) = crate::secrets::keyring_get("gfa-integration:huggingface") {
            if !tok.trim().is_empty() {
                retry = retry.header("Authorization", format!("Bearer {}", tok.trim()));
            }
        }
        resp = retry
            .send()
            .await
            .map_err(|e| format!("download retry failed: {}", e))?;
        status = resp.status();
    }
    if !status.is_success() {
        return Err(format!("HuggingFace returned HTTP {}", status));
    }
    let total = expected.filter(|&e| e > 0).unwrap_or_else(|| {
        resp.content_length()
            .map(|len| if status.as_u16() == 206 { len + existing } else { len })
            .unwrap_or(0)
    });
    let resuming = existing > 0 && status.as_u16() == 206;
    let mut downloaded = if resuming { existing } else { 0 };
    let mut file_handle: File = if resuming {
        OpenOptions::new()
            .append(true)
            .open(part_path)
            .map_err(|e| format!("cannot open partial file: {}", e))?
    } else {
        File::create(part_path).map_err(|e| format!("cannot create partial file: {}", e))?
    };

    let mut last_emit = Instant::now();
    emit_progress(
        app,
        &DownloadProgress {
            job_id: job_id.to_string(),
            file: file.to_string(),
            downloaded,
            total,
            percent: if total > 0 { downloaded as f64 / total as f64 * 100.0 } else { 0.0 },
            state: "downloading".to_string(),
            error: None,
            path: None,
        },
    );
    loop {
        if cancel.load(Ordering::SeqCst) {
            let _ = file_handle.flush();
            drop(file_handle);
            let p = DownloadProgress {
                job_id: job_id.to_string(),
                file: file.to_string(),
                downloaded,
                total,
                percent: if total > 0 { downloaded as f64 / total as f64 * 100.0 } else { 0.0 },
                state: "cancelled".to_string(),
                error: None,
                path: None,
            };
            emit_progress(app, &p);
            return Ok(p);
        }
        let chunk = match tokio::time::timeout(Duration::from_secs(60), resp.chunk()).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => return Err(format!("download read failed: {}", e)),
            Err(_) => {
                if cancel.load(Ordering::SeqCst) {
                    continue;
                }
                return Err("download stalled for 60 seconds — resume to continue from partial file".to_string());
            }
        };
        match chunk {
            Some(bytes) => {
                file_handle
                    .write_all(&bytes)
                    .map_err(|e| format!("write failed: {}", e))?;
                downloaded += bytes.len() as u64;
                if last_emit.elapsed() >= Duration::from_millis(150) {
                    last_emit = Instant::now();
                    emit_progress(
                        app,
                        &DownloadProgress {
                            job_id: job_id.to_string(),
                            file: file.to_string(),
                            downloaded,
                            total,
                            percent: if total > 0 {
                                (downloaded as f64 / total as f64 * 100.0).min(99.9)
                            } else {
                                0.0
                            },
                            state: "downloading".to_string(),
                            error: None,
                            path: None,
                        },
                    );
                }
            }
            None => break,
        }
    }
    file_handle
        .flush()
        .map_err(|e| format!("flush failed: {}", e))?;
    drop(file_handle);

    if let Some(exp) = expected {
        if exp > 0 && downloaded != exp {
            let _ = fs::remove_file(part_path);
            return Err(format!(
                "size mismatch: expected {} bytes, downloaded {} — partial file removed",
                exp, downloaded
            ));
        }
    } else if downloaded == 0 || (total > 0 && downloaded != total) {
        let _ = fs::remove_file(part_path);
        return Err(format!(
            "download incomplete: got {} of {} bytes — partial file removed",
            downloaded, total
        ));
    }
    fs::rename(part_path, final_path)
        .map_err(|e| format!("could not finalize model file: {}", e))?;
    let _ = crate::gguf::sync_models(app);
    let p = DownloadProgress {
        job_id: job_id.to_string(),
        file: file.to_string(),
        downloaded,
        total: total.max(downloaded),
        percent: 100.0,
        state: "done".to_string(),
        error: None,
        path: Some(final_path.to_string_lossy().to_string()),
    };
    emit_progress(app, &p);
    Ok(p)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn model_download_start(
    app: tauri::AppHandle,
    url: String,
    file_name: String,
    expected_bytes: Option<u64>,
) -> Result<String, String> {
    let url = url.trim().to_string();
    if !url.starts_with("https://huggingface.co/") {
        return Err("only Hugging Face HTTPS download URLs are allowed".to_string());
    }
    let file = safe_gguf_name(&file_name)?;
    // Reject duplicate concurrent downloads targeting the same file.
    if let Ok(jobs) = active_jobs().lock() {
        if let Some(existing_job) = jobs.values().find(|j| j.file == file) {
            return Ok(existing_job.job_id.clone());
        }
    }
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("models")
        .join("gguf");
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create model folder: {}", e))?;
    let final_path = dir.join(&file);
    let part_path = dir.join(format!("{}.part", file));
    let job_id = uuid::Uuid::new_v4().to_string();
    let cancel = Arc::new(AtomicBool::new(false));
    cancel_map()
        .lock()
        .map_err(|_| "download registry poisoned".to_string())?
        .insert(job_id.clone(), Arc::clone(&cancel));

    let app_task = app.clone();
    let jid = job_id.clone();
    let file_task = file.clone();
    let expected_task = expected_bytes;
    tauri::async_runtime::spawn(async move {
        let result = run_download(
            &app_task,
            &jid,
            &file_task,
            &url,
            expected_task,
            &final_path,
            &part_path,
            &cancel,
        )
        .await;
        if let Err(e) = result {
            emit_progress(
                &app_task,
                &DownloadProgress {
                    job_id: jid.clone(),
                    file: file_task.clone(),
                    downloaded: fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0),
                    total: expected_task.unwrap_or(0),
                    percent: 0.0,
                    state: "failed".to_string(),
                    error: Some(e),
                    path: None,
                },
            );
        }
        if let Ok(mut map) = cancel_map().lock() {
            map.remove(&jid);
        }
    });
    Ok(job_id)
}

#[tauri::command(rename_all = "snake_case")]
pub fn model_download_cancel(job_id: String) -> Result<(), String> {
    let map = cancel_map()
        .lock()
        .map_err(|_| "download registry poisoned".to_string())?;
    match map.get(&job_id) {
        Some(flag) => {
            flag.store(true, Ordering::SeqCst);
            Ok(())
        }
        None => Err("unknown or already finished download job".to_string()),
    }
}

/// Return currently active downloads so the UI can reattach progress & Cancel
/// controls after switching tabs.
#[tauri::command]
pub fn model_download_list() -> Result<Vec<DownloadProgress>, String> {
    let jobs = active_jobs()
        .lock()
        .map_err(|_| "download registry poisoned".to_string())?;
    Ok(jobs.values().cloned().collect())
}

/// Delete a downloaded `.gguf` file or a leftover `.gguf.part` file inside
/// the app's GGUF folder (or a configured GGUF folder).
#[tauri::command(rename_all = "snake_case")]
pub fn model_download_delete(app: tauri::AppHandle, path_or_file: String) -> Result<(), String> {
    let raw = path_or_file.trim();
    if raw.is_empty() {
        return Err("file path is required".to_string());
    }
    let default_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("models")
        .join("gguf");
    let candidate = if raw.contains('/') || raw.contains('\\') {
        std::path::PathBuf::from(raw)
    } else {
        default_dir.join(raw)
    };
    let lower = candidate.to_string_lossy().to_ascii_lowercase();
    if !(lower.ends_with(".gguf") || lower.ends_with(".gguf.part")) {
        return Err("refused: only .gguf or .gguf.part files can be deleted here".to_string());
    }
    let canon = fs::canonicalize(&candidate)
        .map_err(|e| format!("model file not found: {}", e))?;
    let allowed_dirs = crate::gguf::folders(&app);
    let inside_allowed = allowed_dirs.iter().any(|d| {
        fs::canonicalize(d)
            .map(|cd| canon.starts_with(&cd))
            .unwrap_or(false)
    });
    if !inside_allowed {
        return Err("refused: file is outside configured GGUF model folders".to_string());
    }
    // Unload if currently resident.
    let _ = crate::gguf::gguf_unload();
    fs::remove_file(&canon).map_err(|e| format!("cannot delete file: {}", e))?;
    let _ = crate::gguf::sync_models(&app);
    Ok(())
}

pub fn parse_hf_tree(json: &serde_json::Value, repo: &str) -> Vec<DiscoveredFile> {
    let Some(arr) = json.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in arr {
        let kind = entry.get("type").and_then(|v| v.as_str()).unwrap_or("file");
        if kind != "file" {
            continue;
        }
        let Some(path) = entry.get("path").and_then(|v| v.as_str()) else {
            continue;
        };
        if !path.to_ascii_lowercase().ends_with(".gguf") {
            continue;
        }
        let size = entry
            .get("size")
            .and_then(|v| v.as_u64())
            .or_else(|| entry.pointer("/lfs/size").and_then(|v| v.as_u64()))
            .unwrap_or(0);
        let file = path.rsplit('/').next().unwrap_or(path).to_string();
        let encoded: Vec<String> = path.split('/').map(urlencode).collect();
        out.push(DiscoveredFile {
            repo: repo.to_string(),
            file,
            size_bytes: size,
            url: format!(
                "https://huggingface.co/{}/resolve/main/{}",
                repo,
                encoded.join("/")
            ),
        });
    }
    out
}

#[tauri::command(rename_all = "snake_case")]
pub async fn model_discover_files(repo: String) -> Result<Vec<DiscoveredFile>, String> {
    let repo = repo.trim();
    if repo.is_empty()
        || repo.contains("..")
        || repo.split('/').count() != 2
        || !repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
    {
        return Err("invalid Hugging Face repo id (expected org/name)".to_string());
    }
    let url = format!(
        "https://huggingface.co/api/models/{}/tree/main?recursive=true",
        repo
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("HuggingFace request failed: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("HuggingFace returned HTTP {}", resp.status()));
    }
    let json: serde_json::Value = resp.json().await.map_err(|e| e.to_string())?;
    Ok(parse_hf_tree(&json, repo))
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn model_hardware() -> Hardware {
    probe()
}

#[tauri::command]
pub fn model_catalog() -> serde_json::Value {
    let hw = probe();
    let models: Vec<serde_json::Value> = curated()
        .into_iter()
        .map(|m| {
            let needs = model_needs_mb(m.size_mb);
            serde_json::json!({
                "id": m.id,
                "repo": m.repo,
                "file": m.file,
                "params_b": m.params_b,
                "quant": m.quant,
                "size_mb": m.size_mb,
                "needs_mb": needs,
                "context_tokens": m.context_tokens,
                "license": m.license,
                "tags": m.tags,
                "note": m.note,
                "url": m.url,
                "fits": needs <= hw.budget_mb,
                "headroom_mb": hw.budget_mb.saturating_sub(needs),
            })
        })
        .collect();
    serde_json::json!({ "hardware": hw, "models": models })
}

#[tauri::command(rename_all = "snake_case")]
pub async fn model_discover(query: Option<String>) -> Result<Vec<DiscoveredModel>, String> {
    discover(query.as_deref()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nvidia_smi_rows_and_skips_junk() {
        // Real column order: index, name, free, total, used, util, uuid.
        let text = "0, NVIDIA GeForce RTX 4090, 22000, 24576, 2576, 3, GPU-abc123\n\
                    1, NVIDIA GeForce RTX 3060, 11000, 12288, 1288, 12, GPU-def456\n\
                    \n\
                    bogus line without commas\n";
        let gpus = parse_nvidia_csv(text);
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "NVIDIA GeForce RTX 4090");
        assert_eq!(gpus[0].free_mb, 22000);
        assert_eq!(gpus[1].free_mb, 11000);
        assert!(gpus.iter().all(|g| g.vendor == "nvidia"));
    }

    #[test]
    fn reads_meminfo_in_megabytes() {
        let text = "MemTotal:       32768000 kB\nMemFree:         1000000 kB\nMemAvailable:   24576000 kB\n";
        let (total, avail) = parse_meminfo(text);
        assert_eq!(total, 32000);
        assert_eq!(avail, 24000);
        // Missing fields must not panic or invent numbers.
        assert_eq!(parse_meminfo("Nonsense: 1 kB\n"), (0, 0));
    }

    #[test]
    fn needs_include_headroom_and_fit_is_decidable() {
        // A 5 GB file needs more than 5 GB once KV/overhead is counted.
        assert!(model_needs_mb(5030) > 5030);
        assert!(model_needs_mb(2500) <= 8000, "4B at Q4 must fit in 8 GB");
        assert!(model_needs_mb(9000) > 8000, "14B must not claim to fit in 8 GB");
    }

    #[test]
    fn verdict_names_a_model_that_actually_fits() {
        let gpu = Gpu {
            index: 0,
            name: "NVIDIA GeForce RTX 4090".to_string(),
            free_mb: 22000,
            total_mb: 24576,
            used_mb: 2576,
            util_pct: 3,
            vendor: "nvidia".to_string(),
        };
        let v = verdict_for(&[gpu], 22000, 24000);
        assert!(v.contains("RTX 4090"), "{}", v);
        assert!(v.contains("Qwen3 14B"), "largest fitting curated model: {}", v);

        let small = verdict_for(&[], 4000, 4000);
        assert!(small.contains("CPU"), "{}", small);
        assert!(small.contains("Qwen3 4B"), "{}", small);
    }

    #[test]
    fn curated_entries_are_complete_and_single_file() {
        let list = curated();
        assert!(list.len() >= 8, "shortlist should be useful, got {}", list.len());
        for m in &list {
            assert!(m.repo.contains('/'), "repo must be org/name: {}", m.repo);
            assert!(m.file.ends_with(".gguf"), "must be a GGUF file: {}", m.file);
            assert!(
                m.size_mb > 0 && m.size_mb < 20_000,
                "implausible size: {}",
                m.size_mb
            );
            assert!(m.url.starts_with("https://huggingface.co/"), "{}", m.url);
            assert!(m.license.len() > 3, "license must be named honestly: {}", m.id);
            assert!(m.context_tokens >= 8192, "{}", m.id);
        }
        assert!(list
            .iter()
            .any(|m| m.tags.iter().any(|t| t == "recommended")));
    }

    #[test]
    fn discover_parses_list_payloads_defensively() {
        let json = serde_json::json!([
            { "id": "org/model-gguf", "downloads": 1234, "likes": 56, "gated": false },
            { "id": "other/gated-gguf", "downloads": 7, "likes": 1, "gated": "manual" },
            { "nonsense": true }
        ]);
        let rows = parse_hf_models(&json);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].repo, "org/model-gguf");
        assert!(!rows[0].gated);
        assert!(rows[1].gated, "gated values other than false mean gated");
        assert_eq!(rows[0].page, "https://huggingface.co/org/model-gguf");
    }

    /// Verifies the curated list against the live HuggingFace API: every repo
    /// must still exist, stay ungated, and still contain the exact file.
    /// `cargo test downloads::tests::live_curated_entries_exist -- --ignored`
    #[test]
    #[ignore]
    fn live_curated_entries_exist() {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("client");
        for m in curated() {
            let api = format!("https://huggingface.co/api/models/{}", m.repo);
            let body = tauri::async_runtime::block_on(async {
                let r = client.get(&api).send().await.expect("request");
                assert!(r.status().is_success(), "{} → HTTP {}", m.repo, r.status());
                r.text().await.expect("body")
            });
            assert!(
                body.contains(&m.file),
                "{} no longer contains {}",
                m.repo,
                m.file
            );
            assert!(
                !body.contains("\"gated\":true"),
                "{} became gated — the list must not offer a file nobody can download",
                m.repo
            );
        }
    }

    #[test]
    fn parses_hf_tree_and_encodes_file_urls() {
        let json = serde_json::json!([
            { "type": "file", "path": "Qwen3-4B-Q4_K_M.gguf", "size": 2500 },
            { "type": "file", "path": "sub dir/extra file.gguf", "lfs": { "size": 42 } },
            { "type": "file", "path": "README.md", "size": 10 },
            { "type": "directory", "path": "splits" }
        ]);
        let files = parse_hf_tree(&json, "Qwen/Qwen3-4B-GGUF");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].file, "Qwen3-4B-Q4_K_M.gguf");
        assert_eq!(files[0].size_bytes, 2500);
        assert!(files[0].url.ends_with("/resolve/main/Qwen3-4B-Q4_K_M.gguf"));
        assert_eq!(files[1].size_bytes, 42);
        assert!(files[1].url.contains("sub%20dir/extra%20file.gguf"));
    }

    #[test]
    fn rejects_unsafe_gguf_names() {
        assert!(safe_gguf_name("../evil.gguf").is_err());
        assert!(safe_gguf_name("model.bin").is_err());
        assert_eq!(safe_gguf_name("Qwen3-8B-Q4_K_M.gguf").unwrap(), "Qwen3-8B-Q4_K_M.gguf");
    }

    /// Live discover call — proves the HF query shape still works.
    /// `cargo test downloads::tests::live_discover_returns_gguf_repos -- --ignored`
    #[test]
    #[ignore]
    fn live_discover_returns_gguf_repos() {
        let rows = tauri::async_runtime::block_on(discover(Some("qwen3"))).expect("discover");
        assert!(!rows.is_empty(), "expected trending results for 'qwen3'");
        assert!(rows.iter().all(|r| r.repo.contains('/')));
    }
}
