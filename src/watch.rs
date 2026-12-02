//! Watch mode: keep completing pending timestamps while the daemon runs.
//!
//! For each watched file, the tool finds its `<file>.ots`, verifies it
//! against the file, upgrades pending attestations via the calendars, and
//! atomically writes the upgraded `.ots` back. Repeats forever (or per the
//! CLI flags), logging progress to stderr.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};

use crate::ots;

/// A watched timestamp target.
#[derive(Debug, Clone)]
pub struct WatchTarget {
    /// The data file whose .ots we maintain.
    pub data: PathBuf,
    /// The .ots file (may not exist yet).
    pub ots: PathBuf,
}

/// Collect watch targets from the given paths.
///
/// * If a path is a directory, every regular file inside it (recursively)
///   gets a target. Files that don't have a sibling `.ots` are ignored.
/// * If a path is a bare `.ots` file, the data file is the sibling with the
///   `.ots` suffix stripped. If that doesn't exist, the target is skipped.
/// * Otherwise the path is treated as a data file and the `.ots` path is
///   `<path>.ots` (beside the file, or in the shadow directory when
///   `shadow` is set).
///
/// With `shadow = Some(name)`, the `.ots` is stored in `<managed-root>/<name>/`
/// mirroring the tree structure of `<managed-root>`.
pub fn collect_targets(paths: &[PathBuf], shadow: Option<&str>) -> Result<Vec<WatchTarget>> {
    let mut targets = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        if path.is_dir() {
            let mut stack = vec![path.clone()];
            while let Some(dir) = stack.pop() {
                let entries = std::fs::read_dir(&dir)
                    .with_context(|| format!("cannot read directory {}", dir.display()))?;
                for entry in entries {
                    let entry = entry?;
                    let p = entry.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        // Skip hidden files (including temp files from
                        // atomic_write) and .ots files themselves as data files.
                        let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                        if fname.starts_with('.')
                            || p.extension().and_then(|e| e.to_str()) == Some("ots")
                            || is_in_shadow_dir(&p, shadow)
                        {
                            continue;
                        }
                        let managed_root = path.clone();
                        let ots_path = crate::ots::ots_path_for(&p, &managed_root, shadow);
                        if ots_path.is_file() {
                            add_target(&mut targets, &mut seen, p, ots_path);
                        }
                    }
                }
            }
        } else if path.is_file() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.to_ascii_lowercase().ends_with(".ots") {
                let data = path.with_file_name(
                    &name[..name.len() - ".ots".len()].to_string(),
                );
                if data.is_file() {
                    add_target(&mut targets, &mut seen, data, path.clone());
                } else {
                    eprintln!("note: {} has no sibling data file; skipping", path.display());
                }
            } else {
                let managed_root = crate::ots::managed_root_for(path);
                let ots_path = crate::ots::ots_path_for(path, &managed_root, shadow);
                if ots_path.is_file() {
                    add_target(&mut targets, &mut seen, path.clone(), ots_path);
                } else {
                    eprintln!(
                        "note: {} has no timestamp at {}; skipping (nothing to complete)",
                        path.display(),
                        ots_path.display()
                    );
                }
            }
        } else {
            eprintln!("warning: {} does not exist; skipping", path.display());
        }
    }
    Ok(targets)
}

/// Is `path` inside the shadow directory `(managed-root)/<name>`?
fn is_in_shadow_dir(path: &Path, shadow: Option<&str>) -> bool {
    let Some(name) = shadow else { return false };
    for ancestor in path.ancestors() {
        if ancestor.file_name().and_then(|n| n.to_str()) == Some(name) {
            return true;
        }
    }
    false
}



fn add_target(
    targets: &mut Vec<WatchTarget>,
    seen: &mut std::collections::HashSet<PathBuf>,
    data: PathBuf,
    ots: PathBuf,
) {
    if seen.insert(ots.clone()) {
        targets.push(WatchTarget { data, ots });
    }
}

/// Per-file outcome of one watch pass.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PassOutcome {
    pub file: String,
    pub state: String, // "complete" | "pending" | "upgraded" | "error" | "mismatch"
    pub detail: String,
}

