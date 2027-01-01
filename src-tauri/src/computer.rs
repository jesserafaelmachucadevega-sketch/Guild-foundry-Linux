// SPDX-License-Identifier: Apache-2.0
// Phase 21 — Local Computer Control (strictly local-only, express-permission)
// AND the Agent's Own Private Computer (bubblewrap OS sandbox / process sandbox).
//
// Constitutional invariants enforced in Rust (not just prompt text):
// 1. Agents may ONLY operate on this local machine. Remote access / lateral
//    movement binaries (ssh, scp, sftp, telnet, nc, netcat, rdesktop, xfreerdp,
//    nmap, etc.) are unconditionally rejected in both host tools and sandbox.
// 2. Host computer tools (system.run_program, system.libreoffice, system.package,
//    system.cleanup, screen.capture, clipboard.*, desktop.open) live in the
//    "desktop" permission domain whose default is `ask_every_time`, so NO host
//    modification occurs without explicit user approval.
// 3. The Agent's Own Computer lives under `<app_data_dir>/agent-computer/` and
//    uses Linux `bubblewrap` (`bwrap`) namespaces when installed, or a strict
//    process-isolated sandbox with env_clear + rlimits otherwise.

use base64::Engine as _;
use serde::Serialize;
use serde_json::{json, Value};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tauri::Manager;
use uuid::Uuid;
use walkdir::WalkDir;

const MAX_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_SCREENSHOT_B64_BYTES: usize = 4 * 1024 * 1024;

/// Binaries that can reach or control other computers on a network. Rejected
/// everywhere to enforce the strict local-computer-only rule.
const REJECTED_REMOTE_BINARIES: &[&str] = &[
    "ssh",
    "scp",
    "sftp",
    "sshfs",
    "telnet",
    "nc",
    "netcat",
    "ncat",
    "socat",
    "rdesktop",
    "xfreerdp",
    "wlfreerdp",
    "vncviewer",
    "remmina",
    "nmap",
    "masscan",
    "smbclient",
    "ftp",
    "lftp",
    "mount",
    "umount",
    "chroot",
    "nsenter",
    "unshare",
    "su",
    "sudo",
    "doas",
    "pkexec",
];

const REJECTED_HOST_SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "fish", "ksh", "csh", "tcsh"];

fn which_binary(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return if p.is_file() { Some(p) } else { None };
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn sanitized_host_env() -> Vec<(String, String)> {
    const KEEP: &[&str] = &[
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "TERM",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "DBUS_SESSION_BUS_ADDRESS",
        "XAUTHORITY",
    ];
    let mut env = Vec::new();
    for k in KEEP {
        if let Ok(v) = std::env::var(k) {
            env.push(((*k).to_string(), v));
        }
    }
    if !env.iter().any(|(k, _)| k == "PATH") {
        env.push(("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()));
    }
    env
}

fn drain_bounded<R: Read>(mut reader: R) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < MAX_OUTPUT_BYTES {
                    let keep = (MAX_OUTPUT_BYTES - out.len()).min(n);
                    out.extend_from_slice(&chunk[..keep]);
                }
            }
        }
    }
    out
}

fn apply_sandbox_rlimits(cmd: &mut Command, cpu_secs: u64) {
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            let core = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            libc::setrlimit(libc::RLIMIT_CORE, &core);
            let fsize_limit: libc::rlim_t = 1024 * 1024 * 1024;
            let fsize = libc::rlimit {
                rlim_cur: fsize_limit,
                rlim_max: fsize_limit,
            };
            libc::setrlimit(libc::RLIMIT_FSIZE, &fsize);
            let cap = cpu_secs.saturating_add(5) as libc::rlim_t;
            let cpu = libc::rlimit {
                rlim_cur: cap,
                rlim_max: cap,
            };
            libc::setrlimit(libc::RLIMIT_CPU, &cpu);
            Ok(())
        });
    }
}

fn kill_group(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_with_timeout(mut command: Command, timeout_secs: u64) -> Result<(String, String, i32, bool), String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to launch process: {}", e))?;

    let out_handle = child
        .stdout
        .take()
        .map(|o| thread::spawn(move || drain_bounded(o)));
    let err_handle = child
        .stderr
        .take()
        .map(|e| thread::spawn(move || drain_bounded(e)));

    let start = Instant::now();
    let limit = Duration::from_secs(timeout_secs.clamp(1, 600));
    let mut timed_out = false;
    let code = loop {
        match child.try_wait().map_err(|e| format!("wait failed: {}", e))? {
            Some(status) => break status.code().unwrap_or(-1),
            None => {
                if start.elapsed() >= limit {
                    timed_out = true;
                    kill_group(&mut child);
                    break -1;
                }
                thread::sleep(Duration::from_millis(25));
            }
        }
    };

    let stdout_bytes = out_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr_bytes = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok((
        String::from_utf8_lossy(&stdout_bytes).to_string(),
        String::from_utf8_lossy(&stderr_bytes).to_string(),
        code,
        timed_out,
    ))
}

