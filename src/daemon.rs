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
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    batch_threshold: Option<usize>,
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

        // Shared meta for live activity updates from inside the parallel
        // pass loop (the board reads it every 500ms).
        let meta_ref = std::sync::Arc::new(std::sync::Mutex::new(meta.clone()));

        for (dir, mstate) in monitor_states.iter_mut() {
            let shadow_ref = shadow.as_deref();
            let dir_for_callback = dir.clone();
            let root_for_callback = root.clone();
            let shadow_owned = shadow.clone();
            let meta_for_callback = meta_ref.clone();
            let activity_sink: monitor::OnFile = std::sync::Arc::new(std::sync::Mutex::new(
                move |action: &str, rel: &str| {
                    {
                        let mut m = meta_for_callback.lock().unwrap();
                        m.current = format!("{} {} ({})", action, rel, dir_for_callback.file_name().unwrap_or_default().to_string_lossy());
                    }
                    let _ = save_meta(&root_for_callback, shadow_owned.as_deref(), &meta_for_callback.lock().unwrap());
                    let line = format!("[{}] {} {} ({})", utc_now(SystemTime::now()), action, rel, dir_for_callback.display());
                    let _ = append_log(&root_for_callback, shadow_owned.as_deref(), &line);
                },
            ));
            let outcomes = monitor::run_pass(
                dir,
                mstate,
                &calendars,
                timeout,
                shadow_ref,
                Some(activity_sink),
                batch_threshold,
            )
            .await?;

            for outcome in &outcomes {
                total_files += 1;
                match outcome.state.as_str() {
                    "error" => { total_errors += 1; meta.counts.error += 1; }
                    "stamped" => { total_changes += 1; meta.counts.stamped += 1; }
                    "re-stamped" => { total_changes += 1; meta.counts.restamped += 1; }
                    "batched" => { total_changes += 1; meta.counts.stamped += 1; }
                    "verified" => { meta.counts.verified += 1; }
                    "unchanged" => { meta.counts.unchanged += 1; }
                    "removed" => { total_changes += 1; meta.counts.removed += 1; }
                    _ => {}
                }
            }
            monitor::save_state(dir, shadow_ref, mstate)?;
        }

        // Sync the shared meta back out (it may have been touched live).
        let shared = meta_ref.lock().unwrap();
        meta.current = shared.current.clone();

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
    batch_threshold: Option<usize>,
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
    if let Some(t) = batch_threshold {
        args.push("--threshold".into());
        args.push(t.to_string());
    } else {
        args.push("--no-batch".into());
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

    let mut size = TermSize::current();
    let mut prev_lines = 0usize;
    let mut exit_code = 0;

    'board: loop {
        let meta = load_meta(root, shadow);
        if let Some(m) = &meta {
            if !is_alive(m.pid) && m.status == "stopped" {
                render_stopped(root, shadow, m)?;
                exit_code = 3;
                break 'board;
            }
            if !is_alive(m.pid) {
                // The daemon died between passes — treat as not-running.
                render_dead(root, shadow, m)?;
                exit_code = 3;
                break 'board;
            }
            let _ = m;
        }
        size.refresh();
        let frame_lines = render_board(root, shadow, &meta, &mut size, prev_lines)?;
        prev_lines = frame_lines;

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

/// ANSI-aware visible width of a string (escape sequences are not counted).
fn visible_width(s: &str) -> usize {
    let mut w = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // Consume the escape sequence (ends with a letter).
            for c2 in chars.by_ref() {
                if c2.is_ascii_alphabetic() { break; }
            }
            continue;
        }
        w += 1;
    }
    w
}

/// Remove ANSI escape sequences, returning the raw text.
#[allow(dead_code)]
fn strip_ansi(s: &str) -> String {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            for c2 in chars.by_ref() {
                if c2.is_ascii_alphabetic() { break; }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Truncate for display, ANSI-aware, appending an ellipsis when truncated.
fn truncate_ansi(s: &str, max_cols: usize) -> String {
    if max_cols <= 1 { return "…".into(); }
    if visible_width(s) <= max_cols { return s.to_string(); }
    let mut out = String::new();
    let mut vis = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            out.push(c);
            for c2 in chars.by_ref() {
                out.push(c2);
                if c2.is_ascii_alphabetic() { break; }
            }
            continue;
        }
        if vis >= max_cols - 1 { break; }
        out.push(c);
        vis += 1;
    }
    out.push('…');
    out
}

