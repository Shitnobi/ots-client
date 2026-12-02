//! ots — a small OpenTimestamps client.
//!
//! Subcommands:
//!   stamp   <file>           manually timestamp an individual file
//!   status  <file>           inspect a file + .ots (offline)
//!   upgrade <file>           try to complete a pending timestamp now
//!   verify  <file>           check digest match and report attestations
//!   watch   <path>...        keep completing pending timestamps forever
//!   monitor <dir>...         watch directories for file changes and
//!                            re-stamp/verify them while running
//!   daemon  <dir>...         run the monitor for these directories as a
//!                            daemon and show the live status board

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use ots_client::{daemon, monitor, ots, watch};

#[derive(Parser)]
#[command(name = "ots", version, about = "OpenTimestamps client — stamp files, complete pending timestamps, keep directories current")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Flags for the `.ots` shadow directory.
#[derive(Args, Clone, Debug)]
struct ShadowArgs {
    /// Disable the shadow directory: store `.ots` files next to the data.
    #[arg(long)]
    no_shadow: bool,
    /// Shadow directory name (default: `.ots-shadow`).
    #[arg(long, env = "OTS_SHADOW_DIR", default_value = ots_client::ots::SHADOW_DEFAULT)]
    shadow_dir: String,
}

impl ShadowArgs {
    fn shadow(&self) -> Option<String> {
        ots::resolve_shadow(self.no_shadow, &self.shadow_dir)
    }
}

