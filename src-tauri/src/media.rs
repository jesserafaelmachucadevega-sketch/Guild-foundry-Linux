// SPDX-License-Identifier: Apache-2.0
// Image generation for every model — local or frontier — through one API.
//
// The agent calls `media.generate_image` with a prompt; this module calls the
// Fal API (default model FLUX 2 Dev, ~$0.025/image), downloads the result, and
// saves it under the app-data `media/` directory. The tool result carries the
// saved file path; the frontend renders it with `convertFileSrc`.
//
// The Fal API key lives in the OS keyring under FAL_KEYRING_KEY — it never
// enters the database or the model context. Set it in Connections > Image
// generation. Default model is overridable via the `media.image_model`
// setting; the tool arg wins over the setting.

use std::time::Duration;

use tauri::Manager;

pub const FAL_KEYRING_KEY: &str = "gfa-media-fal-key";
pub const DEFAULT_MODEL: &str = "fal-ai/flux-2-dev";
pub const DEFAULT_VIDEO_MODEL: &str = "fal-ai/wan/v2.7/text-to-video";

/// OpenRouter's dedicated image API (POST /api/v1/images). When the user has
/// an OpenRouter provider key stored, image generation prefers this path —
/// it reuses their existing OpenRouter balance, returns base64 bytes directly
/// (no download step), and reports the exact per-image cost. Fal stays as the
/// automatic fallback, and remains the only video backend.
pub const OPENROUTER_IMAGE_MODEL_KEY: &str = "media.openrouter_image_model";
pub const DEFAULT_OPENROUTER_IMAGE_MODEL: &str = "openai/gpt-image-2";
const OPENROUTER_IMAGES_URL: &str = "https://openrouter.ai/api/v1/images";

/// Honest, actionable mapping of OpenRouter image-API failures.
pub fn openrouter_image_error(status: u16, body: &str) -> String {
    let snippet: String = body.chars().take(300).collect();
    match status {
        401 => "OpenRouter rejected the key (401) — check the OpenRouter provider in the Model & API Hub".to_string(),
        402 => "OpenRouter says the balance is below the $1 minimum the image API requires — top up and retry".to_string(),
        429 => "OpenRouter rate-limited the image request (429) — wait a moment and retry".to_string(),
        s => format!("OpenRouter image API error ({}): {}", s, snippet.trim()),
    }
}

/// Image bytes (base64), file extension, and reported cost from a buffered
/// OpenRouter image response: `{data:[{b64_json, media_type}], usage:{cost}}`.
pub fn parse_openrouter_image(res: &serde_json::Value) -> Result<(String, String, Option<f64>), String> {
    let first = res
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|a| a.first())
        .ok_or_else(|| "OpenRouter returned no image data".to_string())?;
    let b64 = first
        .get("b64_json")
        .and_then(|b| b.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "OpenRouter response had no b64_json image".to_string())?;
    let ext = match first.get("media_type").and_then(|m| m.as_str()) {
        Some("image/jpeg") => "jpg",
        Some("image/webp") => "webp",
        _ => "png",
    };
    let cost = res
        .get("usage")
        .and_then(|u| u.get("cost"))
        .and_then(|c| c.as_f64());
    Ok((b64.to_string(), ext.to_string(), cost))
}

#[cfg(test)]
mod openrouter_image_tests {
    use super::*;

    #[test]
    fn parses_buffered_image_response() {
        let res = serde_json::json!({
            "data": [{ "b64_json": "iVBORw0KGgoAAA", "media_type": "image/png" }],
            "usage": { "cost": 0.0123 }
        });
        let (b64, ext, cost) = parse_openrouter_image(&res).expect("parse");
        assert_eq!(b64, "iVBORw0KGgoAAA");
        assert_eq!(ext, "png");
        assert_eq!(cost, Some(0.0123));

        let jpeg = serde_json::json!({
            "data": [{ "b64_json": "AAAA", "media_type": "image/jpeg" }]
        });
        let (_, ext, cost) = parse_openrouter_image(&jpeg).expect("parse");
        assert_eq!(ext, "jpg");
        assert!(cost.is_none());

        let empty = serde_json::json!({ "data": [] });
        assert!(parse_openrouter_image(&empty).is_err());
        let missing = serde_json::json!({ "data": [{ "media_type": "image/png" }] });
        assert!(parse_openrouter_image(&missing).is_err());
    }

