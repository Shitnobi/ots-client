//! Content-addressed version store (git-annex style) with first-copy retention.
//!
//! Design:
//!   - Versioning is per watched root. A manifest `versions.json` records
//!     every file's content identities (msg0 = sha256 of file content).
//!   - Content blobs are stored content-addressed under
//!     `<shadow>/versions/<2-hex>/<sha256-hex>` — one copy per unique content.
//!   - The FIRST version of each file is ALWAYS retained — no pruning window
//!     may drop it. Everything else is pruned to the latest `keep_latest`.
//!   - Directories on snapshot/versioned filesystems (ZFS, Btrfs) stop
//!     versioning entirely — we don't track anything there.
//!   - Git repositories: everything under the repository root is excluded
//!     from file versioning (git itself tracks the files). What we record is
//!     a tiny git-ref stamp (HEAD commit + tree + dirty flag) written to the
//!     shadow dir and stamped with `ots::stamp` — indirectly committing to
//!     the repository contents.
//!   - Static file types (archives, binaries, fonts, disk images) are
//!     excluded entirely.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};
use serde::{Deserialize, Serialize};

use crate::ots::sha256_digest;

/// Filesystem types whose presence makes versioning redundant.
const VERSIONED_FILESYSTEMS: &[&str] = &["zfs", "btrfs"];

/// Filesystem type name for the given path (e.g. "ext4", "zfs").
pub fn filesystem_type(path: &Path) -> Option<String> {
    let out = Command::new("stat")
        .arg("-f")
        .arg("-c")
        .arg("%T")
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() { return None; }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// True when the path sits on a versioned filesystem (ZFS/Btrfs) — stop all
/// versioning for the root.
pub fn is_versioned_filesystem(path: &Path) -> bool {
    match filesystem_type(path) {
        Some(t) => VERSIONED_FILESYSTEMS.contains(&t.as_str()),
        None => false, // detection unavailable — don't stop versioning
    }
}

/// Find the git repository root for a path (walks up the tree). Returns the
/// repo root if `path` is inside one (including `path == repo root`).
pub fn detect_git_repo(path: &Path) -> Option<PathBuf> {
    let mut current = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    loop {
        let git_entry = current.join(".git");
        if git_entry.is_dir() || git_entry.is_file() {
            return Some(current.clone());
        }
        if !current.pop() {
            return None;
        }
    }
}

/// Static file extensions — never versioned. This is a heuristic for files
/// whose content never meaningfully changes (archives, binaries, fonts,
/// disk images). Objects like source code and text/docs are not here.
const STATIC_EXTENSIONS: &[&str] = &[
    // Archives
    "zip", "tar", "tgz", "gz", "bz2", "xz", "7z", "rar", "lz", "lz4", "lzma", "zst", "zpaq",
    // Disk images
    "iso", "img", "wim", "vdi", "vmdk", "vhd", "ova", "raw", "qcow2", "dmg",
    // Packages / binaries
    "exe", "msi", "pkg", "appimage", "deb", "rpm", "apk", "elf", "so", "dll", "dylib",
    "jar", "class", "bin", "dat", "ipa", "cab",
    // Fonts
    "ttf", "otf", "woff", "woff2",
    // Images
    "png", "jpg", "jpeg", "jfif", "gif", "webp", "bmp", "ico", "tif", "tiff",
    "psd", "psb", "ai", "raw", "cr2", "cr3", "nef", "arw", "orf", "raf", "rw2",
    "pef", "dng", "heic", "heif", "avif", "svg", "eps", "xcf", "pcx", "heic",
    // Video
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "mpg", "mpeg",
    "vob", "ts", "3gp", "ogv", "rm", "rmvb", "asf", "f4v", "mts", "m2ts",
    "m4v", "dv", "divx", "xvid", "vcd",
    // Audio
    "mp3", "wav", "flac", "ogg", "m4a", "aac", "wma", "opus", "aiff", "aif",
    "mid", "midi", "smf", "ra", "ac3", "dts", "mp2", "mp1", "mpa", "w64",
    "au", "snd", "aifc",
];

fn file_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// True when the file is static (immutable) and must never be versioned.
pub fn is_static_file(path: &Path) -> bool {
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if file_name.ends_with(".tar.gz") || file_name.ends_with(".tar.bz2") || file_name.ends_with(".tar.xz") {
        return true;
    }
    let ext = file_extension(path);
    !ext.is_empty() && STATIC_EXTENSIONS.contains(&ext.as_str())
}

/// Classification of a watched path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileClass {
    /// On a versioned filesystem (ZFS/Btrfs) — do not version anything.
    VersionedFs,
    /// Inside a git repository — file versioning skipped; git data is stamped.
    GitRepo,
    /// Static content — never versioned.
    Static,
    /// Normal file — version tracked.
    Normal,
}

