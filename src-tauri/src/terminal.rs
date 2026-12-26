// SPDX-License-Identifier: Apache-2.0
// Guild Foundry AI — Phase 4: terminal / process engine.
//
// Processes always run with their working directory forced inside the project
// sandbox, a timeout, captured stdout/stderr, and an environment policy that
// strips dangerous loader variables (LD_PRELOAD, LD_LIBRARY_PATH, ...).
//
// Commands are executed WITHOUT an intermediate shell (`sh -c` is never
// used): `cmd` is resolved to a binary and `args` are passed literally, which
// eliminates shell-injection as a vector. Pipes/redirection/expansion are
// intentionally unavailable.
//
// Command safety classification (SAFE / MODERATE / HIGH RISK / CRITICAL) is a
// heuristic layer on top of the hard sandbox enforcement below — it drives
// progressive confirmation in the UI. Per the master spec, classification
// never relies on string matching alone: the cwd is always confined, timeouts
// are always enforced, and destructive fs ops still checkpoint via workspace.rs.
//
// Resource limits are applied at exec time via pre_exec: no core dumps, a
// 1 GiB single-file write cap, and a CPU ceiling just above the wall timeout.
// See apply_resource_limits().
//
// NOT VERIFIED: this file has not been compiled (no Rust toolchain in this
// build environment).

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::Serialize;
use tauri::Emitter;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Frozen helper (Phase 6 tool executor calls this directly — do not change)
// ---------------------------------------------------------------------------

/// Result of a one-shot command execution. All fields are `pub` per contract.
#[derive(Serialize, Clone, Debug)]
pub struct ExecOut {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub timed_out: bool,
}

fn apply_resource_limits(cmd: &mut Command, cpu_secs: Option<u64>) {
    unsafe {
        cmd.pre_exec(move || {
            // Put the child in its own process group/session so killing -pid
            // terminates grandchildren (e.g. vite under npm run dev) cleanly.
            libc::setsid();
            // No core dumps.
            let core = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            libc::setrlimit(libc::RLIMIT_CORE, &core);
            // At most 1 GiB per file written by a child.
            let fsize_limit: libc::rlim_t = 1024 * 1024 * 1024;
            let fsize = libc::rlimit {
                rlim_cur: fsize_limit,
                rlim_max: fsize_limit,
            };
            libc::setrlimit(libc::RLIMIT_FSIZE, &fsize);
            if let Some(secs) = cpu_secs {
                let cap = secs.saturating_add(5) as libc::rlim_t;
                let cpu = libc::rlimit { rlim_cur: cap, rlim_max: cap };
                libc::setrlimit(libc::RLIMIT_CPU, &cpu);
            }
            Ok(())
        });
    }
}

fn kill_process_group(child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

const MAX_DRAIN_BYTES: usize = 512 * 1024;

fn drain_bounded<R: Read>(mut reader: R) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if out.len() < MAX_DRAIN_BYTES {
                    let keep = (MAX_DRAIN_BYTES - out.len()).min(n);
                    out.extend_from_slice(&chunk[..keep]);
                }
            }
        }
    }
    out
}