    #[test]
    fn error_mapping_names_the_real_problem() {
        assert!(openrouter_image_error(401, "").contains("rejected the key"));
        assert!(openrouter_image_error(402, "").contains("$1 minimum"));
        assert!(openrouter_image_error(429, "").contains("rate-limited"));
        assert!(openrouter_image_error(500, "boom").contains("HTTP") == false);
        assert!(openrouter_image_error(500, "boom").contains("500"));
        assert!(openrouter_image_error(500, "boom").contains("boom"));
    }
}

/// fal.run model ids we officially support in the UI picker.
pub const KNOWN_MODELS: &[(&str, &str)] = &[
    ("fal-ai/flux-2-dev", "~$0.025/image — best quality per dollar"),
    ("fal-ai/flux-2-pro", "~$0.05/image — highest quality"),
    ("fal-ai/stable-diffusion-xl", "~$0.003/image — cheapest drafts"),
];

/// fal.ai video endpoint ids for the UI picker.
pub const KNOWN_VIDEO_MODELS: &[(&str, &str)] = &[
    ("fal-ai/wan/v2.7/text-to-video", "~$0.05/sec — budget, fast"),
    ("fal-ai/veo3.1", "premium — native audio, top quality"),
    ("fal-ai/kling-video/v3/pro/text-to-video", "premium — native audio, camera control"),
];

pub const DEFAULT_STT_MODEL: &str = "fal-ai/whisper";
/// Kokoro — natural human-sounding TTS (no robotic browser voice).
/// Per-language endpoints; ES/FR take `prompt` instead of `text`.
pub const TTS_ENDPOINTS: &[(&str, &str)] = &[
    ("en", "fal-ai/kokoro/american-english"),
    ("es", "fal-ai/kokoro/spanish"),
    ("fr", "fal-ai/kokoro/french"),
];

fn tts_endpoint_for(language: &str, voice: Option<&str>) -> (&'static str, &'static str) {
    match language {
        "es" => ("fal-ai/kokoro/spanish", "prompt"),
        "fr" => ("fal-ai/kokoro/french", "prompt"),
        _ => {
            // British voices live on the British endpoint.
            let v = voice.unwrap_or("");
            if v.starts_with("bf_") || v.starts_with("bm_") {
                ("fal-ai/kokoro/british-english", "text")
            } else {
                ("fal-ai/kokoro/american-english", "text")
            }
        }
    }
}

/// Strict Fal model id validation: `owner/name[/...]`, ASCII alphanumerics
/// plus `-_. /`, no traversal, no whitespace, no query/fragment.
fn validate_model_id(model: &str) -> Result<String, String> {
    let m = model.trim();
    if m.is_empty() || m.len() > 120 {
        return Err("invalid model id".to_string());
    }
    if m.contains("..") || m.chars().any(|c| c.is_whitespace()) {
        return Err("invalid model id".to_string());
    }
    if !m.contains('/') {
        return Err("invalid model id".to_string());
    }
    if !m.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/')) {
        return Err("invalid model id".to_string());
    }
    if m.starts_with('-') || m.starts_with('/') || m.ends_with('/') || m.contains("//") {
        return Err("invalid model id".to_string());
    }
    Ok(m.to_string())
}

/// Audio paths for model-driven transcription must be real audio files and
/// must not point at credential/system locations. The mic flow writes under
/// app-data media/ or temp; anything under ~/.ssh, ~/.gnupg, ~/.config,
/// /etc, or without an audio extension is refused.
fn validate_audio_path(p: &str) -> Result<std::path::PathBuf, String> {
    let canon = std::fs::canonicalize(p).map_err(|_| format!("audio file not found: {}", p))?;
    if !canon.is_file() {
        return Err(format!("audio file not found: {}", p));
    }
    let low = canon.to_string_lossy().to_lowercase();
    if low.contains("/.ssh/") || low.ends_with("/.ssh")
        || low.contains("/.gnupg/") || low.ends_with("/.gnupg")
        || low.starts_with("/etc/") || low == "/etc"
        || low.contains("/.config/")
    {
        return Err("audio_path must not point at credentials or system config".to_string());
    }
    let ok_ext = matches!(
        canon.extension().and_then(|e| e.to_str()).map(|s| s.to_lowercase()).as_deref(),
        Some("mp3") | Some("wav") | Some("m4a") | Some("ogg") | Some("webm") | Some("flac") | Some("mp4")
    );
    if !ok_ext {
        return Err("audio_path must be an audio file (mp3/wav/m4a/ogg/webm/flac)".to_string());
    }
    Ok(canon)
}