/// Classify a watched root and file.
pub fn classify(root: &Path, file: &Path) -> FileClass {
    if is_versioned_filesystem(root) {
        return FileClass::VersionedFs;
    }
    if detect_git_repo(root).is_some() {
        return FileClass::GitRepo;
    }
    if is_static_file(file) {
        return FileClass::Static;
    }
    FileClass::Normal
}

// ───────────────────────────── Git reference stamp ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitStamp {
    pub commit_hex: String,
    pub tree_hex: String,
    pub dirty: bool,
    pub branch: Option<String>,
}

fn git_rev_parse(repo_root: &Path, ref_name: &str) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .arg("rev-parse")
        .arg(ref_name)
        .output()
        .with_context(|| format!("git rev-parse failed in {:?}", repo_root))?;
    if !out.status.success() {
        bail!("git rev-parse {ref_name} failed: {}", String::from_utf8_lossy(&out.stderr));
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { bail!("git rev-parse returned empty"); }
    Ok(s)
}

fn read_current_branch(repo_root: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .arg("symbolic-ref")
        .arg("--short")
        .arg("HEAD")
        .output()
        .ok()?;
    if out.status.success() {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() { return Some(s); }
    }
    None
}

fn is_git_dirty(repo_root: &Path) -> anyhow::Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .arg("status")
        .arg("--porcelain")
        .output()
        .with_context(|| "git status failed")?;
    if !out.status.success() { bail!("git status failed"); }
    Ok(!out.stdout.is_empty())
}

/// Read the current HEAD commit info from the repository.
pub fn read_git_ref(repo_root: &Path) -> anyhow::Result<GitStamp> {
    let commit = git_rev_parse(repo_root, "HEAD")?;
    let tree = git_rev_parse(repo_root, "HEAD^{tree}")?;
    let branch = read_current_branch(repo_root);
    let dirty = is_git_dirty(repo_root)?;
    Ok(GitStamp { commit_hex: commit, tree_hex: tree, dirty, branch: branch })
}

/// The git-ref stamp content (an ASCII doc hashed by ots::stamp).
pub fn git_stamp_json(stamp: &GitStamp) -> String {
    let branch = stamp.branch.as_deref().unwrap_or("");
    format!(
        "git-stamp/v1\ncommit={commit}\ntree={tree}\ndirty={dirty}\nbranch={branch}\n",
        commit = stamp.commit_hex,
        tree = stamp.tree_hex,
        dirty = if stamp.dirty { "true" } else { "false" },
        branch = branch
    )
}

/// File extension by trailing portion (for the git-ref stamp context).
pub fn git_diff_summary(repo_root: &Path) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .arg("status")
        .arg("--porcelain")
        .output()
        .with_context(|| "git status failed")?;
    if !out.status.success() { bail!("git status failed"); }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// ───────────────────────────── Version store ─────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VersionRecord {
    pub msg0_hex: String,
    pub size: u64,
    pub mtime_ns: i128,
    /// When this version was first recorded (unix seconds).
    pub recorded_unix: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileVersionEntry {
    pub path: String,
    pub first_version_recorded_unix: u64,
    pub versions: Vec<VersionRecord>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, Default)]