/// Run one pass over all targets, each in bounded parallel tasks.
/// Returns per-target outcomes in input order.
pub async fn run_pass(
    targets: &[WatchTarget],
    timeout: Duration,
) -> Vec<PassOutcome> {
    let workers = crate::monitor::parallel_workers();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(workers));
    let mut tasks = Vec::new();
    for target in targets {
        let target = target.clone();
        let semaphore = semaphore.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore poisoned");
            let outcome = run_one(&target, timeout).await;
            (target, outcome)
        }));
    }
    let mut outcomes = Vec::new();
    for task in tasks {
        match task.await {
            Ok((_target, outcome)) => outcomes.push(outcome),
            Err(e) => outcomes.push(PassOutcome {
                file: String::new(),
                state: "error".into(),
                detail: format!("task failed: {e}"),
            }),
        }
    }
    outcomes
}

async fn run_one(target: &WatchTarget, timeout: Duration) -> PassOutcome {
    let file_label = target.data.display().to_string();

    let data = match std::fs::read(&target.data) {
        Ok(d) => d,
        Err(e) => {
            return PassOutcome { file: file_label, state: "error".into(), detail: format!("cannot read file: {e}") };
        }
    };
    let ots_bytes = match std::fs::read(&target.ots) {
        Ok(b) => b,
        Err(e) => {
            return PassOutcome { file: file_label, state: "error".into(), detail: format!("cannot read .ots: {e}") };
        }
    };

    let status = match ots::inspect(&ots_bytes, Some(&data)) {
        Ok(s) => s,
        Err(e) => {
            return PassOutcome { file: file_label, state: "error".into(), detail: format!("cannot parse .ots: {e}") };
        }
    };
    if status.digest_matches != Some(true) {
        return PassOutcome { file: file_label, state: "mismatch".into(), detail: "digest does not match file".into() };
    }
    if status.is_complete() {
        return PassOutcome { file: file_label, state: "complete".into(), detail: "already anchored in Bitcoin".into() };
    }

    let (new_bytes, new_status) = match ots::upgrade(&data, &ots_bytes, timeout).await {
        Ok(x) => x,
        Err(e) => {
            return PassOutcome { file: file_label, state: "error".into(), detail: format!("upgrade failed: {e}") };
        }
    };

    let changed = new_bytes != ots_bytes;
    if changed {
        if let Err(e) = atomic_write(&target.ots, &new_bytes) {
            return PassOutcome { file: file_label, state: "error".into(), detail: format!("cannot write .ots: {e}") };
        }
    }

    let state = if new_status.is_complete() { "upgraded" } else { "pending" };
    let detail = if changed {
        format!("upgraded ({} pending, {} bitcoin)", new_status.pending.len(), new_status.bitcoin_heights.len())
    } else {
        format!("no change ({} pending, {} bitcoin)", new_status.pending.len(), new_status.bitcoin_heights.len())
    };
    PassOutcome { file: file_label, state: state.into(), detail }
}