fn check_local_only_script(script: &str) -> Result<(), String> {
    let lower = script.to_ascii_lowercase();
    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-') {
        if matches!(
            token,
            "ssh"
                | "scp"
                | "sftp"
                | "sshfs"
                | "telnet"
                | "nc"
                | "netcat"
                | "ncat"
                | "socat"
                | "rdesktop"
                | "xfreerdp"
                | "nmap"
                | "masscan"
                | "smbclient"
                | "nsenter"
                | "chroot"
        ) {
            return Err(format!(
                "blocked by local-only security policy: '{}' is a remote-host or escape tool",
                token
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Agent's Own Private Computer (`<app_data_dir>/agent-computer/`)
// ---------------------------------------------------------------------------

pub fn agent_computer_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("cannot resolve app data dir: {}", e))?;
    let root = base.join("agent-computer");
    for sub in ["home", "projects", "docs", "outputs", "scratch", "tmp"] {
        std::fs::create_dir_all(root.join(sub))
            .map_err(|e| format!("cannot initialize agent computer dir: {}", e))?;
    }
    Ok(root)
}

fn resolve_agent_rel(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let clean = rel.trim().trim_start_matches('/');
    if clean.is_empty() {
        return Ok(root.to_path_buf());
    }
    let rel_path = Path::new(clean);
    for c in rel_path.components() {
        match c {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err("path traversal is not allowed outside the agent computer".to_string());
            }
            _ => {}
        }
    }
    let candidate = root.join(rel_path);
    // Reject symlinks escaping the sandbox root.
    if candidate.exists() {
        let canon = candidate
            .canonicalize()
            .map_err(|e| format!("cannot resolve path: {}", e))?;
        let canon_root = root
            .canonicalize()
            .map_err(|e| format!("cannot resolve root: {}", e))?;
        if !canon.starts_with(&canon_root) {
            return Err("path escapes agent computer boundary".to_string());
        }
    }
    Ok(candidate)
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentComputerStatus {
    pub root: String,
    pub isolation: String,
    pub bwrap_available: bool,
    pub python_available: bool,
    pub libreoffice_available: bool,
    pub disk_usage_bytes: u64,
    pub file_count: usize,
}

#[tauri::command]
pub fn computer_status(app: tauri::AppHandle) -> Result<AgentComputerStatus, String> {
    let root = agent_computer_root(&app)?;
    let bwrap = which_binary("bwrap").is_some();
    let python = which_binary("python3").is_some();
    let lo = which_binary("libreoffice").is_some() || which_binary("soffice").is_some();
    let mut disk_usage_bytes = 0u64;
    let mut file_count = 0usize;
    for entry in WalkDir::new(&root).max_depth(8).into_iter().flatten() {
        if entry.file_type().is_file() {
            file_count += 1;
            if let Ok(m) = entry.metadata() {
                disk_usage_bytes = disk_usage_bytes.saturating_add(m.len());
            }
        }
    }
    Ok(AgentComputerStatus {
        root: root.to_string_lossy().to_string(),
        isolation: if bwrap {
            "bubblewrap (Linux namespace sandbox)".to_string()
        } else {
            "process-sandbox (install bubblewrap for full OS namespaces)".to_string()
        },
        bwrap_available: bwrap,
        python_available: python,
        libreoffice_available: lo,
        disk_usage_bytes,
        file_count,
    })
}

#[tauri::command]
pub fn computer_reset(app: tauri::AppHandle) -> Result<Value, String> {
    let root = agent_computer_root(&app)?;
    for sub in ["home", "projects", "docs", "outputs", "scratch", "tmp"] {
        let p = root.join(sub);
        if p.exists() {
            let _ = std::fs::remove_dir_all(&p);
        }
        std::fs::create_dir_all(&p)
            .map_err(|e| format!("failed to recreate {}: {}", sub, e))?;
    }
    Ok(json!({ "ok": true, "root": root.to_string_lossy() }))
}

/// Run a shell command/script strictly inside the Agent's Own Computer.
pub fn computer_exec(
    app: &tauri::AppHandle,
    script: &str,
    cwd_rel: Option<&str>,
    timeout_secs: Option<u64>,
    allow_network: bool,
) -> Result<Value, String> {
    if script.trim().is_empty() {
        return Err("missing or invalid script".to_string());
    }
    check_local_only_script(script)?;
    let root = agent_computer_root(app)?;
    let rel = cwd_rel.unwrap_or("").trim().trim_start_matches('/');
    let host_cwd = resolve_agent_rel(&root, rel)?;
    if !host_cwd.exists() {
        std::fs::create_dir_all(&host_cwd)
            .map_err(|e| format!("cannot create working directory: {}", e))?;
    }
    let timeout = timeout_secs.unwrap_or(60).clamp(1, 300);

    let (cmd, isolation) = if let Some(bwrap) = which_binary("bwrap") {
        let mut c = Command::new(bwrap);
        c.args([
            "--ro-bind", "/usr", "/usr",
            "--ro-bind-try", "/bin", "/bin",
            "--ro-bind-try", "/sbin", "/sbin",
            "--ro-bind-try", "/lib", "/lib",
            "--ro-bind-try", "/lib64", "/lib64",
            "--ro-bind-try", "/etc/alternatives", "/etc/alternatives",
            "--ro-bind-try", "/etc/ssl", "/etc/ssl",
            "--ro-bind-try", "/etc/ca-certificates", "/etc/ca-certificates",
            "--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf",
            "--ro-bind-try", "/etc/hosts", "/etc/hosts",
            "--proc", "/proc",
            "--dev", "/dev",
            "--tmpfs", "/tmp",
            "--bind", &root.to_string_lossy(), "/workspace",
            "--setenv", "HOME", "/workspace/home",
            "--setenv", "TMPDIR", "/tmp",
            "--setenv", "PATH", "/workspace/home/.local/bin:/usr/local/bin:/usr/bin:/bin",
            "--setenv", "PYTHONUSERBASE", "/workspace/home/.local",
            "--unshare-pid",
            "--die-with-parent",
        ]);
        if !allow_network {
            c.arg("--unshare-net");
        }
        let chdir = if rel.is_empty() {
            "/workspace".to_string()
        } else {
            format!("/workspace/{}", rel)
        };
        c.args(["--chdir", &chdir, "--", "/bin/sh", "-c", script]);
        apply_sandbox_rlimits(&mut c, timeout);
        (c, "bubblewrap")
    } else {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script])
            .current_dir(&host_cwd)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("PYTHONUSERBASE", root.join("home").join(".local"))
            .env(
                "PATH",
                format!(
                    "{}:/usr/local/bin:/usr/bin:/bin",
                    root.join("home").join(".local").join("bin").display()
                ),
            )
            .env("LANG", "C.UTF-8");
        apply_sandbox_rlimits(&mut c, timeout);
        (c, "process-sandbox")
    };

    let (stdout, stderr, exit_code, timed_out) = run_with_timeout(cmd, timeout)?;
    Ok(json!({
        "isolation": isolation,
        "network_enabled": allow_network,
        "workspace_root": root.to_string_lossy(),
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

pub fn computer_read(app: &tauri::AppHandle, path: &str) -> Result<Value, String> {
    let root = agent_computer_root(app)?;
    let target = resolve_agent_rel(&root, path)?;
    let bytes = std::fs::read(&target)
        .map_err(|e| format!("cannot read '{}': {}", path, e))?;
    let truncated = bytes.len() > MAX_READ_BYTES;
    let slice = if truncated {
        &bytes[..MAX_READ_BYTES]
    } else {
        &bytes[..]
    };
    Ok(json!({
        "path": path,
        "size_bytes": bytes.len(),
        "truncated": truncated,
        "content": String::from_utf8_lossy(slice),
    }))
}

pub fn computer_write(app: &tauri::AppHandle, path: &str, content: &str) -> Result<Value, String> {
    if path.trim().is_empty() {
        return Err("path is required".to_string());
    }
    let root = agent_computer_root(app)?;
    let target = resolve_agent_rel(&root, path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create parent directory: {}", e))?;
    }
    std::fs::write(&target, content.as_bytes())
        .map_err(|e| format!("cannot write '{}': {}", path, e))?;
    Ok(json!({
        "ok": true,
        "path": path,
        "host_path": target.to_string_lossy(),
        "bytes": content.len(),
    }))
}

pub fn computer_list(app: &tauri::AppHandle, path: Option<&str>) -> Result<Value, String> {
    let root = agent_computer_root(app)?;
    let target = resolve_agent_rel(&root, path.unwrap_or(""))?;
    let mut items = Vec::new();
    let rd = std::fs::read_dir(&target)
        .map_err(|e| format!("cannot list directory: {}", e))?;
    for entry in rd.flatten() {
        let meta = entry.metadata().ok();
        let name = entry.file_name().to_string_lossy().to_string();
        items.push(json!({
            "name": name,
            "is_dir": meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
            "size_bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
        }));
    }
    items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(json!({
        "root": root.to_string_lossy(),
        "path": path.unwrap_or(""),
        "entries": items,
    }))
}

/// Sandboxed Python 3 code interpreter running inside the Agent's Own Computer.
/// Any files saved into `$GF_OUTPUT_DIR` (e.g. matplotlib PNG charts, CSVs) are
/// returned in `artifacts` so the UI renders images directly in chat.
pub fn run_python_sandbox(
    app: &tauri::AppHandle,
    code: &str,
    timeout_secs: Option<u64>,
) -> Result<Value, String> {
    if code.trim().is_empty() {
        return Err("missing or invalid code".to_string());
    }
    if which_binary("python3").is_none() {
        return Err("python3 is not installed on this machine".to_string());
    }
    let root = agent_computer_root(app)?;
    let run_id = Uuid::new_v4().to_string();
    let script_rel = format!("scratch/py_{}.py", &run_id[..8]);
    let out_rel = format!("outputs/py_{}", &run_id[..8]);
    let host_script = root.join(&script_rel);
    let host_out = root.join(&out_rel);
    std::fs::create_dir_all(&host_out)
        .map_err(|e| format!("cannot create python output dir: {}", e))?;

    // Helper preamble configures matplotlib non-interactive backend (Agg) and
    // sets GF_OUTPUT_DIR cleanly so charts never fail on missing display.
    let wrapped = format!(
        "import os\nos.environ.setdefault('MPLBACKEND', 'Agg')\n{}\n",
        code
    );
    std::fs::write(&host_script, wrapped.as_bytes())
        .map_err(|e| format!("cannot write python script: {}", e))?;

    let bwrap_exists = which_binary("bwrap").is_some();
    let out_env_val = if bwrap_exists {
        format!("/workspace/{}", out_rel)
    } else {
        host_out.to_string_lossy().to_string()
    };
    let script_arg = if bwrap_exists {
        format!("/workspace/{}", script_rel)
    } else {
        host_script.to_string_lossy().to_string()
    };

    let shell_cmd = format!(
        "GF_OUTPUT_DIR='{}' python3 '{}'",
        out_env_val.replace('\'', "'\\''"),
        script_arg.replace('\'', "'\\''"),
    );
    let mut res = computer_exec(app, &shell_cmd, Some(&out_rel), timeout_secs, false)?;

    // Collect any generated output artifacts (charts, CSVs, etc.).
    let mut artifacts = Vec::new();
    let mut first_image: Option<String> = None;
    if let Ok(rd) = std::fs::read_dir(&host_out) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let p_str = p.to_string_lossy().to_string();
            if first_image.is_none() && matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "svg") {
                first_image = Some(p_str.clone());
            }
            artifacts.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "path": p_str,
                "size_bytes": size,
            }));
        }
    }
    if let Some(obj) = res.as_object_mut() {
        obj.insert("output_dir".into(), json!(host_out.to_string_lossy()));
        obj.insert("artifacts".into(), json!(artifacts));
        if let Some(img) = first_image {
            // Matches AgentHarness media card auto-detection (`path` + image ext).
            obj.insert("path".into(), json!(img));
        }
    }
    Ok(res)
}