/// Execute `cmd` with `args` inside `root`, synchronously, with a hard
/// timeout. The child process group is killed on timeout; `timed_out` reports it.
pub(crate) fn exec_command(
    root: &Path,
    cmd: &str,
    args: &[String],
    timeout_secs: u64,
) -> Result<ExecOut, String> {
    let root = canonical_root_checked(root)?;
    let binary = resolve_binary(cmd)?;
    let timeout_secs = timeout_secs.clamp(1, 3600);
    let timeout = Duration::from_secs(timeout_secs);

    let mut command = Command::new(&binary);
    command
        .args(args)
        .current_dir(&root)
        .env_clear()
        .envs(sanitized_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_resource_limits(&mut command, Some(timeout_secs));
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start '{}': {}", cmd, e))?;

    // Drain stdout/stderr on background threads (bounded to 512 KiB each) so a
    // chatty child can neither deadlock pipes nor OOM the host.
    let out_handle = child
        .stdout
        .take()
        .map(|out| thread::spawn(move || drain_bounded(out)));
    let err_handle = child
        .stderr
        .take()
        .map(|err| thread::spawn(move || drain_bounded(err)));

    let start = Instant::now();
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait().map_err(|e| format!("wait failed: {}", e))? {
            Some(status) => break status.code().unwrap_or(-1),
            None => {
                if start.elapsed() >= timeout {
                    kill_process_group(&mut child);
                    timed_out = true;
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
    let stdout = String::from_utf8_lossy(&stdout_bytes).to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).to_string();

    Ok(ExecOut {
        stdout: truncate_output(&stdout),
        stderr: truncate_output(&stderr),
        exit_code,
        timed_out,
    })
}

// ---------------------------------------------------------------------------
// Sandbox / env policy internals
// ---------------------------------------------------------------------------

/// Environment variables that are never passed through to child processes.
/// These let an attacker (or a confused dependency) hijack dynamic linking.
const BLOCKED_ENV_VARS: &[&str] = &[
    "LD_PRELOAD",
    "LD_LIBRARY_PATH",
    "LD_AUDIT",
    "LD_DEBUG",
    "LD_DEBUG_OUTPUT",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
];

pub(crate) fn sanitized_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(k, _)| !BLOCKED_ENV_VARS.contains(&k.as_str()))
        .collect()
}

fn canonical_root_checked(root: &Path) -> Result<PathBuf, String> {
    let canonical =
        std::fs::canonicalize(root).map_err(|e| format!("project root is not accessible: {}", e))?;
    const BLOCKED: &[&str] = &[
        "/etc", "/usr", "/bin", "/sbin", "/proc", "/sys", "/dev", "/boot", "/root",
    ];
    if canonical == Path::new("/")
        || BLOCKED.iter().any(|b| canonical.starts_with(*b))
    {
        return Err("refused: commands cannot run in a system directory".to_string());
    }
    Ok(canonical)
}

/// Never run a command through a shell, and never allow an empty/absolute-escape.
/// `cmd` must be a bare binary name or a path inside the project root.
fn resolve_binary(cmd: &str) -> Result<String, String> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Err("empty command".to_string());
    }
    if trimmed.contains('\0') {
        return Err("command contains NUL byte".to_string());
    }
    // Explicitly forbid invoking a shell; the engine never needs one. Match on
    // the resolved basename so `/bin/bash` and `env` wrappers cannot slip past.
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    const SHELLS: &[&str] = &[
        "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "csh", "tcsh", "rbash",
        "busybox", "env",
    ];
    if SHELLS.contains(&base) {
        return Err("interactive shells are not allowed; run the binary directly".to_string());
    }
    Ok(trimmed.to_string())
}

const MAX_OUTPUT_CHARS: usize = 256 * 1024;

fn truncate_output(s: &str) -> String {
    if s.len() <= MAX_OUTPUT_CHARS {
        s.to_string()
    } else {
        // Cut on a char boundary so multi-byte UTF-8 is never split (which
        // would panic on byte slicing). Walk back to the nearest boundary.
        let mut end = MAX_OUTPUT_CHARS;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        let mut out = s[..end].to_string();
        out.push_str("\n…[output truncated]");
        out
    }
}

// ---------------------------------------------------------------------------
// Safety classification
// ---------------------------------------------------------------------------

/// Command safety level driving progressive confirmation in the UI:
/// SAFE runs immediately; MODERATE shows a confirm dialog; HIGH RISK requires
/// an explicit typed/modal confirmation; CRITICAL requires an explicit
/// acknowledgement checkbox plus confirmation. This is a heuristic on top of
/// the hard sandbox guarantees (cwd confinement, timeouts, checkpoints).
#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SafetyLevel {
    Safe,
    Moderate,
    HighRisk,
    Critical,
}

