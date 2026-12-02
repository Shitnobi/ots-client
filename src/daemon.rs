//! Daemon mode: run the monitor loop as a background process with a live
//! status board.
//!
//! Lifecycle:
//!   * `ots daemon <dir>`        — (re)start the daemon for `<dir>`, then
//!                                 attach the live status board; if the
//!                                 daemon is already running for `<dir>`,
//!                                 reattach to it.
//!   * `ots daemon stop <dir>`   — shut down the running daemon for `<dir>`.
//!   * `ots daemon run <dir>`    — (internal) the detached process itself.
//!
//! The board shows the daemon's current activity (pass number, last-pass
//! counts, current file being worked, recent log lines). `q`/`Esc` detaches
//! back to the shell with the daemon still running; `s` shuts the daemon
//! down and detaches.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::monitor;
use crate::watch;

/// Daemon metadata file name (inside the shadow dir of the watched root).
pub const DAEMON_STATE_FILE: &str = ".ots-daemon.json";
/// Daemon log file name.
pub const DAEMON_LOG_FILE: &str = ".ots-daemon.log";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Counts {
    pub stamped: u32,
    pub restamped: u32,
    pub verified: u32,
    pub unchanged: u32,
    pub removed: u32,
    pub error: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonMeta {
    pub version: u32,
    pub pid: i32,
    pub started_at: String,
    pub dir: String,
    pub shadow: Option<String>,
    pub interval_secs: u64,
    pub timeout_secs: u64,
    pub calendars: Vec<String>,
    /// "running" | "stopping" | "stopped".
    pub status: String,
    /// Current activity string, e.g. "stamping sub/notes.txt".
    pub current: String,
    /// Number of passes completed.
    pub pass: u32,
    pub last_pass_at: Option<String>,
    pub last_pass_files: usize,
    pub last_pass_errors: usize,
    pub last_pass_changes: usize,
    #[serde(default)]
    pub counts: Counts,
}

impl DaemonMeta {
    pub fn new(pid: i32, started_at: String, dir: String, shadow: Option<String>, interval_secs: u64, timeout_secs: u64, calendars: Vec<String>) -> Self {
        DaemonMeta {
            version: 1,
            pid,
            started_at,
            dir,
            shadow,
            interval_secs,
            timeout_secs,
            calendars,
            status: "running".into(),
            current: "starting…".into(),
            pass: 0,
            last_pass_at: None,
            last_pass_files: 0,
            last_pass_errors: 0,
            last_pass_changes: 0,
            counts: Counts::default(),
        }
    }
}

pub fn state_dir(root: &Path, shadow: Option<&str>) -> PathBuf {
    match shadow {
        Some(name) => root.join(name),
        None => root.to_path_buf(),
    }
}

pub fn state_path(root: &Path, shadow: Option<&str>) -> PathBuf {
    state_dir(root, shadow).join(DAEMON_STATE_FILE)
}

pub fn log_path(root: &Path, shadow: Option<&str>) -> PathBuf {
    state_dir(root, shadow).join(DAEMON_LOG_FILE)
}

pub fn load_meta(root: &Path, shadow: Option<&str>) -> Option<DaemonMeta> {
    let path = state_path(root, shadow);
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_meta(root: &Path, shadow: Option<&str>, meta: &DaemonMeta) -> anyhow::Result<()> {
    let json = serde_json::to_string_pretty(meta)?;
    watch::atomic_write(&state_path(root, shadow), json.as_bytes())
}

pub fn append_log(root: &Path, shadow: Option<&str>, line: &str) -> anyhow::Result<()> {
    let path = log_path(root, shadow);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(f, "{}", line)?;
    Ok(())
}

/// Is a process with `pid` alive? Uses `kill -0` (POSIX).
pub fn is_alive(pid: i32) -> bool {
    if pid <= 0 { return false; }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn is_pid_running_with_meta(meta: &DaemonMeta, root: &Path, shadow: Option<&str>) -> bool {
    if !is_alive(meta.pid) {
        return false;
    }
    // Cheap sanity check that the state file still matches whoever we trust.
    match load_meta(root, shadow) {
        Some(current) => current.pid == meta.pid,
        None => false,
    }
}

// ------------------------------------------------------------ daemon process

/// The detached daemon process: runs the monitor loop over `root` forever
/// until it receives SIGINT/SIGTERM.
pub async fn run_daemon(
    roots: Vec<PathBuf>,
    shadow: Option<String>,
    interval: Duration,
    timeout: Duration,
    calendars: Vec<String>,
) -> anyhow::Result<i32> {
    let root = roots[0].clone();
    let started_at = utc_now(SystemTime::now());
    let mut meta = DaemonMeta::new(
        std::process::id() as i32,
        started_at.clone(),
        roots.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "),
        shadow.clone(),
        interval.as_secs(),
        timeout.as_secs(),
        calendars.clone(),
    );
    save_meta(&root, shadow.as_deref(), &meta)?;
    append_log(&root, shadow.as_deref(), &format!("[{}] daemon started (pid {}, shadow {:?}, roots: {})", started_at, std::process::id(), shadow, meta.dir))?;

    // Persistent per-root monitor state.
    let mut monitor_states: Vec<(PathBuf, monitor::MonitorState)> = Vec::new();
    for root in &roots {
        monitor_states.push((root.clone(), monitor::load_state(root, shadow.as_deref())?));
    }

    let mut shutdown = false;
    loop {
        if shutdown { break; }
        meta.pass += 1;
        meta.status = "running".into();
        meta.current = format!("scanning pass {}", meta.pass);
        save_meta(&root, shadow.as_deref(), &meta)?;

        let mut total_errors = 0usize;
        let mut total_changes = 0usize;
        let mut total_files = 0usize;
        for (dir, mstate) in monitor_states.iter_mut() {
            let shadow_ref = shadow.as_deref();
            let mut activity_sink = |action: &str, rel: &str| {
                meta.current = format!("{} {} ({})", action, rel, dir.file_name().unwrap_or_default().to_string_lossy());
                let _ = save_meta(&root, shadow_ref, &meta);
                let line = format!("[{}] {} {} ({})", utc_now(SystemTime::now()), action, rel, dir.display());
                let _ = append_log(&root, shadow_ref, &line);
            };
            let outcomes = monitor::run_pass(
                dir,
                mstate,
                &calendars,
                timeout,
                shadow_ref,
                Some(&mut activity_sink),
            )
            .await?;

            for outcome in &outcomes {
                total_files += 1;
                match outcome.state.as_str() {
                    "error" => { total_errors += 1; meta.counts.error += 1; }
                    "stamped" => { total_changes += 1; meta.counts.stamped += 1; }
                    "re-stamped" => { total_changes += 1; meta.counts.restamped += 1; }
                    "verified" => { meta.counts.verified += 1; }
                    "unchanged" => { meta.counts.unchanged += 1; }
                    "removed" => { total_changes += 1; meta.counts.removed += 1; }
                    _ => {}
                }
            }
            monitor::save_state(dir, shadow_ref, mstate)?;
        }

        meta.current = format!("idle — pass {} complete", meta.pass);
        meta.last_pass_at = Some(utc_now(SystemTime::now()));
        meta.last_pass_files = total_files;
        meta.last_pass_errors = total_errors;
        meta.last_pass_changes = total_changes;
        save_meta(&root, shadow.as_deref(), &meta)?;
        append_log(
            &root,
            shadow.as_deref(),
            &format!("[{}] pass {} complete: {} file(s), {} errors, {} changed",
                     utc_now(SystemTime::now()), meta.pass, total_files, total_errors, total_changes),
        )?;

        // Sleep until the next pass or until shutdown.
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => { shutdown = true; }
            _ = sigterm.recv() => { shutdown = true; }
            _ = tokio::time::sleep(interval) => {}
        }
    }

    let now_s = utc_now(SystemTime::now());
    meta.status = "stopped".into();
    meta.current = "stopped".into();
    save_meta(&root, shadow.as_deref(), &meta)?;
    append_log(&root, shadow.as_deref(), &format!("[{}] daemon stopped", now_s))?;
    Ok(0)
}

/// Spawn the detached daemon process.
pub fn spawn_daemon(
    roots: &[PathBuf],
    shadow: Option<&str>,
    interval: Duration,
    timeout: Duration,
    calendars: &[String],
) -> anyhow::Result<std::process::Child> {
    let exe = std::env::current_exe().context("cannot resolve current executable")?;
    let log = log_path(&roots[0], shadow);
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)?;
    }
    let log_out = fs::OpenOptions::new().create(true).append(true).open(&log)
        .with_context(|| format!("cannot open log file {}", log.display()))?;
    let stdout = log_out.try_clone()?;
    let stderr = log_out.try_clone()?;

    let mut args: Vec<String> = vec!["daemon".into(), "run".into()];
    for root in roots {
        args.push(root.display().to_string());
    }
    args.push("--interval".into());
    args.push(interval.as_secs().to_string());
    args.push("--timeout".into());
    args.push(timeout.as_secs().to_string());
    if let Some(name) = shadow {
        args.push("--shadow-dir".into());
        args.push(name.to_string());
    } else {
        args.push("--no-shadow".into());
    }
    if !calendars.is_empty() {
        args.push("--calendars".into());
        args.push(calendars.join(","));
    }

    let mut cmd = std::process::Command::new(exe);
    cmd.args(&args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr));
    let child = cmd.spawn().context("failed to spawn daemon process")?;
    Ok(child)
}