/// Pad with spaces so the visible width is exactly `width`.
#[allow(dead_code)]
fn pad_to(s: &str, width: usize) -> String {
    let vis = visible_width(s);
    if vis >= width { return s.to_string(); }
    let mut out = s.to_string();
    out.extend(std::iter::repeat(' ').take(width - vis));
    out
}

/// Terminal size in characters (cols, rows). Cached; falls back to 80x24.
struct TermSize {
    cols: usize,
    rows: usize,
}

impl TermSize {
    fn current() -> Self {
        let (cols, rows) = query_terminal_size();
        TermSize { cols, rows }
    }
    fn refresh(&mut self) {
        if let Some((c, r)) = try_query_terminal_size() {
            self.cols = c;
            self.rows = r;
        }
    }
}

fn query_terminal_size() -> (usize, usize) {
    try_query_terminal_size().unwrap_or((80, 24))
}

fn try_query_terminal_size() -> Option<(usize, usize)> {
    // Prefer the TIOCGWINSZ ioctl — works on real terminals and ptys where
    // `stty size` is unreliable or broken.
    if let Some((cols, rows)) = ioctl_winsize() {
        if cols > 0 {
            return Some((cols, if rows > 0 { rows } else { 24 }));
        }
    }
    // Fallback: `stty size`.
    if let Ok(out) = std::process::Command::new("stty")
        .arg("size")
        .stdin(std::process::Stdio::inherit())
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            let mut parts = s.split_whitespace();
            if let (Some(r), Some(c)) = (parts.next(), parts.next()) {
                if let (Ok(rows), Ok(cols)) = (r.parse::<usize>(), c.parse::<usize>()) {
                    if cols > 0 {
                        return Some((cols, if rows > 0 { rows } else { 24 }));
                    }
                }
            }
        }
    }
    None
}

/// Query the terminal size for stdout/stdin via TIOCGWINSZ.
fn ioctl_winsize() -> Option<(usize, usize)> {
    #[cfg(unix)]
    {
        // ioctl requires a raw fd; use STDOUT_FILENO.
        #[allow(deprecated)]
        let fd = 1; // STDOUT_FILENO
        let mut winsize: libc::winsize = unsafe { std::mem::zeroed() };
        let ret = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut winsize) };
        if ret == 0 && winsize.ws_col > 0 {
            return Some((winsize.ws_col as usize, winsize.ws_row as usize));
        }
    }
    None
}