/// Upload a local file to Fal storage; returns the public file URL.
/// Two-step flow: initiate → PUT bytes to the upload URL.
async fn fal_upload(
    client: &reqwest::Client,
    key: &str,
    path: &std::path::Path,
    content_type: &str,
) -> Result<String, String> {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload.bin");
    let init: serde_json::Value = post_json(
        client,
        "https://rest.alpha.fal.ai/storage/upload/initiate",
        key,
        &serde_json::json!({ "file_name": file_name, "content_type": content_type }),
    )
    .await?;
    let upload_url = init
        .get("upload_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Fal upload initiate returned no upload_url".to_string())?;
    let file_url = init
        .get("file_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "Fal upload initiate returned no file_url".to_string())?
        .to_string();
    let bytes = std::fs::read(path).map_err(|e| format!("read failed: {}", e))?;
    let resp = client
        .put(upload_url)
        .header("Content-Type", content_type)
        .body(bytes)
        .send()
        .await
        .map_err(|e| format!("Fal upload failed: {}", e))?;
    if !resp.status().is_success() {
        return Err(format!("Fal upload error: {}", resp.status()));
    }
    Ok(file_url)
}

fn fal_key() -> Result<String, String> {
    crate::secrets::secret_get(FAL_KEYRING_KEY.to_string())?
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            "No Fal API key configured. Add one under Connections > Media generation.".to_string()
        })
}

/// Speech-to-text via Fal Whisper. Accepts a public audio URL or a local file
/// path (uploaded to Fal storage first). 99+ languages, auto-detected.
pub fn transcribe(
    audio_url: Option<&str>,
    audio_path: Option<&str>,
    language: Option<&str>,
    task: Option<&str>,
) -> Result<serde_json::Value, String> {
    let key = fal_key()?;
    let task = task.unwrap_or("transcribe");
    if task != "transcribe" && task != "translate" {
        return Err("task must be transcribe or translate".to_string());
    }

    tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;

        let url = match (audio_url, audio_path) {
            (Some(u), _) if !u.trim().is_empty() => u.trim().to_string(),
            (_, Some(p)) => {
                let canon = validate_audio_path(p)?;
                let path = canon.as_path();
                let ct = match path.extension().and_then(|e| e.to_str()) {
                    Some("mp3") => "audio/mpeg",
                    Some("wav") => "audio/wav",
                    Some("m4a") => "audio/mp4",
                    Some("ogg") => "audio/ogg",
                    _ => "audio/webm",
                };
                fal_upload(&client, &key, path, ct).await?
            }
            _ => return Err("provide audio_url or audio_path".to_string()),
        };

        let mut body = serde_json::json!({
            "audio_url": url,
            "task": task,
            "chunk_level": "segment",
        });
        if let Some(l) = language {
            body["language"] = serde_json::json!(l);
        }
        let res = post_json(
            &client,
            &format!("https://fal.run/{}", DEFAULT_STT_MODEL),
            &key,
            &body,
        )
        .await?;
        Ok(serde_json::json!({
            "text": res.get("text").cloned().unwrap_or(serde_json::Value::Null),
            "chunks": res.get("chunks").cloned().unwrap_or(serde_json::Value::Null),
            "languages": res.get("inferred_languages").cloned().unwrap_or(serde_json::Value::Null),
        }))
    })
}