// ------------------------------------------------------------ status board

/// One-shot print of the daemon's current state (used when stdin is not a
/// TTY, or when the board cannot render). Returns the exit code to use.
pub fn print_status_one_shot(root: &Path, shadow: Option<&str>) -> i32 {
    let Some(meta) = load_meta(root, shadow) else {
        println!("daemon: not running (no state file at {})", state_path(root, shadow).display());
        return 3;
    };
    if !is_alive(meta.pid) {
        println!("daemon: not running (last status was \"{}\", pid {} no longer alive)", meta.status, meta.pid);
        println!("  started:  {}", meta.started_at);
        return 3;
    }
    println!("daemon: running");
    println!("  pid:      {}", meta.pid);
    println!("  dir:      {}", meta.dir);
    println!("  started:  {}", meta.started_at);
    println!("  shadow:   {}", meta.shadow.as_deref().unwrap_or("(none)"));
    println!("  interval: {}s · pass {} · last pass {}", meta.interval_secs, meta.pass, meta.last_pass_at.as_deref().unwrap_or("never"));
    println!("  current:  {}", meta.current);
    println!("  last:     {} file(s) · {} errors · {} changed", meta.last_pass_files, meta.last_pass_errors, meta.last_pass_changes);
    println!("  counts:   {} stamped · {} restamped · {} verified · {} unchanged · {} removed · {} errors",
             meta.counts.stamped, meta.counts.restamped, meta.counts.verified, meta.counts.unchanged, meta.counts.removed, meta.counts.error);
    let _ = meta; // silence unused in this branch
    0
}