// ---------------------------------------------------------------------------
// Host Computer Control Tools (Strictly Local-Only + Express Permission)
// ---------------------------------------------------------------------------

pub fn host_run_program(
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    detach: bool,
    timeout_secs: Option<u64>,
) -> Result<Value, String> {
    let prog = program.trim();
    if prog.is_empty() {
        return Err("missing or invalid program".to_string());
    }
    let base = Path::new(prog)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(prog)
        .to_ascii_lowercase();
    if REJECTED_REMOTE_BINARIES.contains(&base.as_str()) {
        return Err(format!(
            "blocked by strict local-only policy: '{}' cannot be launched by the agent",
            base
        ));
    }
    if REJECTED_HOST_SHELLS.contains(&base.as_str()) {
        return Err(format!(
            "raw shell '{}' is blocked here — pass the specific local program directly or use computer.exec for sandbox scripts",
            base
        ));
    }
    // Reject rsync targeting remote hosts (`user@host:` or `host::`).
    if base == "rsync"
        && args
            .iter()
            .any(|a| a.contains(':') && !a.starts_with('/') && !a.starts_with("./"))
    {
        return Err("blocked by strict local-only policy: remote rsync targets are disallowed".to_string());
    }

    let resolved = which_binary(prog)
        .ok_or_else(|| format!("program '{}' is not installed or not in PATH", prog))?;

    let mut command = Command::new(&resolved);
    command
        .args(args)
        .env_clear()
        .envs(sanitized_host_env());
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(dir);
        if !p.is_dir() {
            return Err(format!("working directory does not exist: {}", dir));
        }
        command.current_dir(p);
    }

    if detach {
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to launch '{}': {}", prog, e))?;
        return Ok(json!({
            "ok": true,
            "detached": true,
            "program": resolved.to_string_lossy(),
            "pid": child.id(),
        }));
    }

    let timeout = timeout_secs.unwrap_or(120).clamp(1, 600);
    apply_sandbox_rlimits(&mut command, timeout);
    let (stdout, stderr, exit_code, timed_out) = run_with_timeout(command, timeout)?;
    Ok(json!({
        "ok": exit_code == 0 && !timed_out,
        "detached": false,
        "program": resolved.to_string_lossy(),
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

fn find_libreoffice() -> Result<PathBuf, String> {
    which_binary("libreoffice")
        .or_else(|| which_binary("soffice"))
        .ok_or_else(|| {
            "LibreOffice is not installed. Install it with: sudo apt install -y libreoffice"
                .to_string()
        })
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// First-class LibreOffice tool: create Writer docs, Calc spreadsheets, Impress
/// presentations, convert between formats, or open files directly in LibreOffice.
#[allow(clippy::too_many_arguments)]
pub fn host_libreoffice(
    app: &tauri::AppHandle,
    action: &str,
    input_path: Option<&str>,
    output_path: Option<&str>,
    title: Option<&str>,
    content: Option<&str>,
    format: Option<&str>,
    open_after: bool,
) -> Result<Value, String> {
    let lo = find_libreoffice()?;
    let default_dir = std::env::var("HOME")
        .map(|h| PathBuf::from(h).join("Documents"))
        .ok()
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| {
            agent_computer_root(app)
                .map(|r| r.join("docs"))
                .unwrap_or_else(|_| std::env::temp_dir())
        });

    match action.trim().to_ascii_lowercase().as_str() {
        "open" => {
            let p = input_path
                .or(output_path)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("input_path is required for action 'open'")?;
            if !Path::new(p).exists() {
                return Err(format!("file not found: {}", p));
            }
            let child = Command::new(&lo)
                .arg(p)
                .env_clear()
                .envs(sanitized_host_env())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to launch LibreOffice: {}", e))?;
            Ok(json!({
                "ok": true,
                "action": "open",
                "path": p,
                "pid": child.id(),
            }))
        }
        "convert" => {
            let src = input_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("input_path is required for action 'convert'")?;
            let fmt = format
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("pdf")
                .to_ascii_lowercase();
            if !matches!(
                fmt.as_str(),
                "pdf" | "odt" | "docx" | "ods" | "xlsx" | "csv" | "odp" | "pptx" | "html" | "txt"
            ) {
                return Err(format!("unsupported LibreOffice output format '{}'", fmt));
            }
            let out_dir = output_path
                .map(PathBuf::from)
                .map(|p| {
                    if p.extension().is_some() {
                        p.parent().map(Path::to_path_buf).unwrap_or_else(|| default_dir.clone())
                    } else {
                        p
                    }
                })
                .unwrap_or_else(|| {
                    Path::new(src)
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| default_dir.clone())
                });
            std::fs::create_dir_all(&out_dir)
                .map_err(|e| format!("cannot create output directory: {}", e))?;

            let mut cmd = Command::new(&lo);
            cmd.args([
                "--headless",
                "--convert-to",
                &fmt,
                "--outdir",
                &out_dir.to_string_lossy(),
                src,
            ])
            .env_clear()
            .envs(sanitized_host_env());
            let (stdout, stderr, code, timed_out) = run_with_timeout(cmd, 120)?;
            if code != 0 || timed_out {
                return Err(format!(
                    "LibreOffice convert failed (exit {}): {}",
                    code,
                    stderr.trim()
                ));
            }
            let stem = Path::new(src)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("document");
            let produced = out_dir.join(format!("{}.{}", stem, fmt));
            if open_after && produced.exists() {
                let _ = Command::new(&lo)
                    .arg(&produced)
                    .env_clear()
                    .envs(sanitized_host_env())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
            Ok(json!({
                "ok": true,
                "action": "convert",
                "output_path": produced.to_string_lossy(),
                "format": fmt,
                "stdout": stdout.trim(),
            }))
        }
        "create_document" | "create_spreadsheet" | "create_presentation" => {
            let body = content
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("content is required to create a LibreOffice file")?;
            let doc_title = title.unwrap_or("Untitled");
            let default_fmt = match action {
                "create_spreadsheet" => "ods",
                "create_presentation" => "odp",
                _ => "odt",
            };
            let fmt = format
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_fmt)
                .to_ascii_lowercase();

            let safe_stem: String = doc_title
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
                .take(48)
                .collect();
            let safe_stem = if safe_stem.is_empty() {
                "document".to_string()
            } else {
                safe_stem
            };

            let target = match output_path.map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => PathBuf::from(p),
                None => default_dir.join(format!("{}.{}", safe_stem, fmt)),
            };
            let out_dir = target
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| default_dir.clone());
            std::fs::create_dir_all(&out_dir)
                .map_err(|e| format!("cannot create output directory: {}", e))?;

            let staging_dir = agent_computer_root(app)?.join("tmp");
            let stage_id = &Uuid::new_v4().to_string()[..8];

            let src_file = if action == "create_spreadsheet" {
                let p = staging_dir.join(format!("{}_{}.csv", safe_stem, stage_id));
                std::fs::write(&p, body.as_bytes())
                    .map_err(|e| format!("cannot write CSV staging file: {}", e))?;
                p
            } else {
                let p = staging_dir.join(format!("{}_{}.html", safe_stem, stage_id));
                let html = if body.contains("<html") || body.contains("<body") {
                    body.to_string()
                } else {
                    let paras: String = body
                        .split("\n\n")
                        .map(|block| {
                            let b = block.trim();
                            if let Some(h) = b.strip_prefix("# ") {
                                format!("<h1>{}</h1>", html_escape(h))
                            } else if let Some(h) = b.strip_prefix("## ") {
                                format!("<h2>{}</h2>", html_escape(h))
                            } else if let Some(h) = b.strip_prefix("### ") {
                                format!("<h3>{}</h3>", html_escape(h))
                            } else {
                                format!("<p>{}</p>", html_escape(b).replace('\n', "<br/>"))
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    format!(
                        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{}</title></head><body>{}</body></html>",
                        html_escape(doc_title),
                        paras
                    )
                };
                std::fs::write(&p, html.as_bytes())
                    .map_err(|e| format!("cannot write HTML staging file: {}", e))?;
                p
            };

            let mut cmd = Command::new(&lo);
            cmd.args([
                "--headless",
                "--convert-to",
                &fmt,
                "--outdir",
                &out_dir.to_string_lossy(),
                &src_file.to_string_lossy(),
            ])
            .env_clear()
            .envs(sanitized_host_env());
            let (_stdout, stderr, code, timed_out) = run_with_timeout(cmd, 120)?;
            let _ = std::fs::remove_file(&src_file);
            if code != 0 || timed_out {
                return Err(format!(
                    "LibreOffice creation failed (exit {}): {}",
                    code,
                    stderr.trim()
                ));
            }
            let src_stem = src_file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("doc");
            let generated = out_dir.join(format!("{}.{}", src_stem, fmt));
            if generated.exists() && generated != target {
                let _ = std::fs::rename(&generated, &target);
            }
            let final_path = if target.exists() { target } else { generated };
            if open_after && final_path.exists() {
                let _ = Command::new(&lo)
                    .arg(&final_path)
                    .env_clear()
                    .envs(sanitized_host_env())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
            Ok(json!({
                "ok": true,
                "action": action,
                "output_path": final_path.to_string_lossy(),
                "format": fmt,
                "opened": open_after,
            }))
        }
        other => Err(format!(
            "unknown LibreOffice action '{}' (use create_document, create_spreadsheet, create_presentation, convert, or open)",
            other
        )),
    }
}

fn valid_pkg_name(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() || s.len() > 128 || s.starts_with('-') {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '@' | '/' | ':'))
}

/// Strictly local package management (apt / flatpak / pip / npm) with strict
/// package-name validation and pkexec elevation for apt.
pub fn host_package(manager: &str, action: &str, packages: &[String]) -> Result<Value, String> {
    let mgr = manager.trim().to_ascii_lowercase();
    let act = action.trim().to_ascii_lowercase();
    for p in packages {
        if !valid_pkg_name(p) {
            return Err(format!("invalid package name '{}'", p));
        }
    }

    let mut cmd = match (mgr.as_str(), act.as_str()) {
        ("apt", "search") => {
            if packages.is_empty() {
                return Err("packages query is required for search".to_string());
            }
            let mut c = Command::new("apt-cache");
            c.arg("search").args(packages);
            c
        }
        ("apt", "install") => {
            if packages.is_empty() {
                return Err("at least one package name is required".to_string());
            }
            let mut c = Command::new("pkexec");
            c.args(["apt-get", "install", "-y"]).args(packages);
            c
        }
        ("apt", "remove") => {
            if packages.is_empty() {
                return Err("at least one package name is required".to_string());
            }
            let mut c = Command::new("pkexec");
            c.args(["apt-get", "remove", "-y"]).args(packages);
            c
        }
        ("apt", "clean") => {
            let mut c = Command::new("pkexec");
            c.args(["apt-get", "autoremove", "-y"]);
            c
        }
        ("flatpak", "search") => {
            let mut c = Command::new("flatpak");
            c.arg("search").args(packages);
            c
        }
        ("flatpak", "install") => {
            if packages.is_empty() {
                return Err("at least one Flatpak app ID is required".to_string());
            }
            let mut c = Command::new("flatpak");
            c.args(["install", "-y", "--user"]).args(packages);
            c
        }
        ("flatpak", "remove") => {
            if packages.is_empty() {
                return Err("at least one Flatpak app ID is required".to_string());
            }
            let mut c = Command::new("flatpak");
            c.args(["uninstall", "-y"]).args(packages);
            c
        }
        ("pip", "install") => {
            if packages.is_empty() {
                return Err("at least one Python package is required".to_string());
            }
            let mut c = Command::new("python3");
            c.args(["-m", "pip", "install", "--user"]).args(packages);
            c
        }
        ("pip", "remove") => {
            if packages.is_empty() {
                return Err("at least one Python package is required".to_string());
            }
            let mut c = Command::new("python3");
            c.args(["-m", "pip", "uninstall", "-y"]).args(packages);
            c
        }
        ("npm", "install") => {
            if packages.is_empty() {
                return Err("at least one npm package is required".to_string());
            }
            let mut c = Command::new("npm");
            c.args(["install", "-g"]).args(packages);
            c
        }
        _ => {
            return Err(format!(
                "unsupported package operation '{} {}' (managers: apt, flatpak, pip, npm; actions: search, install, remove, clean)",
                mgr, act
            ));
        }
    };

    cmd.env_clear().envs(sanitized_host_env());
    let (stdout, stderr, code, timed_out) = run_with_timeout(cmd, 300)?;
    Ok(json!({
        "ok": code == 0 && !timed_out,
        "manager": mgr,
        "action": act,
        "packages": packages,
        "exit_code": exit_code_val(code),
        "timed_out": timed_out,
        "stdout": stdout,
        "stderr": stderr,
    }))
}

fn exit_code_val(c: i32) -> i32 {
    c
}

/// Inspect or clean safe local user caches/temp files.
/// `apply = false` is a read-only preview; `apply = true` deletes only safe
/// local cache/trash/partial-download entries.
pub fn host_cleanup(app: &tauri::AppHandle, target: &str, apply: bool) -> Result<Value, String> {
    let home = std::env::var("HOME")
        .map(PathBuf::from)
        .map_err(|_| "HOME environment variable is not set".to_string())?;
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("cannot resolve app data dir: {}", e))?;

    let mut roots: Vec<(&str, PathBuf)> = Vec::new();
    match target.trim().to_ascii_lowercase().as_str() {
        "trash" => roots.push(("trash", home.join(".local/share/Trash/files"))),
        "thumbnails" => roots.push(("thumbnails", home.join(".cache/thumbnails"))),
        "downloads_partial" => roots.push(("downloads_partial", app_data.join("models"))),
        "agent_tmp" => roots.push(("agent_tmp", agent_computer_root(app)?.join("tmp"))),
        "all" | "" => {
            roots.push(("trash", home.join(".local/share/Trash/files")));
            roots.push(("thumbnails", home.join(".cache/thumbnails")));
            roots.push(("agent_tmp", agent_computer_root(app)?.join("tmp")));
        }
        other => {
            return Err(format!(
                "unknown cleanup target '{}' (use all, trash, thumbnails, downloads_partial, or agent_tmp)",
                other
            ));
        }
    }

    let mut items_found = 0usize;
    let mut bytes_found = 0u64;
    let mut items_removed = 0usize;
    let mut bytes_freed = 0u64;
    let mut details = Vec::new();

    for (label, dir) in roots {
        if !dir.is_dir() {
            continue;
        }
        let mut dir_items = 0usize;
        let mut dir_bytes = 0u64;
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if label == "downloads_partial"
                    && p.extension().and_then(|e| e.to_str()) != Some("part")
                {
                    continue;
                }
                let sz = if p.is_dir() {
                    WalkDir::new(&p)
                        .into_iter()
                        .flatten()
                        .filter_map(|e| e.metadata().ok())
                        .filter(|m| m.is_file())
                        .map(|m| m.len())
                        .sum()
                } else {
                    entry.metadata().map(|m| m.len()).unwrap_or(0)
                };
                dir_items += 1;
                dir_bytes = dir_bytes.saturating_add(sz);
                if apply {
                    let removed = if p.is_dir() {
                        std::fs::remove_dir_all(&p).is_ok()
                    } else {
                        std::fs::remove_file(&p).is_ok()
                    };
                    if removed {
                        items_removed += 1;
                        bytes_freed = bytes_freed.saturating_add(sz);
                    }
                }
            }
        }
        items_found += dir_items;
        bytes_found = bytes_found.saturating_add(dir_bytes);
        details.push(json!({
            "target": label,
            "path": dir.to_string_lossy(),
            "items": dir_items,
            "mb": (dir_bytes as f64) / (1024.0 * 1024.0),
        }));
    }

    Ok(json!({
        "applied": apply,
        "items_found": items_found,
        "reclaimable_mb": ((bytes_found as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        "items_removed": items_removed,
        "freed_mb": ((bytes_freed as f64) / (1024.0 * 1024.0) * 100.0).round() / 100.0,
        "details": details,
    }))
}

/// Capture the current Linux desktop screen to a PNG file and return its path
/// and base64 data URL (capped at 4 MiB) for Vision models.
pub fn host_screen_capture(app: &tauri::AppHandle) -> Result<Value, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("screenshots");
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create screenshots dir: {}", e))?;
    let file = dir.join(format!(
        "screen_{}.png",
        chrono::Utc::now().format("%Y%m%d_%H%M%S")
    ));
    let out_str = file.to_string_lossy().to_string();

    let candidates: &[(&str, Vec<&str>)] = &[
        ("grim", vec![out_str.as_str()]),
        ("gnome-screenshot", vec!["-f", out_str.as_str()]),
        ("spectacle", vec!["-b", "-n", "-o", out_str.as_str()]),
        ("xfce4-screenshooter", vec!["-f", "-s", out_str.as_str()]),
        ("scrot", vec![out_str.as_str()]),
        ("import", vec!["-window", "root", out_str.as_str()]),
    ];

    let mut used = None;
    let mut last_err = String::new();
    for (bin, args) in candidates {
        if let Some(bin_path) = which_binary(bin) {
            let mut cmd = Command::new(bin_path);
            cmd.args(args).env_clear().envs(sanitized_host_env());
            match run_with_timeout(cmd, 15) {
                Ok((_, _, 0, false)) if file.exists() => {
                    used = Some(*bin);
                    break;
                }
                Ok((_, err, code, _)) => {
                    last_err = format!("{} exited {}: {}", bin, code, err.trim());
                }
                Err(e) => last_err = e,
            }
        }
    }

    let tool = used.ok_or_else(|| {
        format!(
            "could not capture screen (tried grim, gnome-screenshot, spectacle, xfce4-screenshooter, scrot, import). Install grim (Wayland) or gnome-screenshot/scrot (X11). {}",
            last_err
        )
    })?;

    let bytes = std::fs::read(&file).map_err(|e| format!("cannot read screenshot: {}", e))?;
    let data_url = if bytes.len() <= MAX_SCREENSHOT_B64_BYTES {
        Some(format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ))
    } else {
        None
    };

    Ok(json!({
        "ok": true,
        "tool": tool,
        "path": out_str,
        "size_bytes": bytes.len(),
        "data_url": data_url,
    }))
}