/// Text-to-speech via Fal Kokoro. Language-aware: en/es/fr route to the
/// matching endpoint (more languages are one line in TTS_ENDPOINTS).
/// Returns the saved local MP3 path; the harness plays it.
pub fn speak(
    app: &tauri::AppHandle,
    text: &str,
    voice: Option<&str>,
    language: Option<&str>,
) -> Result<serde_json::Value, String> {
    if text.trim().is_empty() {
        return Err("text must not be empty".to_string());
    }
    if text.len() > 5000 {
        return Err("text too long for one call (max 5000 chars)".to_string());
    }
    // Local-first: Kokoro speaks fully offline when it is ready; cloud TTS is
    // the fallback. `media.tts_prefer_local = false` forces cloud.
    let prefer_local: bool =
        crate::settings::settings_get(app.clone(), "media.tts_prefer_local".to_string())
            .ok()
            .flatten()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

    // Tool arg wins; then settings; then defaults.
    let setting_voice: Option<String> =
        crate::settings::settings_get(app.clone(), "media.tts_voice".to_string())
            .ok()
            .flatten()
            .and_then(|v| v.as_str().map(|s| s.to_string()));
    let setting_lang: Option<String> =
        crate::settings::settings_get(app.clone(), "media.tts_language".to_string())
            .ok()
            .flatten()
            .and_then(|v| v.as_str().map(|s| s.to_string()));
    let voice = voice
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .or(setting_voice)
        .filter(|s| !s.trim().is_empty());
    let language = language
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .or(setting_lang)
        .unwrap_or_else(|| "en".to_string());
    let mut local_error: Option<String> = None;
    if prefer_local {
        match crate::localvoice::synthesize(app, text, voice.as_deref()) {
            Ok(v) => return Ok(v),
            Err(e) => local_error = Some(e),
        }
    }
    let key = match fal_key() {
        Ok(k) => k,
        Err(e) => {
            return Err(match &local_error {
                Some(le) => format!(
                    "offline voice is not usable yet ({}) and no cloud voice key is configured ({})",
                    le, e
                ),
                None => e,
            });
        }
    };
    let (endpoint, text_field) = tts_endpoint_for(&language, voice.as_deref());

    let result = tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;

        let mut body = serde_json::json!({});
        body[text_field] = serde_json::json!(text);
        if let Some(v) = voice.as_deref() {
            body["voice"] = serde_json::json!(v);
        }
        let res = post_json(
            &client,
            &format!("https://fal.run/{}", endpoint),
            &key,
            &body,
        )
        .await?;
        let audio_url = res
            .get("audio")
            .and_then(|a| a.get("url"))
            .and_then(|u| u.as_str())
            .ok_or_else(|| "Fal TTS returned no audio URL".to_string())?
            .to_string();

        let bytes = client
            .get(&audio_url)
            .send()
            .await
            .map_err(|e| format!("audio download failed: {}", e))?
            .bytes()
            .await
            .map_err(|e| format!("audio read failed: {}", e))?;

        let dir = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("media");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let fname = format!("tts-{}.mp3", chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"));
        let path = dir.join(&fname);
        std::fs::write(&path, &bytes).map_err(|e| format!("save failed: {}", e))?;

        Ok(serde_json::json!({
            "path": path.to_string_lossy(),
            "url": audio_url,
            "chars": text.len(),
        }))
    });
    match result {
        Ok(v) => Ok(v),
        Err(e) => Err(match &local_error {
            Some(le) => format!("{} (offline voice was also unavailable: {})", e, le),
            None => e,
        }),
    }
}

/// Frontend mic flow: base64 audio from MediaRecorder → temp file → transcribe.
/// Returns the transcript text directly (not a tool call).
#[tauri::command(rename_all = "snake_case")]
pub async fn media_transcribe_mic(
    app: tauri::AppHandle,
    audio_base64: String,
    content_type: String,
    language: Option<String>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        media_transcribe_mic_blocking(app, audio_base64, content_type, language)
    })
    .await
    .map_err(|e| format!("transcription task failed: {}", e))?
}