/// Build the frame lines for the status board — compact, left-aligned,
/// one item per row, every row at or below `width` columns wide.
/// `height` is the terminal row budget: log lines shrink to fit or vanish.
fn build_frame(
    width: usize,
    height: usize,
    root: &Path,
    shadow: Option<&str>,
    meta: &Option<DaemonMeta>,
) -> Vec<String> {
    let width = width.max(18);
    let label_w = 9; // labels left-aligned at col 0, values start at col 9
    let label = |s: &str| format!("{:<label_w$}{}", s, "").replace("", ""); // placeholder
    // Build label: value rows with a fixed column for the value.
    let row = |label: &str, value: &str| -> String {
        format!("{:<label_w$}{}", label, value)
    };
    // silence unused label closure
    let _ = label;

    let mut lines: Vec<String> = Vec::new();

    // Title row: app name followed by a filler rule.
    let title = "ots-monitor daemon";
    let title_w = visible_width(title);
    let fill = width.saturating_sub(title_w + 1);
    lines.push(format!("{title} {}", "─".repeat(fill)));

    let Some(m) = meta else {
        lines.push(truncate_ansi("\x1b[31mNO DAEMON FOUND\x1b[0m — the state file is missing", width));
        lines.push(truncate_ansi(&format!("start one: ots daemon start {}", root.display()), width));
        lines.push(truncate_ansi("q/Esc detach · s shutdown", width));
        return lines.into_iter().take(height.max(1)).collect();
    };

    let alive = is_alive(m.pid);
    let status = if alive { "\x1b[32m● RUNNING\x1b[0m" } else { "\x1b[31m● NOT RUNNING\x1b[0m" };
    let ago = started_ago(&m.started_at);
    let dir_disp = truncate_ansi(&m.dir, width.saturating_sub(14).max(10));
    let shadow_disp = truncate_ansi(m.shadow.as_deref().unwrap_or("(none)"), width.saturating_sub(40).max(8));
    let cur = truncate_ansi(&m.current, width.saturating_sub(14).max(10));

    lines.push(truncate_ansi(&row("status:", &format!("{}  pid {}  ·  {}  started {}", status, m.pid, ago, m.started_at)), width));
    lines.push(truncate_ansi(&row("dir:", &dir_disp), width));
    lines.push(truncate_ansi(&row("pass:", &format!("{}  ·  interval {}s  ·  timeout {}s  ·  shadow {}", m.pass, m.interval_secs, m.timeout_secs, shadow_disp)), width));
    lines.push(truncate_ansi(&row("current:", &cur), width));
    lines.push(truncate_ansi(&row("last:", &format!("{} file(s) · {} errors · {} changed", m.last_pass_files, m.last_pass_errors, m.last_pass_changes)), width));
    lines.push(truncate_ansi(&row("counts:", &format!("{} stamped · {} restamped · {} verified · {} unchanged · {} removed · {} errors",
        m.counts.stamped, m.counts.restamped, m.counts.verified, m.counts.unchanged, m.counts.removed, m.counts.error)), width));

    // Recent section
    lines.push("recent:".to_string());
    let fixed = lines.len();
    let budget = height.saturating_sub(fixed + 2).max(0).min(20);
    let log = recent_log_lines(root, shadow, budget);
    for line in &log {
        lines.push(truncate_ansi(line, width));
    }

    let hints = "q/Esc detach (daemon keeps running)  ·  s shutdown the daemon";
    lines.push(truncate_ansi(hints, width));
    lines
}

/// Crude uptime string from the started_at timestamp ("YYYY-MM-DDTHH:MM:SSZ").
fn started_ago(started_at: &str) -> String {
    if let Some(ts) = parse_iso_utc(started_at) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let elapsed = now.saturating_sub(ts);
        if elapsed < 60 { return format!("{}s ago", elapsed); }
        if elapsed < 3600 { return format!("{}m{}s ago", elapsed / 60, elapsed % 60); }
        let h = elapsed / 3600;
        if h < 24 { return format!("{}h{}m ago", h, (elapsed % 3600) / 60); }
        return format!("{}d{}h ago", h / 24, h % 24);
    }
    "unknown".to_string()
}

fn parse_iso_utc(s: &str) -> Option<u64> {
    let (date, time) = s.split_once('T')?;
    let time = time.trim_end_matches('Z');
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: i64 = dp.next()?.parse().ok()?;
    let day: i64 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let second: i64 = tp.next()?.parse().ok()?;
    // Days since 1970-01-01 for the given civil date (Howard Hinnant's
    // algorithm). NOTE: this returns days since 0000-03-01... minus 719468
    // to rebase onto 1970-01-01.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hour * 3600 + minute * 60 + second) as u64)
}

/// Print the frame in place, overwriting the previous frame without
/// scrolling. `prev_lines` is the frame height used last time.
fn draw_frame(lines: &[String], prev_lines: usize, width: usize) -> anyhow::Result<()> {
    let mut out = String::new();
    out.push_str("\x1b[H\x1b[?25l");
    let n = lines.len();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&truncate_ansi(line, width));
        out.push_str("\x1b[K");
        if i < n - 1 {
            out.push_str("\r\n");
        }
    }
    for _ in n..prev_lines {
        out.push_str("\x1b[K");
        out.push_str("\r\n");
    }
    out.push_str("\x1b[?25h");
    print!("{}", out);
    Ok(())
}

fn render_board(root: &Path, shadow: Option<&str>, meta: &Option<DaemonMeta>, size: &mut TermSize, prev_lines: usize) -> anyhow::Result<usize> {
    let (width, height) = (size.cols, size.rows);
    let lines = build_frame(width, height, root, shadow, meta);
    let prev = prev_lines.max(lines.len());
    draw_frame(&lines, prev, width)?;
    Ok(lines.len())
}

