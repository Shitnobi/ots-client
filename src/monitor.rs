//! Monitor mode: keep a directory's files timestamped and current.
//!
//! Each pass:
//!   1. walks the watched directory (recursively, skipping hidden files,
//!      `.ots` files themselves, and the state file),
//!   2. compares current files against the last scan (size + mtime first,
//!      then a full content hash — unchanged files are never re-hashed),
//!   3. for any file whose content changed (or that is new, or that has no
//!      usable `.ots`), verifies its timestamp:
//!        - digest matches + parses  → verified, nothing to do
//!        - digest mismatch / corrupt ots → the old `.ots` is retained as
//!          `<file>.ots.bak.<timestamp>` and a fresh timestamp is created.
//!   4. drops state entries for files that were deleted.
//!
//! The state lives in a hidden `.ots-monitor-state.json` inside the watched
//! directory (skipped by every walk), updated and rewritten atomically
//! after each pass.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};

use crate::ots;
use crate::ots::ots_path_for;
use crate::watch;

/// Hidden state file name (skipped by directory walks).
pub const STATE_FILE: &str = ".ots-monitor-state.json";

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct FileRecord {
    pub size: u64,
    pub mtime_ns: i128,
    pub sha256: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct MonitorState {
    pub version: u32,
    pub last_scan: Option<String>,
    #[serde(default)]
    pub files: BTreeMap<String, FileRecord>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MonitorOutcome {
    /// File relative to the watched root.
    pub file: String,
    /// "unchanged" | "verified" | "stamped" | "re-stamped" | "removed" | "error"
    pub state: String,
    pub detail: String,
}

impl MonitorState {
    pub fn with_version() -> Self {
        MonitorState { version: 1, last_scan: None, files: BTreeMap::new() }
    }
}

pub fn state_path(dir: &Path, shadow: Option<&str>) -> PathBuf {
    match shadow {
        Some(name) => dir.join(name).join(STATE_FILE),
        None => dir.join(STATE_FILE),
    }
}

pub fn load_state(dir: &Path, shadow: Option<&str>) -> anyhow::Result<MonitorState> {
    let path = state_path(dir, shadow);
    let raw = match std::fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MonitorState::with_version());
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut state: MonitorState = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("corrupt state file {}: {e}", path.display()))?;
    if state.version == 0 {
        state.version = 1;
    }
    Ok(state)
}

pub fn save_state(dir: &Path, shadow: Option<&str>, state: &MonitorState) -> anyhow::Result<()> {
    let mut state = state.clone();
    state.version = 1;
    let json = serde_json::to_string_pretty(&state)?;
    watch::atomic_write(&state_path(dir, shadow), json.as_bytes())
        .with_context(|| format!("cannot write {}", state_path(dir, shadow).display()))
}