fn media_transcribe_mic_blocking(
    app: tauri::AppHandle,
    audio_base64: String,
    content_type: String,
    language: Option<String>,
) -> Result<String, String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(audio_base64.trim())
        .map_err(|e| format!("bad base64 audio: {}", e))?;
    if bytes.is_empty() || bytes.len() > 25 * 1024 * 1024 {
        return Err("audio must be 1 byte–25 MB".to_string());
    }
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("media")
        .join("mic");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ext = match content_type.as_str() {
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        _ => "webm",
    };
    let path = dir.join(format!(
        "mic-{}.{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"),
        ext
    ));
    std::fs::write(&path, &bytes).map_err(|e| format!("save failed: {}", e))?;
    // Cleanup must happen on BOTH paths. The previous `?` here leaked one
    // recording file per failed transcription into app-data/media/mic.
    let out = transcribe(None, Some(&path.to_string_lossy()), language.as_deref(), None);
    let _ = std::fs::remove_file(&path);
    out?.get("text")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "transcription returned no text".to_string())
}

/// Frontend "read aloud" flow: text → speech → local path for playback.
#[tauri::command]
pub async fn media_speak_text(
    app: tauri::AppHandle,
    text: String,
    voice: Option<String>,
    language: Option<String>,
) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let out = speak(&app, &text, voice.as_deref(), language.as_deref())?;
        out.get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| "TTS returned no path".to_string())
    })
    .await
    .map_err(|e| format!("speech task failed: {}", e))?
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    key: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let resp = client
        .post(url)
        .header("Authorization", format!("Key {}", key))
        .json(body)
        .send()
        .await
        .map_err(|e| format!("Fal request failed: {}", e))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("Fal read failed: {}", e))?;
    if !status.is_success() {
        return Err(format!("Fal API error {}: {}", status, truncate(&text, 300)));
    }
    serde_json::from_str(&text).map_err(|e| format!("Fal bad JSON: {}", e))
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut end = n;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &s[..end])
    }
}

/// Image generation, backend-aware: OpenRouter first when the user has an
/// OpenRouter provider key (their balance, exact cost reporting, base64 in
/// the response), Fal otherwise or as the automatic fallback. An explicit
/// `fal-ai/*` model argument always selects Fal.
pub fn generate_image(
    app: &tauri::AppHandle,
    prompt: &str,
    model_arg: Option<&str>,
    image_size_arg: Option<&str>,
) -> Result<serde_json::Value, String> {
    if prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    let model_arg = model_arg.map(str::trim).filter(|m| !m.is_empty());
    let explicit_fal = model_arg.map(|m| m.starts_with("fal-ai/")).unwrap_or(false);

    if !explicit_fal {
        if let Some(or_key) = crate::providers::openrouter_provider_key(app) {
            let setting_model: Option<String> =
                crate::settings::settings_get(app.clone(), OPENROUTER_IMAGE_MODEL_KEY.to_string())
                    .ok()
                    .flatten()
                    .and_then(|v| v.as_str().map(|s| s.to_string()))
                    .filter(|s| !s.trim().is_empty());
            let or_model = model_arg
                .map(|s| s.to_string())
                .or(setting_model)
                .unwrap_or_else(|| DEFAULT_OPENROUTER_IMAGE_MODEL.to_string());
            match openrouter_generate_image(app, &or_key, prompt, &or_model) {
                Ok(v) => return Ok(v),
                Err(or_err) => {
                    return fal_generate_image(app, prompt, None, image_size_arg).map_err(|fal_err| {
                        format!(
                            "OpenRouter image generation failed ({}) and Fal failed too ({})",
                            or_err, fal_err
                        )
                    });
                }
            }
        }
    }
    fal_generate_image(app, prompt, model_arg, image_size_arg)
}