/// Atomically write bytes to `path` (tmp + rename, same directory).
/// Parent directories are created as needed.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create parent dirs for {}", path.display()))?;
        }
    }
    let tmp = path.with_file_name(format!(
        ".{}.tmp.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    std::fs::write(&tmp, bytes).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

pub struct WatchConfig {
    pub paths: Vec<PathBuf>,
    pub interval: Duration,
    pub timeout: Duration,
    /// Shadow directory name (`None` = beside-the-file behavior).
    pub shadow: Option<String>,
    /// Run exactly one pass, then return.
    pub once: bool,
    /// Exit when every watched file is complete.
    pub exit_when_complete: bool,
}

pub async fn watch(config: &WatchConfig) -> Result<i32> {
    let targets = collect_targets(&config.paths, config.shadow.as_deref())?;
    if targets.is_empty() {
        eprintln!("watch: no timestamp targets found");
        return Ok(2);
    }
    eprintln!(
        "watch: {} target(s); interval {}s; Ctrl-C to stop",
        targets.len(),
        config.interval.as_secs()
    );

    let mut exit_code;
    let mut pass = 0u64;
    loop {
        pass += 1;
        let outcomes = run_pass(&targets, config.timeout).await;
        let mut complete = 0usize;
        let mut pending = 0usize;
        let mut errors = 0usize;
        let mut mismatched = 0usize;
        for outcome in &outcomes {
            match outcome.state.as_str() {
                "complete" | "upgraded" => complete += 1,
                "pending" => pending += 1,
                "mismatch" => mismatched += 1,
                _ => errors += 1,
            }
            eprintln!("  [{}] {} — {}", outcome.state, outcome.file, outcome.detail);
        }
        eprintln!(
            "watch: pass {} — {} complete/upgraded, {} pending, {} mismatched, {} error",
            pass,
            complete,
            pending,
            mismatched,
            errors
        );

        let all_complete = errors == 0 && mismatched == 0 && pending == 0;
        if all_complete {
            eprintln!("watch: all timestamps complete");
            exit_code = 0;
            if config.exit_when_complete {
                return Ok(exit_code);
            }
        } else if mismatched > 0 || errors > 0 {
            exit_code = 1;
        } else {
            exit_code = 3;
        }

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
            "ots-client-watch-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn collect_targets_finds_data_and_ots_siblings() {
        let dir = temp_dir("siblings");
        let data = dir.join("file.txt");
        let ots = dir.join("file.txt.ots");
        fs::write(&data, b"hello").unwrap();
        fs::write(&ots, b"ots").unwrap();

        let targets = collect_targets(&[dir.clone()], None).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].data, data);
        assert_eq!(targets[0].ots, ots);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_targets_ignores_data_without_ots() {
        let dir = temp_dir("lonely");
        fs::write(dir.join("lonely.txt"), b"data").unwrap();

        let targets = collect_targets(&[dir.clone()], None).unwrap();
        assert!(targets.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_targets_skips_hidden_files_and_ots_as_data() {
        let dir = temp_dir("hidden");
        fs::write(dir.join(".hidden.txt"), b"data").unwrap();
        fs::write(dir.join(".hidden.txt.ots"), b"ots").unwrap();
        fs::write(dir.join(".real.ots"), b"ots-only-hidden").unwrap();
        fs::write(dir.join("visible.txt"), b"data").unwrap();
        fs::write(dir.join("visible.txt.ots"), b"ots").unwrap();

        let targets = collect_targets(&[dir.clone()], None).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].data, dir.join("visible.txt"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_targets_dedups_ots_paths() {
        let dir = temp_dir("dedup");
        let data = dir.join("file.txt");
        fs::write(&data, b"data").unwrap();
        fs::write(dir.join("file.txt.ots"), b"ots").unwrap();

        // Pass the same file twice: only one target.
        let targets = collect_targets(&[data.clone(), data.clone()], None).unwrap();
        assert_eq!(targets.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_targets_finds_shadowed_ots() {
        let dir = temp_dir("shadow-collect");
        let data = dir.join("file.txt");
        let shadow_dir = dir.join(".ots-shadow");
        let ots = shadow_dir.join("file.txt.ots");
        fs::create_dir_all(&shadow_dir).unwrap();
        fs::write(&data, b"data").unwrap();
        fs::write(&ots, b"ots").unwrap();

        let targets = collect_targets(&[dir.clone()], Some(".ots-shadow")).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].data, data);
        assert_eq!(targets[0].ots, ots);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_targets_finds_nested_shadowed_ots() {
        let dir = temp_dir("shadow-nested");
        let nested = dir.join("sub").join("deep");
        fs::create_dir_all(&nested).unwrap();
        let data = nested.join("file.txt");
        let shadow_file = dir.join(".ots-shadow").join("sub").join("deep").join("file.txt.ots");
        fs::create_dir_all(shadow_file.parent().unwrap()).unwrap();
        fs::write(&data, b"data").unwrap();
        fs::write(&shadow_file, b"ots").unwrap();

        let targets = collect_targets(&[dir.clone()], Some(".ots-shadow")).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].ots, shadow_file);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_roundtrips() {
        let dir = temp_dir("atomic-write");
        let target = dir.join("out.ots");
        atomic_write(&target, b"bytes").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"bytes");
        // A second write over the same path works too.
        atomic_write(&target, b"new bytes").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new bytes");
        // No temp file lingers.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
