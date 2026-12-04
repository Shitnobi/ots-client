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
use ots_client::{batch, daemon, monitor, ots, version, watch};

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
    /// Keep directories timestamped and current while running. Batch mode is the
    /// default: when the files needing stamps reach the batch threshold, they are
    /// stamped as ONE merkle-rooted batch. Below threshold (or with --no-batch),
    /// files are stamped individually.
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
        /// Files needing stamps before batch mode kicks in (default: 10)
        #[arg(long, default_value = "10")]
        threshold: usize,
        /// Disable batch mode (stamp every file individually)
        #[arg(long)]
        no_batch: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Version tracking: content-addressed versioned proofs for a watched
    /// directory (first copy of every file is always retained).
    ///
    /// Static file types are skipped entirely. Git repositories: file versioning
    /// is skipped (git tracks the files); instead the current git reference
    /// (HEAD commit + tree + dirty flag) is stamped into the shadow directory.
    /// Versioned filesystems (ZFS/Btrfs): all versioning stops.
    Version {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Seconds between passes (default 300)
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds (for git ref stamps)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Keep the latest N versions per file (always keeps the first)
        #[arg(long, env = "OTS_KEEP_LATEST", default_value = "10")]
        keep_latest: usize,
        /// Calendar(s) for the git-ref stamp
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        /// Run exactly one pass and exit
        #[arg(long)]
        once: bool,
        /// Skip the versioned-filesystem check (version everything even on ZFS/Btrfs)
        #[arg(long)]
        no_versioned_fs_check: bool,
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
    /// Batch stamping (alias for `ots monitor` — batch-aware). Collects new/changed files and stamps them as a single merkle-rooted batch once the set reaches the threshold. Below threshold, files are stamped individually.
    ///
    /// `ots batch <dir>... [--once] [--interval <secs>] [--timeout <secs>] [--calendars <list>] [--threshold <n>] [--no-shadow]`
    Batch {
        /// Directories to watch recursively
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Seconds between passes (default 300)
        #[arg(long, env = "OTS_INTERVAL", default_value = "300")]
        interval: u64,
        /// Per-calendar HTTP timeout in seconds (for new stamps)
        #[arg(long, env = "OTS_TIMEOUT", default_value = "30")]
        timeout: u64,
        /// Calendar(s) for new stamps (default: the two canonical pools)
        #[arg(long, env = "OTS_CALENDARS", value_delimiter = ',')]
        calendars: Option<Vec<String>>,
        /// Files needing stamps before batch mode kicks in (default: 10)
        #[arg(long, default_value = "10")]
        threshold: usize,
        /// Disable batch mode (stamp every file individually)
        #[arg(long)]
        no_batch: bool,
        /// Run exactly one pass and exit
        #[arg(long)]
        once: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Extract a per-file proof from a batch (re-reads current file).
    ///
    /// `ots proof <file> [--output <path>] [--json]`
    Proof {
        /// The file to extract a proof for (must be in some batch)
        file: PathBuf,
        /// Where to write the .ots file (default: shadow dir of the file's parent)
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Expand all batches in the watched directory(ies) into individual
    /// per-file .ots files. Prints the total bytes that would be written.
    /// Requires --yes to actually write.
    ///
    /// `ots expand <dir>... [--yes] [--no-shadow]`
    Expand {
        /// Directories to scan for batches
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Actually write the proofs (without this, only the estimate is printed)
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Delete old batches in the shadow dir. REQUIRES --i-understand-proof-loss
    /// and a very explicit warning. Default is keep everything forever.
    Prune {
        /// Directories to prune batches from
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Delete batches older than this duration (e.g. "30d", "24h")
        #[arg(long)]
        older_than: String,
        /// Required to actually delete — prints a warning before touching anything
        #[arg(long)]
        i_understand_proof_loss: bool,
        #[command(flatten)]
        shadow: ShadowArgs,
    },
    /// Run a batch-aware monitor for these directories as a daemon, showing a live
    /// status board (batch-rooted stamping is the default — `--no-batch` to
    /// force per-file). Start:  `ots daemon start <dir>...`. Re-attach while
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
        /// Files needing stamps before batch mode kicks in (default: 10)
        #[arg(long, default_value = "10")]
        threshold: usize,
        /// Disable batch mode (stamp every file individually)
        #[arg(long)]
        no_batch: bool,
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
        /// Files needing stamps before batch mode kicks in (default: 10)
        #[arg(long, default_value = "10")]
        threshold: usize,
        /// Disable batch mode (stamp every file individually)
        #[arg(long)]
        no_batch: bool,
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
        Command::Monitor { dirs, interval, timeout, calendars, once, threshold, no_batch, shadow } => {
            let batch_threshold = if no_batch { None } else { Some(threshold) };
            let code = monitor_run_over(&dirs, shadow.shadow().as_deref(), interval, timeout, calendars, batch_threshold, once).await?;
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
        Command::Batch { dirs, interval, timeout, calendars, threshold, no_batch, once, shadow } => {
            // `ots batch` is an alias for `ots monitor` (which defaults to batch mode).
            let batch_threshold = if no_batch { None } else { Some(threshold) };
            let code = monitor_run_over(&dirs, shadow.shadow().as_deref(), interval, timeout, calendars, batch_threshold, once).await?;
            std::process::exit(code);
        }
        Command::Proof { file, output, json, shadow } => {
            let shadow = shadow.shadow();
            let code = run_proof(&file, output.as_deref(), json, shadow.as_deref())?;
            std::process::exit(code);
        }
        Command::Expand { dirs, yes, shadow } => {
            let shadow = shadow.shadow();
            let code = run_expand(&dirs, yes, shadow.as_deref())?;
            std::process::exit(code);
        }
        Command::Prune { dirs, older_than, i_understand_proof_loss, shadow } => {
            let shadow = shadow.shadow();
            let code = run_prune(&dirs, &older_than, i_understand_proof_loss, shadow.as_deref())?;
            std::process::exit(code);
        }
        Command::Version { dirs, interval, timeout, keep_latest, calendars, once, no_versioned_fs_check, shadow } => {
            let shadow = shadow.shadow();
            let code = run_version(&dirs, shadow.as_deref(), interval, timeout, keep_latest, calendars, once, no_versioned_fs_check).await?;
            std::process::exit(code);
        }
        Command::Daemon { action } => {
            match action {
                DaemonAction::Start { dirs, interval, timeout, calendars, threshold, no_batch, shadow } => {
                    let batch_threshold = if no_batch { None } else { Some(threshold) };
                    daemon_start(&dirs, shadow.shadow(), interval, timeout, calendars, batch_threshold).await?;
                }
                DaemonAction::Status { dirs, shadow } => {
                    let code = daemon_status(&dirs, shadow.shadow()).await?;
                    std::process::exit(code);
                }
                DaemonAction::Stop { dirs, shadow } => {
                    let code = daemon_stop(&dirs, shadow.shadow().as_deref())?;
                    std::process::exit(code);
                }
                DaemonAction::Run { dirs, interval, timeout, calendars, threshold, no_batch, shadow } => {
                    let shadow = shadow.shadow();
                    let batch_threshold = if no_batch { None } else { Some(threshold) };
                    let code = daemon::run_daemon(
                        dirs,
                        shadow,
                        Duration::from_secs(interval),
                        Duration::from_secs(timeout),
                        resolve_calendars(calendars),
                        batch_threshold,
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
async fn daemon_start(dirs: &[PathBuf], shadow: Option<String>, interval: u64, timeout: u64, calendars: Option<Vec<String>>, batch_threshold: Option<usize>) -> Result<()> {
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
        batch_threshold,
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

// ───────────────────────────── Batch commands ─────────────────────────────

/// Shared batch-aware monitor loop used by `ots monitor` and `ots batch`.
async fn monitor_run_over(
    dirs: &[PathBuf],
    shadow: Option<&str>,
    interval_secs: u64,
    timeout_secs: u64,
    calendars: Option<Vec<String>>,
    batch_threshold: Option<usize>,
    once: bool,
) -> Result<i32> {
    let config = monitor::MonitorConfig {
        roots: dirs.to_vec(),
        interval: Duration::from_secs(interval_secs),
        timeout: Duration::from_secs(timeout_secs),
        calendars: resolve_calendars(calendars),
        shadow: shadow.map(|s| s.to_string()),
        batch_threshold,
        once,
    };
    monitor::monitor_run(&config).await
}

/// `ots proof <file>` — extract this file's proof from the batches.
fn run_proof(file: &Path, output: Option<&Path>, json: bool, shadow: Option<&str>) -> Result<i32> {
    if !file.is_file() {
        eprintln!("proof: {} does not exist", file.display());
        return Ok(1);
    }
    let managed_root = ots::managed_root_for(file);
    let Some((bytes, _manifest, batch_id)) = batch::proof_for_file(&managed_root, shadow, file)? else {
        eprintln!("proof: {} is not in any batch (stale, changed, or un-batched)", file.display());
        return Ok(3);
    };

    let out = output
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| ots::ots_path_for(file, &managed_root, shadow));
    let data = std::fs::read(file)?;
    let status = ots::inspect(&bytes, Some(&data))?;

    watch::atomic_write(&out, &bytes)
        .with_context(|| format!("cannot write {}", out.display()))?;

    let code = if status.is_complete() { 0 } else { 3 };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "file": file.display().to_string(),
                "ots": out.display().to_string(),
                "batch": batch_id,
                "digest_hex": status.digest_hex,
                "digest_matches": status.digest_matches,
                "pending": status.pending,
                "bitcoin_heights": status.bitcoin_heights,
                "unknown": status.unknown,
            }))?
        );
    } else {
        println!("proof:  {}", file.display());
        println!("ots:    {}", out.display());
        println!("batch:  {}", batch_id);
        print_status_human(file.to_str().unwrap_or("file"), &status);
    }
    Ok(code)
}

/// `ots expand <dir>...` — extract every proof from every batch in the dirs.
fn run_expand(dirs: &[PathBuf], yes: bool, shadow: Option<&str>) -> Result<i32> {
    let mut total_proofs = 0u64;
    let mut total_bytes = 0u64;
    let mut total_skipped = 0u64;
    let mut total_batches = 0u64;
    let mut total_batches_errored = 0u64;

    struct Pending {
        root: PathBuf,
        proofs: Vec<(String, Vec<u8>)>,
        #[allow(dead_code)]
        skipped: Vec<(String, String)>,
    }
    let mut all_pending: Vec<Pending> = Vec::new();

    for root in dirs {
        if !root.is_dir() {
            bail!("{} is not a directory", root.display());
        }
        let (proofs, skipped, batches_checked, batches_errored) = batch::build_all_proofs(root, shadow)?;
        total_batches += batches_checked as u64;
        total_batches_errored += batches_errored as u64;
        let bytes: u64 = proofs.iter().map(|(_, b)| b.len() as u64).sum();
        total_proofs += proofs.len() as u64;
        total_bytes += bytes;
        total_skipped += skipped.len() as u64;
        all_pending.push(Pending { root: root.clone(), proofs, skipped });
    }

    println!(
        "expand: {} proof(s) across {} batch(es) — total {} bytes ({} / {} skipped)",
        total_proofs,
        total_batches,
        total_bytes,
        total_skipped,
        total_batches_errored
    );
    if !yes {
        println!("re-run with --yes to write the proofs into the shadow dirs.");
        return Ok(0);
    }

    let mut written = 0u64;
    for pending in &all_pending {
        for (rel, bytes) in &pending.proofs {
            let file_path = pending.root.join(rel);
            let managed_root = ots::managed_root_for(&file_path);
            let ots_path = ots::ots_path_for(&file_path, &managed_root, shadow);
            if let Err(e) = watch::atomic_write(&ots_path, bytes) {
                eprintln!("  error: cannot write {}: {e}", ots_path.display());
                continue;
            }
            written += 1;
        }
    }

    println!(
        "expand: wrote {} proof(s) ({} bytes). {} skipped.",
        written,
        total_bytes,
        total_skipped
    );
    Ok(if total_batches_errored > 0 { 1 } else { 0 })
}

/// `ots prune <dir>...` — delete old batches (requires explicit acknowledgement).
fn run_prune(dirs: &[PathBuf], older_than: &str, i_understand_proof_loss: bool, shadow: Option<&str>) -> Result<i32> {
    let older_than_secs = batch::parse_duration_secs(older_than)?;

    for root in dirs {
        if !root.is_dir() {
            bail!("{} is not a directory", root.display());
        }
    }

    // Gather the old batches first.
    let mut old: Vec<(PathBuf, String, u64)> = Vec::new(); // (root, batch_id, age_secs)
    for root in dirs {
        let batches = batch::list_batches(root, shadow)?;
        for (batch_id, manifest) in &batches {
            if batch::batch_is_older_than(manifest, older_than_secs) {
                old.push((root.clone(), batch_id.clone(), 0));
            }
        }
    }

    if old.is_empty() {
        println!("prune: no batches older than {} — nothing to delete", older_than);
        return Ok(0);
    }

    eprintln!();
    eprintln!("╔══════════════════════════════════════════════════════════════╗");
    eprintln!("║  DANGER — DELETING PROOFS                                    ║");
    eprintln!("║                                                              ║");
    eprintln!("║  This will PERMANENTLY DELETE the following batch proofs:    ║");
    for (root, batch_id, _) in &old {
        eprintln!("║    {:35}  {:?}", batch_id, root.display());
    }
    eprintln!("║                                                              ║");
    eprintln!("║  These proofs will NOT be recreated automatically. Files     ║");
    eprintln!("║  covered by them can only be re-proven by re-stamping, which ║");
    eprintln!("║  requires the files to still exist and the calendars to work.║");
    eprintln!("║                                                              ║");
    eprintln!("║  Per-file .ots files already written by the expand command  ║");
    eprintln!("║  are NOT affected — they stand alone.                       ║");
    eprintln!("║                                                              ║");
    eprintln!("║  Proceeding REQUIRES:  --i-understand-proof-loss             ║");
    eprintln!("╚══════════════════════════════════════════════════════════════╝");
    eprintln!();

    if !i_understand_proof_loss {
        eprintln!("prune: aborted — re-run with --i-understand-proof-loss to delete.");
        return Ok(2);
    }

    // Now actually delete.
    let mut deleted = 0usize;
    for root in dirs {
        let deleted_here = batch::prune_batches(root, shadow, older_than_secs)?;
        deleted += deleted_here.len();
        for id in deleted_here {
            eprintln!("pruned: {id}");
        }
    }

    println!("prune: deleted {} batch(es) older than {}", deleted, older_than);
    Ok(0)
}

// ───────────────────────────── Versioning ─────────────────────────────

/// `ots version <dir>...` — track versions of files in watched directories
/// (content-addressed, first copy always retained). Git repositories get a
/// small git-ref stamp instead of per-file versioning. Versioned filesystems
/// stop all versioning.
async fn run_version(
    dirs: &[PathBuf],
    shadow: Option<&str>,
    interval_secs: u64,
    timeout_secs: u64,
    keep_latest: usize,
    calendars: Option<Vec<String>>,
    once: bool,
    no_versioned_fs_check: bool,
) -> Result<i32> {
    for dir in dirs {
        if !dir.is_dir() {
            bail!("{} is not a directory", dir.display());
        }
    }

    let cals = resolve_calendars(calendars);
    let mut pass = 0u32;

    loop {
        pass += 1;
        let mut total_errors = 0usize;
        let mut total_changes = 0usize;
        let mut total_files = 0usize;

        for root in dirs {
            // Versioned filesystem check (once per dir).
            if !no_versioned_fs_check && version::is_versioned_filesystem(root) {
                eprintln!("version: {} — versioned filesystem detected (ZFS/Btrfs) — NOT tracking versions", root.display());
                continue;
            }

            // Git repo check (once per dir).
            if let Some(repo_root) = version::detect_git_repo(root) {
                let stamp = match version::read_git_ref(&repo_root) {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("error: cannot read git ref for {}: {e}", repo_root.display());
                        total_errors += 1;
                        continue;
                    }
                };
                let stamp_doc = version::git_stamp_json(&stamp);
                let shadow_dir = match shadow {
                    Some(name) => root.join(name),
                    None => root.to_path_buf(),
                };
                if let Err(e) = std::fs::create_dir_all(&shadow_dir) {
                    eprintln!("error: cannot create shadow directory: {e}");
                    total_errors += 1;
                    continue;
                }
                let json_path = shadow_dir.join("git-ref.json");
                if let Err(e) = std::fs::write(&json_path, stamp_doc.as_bytes()) {
                    eprintln!("error: cannot write git-ref.json: {e}");
                    total_errors += 1;
                    continue;
                }
                match ots::stamp(stamp_doc.as_bytes(), &cals, Duration::from_secs(timeout_secs)).await {
                    Ok(bytes) => {
                        let ots_path = shadow_dir.join("git-ref.json.ots");
                        if let Err(e) = watch::atomic_write(&ots_path, &bytes) {
                            eprintln!("error: cannot write git-ref.json.ots: {e}");
                            total_errors += 1;
                            continue;
                        }
                        let dirty = if stamp.dirty { " (dirty)" } else { "" };
                        eprintln!("version: {} ({}){} — git ref stamped ({})",
                            stamp.commit_hex,
                            stamp.branch.as_deref().unwrap_or("detached"),
                            dirty,
                            ots_path.display());
                        total_changes += 1;
                    }
                    Err(e) => {
                        eprintln!("error: cannot stamp git ref: {e}");
                        total_errors += 1;
                        continue;
                    }
                }
                continue;
            }

            // Normal directory — run the versioning pass.
            let (outcomes, _manifest) = version::run_version_pass(
                root,
                shadow,
                keep_latest,
                None::<&mut dyn FnMut(&str, &str)>,
            )?;

            for outcome in &outcomes {
                match outcome.state.as_str() {
                    "recorded" | "removed" => total_changes += 1,
                    "error" => total_errors += 1,
                    _ => {}
                }
                total_files += 1;
                eprintln!("  [{}] {} — {}", outcome.state, outcome.file, outcome.detail);
            }
        }

        eprintln!("version: pass {} — {} file(s), {} errors, {} changed", pass, total_files, total_errors, total_changes);

        let exit_code = if total_errors > 0 { 1 } else { 0 };
        if once {
            return Ok(exit_code);
        }
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
    }
}