pub struct VersionsManifest {
    pub version: u32,
    pub files: Vec<FileVersionEntry>,
}

pub fn manifest_path(root: &Path, shadow: Option<&str>) -> PathBuf {
    let dir = match shadow {
        Some(name) => root.join(name),
        None => root.to_path_buf(),
    };
    dir.join("versions.json")
}

pub fn load_manifest(root: &Path, shadow: Option<&str>) -> anyhow::Result<VersionsManifest> {
    let path = manifest_path(root, shadow);
    let raw = match fs::read_to_string(&path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(VersionsManifest { version: 1, files: Vec::new() });
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut m: VersionsManifest = serde_json::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("corrupt versions manifest {}: {e}", path.display()))?;
    if m.version == 0 { m.version = 1; }
    Ok(m)
}

pub fn save_manifest(root: &Path, shadow: Option<&str>, manifest: &VersionsManifest) -> anyhow::Result<()> {
    let path = manifest_path(root, shadow);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(manifest)?;
    crate::watch::atomic_write(&path, json.as_bytes())?;
    Ok(())
}

/// Content blob path under `<shadow>/versions/<2-hex>/<msg0_hex>`.
fn blob_path(root: &Path, shadow: Option<&str>, msg0_hex: &str) -> PathBuf {
    let dir = match shadow {
        Some(name) => root.join(name).join("versions"),
        None => root.join("versions"),
    };
    let bucket = if msg0_hex.len() >= 2 { &msg0_hex[..2] } else { "00" };
    dir.join(bucket).join(msg0_hex)
}

/// Store the blob for a content (idempotent). Returns the msg0 hex.
pub fn store_content(root: &Path, shadow: Option<&str>, data: &[u8]) -> anyhow::Result<String> {
    let msg0 = sha256_digest(data);
    let msg0_hex = hex::encode(msg0);
    let blob = blob_path(root, shadow, &msg0_hex);
    if blob.is_file() {
        return Ok(msg0_hex);
    }
    if let Some(parent) = blob.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::watch::atomic_write(&blob, data)?;
    Ok(msg0_hex)
}

/// Delete blobs that are not referenced by any surviving version.
fn delete_orphan_blobs(root: &Path, shadow: Option<&str>, manifest: &VersionsManifest) -> anyhow::Result<usize> {
    let mut referenced = std::collections::HashSet::new();
    for entry in &manifest.files {
        for v in &entry.versions {
            referenced.insert(v.msg0_hex.clone());
        }
    }
    let versions_dir = match shadow {
        Some(name) => root.join(name).join("versions"),
        None => root.join("versions"),
    };
    if !versions_dir.is_dir() { return Ok(0); }
    let mut deleted = 0usize;
    for bucket in fs::read_dir(&versions_dir)? {
        let bucket = bucket?;
        if !bucket.path().is_dir() { continue; }
        for blob in fs::read_dir(bucket.path())? {
            let blob = blob?;
            let msg0_hex = blob.file_name().to_string_lossy().to_string();
            if !referenced.contains(&msg0_hex) {
                fs::remove_file(blob.path())?;
                deleted += 1;
            }
        }
    }
    Ok(deleted)
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PruneReport {
    pub pruned_versions: usize,
    pub pruned_blobs: usize,
}

/// Prune old versions of each file, ALWAYS retaining the first-ever version
/// of each file. The latest `keep_latest` versions (including the first)
/// are kept; everything else is dropped.
pub fn prune_versions(
    root: &Path,
    shadow: Option<&str>,
    manifest: &mut VersionsManifest,
    keep_latest: usize,
) -> anyhow::Result<PruneReport> {
    let mut pruned_versions = 0usize;
    for entry in &mut manifest.files {
        // Sort by recorded_unix ascending
        entry.versions.sort_by_key(|v| v.recorded_unix);
        if entry.versions.len() <= 1 { continue; }

        // The first-ever version is ALWAYS kept.
        let first = entry.versions[0].clone();

        // Keep the latest `keep_latest` versions too. The first may already be in that set.
        let mut kept: Vec<VersionRecord> = Vec::new();
        kept.push(first);
        for v in entry.versions.iter().rev().take(keep_latest.saturating_sub(1)) {
            if !kept.iter().any(|k| k.msg0_hex == v.msg0_hex) {
                kept.push(v.clone());
            }
        }
        // Keep distinct by recorded_unix ordering for the remainder
        kept.sort_by_key(|v| v.recorded_unix);
        let dropped = entry.versions.len() - kept.len();
        if dropped > 0 {
            pruned_versions += dropped;
        }
        entry.versions = kept;
    }
    let pruned_blobs = delete_orphan_blobs(root, shadow, manifest)?;
    Ok(PruneReport { pruned_versions, pruned_blobs })
}

/// One pass over a watched directory: classify, record new versions, prune.
/// Returns per-file outcomes and the classification counts.
pub struct VersionPassOutcome {
    pub file: String,
    pub state: String, // "recorded" | "unchanged" | "excluded" | "git-repo" | "error"
    pub detail: String,
}

/// Compute metadata for a versioned file.
fn file_metadata(path: &Path) -> anyhow::Result<(u64, i128, Vec<u8>)> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let data = fs::read(path)?;
    Ok((size, mtime_ns, data))
}