#[derive(Subcommand)]
enum Command {
    /// Manually timestamp an individual file
    Stamp {
        /// File to timestamp
        file: PathBuf,
        /// Where to write the .ots file (default: shadow dir, or beside the file with --no-shadow)
        #[arg(long, env = "OTS_OUT")]
        ots: Option<PathBuf>,
        /// Calendar(s) to submit to (default: the two canonical pools)
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        /// Per-calendar HTTP timeout (seconds)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Overwrite an existing .ots file
        #[arg(long)]
        force: bool,
        /// Print a JSON summary instead of human-readable output
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Inspect a file's timestamp offline
    Status {
        file: PathBuf,
        #[arg(long, env = "OTS_OTS")]
        ots: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Try to complete a pending timestamp now
    Upgrade {
        file: PathBuf,
        #[arg(long, env = "OTS_OTS")]
        ots: Option<PathBuf>,
        /// Per-calendar HTTP timeout (seconds)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Verify a file against its timestamp (structural check)
    Verify {
        file: PathBuf,
        #[arg(long, env = "OTS_OTS")]
        ots: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Keep directories timestamped and current while running: scans for
    /// file changes, verifies each changed file's timestamp, and makes a
    /// fresh timestamp (retaining the old one) if verification fails.
    Monitor {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Seconds between passes
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds (for new stamps)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Calendar(s) for new stamps (default: the two canonical pools)
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        /// Run exactly one pass and exit
        #[arg(long)]
        once: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Keep completing pending timestamps while the daemon runs
    Watch {
        /// Files, .ots files, or directories to watch (recursively)
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Seconds between passes
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Run exactly one pass and exit
        #[arg(long)]
        once: bool,
        /// Exit once every watched timestamp is complete
        #[arg(long)]
        exit_when_complete: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Run the monitor for these directories as a daemon, showing a live
    /// status board. Start:  `ots daemon start <dir>...`. Re-attach while
    /// it runs:  `ots daemon status <dir>...`. Shut it down:
    /// `ots daemon stop <dir>...`.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
}

#[derive(Subcommand)]
enum DaemonAction {
    /// Start the daemon (re-attach if it is already running) and show the
    /// live status board
    Start {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Seconds between passes
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds (for new stamps)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Calendar(s) for new stamps (default: the two canonical pools)
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Re-attach the status board to the running daemon (error if not running)
    Status {
        /// Directories to inspect (the daemon's state is looked up in the
        /// first directory's shadow directory)
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Shut down the running daemon for these directories
    Stop {
        /// Directories to stop (the daemon's state is looked up in the first
        /// directory's shadow directory)
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// The detached daemon process (internal — do not run directly)
    #[command(hide = true)]
    Run {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Seconds between passes
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Calendars to use for new stamps
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
}

fn shadow_path(file: &Path, shadow: Option<&str>) -> PathBuf {
    let managed = ots::managed_root_for(file);
    ots::ots_path_for(file, &managed, shadow)
}

fn resolve_calendars(arg: Option<Vec<String>>) -> Vec<String> {
    arg.filter(|v| !v.is_empty())
        .unwrap_or_else(|| ots::DEFAULT_CALENDARS.iter().map(|s| s.to_string()).collect())
}

fn print_status_human(target: &str, status: &ots::OtsStatus) {
    println!("digest:  {}", status.digest_hex);
    match status.digest_matches {
        Some(true) => println!("match:   OK (digest matches {})", target),
        Some(false) => println!("match:   MISMATCH (digest does not match {})", target),
        None => println!("match:   not checked"),
    }
    if status.bitcoin_heights.is_empty() && status.pending.is_empty() && status.unknown.is_empty() {
        println!("state:   EMPTY (no attestations)");
    } else {
        if !status.bitcoin_heights.is_empty() {
            println!("state:   CONFIRMED ({} bitcoin attestation(s))", status.bitcoin_heights.len());
            println!("blocks:  {}", status.bitcoin_heights.iter().map(|h| h.to_string()).collect::<Vec<_>>().join(", "));
        } else {
            println!("state:   PENDING");
        }
        if !status.pending.is_empty() {
            println!("pending:");
            for p in &status.pending {
                println!("  - {}", p);
            }
        }
        if !status.unknown.is_empty() {
            println!("unknown: {} attestation type(s)", status.unknown.len());
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Stamp { file, ots: ots_out, calendars, timeout, force, json, shadow } => {
            let shadow = shadow.shadow();
            let ots_out = ots_out.unwrap_or_else(|| shadow_path(&file, shadow.as_deref()));
            let data = std::fs::read(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            if !force && ots_out.exists() {
                bail!(
                    "{} already exists (pass --force to overwrite)",
                    ots_out.display()
                );
            }
            let cals = resolve_calendars(calendars);
            let bytes = ots::stamp(
                &data,
                &cals,
                Duration::from_secs(timeout),
            )
            .await
            .context("failed to stamp file")?;
            watch::atomic_write(&ots_out, &bytes)
                .with_context(|| format!("cannot write {}", ots_out.display()))?;

            let status = ots::inspect(&bytes, Some(&data))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "file": file.display().to_string(),
                        "ots": ots_out.display().to_string(),
                        "digest_hex": status.digest_hex,
                        "digest_matches": status.digest_matches,
                        "pending": status.pending,
                        "bitcoin_heights": status.bitcoin_heights,
                        "unknown": status.unknown,
                    }))?
                );
            } else {
                println!("stamped: {}", file.display());
                println!("ots:     {}", ots_out.display());
                print_status_human(file.to_str().unwrap_or("file"), &status);
                if !status.bitcoin_heights.is_empty() {
                    println!("note:   timestamp is already Bitcoin-anchored (rare)");
                } else {
                    println!("note:   timestamp is pending confirmation; use `ots upgrade {file}` or `ots watch {file}` to complete it", file = file.display());
                }
            }
        }
        Command::Status { file, ots: ots_path, json, shadow } => {
            let shadow = shadow.shadow();
            let ots_path = ots_path.unwrap_or_else(|| shadow_path(&file, shadow.as_deref()));
            let data = std::fs::read(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let ots_bytes = std::fs::read(&ots_path)
                .with_context(|| format!("cannot read {}", ots_path.display()))?;
            let status = ots::inspect(&ots_bytes, Some(&data))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print_status_human(file.to_str().unwrap_or("file"), &status);
            }
            if status.digest_matches != Some(true) {
                bail!("digest mismatch");
            }
        }
        Command::Upgrade { file, ots: ots_path, timeout, json, shadow } => {
            let shadow = shadow.shadow();
            let ots_path = ots_path.unwrap_or_else(|| shadow_path(&file, shadow.as_deref()));
            let data = std::fs::read(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let ots_bytes = std::fs::read(&ots_path)
                .with_context(|| format!("cannot read {}", ots_path.display()))?;

            let (new_bytes, new_status) = ots::upgrade(
                &data,
                &ots_bytes,
                Duration::from_secs(timeout),
            )
            .await?;

            let changed = new_bytes != ots_bytes;
            if changed {
                watch::atomic_write(&ots_path, &new_bytes)
                    .with_context(|| format!("cannot write {}", ots_path.display()))?;
            }

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "file": file.display().to_string(),
                        "ots": ots_path.display().to_string(),
                        "changed": changed,
                        "complete": new_status.is_complete(),
                        "digest_matches": new_status.digest_matches,
                        "pending": new_status.pending,
                        "bitcoin_heights": new_status.bitcoin_heights,
                        "unknown": new_status.unknown,
                    }))?
                );
            } else {
                println!("upgrade: {}", file.display());
                println!("ots:     {}", ots_path.display());
                if changed {
                    println!("status:  upgraded and saved");
                } else {
                    println!("status:  no change (still pending or calendars silent)");
                }
                print_status_human(file.to_str().unwrap_or("file"), &new_status);
            }
            if !new_status.is_complete() {
                std::process::exit(3);
            }
        }
        Command::Verify { file, ots: ots_path, json, shadow } => {
            let shadow = shadow.shadow();
            let ots_path = ots_path.unwrap_or_else(|| shadow_path(&file, shadow.as_deref()));
            let data = std::fs::read(&file)
                .with_context(|| format!("cannot read {}", file.display()))?;
            let ots_bytes = std::fs::read(&ots_path)
                .with_context(|| format!("cannot read {}", ots_path.display()))?;
            let status = ots::inspect(&ots_bytes, Some(&data))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                print_status_human(file.to_str().unwrap_or("file"), &status);
            }
            match status.digest_matches {
                Some(true) if status.is_confirmed() => {}
                Some(true) => {
                    eprintln!("unconfirmed: file digest matches, but the timestamp is not yet anchored in Bitcoin");
                    std::process::exit(3);
                }
                Some(false) => bail!("digest mismatch"),
                None => bail!("digest not checked"),
            }
        }
        Command::Monitor { dirs, interval, timeout, calendars, once, shadow } => {
            let config = monitor::MonitorConfig {
                roots: dirs,
                interval: Duration::from_secs(interval),
                timeout: Duration::from_secs(timeout),
                calendars: resolve_calendars(calendars),
                shadow: shadow.shadow(),
                once,
            };
            let code = monitor::monitor_run(&config).await?;
            std::process::exit(code);
        }
        Command::Watch { paths, interval, timeout, once, exit_when_complete, shadow } => {
            let config = watch::WatchConfig {
                paths,
                interval: Duration::from_secs(interval),
                timeout: Duration::from_secs(timeout),
                shadow: shadow.shadow(),
                once,
                exit_when_complete,
            };
            let code = watch::watch(&config).await?;
            std::process::exit(code);
        }
        Command::Daemon { action } => {
            match action {
                DaemonAction::Start { dirs, interval, timeout, calendars, shadow } => {
                    daemon_start(&dirs, shadow.shadow(), interval, timeout, calendars).await?;
                }
                DaemonAction::Status { dirs, shadow } => {
                    let code = daemon_status(&dirs, shadow.shadow()).await?;
                    std::process::exit(code);
                }
                DaemonAction::Stop { dirs, shadow } => {
                    let code = daemon_stop(&dirs, shadow.shadow().as_deref())?;
                    std::process::exit(code);
                }
                DaemonAction::Run { dirs, interval, timeout, calendars, shadow } => {
                    let shadow = shadow.shadow();
                    let code = daemon::run_daemon(
                        dirs,
                        shadow,
                        Duration::from_secs(interval),
                        Duration::from_secs(timeout),
                        resolve_calendars(calendars),
                    )
                    .await?;
                    std::process::exit(code);
                }
            }
        }
    }
    Ok(())
}

fn absolutize_dirs(dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for d in dirs {
        if !d.is_dir() {
            bail!("{} is not a directory", d.display());
        }
        out.push(std::path::absolute(d).context("cannot resolve absolute path")?);
    }
    Ok(out)
}

/// `ots daemon start <dirs>...` — spawn the daemon process (unless the
/// daemon for these dirs is already running) and attach the status board.
async fn daemon_start(dirs: &[PathBuf], shadow: Option<String>, interval: u64, timeout: u64, calendars: Option<Vec<String>>) -> Result<()> {
    let dirs = absolutize_dirs(dirs)?;
    let root = dirs[0].clone();
    let shadow = shadow.as_deref();

    // Already running? Re-attach instead of spawning.
    if let Some(meta) = daemon::load_meta(&root, shadow) {
        if daemon::is_alive(meta.pid) {
            eprintln!("daemon already running (pid {}) — re-attaching", meta.pid);
            let code = daemon::attach_board(&root, shadow).await?;
            std::process::exit(code);
        }
    }

    let cals = resolve_calendars(calendars);
    let child = daemon::spawn_daemon(
        &dirs,
        shadow,
        Duration::from_secs(interval),
        Duration::from_secs(timeout),
        &cals,
    )?;
    let pid = child.id() as i32;
    eprintln!("starting daemon (pid {})…", pid);

    // Wait for the state file to appear (the spawned daemon writes it).
    let mut meta = None;
    for _ in 0..100 {
        if let Some(m) = daemon::load_meta(&root, shadow) {
            meta = Some(m);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if meta.is_none() {
        eprintln!("warning: daemon did not report in within 10s (check the log)");
    }

    let code = daemon::attach_board(&root, shadow).await?;
    std::process::exit(code);
}

/// `ots daemon status <dirs>...` — re-attach the status board. Errors if
/// the daemon is not running for these directories.
async fn daemon_status(dirs: &[PathBuf], shadow: Option<String>) -> Result<i32> {
    let dirs = absolutize_dirs(dirs)?;
    let root = dirs[0].clone();
    let shadow = shadow.as_deref();
    let meta = daemon::load_meta(&root, shadow);
    let Some(m) = meta else {
        println!("daemon: not running for {}", root.display());
        println!("start one:  ots daemon start {}", root.display());
        return Ok(3);
    };
    if !daemon::is_alive(m.pid) {
        println!("daemon: not running for {}", root.display());
        println!("start one:  ots daemon start {}", root.display());
        return Ok(3);
    }
    daemon::attach_board(&root, shadow).await
}

/// `ots daemon stop <dirs>...` — shut down the daemon for these directories.
fn daemon_stop(dirs: &[PathBuf], shadow: Option<&str>) -> Result<i32> {
    let dirs = absolutize_dirs(dirs)?;
    let root = dirs[0].clone();
    let meta = daemon::load_meta(&root, shadow);
    let Some(m) = meta else {
        println!("daemon: not running for {}", root.display());
        return Ok(3);
    };
    if !daemon::is_alive(m.pid) {
        println!("daemon: not running for {} (pid {} is not alive)", root.display(), m.pid);
        return Ok(3);
    }
    daemon::do_stop(&root, shadow, &Some(m))
}