/// Collect regular files under `root`, recursively, skipping hidden files,
/// `.ots` files and the state file itself. Returns sorted `(rel_path, abs)`
/// pairs.
pub fn collect_files(root: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .with_context(|| format!("cannot read directory {}", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let is_ots = path.extension().and_then(|e| e.to_str()) == Some("ots");
            if is_ots {
                continue;
            }
            // Relative path from root, always with forward slashes.
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            out.push((rel, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Human-readable UTC timestamp for backup names.
fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let tod = secs % 86400;
    let (h, m, s) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Gregorian civil date from days since epoch (Howard Hinnant's algorithm)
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
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}-{m:02}-{s:02}Z")
}

/// A backup name for the old .ots — `<file>.ots.bak.<utc>` (unique via an
/// incrementing suffix if the name already exists).
fn backup_ots(ots_path: &Path, now: SystemTime) -> anyhow::Result<PathBuf> {
    let backup = ots_path.with_file_name(format!(
        "{}.bak.{}",
        ots_path.file_name().unwrap_or_default().to_string_lossy(),
        utc_stamp(now)
    ));
    let mut candidate = backup.clone();
    let mut suffix = 1;
    while candidate.exists() {
        candidate = ots_path.with_file_name(format!(
            "{}.bak.{}.{}",
            ots_path.file_name().unwrap_or_default().to_string_lossy(),
            utc_stamp(now),
            suffix
        ));
        suffix += 1;
    }
    std::fs::rename(ots_path, &candidate)
        .with_context(|| format!("cannot retain old .ots {}", ots_path.display()))?;
    Ok(candidate)
}

/// One pass over a watched directory. `calendars` is passed to each new
/// stamp (the same list as `ots stamp`). Returns per-file outcomes.
pub async fn run_pass(
    root: &Path,
    state: &mut MonitorState,
    calendars: &[String],
    timeout: Duration,
    shadow: Option<&str>,
    on_file: Option<&mut dyn FnMut(&str, &str)>,
) -> anyhow::Result<Vec<MonitorOutcome>> {
    let mut on_file = on_file;
    state.version = 1;
    let files = collect_files(root)?;

    let mut current: BTreeMap<String, (u64, i128, PathBuf)> = BTreeMap::new();
    for (rel, path) in files {
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("cannot stat {}", path.display()))?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        current.insert(rel, (meta.len(), mtime_ns, path));
    }

    let mut outcomes = Vec::new();
    let now = SystemTime::now();

    for (rel, (size, mtime_ns, path)) in &current {
        let rel = rel.clone();
        let ots_path = ots_path_for(path, root, shadow);
        let ots_exists = ots_path.exists();

        let _ = on_file.as_mut();

        // 1. Cheap skip: same size+mtime as last pass and .ots still there.
        if let Some(prev) = state.files.get(&rel) {
            if prev.size == *size && prev.mtime_ns == *mtime_ns && ots_exists {
                outcomes.push(MonitorOutcome {
                    file: rel,
                    state: "unchanged".into(),
                    detail: "unchanged, .ots still valid".into(),
                });
                continue;
            }
        }

        if let Some(cb) = on_file.as_mut() {
            cb("checking", &rel);
        }

        // 2. Read + hash.
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => {
                outcomes.push(MonitorOutcome {
                    file: rel,
                    state: "error".into(),
                    detail: format!("cannot read file: {e}"),
                });
                continue;
            }
        };
        let sha256 = hex::encode(ots::sha256_digest(&data));

        let prev_hash = state.files.get(&rel).map(|p| p.sha256.clone());
        let had_prior = state.files.contains_key(&rel);
        let content_changed = match &prev_hash {
            Some(prev) => prev != &sha256,
            None => true,
        };

        if !content_changed && prev_hash.as_deref() == Some(sha256.as_str()) {
            // Same content, timestamp may still be fine — check it, and if we
            // cannot read or verify it, fall through to the stamp path.
            if verify_ok(&ots_path, &data) {
                state.files.insert(
                    rel.clone(),
                    FileRecord { size: *size, mtime_ns: *mtime_ns, sha256: sha256.clone() },
                );
                outcomes.push(MonitorOutcome {
                    file: rel,
                    state: "unchanged".into(),
                    detail: "unchanged (mtime or size changed), .ots still valid".into(),
                });
                continue;
            }
            // content same but timestamp unusable → fall through to re-stamp
        }

        if content_changed && verify_ok(&ots_path, &data) {
            // Content hash moved but the .ots still verifies — trust verify.
            state.files.insert(
                rel.clone(),
                FileRecord { size: *size, mtime_ns: *mtime_ns, sha256: sha256.clone() },
            );
            outcomes.push(MonitorOutcome {
                file: rel,
                state: "verified".into(),
                detail: "timestamp valid for current content".into(),
            });
            continue;
        }

        // 3. Verification failed → re-stamp (retain old .ots).
        if let Some(cb) = on_file.as_mut() {
            cb(if had_prior { "re-stamping" } else { "stamping" }, &rel);
        }
        let old_status = if ots_exists {
            match std::fs::read(&ots_path) {
                Ok(bytes) => match ots::inspect(&bytes, Some(&data)) {
                    Ok(st) => format!("digest mismatch: file is {}, .ots commits to {}", st.digest_hex, hex::encode(ots::sha256_digest(&data))),
                    Err(e) => format!("corrupt .ots: {e}"),
                },
                Err(e) => format!("cannot read .ots: {e}"),
            }
        } else {
            "missing .ots".to_string()
        };

        let mut backup_note = String::new();
        if ots_exists {
            match backup_ots(&ots_path, now) {
                Ok(backup) => {
                    backup_note = format!("; old .ots retained at {}", backup.display());
                }
                Err(e) => {
                    outcomes.push(MonitorOutcome {
                        file: rel,
                        state: "error".into(),
                        detail: format!("{old_status}; cannot retain old .ots: {e}"),
                    });
                    continue;
                }
            }
        }

        let new_bytes = match ots::stamp(&data, calendars, timeout).await {
            Ok(bytes) => bytes,
            Err(e) => {
                outcomes.push(MonitorOutcome {
                    file: rel,
                    state: "error".into(),
                    detail: format!("{old_status}; stamp failed: {e}"),
                });
                // Keep the old state record so the file is retried next pass.
                continue;
            }
        };

        if let Err(e) = watch::atomic_write(&ots_path, &new_bytes) {
            outcomes.push(MonitorOutcome {
                file: rel,
                state: "error".into(),
                detail: format!("{old_status}; cannot write .ots: {e}"),
            });
            continue;
        }

        state.files.insert(
            rel.clone(),
            FileRecord { size: *size, mtime_ns: *mtime_ns, sha256: sha256.clone() },
        );

        let outcome_state = if had_prior { "re-stamped" } else { "stamped" };
        outcomes.push(MonitorOutcome {
            file: rel,
            state: outcome_state.into(),
            detail: format!("{old_status}{backup_note}"),
        });
    }

    // Deletions: drop state entries for files that no longer exist.
    let mut gone: Vec<String> = Vec::new();
    for rel in state.files.keys() {
        if !current.contains_key(rel) {
            gone.push(rel.clone());
        }
    }
    for rel in gone {
        state.files.remove(&rel);
        outcomes.push(MonitorOutcome {
            file: rel,
            state: "removed".into(),
            detail: "file no longer exists".into(),
        });
    }

        outcomes.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(outcomes)
}

/// Structural check used everywhere in this pass.
fn verify_ok(ots_path: &Path, data: &[u8]) -> bool {
    if !ots_path.exists() {
        return false;
    }
    let Ok(bytes) = std::fs::read(ots_path) else {
        return false;
    };
    match ots::inspect(&bytes, Some(data)) {
        Ok(status) => status.digest_matches == Some(true),
        Err(_) => false,
    }
}

pub struct MonitorConfig {
    /// Directories to watch (one state file per directory).
    pub roots: Vec<PathBuf>,
    /// Seconds between passes (default 300).
    pub interval: Duration,
    /// Per-calendar HTTP timeout for new stamps.
    pub timeout: Duration,
    /// Calendars used for new stamps (the same list as `ots stamp`).
    pub calendars: Vec<String>,
    /// Shadow directory name (`None` = beside-the-file behavior).
    pub shadow: Option<String>,
    /// Run exactly one pass, then exit.
    pub once: bool,
}

/// Run the monitor over the given roots: one pass over every watched root
/// per interval, until interrupted (or `once` passes).
///
/// Exit code: 0 = every watched file is in a valid, current state (or was
/// stamped/re-stamped successfully); 1 = errors occurred.
pub async fn monitor_run(config: &MonitorConfig) -> anyhow::Result<i32> {
    for root in &config.roots {
        if !root.is_dir() {
            bail!("{} is not a directory", root.display());
        }
    }

    let mut states: Vec<(PathBuf, MonitorState)> = Vec::new();
    for root in &config.roots {
        eprintln!("monitor: watching {}", root.display());
        states.push((root.clone(), load_state(root, config.shadow.as_deref())?));
    }

    let mut pass = 0u32;
    loop {
        pass += 1;
        let mut total_errors = 0usize;
        let mut total_changes = 0usize;
        let mut total_files = 0usize;
        for (root, state) in &mut states {
            let outcomes = run_pass(root, state, &config.calendars, config.timeout, config.shadow.as_deref(), None).await?;
            save_state(root, config.shadow.as_deref(), state)?;

            for outcome in &outcomes {
                match outcome.state.as_str() {
                    "error" => total_errors += 1,
                    "stamped" | "re-stamped" | "removed" => total_changes += 1,
                    _ => {}
                }
                total_files += 1;
                eprintln!("  [{}] {} — {}", outcome.state, outcome.file, outcome.detail);
            }
        }
        eprintln!(
            "monitor: pass {} — {} file(s), {} errors, {} changed",
            pass, total_files, total_errors, total_changes
        );

        let exit_code = if total_errors > 0 { 1 } else { 0 };
        if config.once {
            return Ok(exit_code);
        }
        tokio::time::sleep(config.interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ots-monitor-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn state_roundtrips() {
        let dir = temp_dir("state");
        let mut state = MonitorState::with_version();
        state.files.insert(
            "a.txt".into(),
            FileRecord { size: 1, mtime_ns: 2, sha256: "aa".into() },
        );
        save_state(&dir, None, &state).unwrap();
        let loaded = load_state(&dir, None).unwrap();
        assert_eq!(loaded.files.get("a.txt").unwrap().sha256, "aa");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_files_skips_hidden_ots_and_statefile() {
        let dir = temp_dir("collect");
        fs::write(dir.join("visible.txt"), b"x").unwrap();
        fs::write(dir.join(".hidden.txt"), b"x").unwrap();
        fs::write(dir.join(".ots-monitor-state.json"), b"{}").unwrap();
        fs::write(dir.join("data.ots"), b"ots").unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/nested.txt"), b"x").unwrap();

        let files = collect_files(&dir).unwrap();
        assert_eq!(files.len(), 2);
        let rels: Vec<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
        assert!(rels.contains(&"visible.txt"));
        assert!(rels.contains(&"sub/nested.txt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_stamp_is_well_formed() {
        let stamp = utc_stamp(UNIX_EPOCH + std::time::Duration::from_secs(0));
        assert_eq!(stamp, "1970-01-01T00-00-00Z");
    }
}