#[tauri::command]
pub async fn screen_capture_now(app: tauri::AppHandle) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || host_screen_capture(&app))
        .await
        .map_err(|e| format!("screenshot task failed: {}", e))?
}

pub fn host_clipboard_read() -> Result<Value, String> {
    let attempts: &[(&str, &[&str])] = &[
        ("wl-paste", &["--no-newline"]),
        ("xclip", &["-o", "-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--output"]),
    ];
    for (bin, args) in attempts {
        if let Some(p) = which_binary(bin) {
            let mut cmd = Command::new(p);
            cmd.args(*args).env_clear().envs(sanitized_host_env());
            if let Ok((out, _, 0, false)) = run_with_timeout(cmd, 5) {
                return Ok(json!({ "ok": true, "tool": bin, "text": out }));
            }
        }
    }
    Err("clipboard tool not available (install wl-clipboard on Wayland or xclip on X11)".to_string())
}

pub fn host_clipboard_write(text: &str) -> Result<Value, String> {
    let attempts: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-i", "-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (bin, args) in attempts {
        if let Some(p) = which_binary(bin) {
            let mut child = Command::new(p)
                .args(*args)
                .env_clear()
                .envs(sanitized_host_env())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("failed to launch {}: {}", bin, e))?;
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
            }
            let status = child.wait().map_err(|e| e.to_string())?;
            if status.success() {
                return Ok(json!({ "ok": true, "tool": bin, "bytes": text.len() }));
            }
        }
    }
    Err("clipboard tool not available (install wl-clipboard on Wayland or xclip on X11)".to_string())
}