/// Run one versioning pass for `root`.
pub fn run_version_pass(
    root: &Path,
    shadow: Option<&str>,
    keep_latest: usize,
    mut on_file: Option<&mut dyn FnMut(&str, &str)>,
) -> anyhow::Result<(Vec<VersionPassOutcome>, VersionsManifest)> {
    let mut manifest = load_manifest(root, shadow)?;

    // 1. Enumerate files (skip hidden + .ots + state files).
    let files = collect_versions_target_files(root)?;

    // 2. Classify.
    let mut outcomes = Vec::new();
    for (rel, path) in &files {
        let class = classify(root, path);
        match class {
            FileClass::VersionedFs => {
                outcomes.push(VersionPassOutcome {
                    file: rel.clone(),
                    state: "excluded".into(),
                    detail: "versioned filesystem (zfs/btrfs) — versioning stopped".into(),
                });
                continue;
            }
            FileClass::GitRepo => {
                outcomes.push(VersionPassOutcome {
                    file: rel.clone(),
                    state: "excluded".into(),
                    detail: "git repository — git handles file history".into(),
                });
                continue;
            }
            FileClass::Static => {
                outcomes.push(VersionPassOutcome {
                    file: rel.clone(),
                    state: "excluded".into(),
                    detail: "static file (excluded from versioning)".into(),
                });
                continue;
            }
            FileClass::Normal => {
                if let Some(cb) = on_file.as_mut() {
                    cb("versioning", rel);
                }
                let (size, mtime_ns, data) = match file_metadata(path) {
                    Ok(x) => x,
                    Err(e) => {
                        outcomes.push(VersionPassOutcome {
                            file: rel.clone(),
                            state: "error".into(),
                            detail: format!("cannot read file: {e}"),
                        });
                        continue;
                    }
                };
                let sha256 = hex::encode(crate::ots::sha256_digest(&data));

                // Check existing versions for this file
                let mut found = false;
                if let Some(entry) = manifest.files.iter_mut().find(|e| e.path == *rel) {
                    found = entry.versions.iter().any(|v| v.msg0_hex == sha256);
                    if !found {
                        // New content — store it.
                        if let Err(e) = store_content(root, shadow, &data) {
                            outcomes.push(VersionPassOutcome {
                                file: rel.clone(),
                                state: "error".into(),
                                detail: format!("cannot store content: {e}"),
                            });
                            continue;
                        }
                        entry.versions.push(VersionRecord {
                            msg0_hex: sha256.clone(),
                            size,
                            mtime_ns,
                            recorded_unix: SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                        });
                        entry.versions.sort_by_key(|v| v.recorded_unix);
                    }
                } else {
                    // New file — create entry.
                    if let Err(e) = store_content(root, shadow, &data) {
                        outcomes.push(VersionPassOutcome {
                            file: rel.clone(),
                            state: "error".into(),
                            detail: format!("cannot store content: {e}"),
                        });
                        continue;
                    }
                    manifest.files.push(FileVersionEntry {
                        path: rel.clone(),
                        first_version_recorded_unix: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs(),
                        versions: vec![VersionRecord {
                            msg0_hex: sha256.clone(),
                            size,
                            mtime_ns,
                            recorded_unix: SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_secs(),
                        }],
                    });
                }

                if found {
                    outcomes.push(VersionPassOutcome {
                        file: rel.clone(),
                        state: "unchanged".into(),
                        detail: "unchanged".into(),
                    });
                } else {
                    outcomes.push(VersionPassOutcome {
                        file: rel.clone(),
                        state: "recorded".into(),
                        detail: format!("new version recorded ({} bytes)", size),
                    });
                }
            }
        }
    }

    // Prune old versions.
    let report = prune_versions(root, shadow, &mut manifest, keep_latest)?;
    if report.pruned_versions > 0 || report.pruned_blobs > 0 {
        outcomes.push(VersionPassOutcome {
            file: String::new(),
            state: "pruned".into(),
            detail: format!("pruned {} old version(s); deleted {} unreferenced blob(s)", report.pruned_versions, report.pruned_blobs),
        });
    }

    // Drop entries for files that no longer exist.
    let walked: std::collections::BTreeSet<String> = files.iter().map(|(rel, _)| rel.clone()).collect();
    let mut gone: Vec<String> = Vec::new();
    for entry in &manifest.files {
        if !walked.contains(&entry.path) {
            gone.push(entry.path.clone());
        }
    }
    for rel in &gone {
        manifest.files.retain(|e| e.path != *rel);
        outcomes.push(VersionPassOutcome {
            file: rel.clone(),
            state: "removed".into(),
            detail: "file no longer exists".into(),
        });
    }

    save_manifest(root, shadow, &manifest)?;
    Ok((outcomes, manifest))
}