struct BoardState {
    last_pass: u32,
}

/// Check whether `root` has the given shadow setting: pass shadow through.
pub async fn attach_board(root: &Path, shadow: Option<&str>) -> anyhow::Result<i32> {
    use std::io::IsTerminal;
    use std::io::Read;

    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Ok(print_status_one_shot(root, shadow));
    }

    // Enter raw mode; restore on drop.
    let stty_started = enter_raw_mode();
    let _guard = RawModeGuard { active: stty_started };

    let (tx, rx) = std::sync::mpsc::channel::<u8>();
    let stdin_alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let tx = tx.clone();
        let stdin_alive = stdin_alive.clone();
        std::thread::spawn(move || {
            let mut stdin = std::io::stdin();
            loop {
                if !stdin_alive.load(std::sync::atomic::Ordering::Relaxed) { break; }
                let mut buf = [0u8; 1];
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => { let _ = tx.send(buf[0]); }
                    Err(_) => break,
                }
            }
        });
    }

    let mut board = BoardState { last_pass: 0 };
    let mut exit_code = 0;

    'board: loop {
        let meta = load_meta(root, shadow);
        if let Some(m) = &meta {
            if !is_alive(m.pid) && m.status == "stopped" {
                render_stopped(root, shadow, m)?;
                exit_code = 3;
                break 'board;
            }
            if !is_alive(m.pid) && m.pass > board.last_pass {
                // The daemon died between passes — treat as not-running.
                render_dead(root, shadow, m)?;
                exit_code = 3;
                break 'board;
            }
            board.last_pass = m.pass;
        }
        render_board(root, shadow, &meta, None)?;

        // Wait for input or the next refresh tick.
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(b) => match b {
                b'q' | b'Q' | 0x1b | 0x03 => {
                    println!("\r\ndetached — daemon still running; `ots daemon stop {}` to shut it down", root.display());
                    exit_code = 0;
                    break 'board;
                }
                b's' | b'S' => {
                    exit_code = do_stop(root, shadow, &meta)?;
                    break 'board;
                }
                _ => {}
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break 'board,
        }
    }

    stdin_alive.store(false, std::sync::atomic::Ordering::Relaxed);
    leave_raw_mode();
    let _ = &board;
    Ok(exit_code)
}