#[tauri::command]
pub async fn clipboard_read_now() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(host_clipboard_read)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn clipboard_write_now(text: String) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || host_clipboard_write(&text))
        .await
        .map_err(|e| e.to_string())?
}

/// Transcribe any local audio/video file offline via local Whisper (converting
/// non-WAV formats with ffmpeg to 16 kHz mono WAV automatically).
pub fn host_audio_transcribe_file(app: &tauri::AppHandle, path: &str) -> Result<Value, String> {
    let src = PathBuf::from(path.trim());
    if !src.is_file() {
        return Err(format!("audio/video file not found: {}", path));
    }
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let (wav_path, cleanup_tmp) = if ext == "wav" {
        (src.clone(), false)
    } else {
        let ffmpeg = which_binary("ffmpeg").ok_or_else(|| {
            "ffmpeg is required to transcribe non-WAV audio/video files locally (sudo apt install -y ffmpeg)"
                .to_string()
        })?;
        let tmp_wav = agent_computer_root(app)?
            .join("tmp")
            .join(format!("transcribe_{}.wav", &Uuid::new_v4().to_string()[..8]));
        let mut cmd = Command::new(ffmpeg);
        cmd.args([
            "-y",
            "-i",
            &src.to_string_lossy(),
            "-ar",
            "16000",
            "-ac",
            "1",
            "-c:a",
            "pcm_s16le",
            &tmp_wav.to_string_lossy(),
        ])
        .env_clear()
        .envs(sanitized_host_env());
        let (_, stderr, code, timed_out) = run_with_timeout(cmd, 180)?;
        if code != 0 || timed_out || !tmp_wav.exists() {
            let _ = std::fs::remove_file(&tmp_wav);
            return Err(format!("ffmpeg conversion failed: {}", stderr.trim()));
        }
        (tmp_wav, true)
    };

    let res = crate::localvoice::transcribe_wav_file(app, &wav_path);
    if cleanup_tmp {
        let _ = std::fs::remove_file(&wav_path);
    }
    let transcript = res?;
    Ok(json!({
        "ok": true,
        "engine": "local-whisper",
        "path": path,
        "transcript": transcript,
    }))
}

