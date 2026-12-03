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
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};

use crate::ots;
use crate::ots::ots_path_for;
use rayon::prelude::*;
use crate::watch;

/// Hidden state file name (skipped by directory walks).
pub const STATE_FILE: &str = ".ots-monitor-state.json";

/// Maximum number of parallel scan/stamp workers: strictly below 50% of
/// available cores (capped at 8), so the monitor leaves headroom for other
/// work.
pub fn parallel_workers() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let w = (cores as f64 * 0.4).floor() as usize;
    std::cmp::max(1, std::cmp::min(w, 8))
}

/// Dedicated rayon pool for CPU-bound disk work (hashing). Lazily built and
/// only ever hosts `parallel_workers()` threads.
static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
fn pool() -> &'static rayon::ThreadPool {
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(parallel_workers())
            .build()
            .expect("failed to build parallelism pool")
    })
}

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

/// Callback type for live activity updates (log lines / status board).
pub type OnFile = Arc<Mutex<dyn FnMut(&str, &str) + Send>>;

/// One pass over a watched directory.
///
/// Pipeline:
///   1. (sequential) collect files + cheap metadata skip,
///   2. (parallel, bounded by `parallel_workers()`) hash + verify,
///   3. (parallel, bounded by `parallel_workers()`) backup + stamp + write.
///
/// Returns per-file outcomes in file order.
pub async fn run_pass(
    root: &Path,
    state: &mut MonitorState,
    calendars: &[String],
    timeout: Duration,
    shadow: Option<&str>,
    on_file: Option<OnFile>,
    batch_threshold: Option<usize>,
) -> anyhow::Result<Vec<MonitorOutcome>> {
    state.version = 1;

    let mut outcomes = Vec::new();

    // Phase 1 — collect + cheap skip (sequential; stat is cheap).
    let mut current: Vec<(String, u64, i128, PathBuf, PathBuf)> = Vec::new();
    let files = collect_files(root)?;
    for (rel, path) in files {
        let meta = std::fs::metadata(&path)
            .with_context(|| format!("cannot stat {}", path.display()))?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        let ots_path = ots_path_for(&path, root, shadow);
        let ots_exists = ots_path.is_file();
        let size = meta.len();

        // Cheap skip: same size+mtime as last pass and .ots still present.
        if let Some(prev) = state.files.get(&rel) {
            if prev.size == size && prev.mtime_ns == mtime_ns && ots_exists {
                outcomes.push(MonitorOutcome {
                    file: rel,
                    state: "unchanged".into(),
                    detail: "unchanged, .ots still valid".into(),
                });
                continue;
            }
        }

        if let Some(cb) = on_file.as_ref() {
            cb.lock().unwrap()("checking", &rel);
        }

        current.push((rel, size, mtime_ns, path, ots_path));
    }

    // Phase 2 — parallel hash + verify.
    let current_rels: std::collections::BTreeSet<String> = current.iter().map(|(rel, _, _, _, _)| rel.clone()).collect();
    let work_results: Vec<WorkedFile> = pool().install(|| {
        current
            .into_par_iter()
            .map(|(rel, size, mtime_ns, path, ots_path)| {
                let data = std::fs::read(&path);
                let (data, sha256, read_err) = match data {
                    Ok(d) => {
                        let hash = hex::encode(ots::sha256_digest(&d));
                        (d, hash, None)
                    }
                    Err(e) => (Vec::new(), String::new(), Some(format!("cannot read file: {e}"))),
                };
                let verify_ok = match (read_err.is_none(), data.is_empty()) {
                    // Verify needs real bytes; skip when read failed.
                    (false, _) => false,
                    (true, _) => verify_ok(&ots_path, &data),
                };
                WorkedFile {
                    rel,
                    size,
                    mtime_ns,
                    path,
                    ots_path,
                    data,
                    sha256,
                    read_err,
                    verify_ok,
                }
            })
            .collect()
    });

    // Phase 3 — classify.
    let mut stamp_items: Vec<(WorkedFile, bool, String)> = Vec::new();
    for wf in work_results {
        let prev_hash = state.files.get(&wf.rel).map(|p| p.sha256.clone());
        let had_prior = state.files.contains_key(&wf.rel);
        let content_changed = match &prev_hash {
            Some(p) => p != &wf.sha256,
            None => true,
        };

        // Unchanged (readable, same content) — record refresh, no stamp.
        if !content_changed && !wf.verify_ok && false {
            // placeholder never reached
            continue;
        }
        if !content_changed && wf.verify_ok {
            state.files.insert(
                wf.rel.clone(),
                FileRecord { size: wf.size, mtime_ns: wf.mtime_ns, sha256: wf.sha256.clone() },
            );
            outcomes.push(MonitorOutcome {
                file: wf.rel,
                state: "unchanged".into(),
                detail: "unchanged (mtime or size changed), .ots still valid".into(),
            });
            continue;
        }
        if content_changed && wf.verify_ok {
            // Content hash moved but the .ots still verifies — trust verify.
            state.files.insert(
                wf.rel.clone(),
                FileRecord { size: wf.size, mtime_ns: wf.mtime_ns, sha256: wf.sha256.clone() },
            );
            outcomes.push(MonitorOutcome {
                file: wf.rel,
                state: "verified".into(),
                detail: "timestamp valid for current content".into(),
            });
            continue;
        }
        if let Some(err) = wf.read_err {
            outcomes.push(MonitorOutcome {
                file: wf.rel,
                state: "error".into(),
                detail: err,
            });
            continue;
        }
        let old_status = if wf.ots_path.exists() {
            match std::fs::read(&wf.ots_path) {
                Ok(bytes) => match ots::inspect(&bytes, Some(&wf.data)) {
                    Ok(st) => format!("digest mismatch: file is {}, .ots commits to {}", st.digest_hex, hex::encode(ots::sha256_digest(&wf.data))),
                    Err(e) => format!("corrupt .ots: {e}"),
                },
                Err(e) => format!("cannot read .ots: {e}"),
            }
        } else {
            "missing .ots".to_string()
        };
        stamp_items.push((wf, had_prior, old_status));
    }

    // Phase 4a — batch stamping (the default): one merkle batch for all
    // files needing stamps once the set reaches the threshold.
    let threshold_enabled = batch_threshold.unwrap_or(usize::MAX);
    if stamp_items.len() >= threshold_enabled {
        let paths: Vec<PathBuf> = stamp_items.iter().map(|(wf, _, _)| wf.path.clone()).collect();
        if let Some(cb) = on_file.as_ref() {
            cb.lock().unwrap()("batching", &format!("{} files", stamp_items.len()));
        }
        match crate::batch::create_batch(root, shadow, &paths, calendars, timeout).await {
            Ok(manifest) => {
                let batch_id = manifest.batch_id_utc.clone();
                for (wf, had_prior, _old_status) in stamp_items {
                    let record = FileRecord {
                        size: wf.size,
                        mtime_ns: wf.mtime_ns,
                        sha256: wf.sha256.clone(),
                    };
                    state.files.insert(wf.rel.clone(), record);
                    let cb_action = if had_prior { "re-stamping" } else { "stamping" };
                    if let Some(cb) = on_file.as_ref() {
                        cb.lock().unwrap()(cb_action, &wf.rel);
                    }
                    outcomes.push(MonitorOutcome {
                        file: wf.rel,
                        state: "batched".into(),
                        detail: format!("batched via batch {}", batch_id),
                    });
                }
            }
            Err(e) => {
                eprintln!("batch: batch creation failed ({e}) — falling back to per-file stamps");
                per_file_stamp(&stamp_items, &mut outcomes, state, calendars, timeout, on_file.clone()).await?;
            }
        }
    } else {
        // Phase 4b — per-file stamping (below threshold or disabled).
        per_file_stamp(&stamp_items, &mut outcomes, state, calendars, timeout, on_file.clone()).await?;
    }

    // Deletions: drop state entries for files that are no longer present.
    let mut gone: Vec<String> = Vec::new();
    for rel in state.files.keys() {
        if !current_rels.contains(rel.as_str()) {
            gone.push(rel.clone());
        }
    }
    for rel in &gone {
        state.files.remove(rel);
        outcomes.push(MonitorOutcome {
            file: rel.clone(),
            state: "removed".into(),
            detail: "file no longer exists".into(),
        });
    }

    // Deletions also include files that were skipped as "unchanged" —
    // those are in current_rels already, so they survive.

    // Sort outcomes by file for stable output.
    outcomes.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(outcomes)
}