/// OpenRouter buffered image generation. Saves the decoded bytes locally and
/// records the reported per-image cost in the usage ledger.
fn openrouter_generate_image(
    app: &tauri::AppHandle,
    key: &str,
    prompt: &str,
    model: &str,
) -> Result<serde_json::Value, String> {
    use base64::Engine as _;
    let out = tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;
        let resp = client
            .post(OPENROUTER_IMAGES_URL)
            .bearer_auth(key)
            .json(&serde_json::json!({ "model": model, "prompt": prompt }))
            .send()
            .await
            .map_err(|e| format!("OpenRouter request failed: {}", e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(openrouter_image_error(status, &text));
        }
        let res: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| format!("OpenRouter returned invalid JSON: {}", e))?;
        let (b64, ext, cost) = parse_openrouter_image(&res)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.trim())
            .map_err(|e| format!("image decode failed: {}", e))?;
        if bytes.is_empty() {
            return Err("OpenRouter returned zero image bytes".to_string());
        }

        let dir = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("media");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!(
            "img-{}.{}",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"),
            ext
        ));
        std::fs::write(&path, &bytes).map_err(|e| format!("save failed: {}", e))?;

        // The API reports the exact cost of this image; ledger it.
        if let Some(c) = cost {
            crate::cost::record_cost(app, "openrouter", model, c);
        }

        Ok::<serde_json::Value, String>(serde_json::json!({
            "path": path.to_string_lossy(),
            "model": model,
            "provider": "openrouter",
            "cost_usd": cost,
            "bytes": bytes.len(),
        }))
    })?;
    Ok(out)
}

/// The original Fal path, kept intact as the fallback (and the explicit
/// choice when a `fal-ai/*` model is named).
fn fal_generate_image(
    app: &tauri::AppHandle,
    prompt: &str,
    model_arg: Option<&str>,
    image_size_arg: Option<&str>,
) -> Result<serde_json::Value, String> {
    if prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    let key = crate::secrets::secret_get(FAL_KEYRING_KEY.to_string())?
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            "No Fal API key configured. Add one under Connections > Image generation.".to_string()
        })?;

    // Tool arg wins; then the media.image_model setting; then the default.
    let setting_model: Option<String> = crate::settings::settings_get(app.clone(), "media.image_model".to_string())
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    let model = validate_model_id(
        &model_arg
            .map(|s| s.to_string())
            .or(setting_model)
            .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
    )?;
    let image_size = image_size_arg.unwrap_or("square_hd");

    let out = tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(180))
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;
        let endpoint = format!("https://fal.run/{}", model.trim());
        let body = serde_json::json!({ "prompt": prompt, "image_size": image_size });
        let res = post_json(&client, &endpoint, &key, &body).await?;

        let img_url = res
            .get("images")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|o| o.get("url"))
            .and_then(|u| u.as_str())
            .ok_or_else(|| "Fal returned no image URL".to_string())?
            .to_string();
        let seed = res.get("seed").cloned().unwrap_or(serde_json::Value::Null);

        // Download the bytes and save locally so the result survives URL expiry.
        let bytes = client
            .get(&img_url)
            .send()
            .await
            .map_err(|e| format!("image download failed: {}", e))?
            .bytes()
            .await
            .map_err(|e| format!("image read failed: {}", e))?;

        let dir = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("media");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let fname = format!(
            "img-{}.jpg",
            chrono::Utc::now().format("%Y%m%dT%H%M%S%3f")
        );
        let path = dir.join(&fname);
        std::fs::write(&path, &bytes).map_err(|e| format!("save failed: {}", e))?;

        Ok::<serde_json::Value, String>(serde_json::json!({
            "path": path.to_string_lossy(),
            "url": img_url,
            "model": model,
            "seed": seed,
            "bytes": bytes.len(),
        }))
    })?;

    Ok(out)
}