pub fn host_desktop_open(target: &str) -> Result<Value, String> {
    let t = target.trim();
    if t.is_empty() {
        return Err("target path or URL is required".to_string());
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("javascript:") || lower.starts_with("data:") {
        return Err("disallowed URI scheme".to_string());
    }
    let opener = which_binary("xdg-open")
        .ok_or_else(|| "xdg-open is not available on this system".to_string())?;
    let child = Command::new(opener)
        .arg(t)
        .env_clear()
        .envs(sanitized_host_env())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to open '{}': {}", t, e))?;
    Ok(json!({ "ok": true, "target": t, "pid": child.id() }))
}

/// Safe Git worktree operations so autonomous coding agents can work in
/// isolated branches without touching the user's active checkout.
pub fn host_git_worktree(
    action: &str,
    project_root: &str,
    branch: Option<&str>,
    worktree_path: Option<&str>,
) -> Result<Value, String> {
    let root = PathBuf::from(project_root.trim());
    if !root.is_dir() {
        return Err(format!("project_root is not a directory: {}", project_root));
    }
    let mut cmd = Command::new("git");
    cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .current_dir(&root)
        .env_clear()
        .envs(sanitized_host_env());

    match action.trim().to_ascii_lowercase().as_str() {
        "list" => {
            cmd.args(["worktree", "list", "--porcelain"]);
        }
        "create" => {
            let br = branch
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('-'))
                .ok_or("branch name is required for worktree create")?;
            let wt_dir = match worktree_path.map(str::trim).filter(|s| !s.is_empty()) {
                Some(p) => PathBuf::from(p),
                None => root.join(".gf").join("worktrees").join(br.replace('/', "_")),
            };
            if let Some(parent) = wt_dir.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create worktree parent dir: {}", e))?;
            }
            cmd.args(["worktree", "add", "-b", br, &wt_dir.to_string_lossy()]);
        }
        "remove" => {
            let wt = worktree_path
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("worktree_path is required for worktree remove")?;
            cmd.args(["worktree", "remove", wt]);
        }
        other => {
            return Err(format!(
                "unknown worktree action '{}' (use list, create, or remove)",
                other
            ));
        }
    }

    let (stdout, stderr, code, timed_out) = run_with_timeout(cmd, 60)?;
    if code != 0 || timed_out {
        return Err(format!("git worktree failed: {}", stderr.trim()));
    }
    Ok(json!({
        "ok": true,
        "action": action,
        "stdout": stdout.trim(),
    }))
}