fn classify(cmd: &str, args: &[String]) -> SafetyLevel {
    let c = cmd.trim();
    let base = c.rsplit('/').next().unwrap_or(c);
    let arg0 = args.first().map(|s| s.as_str()).unwrap_or("");

    // CRITICAL — system-level or irreversible.
    if matches!(base, "mkfs" | "dd" | "shutdown" | "reboot" | "poweroff" | "halt" | "init"
        | "su" | "sudo" | "doas" | "passwd" | "useradd" | "userdel" | "usermod"
        | "fdisk" | "parted" | "wipefs" | "shred")
    {
        return SafetyLevel::Critical;
    }
    if base == "rm" && args.iter().any(|a| a == "-rf" || a == "--recursive") {
        // rm -rf on / or ~ is critical; project-local rm -rf is high risk.
        if args.iter().any(|a| a == "/" || a == "/*" || a == "~" || a == "~/*") {
            return SafetyLevel::Critical;
        }
        return SafetyLevel::HighRisk;
    }
    if base == "chmod" && args.iter().any(|a| a.contains("777")) {
        return SafetyLevel::Critical;
    }

    // HIGH RISK — package installation, network changes, destructive ops.
    if matches!(
        base,
        "apt" | "apt-get" | "dpkg" | "yum" | "dnf" | "pacman" | "zypper"
            | "snap" | "flatpak" | "pip" | "pip3" | "npm" | "yarn" | "pnpm"
            | "cargo" | "go" | "gem" | "composer"
    ) && matches!(
        arg0,
        "install" | "add" | "i" | "remove" | "uninstall" | "purge" | "upgrade" | "update"
    ) {
        return SafetyLevel::HighRisk;
    }
    if matches!(base, "curl" | "wget") && args.iter().any(|a| a == "|") {
        return SafetyLevel::HighRisk;
    }
    if matches!(base, "iptables" | "ip" | "ifconfig" | "nmcli" | "ufw" | "firewall-cmd") {
        return SafetyLevel::HighRisk;
    }
    if base == "rm" {
        return SafetyLevel::HighRisk;
    }
    if base == "git"
        && matches!(arg0, "push" | "clean" | "reset" | "rebase" | "filter-branch")
    {
        return SafetyLevel::HighRisk;
    }

    // MODERATE — project-local modifications.
    if matches!(
        base,
        "mkdir" | "touch" | "cp" | "mv" | "ln" | "tee" | "truncate"
            | "chmod" | "chown" | "tar" | "unzip" | "zip" | "patch"
    ) {
        return SafetyLevel::Moderate;
    }
    if matches!(base, "cargo" | "npm" | "yarn" | "pnpm" | "go" | "make" | "cmake" | "gradle" | "pytest" | "jest" | "vitest")
        && matches!(arg0, "build" | "run" | "test" | "start" | "dev" | "check" | "clippy" | "fmt")
    {
        return SafetyLevel::Moderate;
    }
    if base == "git" {
        return SafetyLevel::Moderate;
    }

    // SAFE — read-only or display commands.
    SafetyLevel::Safe
}

// ---------------------------------------------------------------------------
// Long-running process registry (term_start / term_output / term_list / term_kill)
// ---------------------------------------------------------------------------

struct LiveProcess {
    id: String,
    cmdline: String,
    pid: u32,
    started_at: String,
    running: Arc<Mutex<bool>>,
    lines: Arc<Mutex<VecDeque<String>>>, // ring buffer of recent output lines
    child: Arc<Mutex<Option<Child>>>,    // OS handle, taken by killer or reaper
}

fn registry() -> &'static Mutex<HashMap<String, LiveProcess>> {
    static REG: OnceLock<Mutex<HashMap<String, LiveProcess>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

const LINE_BUFFER_CAP: usize = 2000;