/// Generate a short video clip via the Fal queue API.
///
/// Video takes minutes, so unlike images this uses the async queue:
/// submit → poll status → fetch result → download → save locally.
/// Costs are per-second (roughly $0.05/sec budget to $0.30+/sec premium),
/// so the tool description warns the model to confirm duration with the user.
pub fn generate_video(
    app: &tauri::AppHandle,
    prompt: &str,
    model_arg: Option<&str>,
    duration_secs: Option<u64>,
    aspect_ratio_arg: Option<&str>,
) -> Result<serde_json::Value, String> {
    if prompt.trim().is_empty() {
        return Err("prompt must not be empty".to_string());
    }
    let key = crate::secrets::secret_get(FAL_KEYRING_KEY.to_string())?
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            "No Fal API key configured. Add one under Connections > Media generation.".to_string()
        })?;

    let setting_model: Option<String> = crate::settings::settings_get(app.clone(), "media.video_model".to_string())
        .ok()
        .flatten()
        .and_then(|v| v.as_str().map(|s| s.to_string()));
    let model = validate_model_id(
        &model_arg
            .map(|s| s.to_string())
            .or(setting_model)
            .unwrap_or_else(|| DEFAULT_VIDEO_MODEL.to_string()),
    )?;
    let duration_secs = duration_secs.unwrap_or(5).clamp(3, 15);
    let aspect_ratio = aspect_ratio_arg.unwrap_or("16:9");

    let out = tauri::async_runtime::block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| format!("HTTP client failed: {}", e))?;

        // 1. Submit to the queue.
        let submit_url = format!("https://queue.fal.run/{}", model.trim());
        let body = serde_json::json!({
            "prompt": prompt,
            "duration": format!("{}s", duration_secs),
            "aspect_ratio": aspect_ratio,
        });
        let submit: serde_json::Value = post_json(&client, &submit_url, &key, &body).await?;
        let request_id = submit
            .get("request_id")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "Fal queue returned no request_id".to_string())?
            .to_string();

        // 2. Poll until done (video takes minutes; poll every 5s, up to 12 min).
        let status_url = format!("{}/requests/{}/status", submit_url, request_id);
        let deadline = std::time::Instant::now() + Duration::from_secs(720);
        loop {
            if std::time::Instant::now() > deadline {
                return Err(format!(
                    "video generation timed out after 12 minutes (request {})",
                    request_id
                ));
            }
            // Status endpoint: GET per docs, but some deployments 405 — fall back to POST.
            let stext = {
                let get = client
                    .get(&status_url)
                    .header("Authorization", format!("Key {}", key))
                    .send()
                    .await;
                let use_post = matches!(&get, Ok(r) if r.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED);
                if use_post {
                    client
                        .post(&status_url)
                        .header("Authorization", format!("Key {}", key))
                        .json(&serde_json::json!({}))
                        .send()
                        .await
                        .map_err(|e| format!("Fal status failed: {}", e))?
                        .text()
                        .await
                        .map_err(|e| format!("Fal read failed: {}", e))?
                } else {
                    get.map_err(|e| format!("Fal status failed: {}", e))?
                        .text()
                        .await
                        .map_err(|e| format!("Fal read failed: {}", e))?
                }
            };
            let status: serde_json::Value =
                serde_json::from_str(&stext).map_err(|e| format!("Fal bad JSON: {}", e))?;
            let st = status.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if st == "COMPLETED" {
                break;
            }
            if st == "FAILED" {
                return Err(format!(
                    "video generation failed: {}",
                    truncate(&status.to_string(), 300)
                ));
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }

        // 3. Fetch the result.
        let result_url = format!("{}/requests/{}", submit_url, request_id);
        let resp = client
            .get(&result_url)
            .header("Authorization", format!("Key {}", key))
            .send()
            .await
            .map_err(|e| format!("Fal result failed: {}", e))?;
        let rtext = resp.text().await.map_err(|e| format!("Fal read failed: {}", e))?;
        let result: serde_json::Value =
            serde_json::from_str(&rtext).map_err(|e| format!("Fal bad JSON: {}", e))?;
        let vid_url = result
            .get("video")
            .and_then(|v| v.get("url"))
            .and_then(|u| u.as_str())
            .ok_or_else(|| "Fal returned no video URL".to_string())?
            .to_string();

        // 4. Download and save locally.
        let bytes = client
            .get(&vid_url)
            .send()
            .await
            .map_err(|e| format!("video download failed: {}", e))?
            .bytes()
            .await
            .map_err(|e| format!("video read failed: {}", e))?;

        let dir = app
            .path()
            .app_data_dir()
            .map_err(|e| e.to_string())?
            .join("media");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let fname = format!("vid-{}.mp4", chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"));
        let path = dir.join(&fname);
        std::fs::write(&path, &bytes).map_err(|e| format!("save failed: {}", e))?;

        Ok::<serde_json::Value, String>(serde_json::json!({
            "path": path.to_string_lossy(),
            "url": vid_url,
            "model": model,
            "duration_secs": duration_secs,
            "bytes": bytes.len(),
        }))
    })?;

    Ok(out)
}