fn collect_versions_target_files(root: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = fs::read_dir(&dir).with_context(|| format!("cannot read directory {:?}", dir))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with('.') {
                // skip hidden (includes .git, versions.json, versions/)
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if !path.is_file() {
                continue;
            }
            let ext = file_name.rsplit('.').next().unwrap_or("").to_string();
            if ext == "ots" {
                continue;
            }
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

/// Rebuild the file content from a stored version (used by revert/restore).
pub fn restore_version(root: &Path, shadow: Option<&str>, msg0_hex: &str) -> anyhow::Result<Vec<u8>> {
    let blob = blob_path(root, shadow, msg0_hex);
    let data = fs::read(&blob).with_context(|| format!("cannot read version blob {}", blob.display()))?;
    let msg0 = sha256_digest(&data);
    if hex::encode(msg0) != msg0_hex {
        bail!("version blob integrity failure: {blob:?} (hash mismatch)");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ots-version-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn static_file_detection_by_extension() {
        assert!(is_static_file(Path::new("x.zip")));
        assert!(is_static_file(Path::new("firmware.bin")));
        assert!(is_static_file(Path::new("data.tar.gz")));
        assert!(is_static_file(Path::new("a.woff2")));
        assert!(is_static_file(Path::new("installer.exe")));
        // Pictures
        assert!(is_static_file(Path::new("photo.png")));
        assert!(is_static_file(Path::new("photo.jpg")));
        assert!(is_static_file(Path::new("image.webp")));
        assert!(is_static_file(Path::new("camera.cr2")));
        // Videos
        assert!(is_static_file(Path::new("clip.mp4")));
        assert!(is_static_file(Path::new("movie.mkv")));
        assert!(is_static_file(Path::new("clip.webm")));
        // Audio
        assert!(is_static_file(Path::new("song.mp3")));
        assert!(is_static_file(Path::new("track.flac")));
        assert!(is_static_file(Path::new("sound.wav")));
        assert!(!is_static_file(Path::new("source.txt")));
        assert!(!is_static_file(Path::new("README.md")));
        assert!(!is_static_file(Path::new("no-extension")));
    }

    #[test]
    fn versioned_filesystem_detects_by_name() {
        // tmpfs and ecryptfs are NOT versioned filesystems — must not stop versioning.
        assert!(!is_versioned_filesystem(Path::new("/tmp")));
        // Detection itself is available on /tmp at least
        // (we can't force a btrfs mount here).
        assert!(filesystem_type(Path::new("/tmp")).is_some());
    }

    #[test]
    fn git_repo_detection_finds_root() {
        let dir = temp_dir("git-detect");
        fs::create_dir_all(dir.join(".git")).unwrap();
        let nested = dir.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(detect_git_repo(&nested), Some(dir.clone()));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_copy_is_retained_despite_prune() {
        let dir = temp_dir("first-copy");
        let file = dir.join("file.txt");
        fs::write(&file, b"v1").unwrap();

        let mut manifest = VersionsManifest::default();
        let mut cb = |_a: &str, _r: &str| {};
        let (_outcomes, manifest1) = run_version_pass(&dir, Some(".shadow"), 1, Some(&mut cb)).unwrap();
        assert_eq!(manifest1.files.len(), 1);
        let first_hash = manifest1.files[0].versions[0].msg0_hex.clone();

        // Append new versions
        for i in 2..=5 {
            fs::write(&file, format!("v{i}")).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(120));
            let (_o, m) = run_version_pass(&dir, Some(".shadow"), 2, None::<&mut dyn FnMut(&str, &str)>).unwrap();
            manifest = m;
        }

        // Keep only latest 2 — but the FIRST version must survive.
        assert!(manifest.files[0].versions.iter().any(|v| v.msg0_hex == first_hash));
        let first = &manifest.files[0].versions[0];
        assert_eq!(first.msg0_hex, first_hash);
        assert!(manifest.files[0].versions.len() <= 3, "first + latest 2 = 3 max");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_version_integrity_check() {
        let dir = temp_dir("restore");
        let file = dir.join("file.txt");
        fs::write(&file, b"content-A").unwrap();
        let (_outcomes, manifest) = run_version_pass(&dir, Some(".shadow"), 5, None::<&mut dyn FnMut(&str, &str)>).unwrap();
        let msg0 = manifest.files[0].versions[0].msg0_hex.clone();
        let data = restore_version(&dir, Some(".shadow"), &msg0).unwrap();
        assert_eq!(data, b"content-A");
        // Corrupt blob detection
        let blob = dir.join(".shadow/versions").join(&msg0[..2]).join(&msg0);
        fs::write(blob, b"corrupted").unwrap();
        assert!(restore_version(&dir, Some(".shadow"), &msg0).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_repo_exclusion_works() {
        let dir = temp_dir("git-exclusion");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::write(dir.join("file.txt"), b"content").unwrap();
        let outcomes = {
            let (o, _m) = run_version_pass(&dir, Some(".shadow"), 5, None::<&mut dyn FnMut(&str, &str)>).unwrap();
            o
        };
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].state, "excluded");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identical_content_dedupes_blobs() {
        let dir = temp_dir("dedup");
        fs::write(dir.join("a.txt"), b"same").unwrap();
        fs::write(dir.join("b.txt"), b"same").unwrap();
        let (_outcomes, manifest) = run_version_pass(&dir, Some(".shadow"), 5, None::<&mut dyn FnMut(&str, &str)>).unwrap();
        assert_eq!(manifest.files.len(), 2);
        // Both files recorded but only ONE blob on disk.
        let versions_dir = dir.join(".shadow/versions");
        let blob_count: usize = fs::read_dir(&versions_dir)
            .unwrap()
            .map(|e| fs::read_dir(e.unwrap().path()).unwrap().count())
            .sum();
        assert_eq!(blob_count, 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