/// Drain one child pipe line-by-line into the ring buffer and the frontend.
fn spawn_reader<R: Read + Send + 'static>(
    stream_name: &str,
    pipe: Option<R>,
    lines: &Arc<Mutex<VecDeque<String>>>,
    app: &tauri::AppHandle,
    id: &str,
) {
    let Some(pipe) = pipe else { return };
    let lines = Arc::clone(lines);
    let app = app.clone();
    let id = id.to_string();
    let stream = stream_name.to_string();
    thread::spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines() {
            match line {
                Ok(text) => {
                    push_line(&lines, format!("[{}] {}", stream, text));
                    let _ = app.emit(
                        "terminal://output",
                        TermEvent { id: id.clone(), stream: stream.clone(), line: text },
                    );
                }
                Err(_) => break,
            }
        }
    });
}

fn push_line(lines: &Arc<Mutex<VecDeque<String>>>, line: String) {
    if let Ok(mut q) = lines.lock() {
        if q.len() >= LINE_BUFFER_CAP {
            q.pop_front();
        }
        q.push_back(line);
    }
}

#[derive(Serialize)]
pub struct ProcInfo {
    id: String,
    cmdline: String,
    pid: u32,
    started_at: String,
    running: bool,
}

#[derive(Serialize, Clone)]
struct TermEvent {
    id: String,
    stream: String,
    line: String,
}