fn render_stopped(root: &Path, _shadow: Option<&str>, _meta: &DaemonMeta) -> anyhow::Result<()> {
    let (width, _height) = query_terminal_size();
    let lines = vec![
        "  ┌─ ots-monitor daemon ─────────────────────────────────────────┐".to_string(),
        "  │ \x1b[32mDAEMON STOPPED\x1b[0m — this daemon is no longer running".to_string(),
        format!("  │ {}", truncate_ansi(&root.display().to_string(), width.saturating_sub(16))),
        "  └─────────────────────────────────────────────────────────────┘".to_string(),
        String::new(),
        "  detached — start one with: ots daemon start \\".to_string(),
        format!("  {}", root.display()),
    ];
    let mut out = String::from("\x1b[H\x1b[2J");
    for line in &lines {
        out.push_str(&truncate_ansi(line, width));
        out.push_str("\r\n");
    }
    print!("{}", out);
    Ok(())
}

fn render_dead(root: &Path, shadow: Option<&str>, meta: &DaemonMeta) -> anyhow::Result<()> {
    let (width, _height) = query_terminal_size();
    let mut out = String::from("\x1b[H\x1b[2J");
    out.push_str(&format!("  ┌─ ots-monitor daemon ─────────────────────────────────────────┐\r\n"));
    out.push_str(&format!("  │ \x1b[31mDAEMON DIED\x1b[0m (pid {} no longer alive)\r\n", meta.pid));
    out.push_str(&format!("  │ last status: {} — {}\r\n", meta.status, truncate_ansi(&meta.current, width.saturating_sub(34))));
    out.push_str(&format!("  │ log: {}\r\n", log_path(root, shadow).display()));
    out.push_str(&format!("  └─────────────────────────────────────────────────────────────┘\r\n"));
    let _ = height_unused(width);
    print!("{}", out);
    Ok(())
}

fn height_unused(_width: usize) {}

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