/// Per-file stamping — one bounded semaphore + tokio tasks. Used when the
/// batch threshold isn't met, or when batching is disabled.
async fn per_file_stamp(
    stamp_items: &[(WorkedFile, bool, String)],
    outcomes: &mut Vec<MonitorOutcome>,
    state: &mut MonitorState,
    calendars: &[String],
    timeout: Duration,
    on_file: Option<OnFile>,
) -> anyhow::Result<()> {
    let workers = parallel_workers();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(workers));
    let mut tasks = Vec::new();
    for (wf, had_prior, old_status) in stamp_items {
        let semaphore = semaphore.clone();
        let on_file = on_file.clone();
        let calendars_owned = calendars.to_vec();
        let wf = wf.clone();
        let had_prior = *had_prior;
        let old_status = old_status.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore poisoned");
            let rel = wf.rel.clone();
            let cb_action = if had_prior { "re-stamping" } else { "stamping" };
            if let Some(cb) = on_file.as_ref() {
                cb.lock().unwrap()(cb_action, &rel);
            }

            let old_ots_exists = wf.ots_path.exists();
            let mut backup_note = String::new();
            if old_ots_exists {
                match backup_ots(&wf.ots_path, SystemTime::now()) {
                    Ok(backup) => {
                        backup_note = format!("; old .ots retained at {}", backup.display());
                    }
                    Err(e) => {
                        return (rel.clone(), None, MonitorOutcome {
                            file: rel.clone(),
                            state: "error".into(),
                            detail: format!("{old_status}; cannot retain old .ots: {e}"),
                        });
                    }
                }
            }

            let new_bytes = match ots::stamp(&wf.data, &calendars_owned, timeout).await {
                Ok(b) => b,
                Err(e) => {
                    return (rel.clone(), None, MonitorOutcome {
                        file: rel.clone(),
                        state: "error".into(),
                        detail: format!("{old_status}; stamp failed: {e}"),
                    });
                }
            };

            if let Err(e) = watch::atomic_write(&wf.ots_path, &new_bytes) {
                return (rel.clone(), None, MonitorOutcome {
                    file: rel.clone(),
                    state: "error".into(),
                    detail: format!("{old_status}; cannot write .ots: {e}"),
                });
            }

            let record = FileRecord {
                size: wf.size,
                mtime_ns: wf.mtime_ns,
                sha256: wf.sha256.clone(),
            };
            let outcome_state = if had_prior { "re-stamped" } else { "stamped" };
            (rel.clone(), Some(record), MonitorOutcome {
                file: rel,
                state: outcome_state.into(),
                detail: format!("{old_status}{backup_note}"),
            })
        }));
    }

    for task in tasks {
        match task.await {
            Ok((_rel, record, outcome)) => {
                if let Some(record) = record {
                    state.files.insert(outcome.file.clone(), record);
                }
                outcomes.push(outcome);
            }
            Err(e) => {
                outcomes.push(MonitorOutcome {
                    file: String::new(),
                    state: "error".into(),
                    detail: format!("task failed: {e}"),
                });
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct WorkedFile {
    rel: String,
    size: u64,
    mtime_ns: i128,
    path: PathBuf,
    ots_path: PathBuf,
    data: Vec<u8>,
    sha256: String,
    read_err: Option<String>,
    verify_ok: bool,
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
    /// Batch stamping threshold. `None` = never batch (per-file only).
    /// `Some(t)` = batch when the stamping set reaches `t` files.
    pub batch_threshold: Option<usize>,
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
            let outcomes = run_pass(root, state, &config.calendars, config.timeout, config.shadow.as_deref(), None, config.batch_threshold).await?;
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

#[cfg(test)]
mod concurrency_tests {
    use super::*;

    #[test]
    fn worker_cap_is_below_half_of_cores_and_bounded() {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let w = parallel_workers();
        assert!(w >= 1, "at least one worker");
        assert!(w * 2 <= cores, "must stay strictly below 50% of cores (got {w} workers on {cores} cores)");
        assert!(w <= 8, "cap at 8 workers");
    }
}
