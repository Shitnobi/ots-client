//! ots — a small OpenTimestamps client.
//!
//! Subcommands:
//!   stamp   <file>           manually timestamp an individual file
//!   status  <file>           inspect a file + .ots (offline)
//!   upgrade <file>           try to complete a pending timestamp now
//!   verify  <file>           check digest match and report attestations
//!   watch   <path>...        keep completing pending timestamps forever
//!   monitor <dir>...        watch directories for file changes and
//!                            re-stamp/verify them while running

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use ots_client::{monitor, ots, watch};
use clap::{Parser, Subcommand};


#[derive(Parser)]
#[command(name = "ots", version, about = "OpenTimestamps client — stamp files and complete pending timestamps")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Manually timestamp an individual file (writes <file>.ots)
    Stamp {
        /// File to timestamp
        file: PathBuf,
        /// Where to write the .ots file (default: <file>.ots)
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
    },
    /// Inspect a file's timestamp offline
    Status {
        file: PathBuf,
        #[arg(long, env = "OTS_OTS")]
        ots: Option<PathBuf>,
        #[arg(long)]
        json: bool,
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
    },
    /// Verify a file against its timestamp (structural check)
    Verify {
        file: PathBuf,
        #[arg(long, env = "OTS_OTS")]
        ots: Option<PathBuf>,
        #[arg(long)]
        json: bool,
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
    },
}

fn default_ots_path(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.ots", file.display()))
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
        Command::Stamp { file, ots: ots_out, calendars, timeout, force, json } => {
            let ots_out = ots_out.unwrap_or_else(|| default_ots_path(&file));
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
        Command::Status { file, ots: ots_path, json } => {
            let ots_path = ots_path.unwrap_or_else(|| default_ots_path(&file));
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
        Command::Upgrade { file, ots: ots_path, timeout, json } => {
            let ots_path = ots_path.unwrap_or_else(|| default_ots_path(&file));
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
        Command::Verify { file, ots: ots_path, json } => {
            let ots_path = ots_path.unwrap_or_else(|| default_ots_path(&file));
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
        Command::Monitor { dirs, interval, timeout, calendars, once } => {
            let config = monitor::MonitorConfig {
                roots: dirs,
                interval: Duration::from_secs(interval),
                timeout: Duration::from_secs(timeout),
                calendars: resolve_calendars(calendars),
                once,
            };
            let code = monitor::monitor_run(&config).await?;
            std::process::exit(code);
        }
        Command::Watch { paths, interval, timeout, once, exit_when_complete } => {
            let config = watch::WatchConfig {
                paths,
                interval: Duration::from_secs(interval),
                timeout: Duration::from_secs(timeout),
                once,
                exit_when_complete,
            };
            let code = watch::watch(&config).await?;
            std::process::exit(code);
        }
    }
    Ok(())
}