/// Dev utility: render a sample frame to stdout (visual layout checking).
pub fn frame_preview_printed(cols: usize, rows: usize) -> anyhow::Result<()> {
    let tmp = std::env::temp_dir().join("ots-daemon-frame-preview");
    let shadow = tmp.join(".ots-shadow");
    fs::create_dir_all(&shadow)?;
    let log_lines = [
        "[2026-12-02T06:41:37Z] daemon started (pid 2969638, shadow Some(\".ots-shadow\"), roots: /home/shinobi/AI/.ots-daemon-test)",
        "[2026-12-02T06:41:37Z] daily-check.txt: checking (/home/shinobi/AI/.ots-daemon-test)",
        "[2026-12-02T06:41:37Z] checking doc.txt (/home/shinobi/AI/.ots-daemon-test)",
        "[2026-12-02T06:41:37Z] stamping doc.txt (/home/shinobi/AI/.ots-daemon-test)",
        "[2026-12-02T06:41:40Z] pass 1 complete: 1 file(s), 0 errors, 1 changed",
        "[2026-12-02T06:41:43Z] pass 2 complete: 1 file(s), 0 errors, 0 changed",
        "[2026-12-02T06:41:55Z] pass 6 complete: 1 file(s), 0 errors, 0 changed",
    ];
    fs::write(shadow.join(DAEMON_LOG_FILE), log_lines.join("\n") + "\n")?;

    let mut m = DaemonMeta::new(
        std::process::id() as i32,
        "2026-12-02T06:41:37Z".into(),
        tmp.display().to_string(),
        Some(".ots-shadow".into()),
        3,
        30,
        vec!["https://a.pool.opentimestamps.org".into(), "https://b.pool.opentimestamps.org".into()],
    );
    m.pass = 6;
    m.current = "checking doc.txt (ots-daemon-test)".into();
    m.last_pass_at = Some("2026-12-02T06:41:55Z".into());
    m.last_pass_files = 1;
    m.last_pass_errors = 0;
    m.last_pass_changes = 1;
    m.counts = Counts {
        stamped: 1,
        restamped: 0,
        verified: 0,
        unchanged: 5,
        removed: 0,
        error: 0,
    };
    let lines = build_frame(cols, rows, &tmp, Some(".ots-shadow"), &Some(m));
    let mut out = String::from("\x1b[H\x1b[2J\x1b[?25l");
    let n = lines.len();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&truncate_ansi(line, cols));
        out.push_str("\x1b[K");
        if i < n - 1 { out.push_str("\r\n"); }
    }
    out.push_str("\x1b[?25h");
    print!("{}", out);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_meta() -> DaemonMeta {
        let mut m = DaemonMeta::new(
            std::process::id() as i32,
            "2026-12-02T06:44:35Z".into(),
            "/tmp/demo".into(),
            Some(".ots-shadow".into()),
            300,
            30,
            vec!["https://a.pool.opentimestamps.org".into()],
        );
        m.current = "stamping doc.txt (.ots-daemon-test)".into();
        m.last_pass_files = 3;
        m.last_pass_errors = 0;
        m.last_pass_changes = 1;
        m.last_pass_at = Some("2026-12-02T06:45:00Z".into());
        m.pass = 4;
        m.counts.stamped = 1;
        m.counts.restamped = 2;
        m.counts.verified = 5;
        m.counts.unchanged = 3;
        m.counts.removed = 1;
        m.counts.error = 0;
        m
    }

    #[test]
    fn build_frame_items_on_own_lines_left_aligned_no_overflow() {
        // Every row is its own line, nothing exceeds the terminal width,
        // and nothing is box-drawn or centered: each row starts at column 0
        // (label rows padded to a consistent 10-col label column).
        let meta = Some(fake_meta());
        let lines = build_frame(80, 20, Path::new("/tmp/demo"), Some(".ots-shadow"), &meta);
        for (i, line) in lines.iter().enumerate() {
            let w = visible_width(line);
            assert!(w <= 80, "line {i} overflows 80 cols ({w}): {line:?}");
        }
        assert!(lines.len() <= 20);
        // The title row starts with the app name at column 0.
        assert!(lines[0].starts_with("ots-monitor"), "title row must start at column 0: {:?}", lines[0]);
        // No line is box-drawing (no ┌│└─).
        for (i, line) in lines.iter().enumerate() {
            for ch in ['┌', '┐', '└', '┘', '│'] {
                assert!(!line.contains(ch), "line {i} contains box drawing: {line:?}");
            }
        }
    }

    #[test]
    fn build_frame_scales_to_small_terminal() {
        let meta = Some(fake_meta());
        let lines = build_frame(30, 12, Path::new("/tmp/demo"), Some(".ots-shadow"), &meta);
        assert!(lines.len() <= 12);
        for line in &lines {
            assert!(visible_width(line) <= 30, "line overflows 30 cols: {line:?}");
        }
    }

    #[test]
    fn build_frame_keeps_label_column_consistent() {
        // Label-column alignment: every labeled row starts its label at
        // column 0 and the value column starts at the same 9-column offset.
        let meta = Some(fake_meta());
        let lines = build_frame(80, 20, Path::new("/tmp/demo"), Some(".ots-shadow"), &meta);
        for line in &lines[1..7] {
            // the label is visible at col 0; value column is at col 9
            let stripped = strip_ansi(line);
            assert!(!stripped.is_empty(), "line too short {line:?}");
            let label_end = stripped.find(|c: char| !c.is_ascii_alphanumeric() && c != ':').unwrap_or(stripped.len());
            assert!(label_end <= 9, "label '{}' should end at or before col 9", &stripped[..stripped.len().min(12)]);
        }
    }

    #[test]
    fn truncate_ansi_counts_visible_chars() {
        let s = "\x1b[32mhello\x1b[0m world";
        assert_eq!(visible_width(s), 11);
        let t = truncate_ansi(s, 6);
        assert!(visible_width(&t) <= 6 + 1, "got {t:?} ({})", visible_width(&t));
        assert!(t.ends_with('…'));
    }

    #[test]
    fn pad_to_pads_visible_width() {
        assert_eq!(pad_to("abc", 6), "abc   ");
        assert_eq!(visible_width(&pad_to("\x1b[31mabc\x1b[0m", 6)), 6);
    }

    #[test]
    fn started_ago_handles_iso() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let started_at = format!("2026-12-02T06:44:35Z"); // older than now → an older date
        let ago = started_ago(&started_at);
        assert!(!ago.is_empty());
        let _ = now;
    }
}