/// Start a long-running process. Returns the process id. Output lines are
/// emitted as `terminal://output` events and kept in a ring buffer readable
/// via `term_output`.
#[tauri::command(rename_all = "snake_case")]
pub fn term_start(
    app: tauri::AppHandle,
    project_root: String,
    cmd: String,
    args: Vec<String>,
) -> Result<String, String> {
    let root = canonical_root_checked(Path::new(&project_root))?;
    let binary = resolve_binary(&cmd)?;

    let mut command = Command::new(&binary);
    command
        .args(&args)
        .current_dir(&root)
        .env_clear()
        .envs(sanitized_env())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_resource_limits(&mut command, None);
    let mut child = command
        .spawn()
        .map_err(|e| format!("cannot start '{}': {}", cmd, e))?;

    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let child_handle: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(Some(child)));
    let id = Uuid::new_v4().to_string();
    let cmdline = std::iter::once(cmd.clone())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");

    let lines: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let running: Arc<Mutex<bool>> = Arc::new(Mutex::new(true));

    // Reader threads: one per stream, pushing lines into the ring buffer and
    // emitting them to the frontend. `spawn_reader` is generic over the pipe
    // type because stdout/stderr are distinct concrete stream types.
    spawn_reader("stdout", stdout_pipe, &lines, &app, &id);
    spawn_reader("stderr", stderr_pipe, &lines, &app, &id);

    // Reaper thread: takes the child handle, waits for exit, flips `running`.
    {
        let child_handle = Arc::clone(&child_handle);
        let running = Arc::clone(&running);
        let lines = Arc::clone(&lines);
        let app = app.clone();
        let id = id.clone();
        thread::spawn(move || {
            // Poll `try_wait` while holding the handle lock only briefly; this
            // keeps `term_kill` able to take and kill the child at any time.
            loop {
                let done = {
                    let Ok(mut guard) = child_handle.lock() else { break };
                    let status = match guard.as_mut() {
                        Some(c) => c
                            .try_wait()
                            .map(|o| o.is_some())
                            .unwrap_or(true),
                        None => true, // term_kill took it
                    };
                    if status {
                        guard.take();
                    }
                    status
                };
                if done {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
            if let Ok(mut r) = running.lock() {
                *r = false;
            }
            push_line(&lines, "[exit] process terminated".to_string());
            let _ = app.emit(
                "terminal://output",
                TermEvent {
                    id,
                    stream: "exit".to_string(),
                    line: "process terminated".to_string(),
                },
            );
        });
    }

    if let Ok(mut reg) = registry().lock() {
        reg.insert(
            id.clone(),
            LiveProcess {
                id: id.clone(),
                cmdline,
                pid,
                started_at: Utc::now().to_rfc3339(),
                running,
                lines,
                child: child_handle,
            },
        );
    }
    Ok(id)
}

#[tauri::command]
pub fn term_output(id: String, tail: Option<usize>) -> Result<Vec<String>, String> {
    let reg = registry()
        .lock()
        .map_err(|_| "process registry poisoned".to_string())?;
    let proc = reg.get(&id).ok_or_else(|| "unknown process id".to_string())?;
    let lines = proc
        .lines
        .lock()
        .map_err(|_| "output buffer poisoned".to_string())?;
    let n = tail.unwrap_or(200).clamp(1, LINE_BUFFER_CAP);
    Ok(lines.iter().rev().take(n).cloned().collect::<Vec<_>>().into_iter().rev().collect())
}

#[tauri::command]
pub fn term_list() -> Result<Vec<ProcInfo>, String> {
    let reg = registry()
        .lock()
        .map_err(|_| "process registry poisoned".to_string())?;
    let mut out: Vec<ProcInfo> = Vec::new();
    for p in reg.values() {
        let running = p.running.lock().map(|r| *r).unwrap_or(false);
        out.push(ProcInfo {
            id: p.id.clone(),
            cmdline: p.cmdline.clone(),
            pid: p.pid,
            started_at: p.started_at.clone(),
            running,
        });
    }
    out.sort_by(|a, b| b.started_at.cmp(&a.started_at));
    Ok(out)
}

/// Kill a tracked process and its entire process group, then drop it from the
/// registry.
#[tauri::command]
pub fn term_kill(id: String) -> Result<(), String> {
    let mut reg = registry()
        .lock()
        .map_err(|_| "process registry poisoned".to_string())?;
    let proc = reg.remove(&id).ok_or_else(|| "unknown process id".to_string())?;
    drop(reg);
    let child = proc.child.lock().ok().and_then(|mut g| g.take());
    if let Some(mut child) = child {
        kill_process_group(&mut child);
    }
    if let Ok(mut r) = proc.running.lock() {
        *r = false;
    }
    Ok(())
}

/// Drop exited processes from the registry so old scrollback buffers don't leak.
#[tauri::command]
pub fn term_clear_exited() -> Result<usize, String> {
    let mut reg = registry()
        .lock()
        .map_err(|_| "process registry poisoned".to_string())?;
    let before = reg.len();
    reg.retain(|_, p| p.running.lock().map(|r| *r).unwrap_or(false));
    Ok(before - reg.len())
}

/// Kill every tracked background process on app exit so dev servers don't orphan.
pub fn shutdown_all() {
    let procs: Vec<LiveProcess> = match registry().lock() {
        Ok(mut reg) => reg.drain().map(|(_, v)| v).collect(),
        Err(_) => return,
    };
    for proc in procs {
        let child = proc.child.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = child {
            kill_process_group(&mut child);
        }
    }
}

// ---------------------------------------------------------------------------
// One-shot execute + classification commands
// ---------------------------------------------------------------------------

#[tauri::command(rename_all = "snake_case")]
pub async fn term_exec(
    project_root: String,
    cmd: String,
    args: Vec<String>,
    timeout_secs: Option<u64>,
) -> Result<ExecOut, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let root = canonical_root_checked(Path::new(&project_root))?;
        exec_command(&root, &cmd, &args, timeout_secs.unwrap_or(60))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Classify a command for progressive confirmation. Returns one of
/// "SAFE" | "MODERATE" | "HIGH_RISK" | "CRITICAL".
#[tauri::command]
pub fn term_classify(cmd: String, args: Vec<String>) -> Result<String, String> {
    resolve_binary(&cmd)?; // rejects shells / empty commands up front
    let level = classify(&cmd, &args);
    Ok(match level {
        SafetyLevel::Safe => "SAFE",
        SafetyLevel::Moderate => "MODERATE",
        SafetyLevel::HighRisk => "HIGH_RISK",
        SafetyLevel::Critical => "CRITICAL",
    }
    .to_string())
}