fn enter_raw_mode() -> bool {
    std::process::Command::new("stty")
        .args(["raw", "-echo"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn leave_raw_mode() {
    let _ = std::process::Command::new("stty")
        .args(["sane"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

struct RawModeGuard {
    active: bool,
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.active {
            leave_raw_mode();
        }
    }
}

fn render_board(root: &Path, shadow: Option<&str>, meta: &Option<DaemonMeta>, error: Option<&str>) -> anyhow::Result<()> {
    // ANSI: move cursor up and clear (draw in place).
    print!("\x1b[H\x1b[2J");
    println!("  ┌─ ots-monitor daemon ─────────────────────────────────────────────┐");
    match meta {
        Some(m) => {
            let alive = is_alive(m.pid);
            let status_color = if alive { "\x1b[32m" } else { "\x1b[31m" };
            println!(
                "  │ {}{}{} pid {}{}  ·  {} ({})",
                status_color,
                if alive { "RUNNING" } else { "NOT RUNNING" },
                "\x1b[0m",
                m.pid,
                "",
                m.started_at,
                m.status
            );
            let dir_display = m.dir.clone();
            println!("  │ dir:      {}", dir_display);
            println!("  │ shadow:   {}", m.shadow.as_deref().unwrap_or("(none)"));
            println!("  │ interval: {}s  ·  pass {}  ·  last pass: {}", m.interval_secs, m.pass, m.last_pass_at.as_deref().unwrap_or("never"));
            println!("  │ current:  {}", m.current);
            println!("  │ last:     {} file(s) · {} errors · {} changed · {} total", m.last_pass_files, m.last_pass_errors, m.last_pass_changes, m.pass);
            println!("  │ counts:   {} stamped · {} restamped · {} verified · {} unchanged", m.counts.stamped, m.counts.restamped, m.counts.verified, m.counts.unchanged);
            println!("  │           {} removed · {} errors", m.counts.removed, m.counts.error);
            if let Some(err) = error {
                println!("  │ \x1b[31merror: {}\x1b[0m", err);
            }
            // Recent log lines
            println!("  │ recent:");
            for line in recent_log_lines(root, shadow, 3) {
                println!("  │   {}", line);
            }
        }
        None => {
            println!("  │ \x1b[31mNO SEEN DAEMON\x1b[0m (state file missing)");
            println!("  │ start one:  ots daemon {}", root.display());
        }
    }
    println!("  └──────────────────────────────────────────────────────────────────┘");
    println!();
    println!("  q/Esc detach (daemon keeps running)  ·  s shutdown the daemon");
    Ok(())
}

fn render_stopped(root: &Path, _shadow: Option<&str>, _meta: &DaemonMeta) -> anyhow::Result<()> {
    print!("\x1b[H\x1b[2J");
    println!("  ┌─ ots-monitor daemon ─────────────────────────────────────────────┐");
    println!("  │ \x1b[32mDAEMON STOPPED\x1b[0m — {}", root.display());
    println!("  └──────────────────────────────────────────────────────────────────┘");
    println!();
    println!("  detached — no daemon is running for this directory.");
    Ok(())
}

fn render_dead(root: &Path, shadow: Option<&str>, meta: &DaemonMeta) -> anyhow::Result<()> {
    print!("\x1b[H\x1b[2J");
    println!("  ┌─ ots-monitor daemon ─────────────────────────────────────────────┐");
    println!("  │ \x1b[31mDAEMON DIED\x1b[0m (pid {} no longer alive)", meta.pid);
    println!("  │ last status: {} — {}", meta.status, meta.current);
    println!("  │ log: {}", log_path(root, shadow).display());
    println!("  └──────────────────────────────────────────────────────────────────┘");
    Ok(())
}

fn recent_log_lines(root: &Path, shadow: Option<&str>, max: usize) -> Vec<String> {
    let path = log_path(root, shadow);
    let raw = match fs::read_to_string(&path) {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    let mut lines: Vec<String> = raw.lines().map(|l| l.to_string()).collect();
    if lines.len() > max {
        lines = lines.split_off(lines.len() - max);
    }
    lines
}

/// Shut down the daemon process gracefully. Returns the board exit code.
pub fn do_stop(root: &Path, shadow: Option<&str>, meta: &Option<DaemonMeta>) -> anyhow::Result<i32> {
    do_stop_inner(root, shadow, meta)
}

fn do_stop_inner(root: &Path, shadow: Option<&str>, meta: &Option<DaemonMeta>) -> anyhow::Result<i32> {
    let Some(m) = meta.clone() else {
        println!("\r\ndaemon: no daemon found for {}", root.display());
        return Ok(3);
    };
    if !is_alive(m.pid) {
        println!("\r\ndaemon: already not running (pid {})", m.pid);
        return Ok(0);
    }
    println!("\r\nshutting down daemon pid {} … (TERM)", m.pid);
    send_signal(m.pid, "TERM")?;
    // Wait up to 10s for it to exit.
    for _ in 0..50 {
        if !is_alive(m.pid) {
            println!("daemon stopped (pid {})", m.pid);
            let mut m2 = m.clone();
            m2.status = "stopped".into();
            m2.current = "stopped".into();
            let _ = save_meta(root, shadow, &m2);
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("warning: pid {} did not exit in 10s — sending KILL", m.pid);
    send_signal(m.pid, "KILL")?;
    for _ in 0..25 {
        if !is_alive(m.pid) {
            println!("daemon killed (pid {})", m.pid);
            let mut m2 = m.clone();
            m2.status = "stopped".into();
            m2.current = "stopped".into();
            let _ = save_meta(root, shadow, &m2);
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("error: pid {} still alive after KILL", m.pid);
    Ok(1)
}

fn send_signal(pid: i32, sig: &str) -> anyhow::Result<()> {
    let status = std::process::Command::new("kill")
        .args([&format!("-{sig}"), &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    if !status.success() {
        bail!("kill -{sig} {pid} failed (exit {status})");
    }
    Ok(())
}

pub fn utc_now(now: SystemTime) -> String {
    let secs = now
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let tod = secs % 86400;
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    let z = days as i64 + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Absolute path of a CLI-provided directory (must exist).
pub fn absolutize(path: &Path) -> anyhow::Result<PathBuf> {
    let abs = std::path::absolute(path).context("cannot resolve absolute path")?;
    Ok(abs)
}
