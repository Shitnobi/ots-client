//! Batch stamping: one merkle tree + one calendar submission per batch.
//!
//! Design (per design discussion):
//! - A batch is built from the files needing stamps in a pass (new or
//!   content-changed) once that set reaches `BATCH_THRESHOLD`.
//! - Each unique content (by msg0 = sha256(file)) gives one leaf; the tree
//!   is built over those leaves ordered by sorted msg0_hex.
//! - The root msg is submitted to the calendars exactly once. The batch
//!   `.ots` holds the calendar-derived structure (pending/bitcoin
//!   attestations) at the root; per-file details live in the manifest.
//! - The manifest records, per unique content:
//!     - msg0_hex + leaf_hex (hash identity)
//!     - size, mtime_ns
//!     - paths (relative to the watched root)
//! - Proofs for individual files are extracted on demand (`proof_for_file`)
//!   and write a perfectly ordinary per-file `.ots` (verified by the same
//!   checks as everything else).
//! - Old batches are retained forever by default; `--prune` deletes them
//!   only with an explicit acknowledgement (see the module doc for the
//!   dangers).
//!
//! No per-file nonce is used: the calendar only ever sees the batch root,
//! so identical content across files shares a leaf and a proof cost.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context};

use crate::monitor;
use crate::ots;
use crate::ots::{sha256_digest, ots_path_for};
use crate::watch;

/// Files needing stamps in a pass before batch mode is used.
pub const BATCH_THRESHOLD: usize = 10;

/// Filter out which files need new/changed stamps. Returns None when the
/// batch path is taken; Some(outcomes) when every file is already current.
pub const BATCH_MIN_FILES: usize = 10;

/// A single content record in the manifest. Shared by all identical files.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ManifestContent {
    /// sha256 of the file contents (file digest).
    pub msg0_hex: String,
    /// sha256(msg0) — the merkle leaf for this content.
    pub leaf_hex: String,
    pub size: u64,
    pub mtime_ns: i128,
    /// Relative paths (under the watched root) of files carrying this content.
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BatchManifest {
    pub version: u32,
    pub created_at_utc: String,
    pub batch_id_utc: String,
    pub root_hex: String,
    pub leaves_hashed: usize,
    pub leaves_total_files: usize,
    /// Content records ordered by sorted msg0_hex (tree leaf order).
    pub contents: Vec<ManifestContent>,
}

impl BatchManifest {
    pub fn batch_file_name(&self) -> String {
        // Filesystem-safe id (colons replaced by dashes).
        let safe = self.batch_id_utc.replace(':', "-");
        format!("batch-{}.ots", safe)
    }
    pub fn manifest_file_name(&self) -> String {
        let safe = self.batch_id_utc.replace(':', "-");
        format!("batch-{}.json", safe)
    }
    pub fn manifest_path(&self, root: &Path, shadow: Option<&str>) -> PathBuf {
        let dir = match shadow {
            Some(name) => root.join(name),
            None => root.to_path_buf(),
        };
        dir.join(self.manifest_file_name())
    }
    pub fn batch_ots_path(&self, root: &Path, shadow: Option<&str>) -> PathBuf {
        let dir = match shadow {
            Some(name) => root.join(name),
            None => root.to_path_buf(),
        };
        dir.join(self.batch_file_name())
    }
}

/// Load a manifest from disk; returns None when absent/corrupt.
pub fn load_manifest(root: &Path, shadow: Option<&str>, batch_id_utc: &str) -> Option<BatchManifest> {
    let path = {
        let dir = match shadow {
            Some(name) => root.join(name),
            None => root.to_path_buf(),
        };
        dir.join(format!("batch-{}.json", batch_id_utc.replace(':', "-")))
    };
    let raw = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Find every batch manifest in the shadow directory (sorted by id).
pub fn list_batches(root: &Path, shadow: Option<&str>) -> anyhow::Result<Vec<(String, BatchManifest)>> {
    let dir = match shadow {
        Some(name) => root.join(name),
        None => root.to_path_buf(),
    };
    let mut out = Vec::new();
    if !dir.is_dir() {
        return Ok(out);
    }
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("batch-") || !name.ends_with(".json") {
            continue;
        }
        // The canonical id comes from the manifest itself — the filename uses
        // dashes for filesystem safety.
        if let Some(manifest) = load_manifest(root, shadow, name.trim_start_matches("batch-").trim_end_matches(".json").to_string().as_str()) {
            out.push((manifest.batch_id_utc.clone(), manifest));
        }
    }
    out.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok(out)
}

/// Sorted path of the manifest: the exact file to write.
pub fn write_manifest(root: &Path, shadow: Option<&str>, manifest: &BatchManifest) -> anyhow::Result<PathBuf> {
    let path = manifest.manifest_path(root, shadow);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(manifest)?;
    crate::watch::atomic_write(&path, json.as_bytes())?;
    Ok(path)
}

/// UTC timestamp for id/naming.
fn utc_stamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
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

/// Compute the msg0 (sha256 of the file content) and other metadata for a
/// batch-target file.
pub struct BatchFile {
    pub rel: String,
    pub data: Vec<u8>,
    pub size: u64,
    pub mtime_ns: i128,
    pub msg0_hex: String,
    pub leaf_hex: String,
}

/// Collect metadata and hashes for files needing stamps. Returns one
/// BatchFile per unique content (deduped by msg0), each carrying the list
/// of relative paths it covers.
pub fn collect_batch_items(root: &Path, rel_paths: &[PathBuf]) -> anyhow::Result<(Vec<ManifestContent>, Vec<BatchFile>)> {
    struct Pending {
        size: u64,
        mtime_ns: i128,
        paths: Vec<String>,
    }
    let mut contents: BTreeMap<String, Pending> = BTreeMap::new();
    let mut file_map: Vec<BatchFile> = Vec::new();

    for path in rel_paths {
        let meta = fs::metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
        let size = meta.len();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        let data = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
        let msg0 = sha256_digest(&data);
        let msg0_hex = hex::encode(msg0);
        let leaf = sha256_digest(&msg0);
        let leaf_hex = hex::encode(leaf);

        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");

        let entry = contents.entry(msg0_hex.clone()).or_insert(Pending {
            size,
            mtime_ns,
            paths: Vec::new(),
        });
        entry.paths.push(rel.clone());

        file_map.push(BatchFile {
            rel: rel.clone(),
            data: data.clone(),
            size,
            mtime_ns,
            msg0_hex: msg0_hex.clone(),
            leaf_hex: leaf_hex.clone(),
        });
    }

    // Sort by msg0_hex (deterministic tree order).
    let contents: Vec<ManifestContent> = contents
        .into_iter()
        .map(|(msg0_hex, p)| ManifestContent {
            msg0_hex: msg0_hex.clone(),
            leaf_hex: hex::encode(sha256_digest(&hex::decode(&msg0_hex).unwrap())),
            size: p.size,
            mtime_ns: p.mtime_ns,
            paths: p.paths,
        })
        .collect();

    Ok((contents, file_map))
}

/// Build the merkle tree root over the leaves. The tree is ordered by
/// sorted msg0_hex (matching the manifest's contents order). Returns
/// (root_msg, levels) where levels[0] is the leaves and levels[-1] is the
/// root.
pub fn build_tree_root(contents: &[ManifestContent]) -> (Vec<u8>, Vec<Vec<Vec<u8>>>) {
    let mut leaves: Vec<Vec<u8>> = contents
        .iter()
        .map(|c| hex::decode(&c.leaf_hex).expect("invalid leaf hex"))
        .collect();
    let mut levels = vec![leaves.clone()];
    loop {
        if leaves.len() == 1 {
            return (leaves[0].clone(), levels);
        }
        let mut next = Vec::new();
        let mut i = 0;
        while i < leaves.len() {
            if i + 1 < leaves.len() {
                let mut cat = leaves[i].clone();
                cat.extend_from_slice(&leaves[i + 1]);
                next.push(sha256_digest(&cat).to_vec());
                i += 2;
            } else {
                next.push(leaves[i].clone());
                i += 1;
            }
        }
        levels.push(next.clone());
        leaves = next;
    }
}

/// Compute the ops path from the leaf at `leaf_idx` up to the root.
/// Returns (Append or Prepend marker, neighbor msg) pairs, leaf → root order.
/// Each pair drives one Append+Sha256 or Prepend+Sha256 step in the .ots.
pub fn tree_path_for(levels: &[Vec<Vec<u8>>], leaf_idx: usize) -> Vec<(bool, Vec<u8>)> {
    // bool = is_append (true) → Append(neighbor); false → Prepend(neighbor).
    let mut idx = leaf_idx;
    let mut level = 0;
    let mut path = Vec::new();
    loop {
        let len = levels[level].len();
        if len == 1 {
            break;
        }
        let is_odd_last = len % 2 == 1 && idx == len - 1;
        if is_odd_last {
            // The leaf carries unchanged to the next level — no ops.
            idx = (len - 1) / 2;
            level += 1;
            continue;
        }
        let is_left = idx % 2 == 0; // even index = left child
        let sibling = idx ^ 1;
        path.push((is_left, levels[level][sibling].clone()));
        idx = idx / 2;
        level += 1;
    }
    path
}

/// Create a batch: build the local merkle tree, submit the root to the
/// calendars, and write the batch .ots + manifest (atomic). Returns the
/// manifest.
pub async fn create_batch(
    root: &Path,
    shadow: Option<&str>,
    file_paths: &[PathBuf],
    calendars: &[String],
    timeout: Duration,
) -> anyhow::Result<BatchManifest> {
    let (contents, _file_map) = collect_batch_items(root, file_paths)?;
    if contents.is_empty() {
        bail!("no files to batch");
    }

    // Build tree.
    let (root_msg, _levels) = build_tree_root(&contents);

    // Submit root to calendars.
    let commitment: [u8; 32] = root_msg.as_slice().try_into().expect("root is 32 bytes");
    let attestations = ots::submit_to_calendars(&commitment, calendars, timeout).await?;

    // Build the batch .ots: header = root msg, ops = calendar internal tree.
    let timestamp = opentimestamps::timestamp::Timestamp {
        start_digest: root_msg.clone(),
        first_step: opentimestamps::timestamp::Step {
            data: opentimestamps::timestamp::StepData::Fork,
            output: root_msg.clone(),
            next: attestations,
        },
    };
    let file = opentimestamps::ser::DetachedTimestampFile {
        digest_type: opentimestamps::ser::DigestType::Sha256,
        timestamp,
    };
    let mut ots_bytes = Vec::new();
    file.to_writer(&mut ots_bytes)?;

    let tension_id = utc_stamp(SystemTime::now());
    let manifest = BatchManifest {
        version: 1,
        created_at_utc: tension_id.clone(),
        batch_id_utc: tension_id,
        root_hex: hex::encode(&root_msg),
        leaves_hashed: contents.len(),
        leaves_total_files: file_paths.len(),
        contents,
    };

    // Write .ots + manifest atomically.
    let ots_path = manifest.batch_ots_path(root, shadow);
    if let Some(parent) = ots_path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::watch::atomic_write(&ots_path, &ots_bytes)?;
    let manifest_path = write_manifest(root, shadow, &manifest)?;

    // Flush stderr for the batch log.
    eprintln!("batch: {} file(s) → {} leaf/content(s) → {}", file_paths.len(), manifest.leaves_hashed, manifest_path.display());

    Ok(manifest)
}

/// Extract the per-file .ots bytes for a file from a batch manifest.
/// Returns the serialized per-file .ots, or None when the file is stale or
/// absent from the batch.
pub fn extract_proof_bytes(
    manifest: &BatchManifest,
    _file_path: &Path,
    file_data: &[u8],
    attestations: Vec<opentimestamps::timestamp::Step>,
) -> Option<Vec<u8>> {
    // 1. Identify the content by the current file's msg0.
    let msg0 = sha256_digest(file_data);
    let msg0_hex = hex::encode(msg0);
    let Some(content_idx) = manifest.contents.iter().position(|c| c.msg0_hex == msg0_hex) else {
        return None;
    };
    let content = &manifest.contents[content_idx];

    // 2. Verify the leaf against the manifest.
    let leaf = sha256_digest(&msg0);
    let leaf_hex = hex::encode(leaf);
    if leaf_hex != content.leaf_hex {
        return None;
    }

    // 3. Verify root consistency: rebuild the tree and check the root.
    let (root_msg, levels) = build_tree_root(&manifest.contents);
    let root_hex_recomputed = hex::encode(&root_msg);
    if root_hex_recomputed != manifest.root_hex {
        return None;
    }

    // 4. Walk the tree from this content's leaf up to the root.
    let path_ops = tree_path_for(&levels, content_idx);

    // 5. Build the op chain forward: first op is the file's own Sha256
    //    (msg0 → leaf), then per-level Append/Prepend(neighbor) + Sha256.
    let mut chain: Vec<(opentimestamps::op::Op, Vec<u8>)> = Vec::new();
    let mut current_output = leaf.to_vec();
    chain.push((opentimestamps::op::Op::Sha256, leaf.to_vec()));
    for (is_append, neighbor) in path_ops.iter() {
        let cat = if *is_append {
            // left child: Append(right.msg) — left.msg || right.msg
            let mut v = current_output.clone();
            v.extend_from_slice(neighbor);
            v
        } else {
            // right child: Prepend(left.msg) — left.msg || right.msg
            let mut v = neighbor.clone();
            v.extend_from_slice(&current_output);
            v
        };
        let op = if *is_append {
            opentimestamps::op::Op::Append(neighbor.clone())
        } else {
            opentimestamps::op::Op::Prepend(neighbor.clone())
        };
        chain.push((op, cat.clone()));
        let parent = sha256_digest(&cat).to_vec();
        chain.push((opentimestamps::op::Op::Sha256, parent.clone()));
        current_output = parent;
    }
    // The final output must equal the batch root.
    if hex::encode(&current_output) != manifest.root_hex {
        return None;
    }

    // 6. Nest backwards into the Step tree.
    let mut tail = opentimestamps::timestamp::Step {
        data: opentimestamps::timestamp::StepData::Fork,
        output: current_output.clone(),
        next: attestations,
    };
    for (op, output) in chain.iter().rev() {
        tail = opentimestamps::timestamp::Step {
            data: opentimestamps::timestamp::StepData::Op(op.clone()),
            output: output.clone(),
            next: vec![tail],
        };
    }

    // 7. Serialize the per-file .ots.
    let timestamp = opentimestamps::timestamp::Timestamp {
        start_digest: msg0.to_vec(),
        first_step: tail,
    };
    let file = opentimestamps::ser::DetachedTimestampFile {
        digest_type: opentimestamps::ser::DigestType::Sha256,
        timestamp,
    };
    let mut out = Vec::new();
    file.to_writer(&mut out).ok()?;
    Some(out)
}

/// Load attestation steps from a parsed batch .ots file.
pub fn load_batch_attestations(
    root: &Path,
    shadow: Option<&str>,
    batch_id: &str,
) -> anyhow::Result<Vec<opentimestamps::timestamp::Step>> {
    let path = {
        let dir = match shadow {
            Some(name) => root.join(name),
            None => root.to_path_buf(),
        };
        let safe = batch_id.replace(':', "-");
        dir.join(format!("batch-{}.ots", safe))
    };
    let bytes = fs::read(&path).with_context(|| format!("cannot read batch .ots {}", path.display()))?;
    let file = opentimestamps::ser::DetachedTimestampFile::from_reader(std::io::Cursor::new(&bytes))?;
    let mut out = Vec::new();
    collect_attestation_steps(&file.timestamp.first_step, &mut out);
    Ok(out)
}

fn collect_attestation_steps(
    step: &opentimestamps::timestamp::Step,
    out: &mut Vec<opentimestamps::timestamp::Step>,
) {
    use opentimestamps::timestamp::StepData;
    match &step.data {
        StepData::Attestation(_) => out.push(step.clone()),
        StepData::Fork => {
            for next in &step.next {
                collect_attestation_steps(next, out);
            }
        }
        StepData::Op(_) => collect_attestation_steps(&step.next[0], out),
    }
}

/// Extract the per-file proof for a single file. Returns the proof bytes,
/// or None when the file is stale/missing or the batch is corrupt.
pub fn proof_for_file(
    root: &Path,
    shadow: Option<&str>,
    file_path: &Path,
) -> anyhow::Result<Option<(Vec<u8>, BatchManifest, String)>> {
    let data = fs::read(file_path)?;
    let batches = list_batches(root, shadow)?;
    if batches.is_empty() {
        return Ok(None);
    }

    // Search newest batch first.
    for (batch_id, manifest) in batches.iter().rev() {
        // Quick manifest match test
        let msg0 = sha256_digest(&data);
        let msg0_hex = hex::encode(msg0);
        if !manifest.contents.iter().any(|c| c.msg0_hex == msg0_hex) {
            continue;
        }

        let attestations = load_batch_attestations(root, shadow, batch_id)?;
        let proof = extract_proof_bytes(manifest, file_path, &data, attestations);
        if let Some(bytes) = proof {
            return Ok(Some((bytes, manifest.clone(), batch_id.clone())));
        }
    }

    Ok(None)
}

/// One-shot batch expansion report.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ExpandResult {
    pub proofs_written: usize,
    pub proofs_skipped_stale: usize,
    pub proofs_skipped_missing: usize,
    pub bytes_written: u64,
    pub batches_checked: usize,
    pub batches_errored: usize,
    pub skipped_files: Vec<String>,
}

/// Compute ALL proofs across ALL batches in the shadow dir WITHOUT writing
/// anything. Entries are `(rel_path_under_root, bytes)`. Returns also a list
/// of (rel, reason) for files that are stale or missing.
pub fn build_all_proofs(
    root: &Path,
    shadow: Option<&str>,
) -> anyhow::Result<(Vec<(String, Vec<u8>)>, Vec<(String, String)>, usize, usize)> {
    let batches = list_batches(root, shadow)?;
    let mut proofs = Vec::new();
    let mut skipped = Vec::new();
    let mut batches_errored = 0usize;
    let mut batches_checked = 0usize;

    for (batch_id, manifest) in &batches {
        batches_checked += 1;
        let attestations = match load_batch_attestations(root, shadow, batch_id) {
            Ok(att) => att,
            Err(e) => {
                batches_errored += 1;
                eprintln!("batch: {} — cannot load attestations: {e}", batch_id);
                continue;
            }
        };
        for content in &manifest.contents {
            for rel in &content.paths {
                let file_path = root.join(rel);
                let data = match fs::read(&file_path) {
                    Ok(d) => d,
                    Err(_) => {
                        skipped.push((rel.clone(), "missing".to_string()));
                        continue;
                    }
                };
                let proof = extract_proof_bytes(manifest, &file_path, &data, attestations.clone());
                match proof {
                    Some(bytes) => proofs.push((rel.clone(), bytes)),
                    None => skipped.push((rel.clone(), "stale (content differs from batch)".to_string())),
                }
            }
        }
    }

    Ok((proofs, skipped, batches_checked, batches_errored))
}

/// Parse a duration string like "7d", "30d", "24h", "8w" into seconds.
pub fn parse_duration_secs(s: &str) -> anyhow::Result<u64> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = num.parse().with_context(|| format!("invalid duration '{s}'"))?;
    let secs = match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        "d" => n * 86400,
        "w" => n * 604800,
        "y" => n * 31536000, // 365 days
        other => bail!("unknown duration unit '{other}' (use s/m/h/d/w/y)"),
    };
    Ok(secs)
}

/// True when the batch created_at is older than `older_than_secs`.
pub fn batch_is_older_than(manifest: &BatchManifest, older_than_secs: u64) -> bool {
    let Some(created) = parse_utc_iso(&manifest.created_at_utc) else { return false };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    now.saturating_sub(created) >= older_than_secs
}

fn parse_utc_iso(s: &str) -> Option<u64> {
    let s = s.trim().trim_end_matches('Z');
    // Format: "YYYY-MM-DDTHH:MM:SS"
    let (date, time) = s.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: i64 = dp.next()?.parse().ok()?;
    let day: i64 = dp.next()?.parse().ok()?;
    let mut tp = time.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let minute: i64 = tp.next()?.parse().ok()?;
    let second: i64 = tp.next()?.parse().ok()?;
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some((days * 86400 + hour * 3600 + minute * 60 + second) as u64)
}

/// Delete old batches (.ots + manifest) for files older than the given
/// duration. Returns the deleted batch ids. Caller must have printed the
/// warning and confirmed explicitly.
pub fn prune_batches(
    root: &Path,
    shadow: Option<&str>,
    older_than_secs: u64,
) -> anyhow::Result<Vec<String>> {
    let batches = list_batches(root, shadow)?;
    let mut deleted = Vec::new();
    for (batch_id, manifest) in &batches {
        if !batch_is_older_than(manifest, older_than_secs) {
            continue;
        }
        let ots_path = manifest.batch_ots_path(root, shadow);
        let manifest_path = manifest.manifest_path(root, shadow);
        if ots_path.is_file() {
            fs::remove_file(&ots_path).with_context(|| format!("cannot remove {}", ots_path.display()))?;
        }
        if manifest_path.is_file() {
            fs::remove_file(&manifest_path).with_context(|| format!("cannot remove {}", manifest_path.display()))?;
        }
        deleted.push(batch_id.clone());
    }
    Ok(deleted)
}

/// Outcome classification per file (same wording as monitor).
#[derive(Debug, Clone, serde::Serialize)]
pub struct BatchPassOutcome {
    pub file: String,
    pub state: String,
    pub detail: String,
}

/// One batch pass over the given root: collect new/changed files, then either
/// stamp them individually (below threshold) or as a single merkle batch.
/// Returns one BatchPassOutcome per file, in stable file order.
pub async fn run_batch_pass(
    root: &Path,
    state: &mut monitor::MonitorState,
    calendars: &[String],
    timeout: Duration,
    shadow: Option<&str>,
    threshold: usize,
) -> anyhow::Result<Vec<BatchPassOutcome>> {
    state.version = 1;

    // Collect files.
    let walked = monitor::collect_files(root)?;
    let mut walked_rels = std::collections::BTreeSet::new();
    let mut candidates: Vec<(String, u64, i128, PathBuf, PathBuf)> = Vec::new();
    let mut outcomes: Vec<BatchPassOutcome> = Vec::new();
    let mut to_delete: Vec<String> = Vec::new();

    for (rel, path) in &walked {
        let meta = fs::metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
        let size = meta.len();
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(0);
        let ots_path = ots_path_for(path, root, shadow);
        let ots_exists = ots_path.is_file();

        walked_rels.insert(rel.clone());

        // Cheap skip: same size+mtime and .ots present.
        if let Some(prev) = state.files.get(rel) {
            if prev.size == size && prev.mtime_ns == mtime_ns && ots_exists {
                outcomes.push(BatchPassOutcome {
                    file: rel.clone(),
                    state: "unchanged".into(),
                    detail: "unchanged, .ots still valid".into(),
                });
                continue;
            }
        }

        candidates.push((rel.clone(), size, mtime_ns, path.clone(), ots_path));
    }

    // For files removed from the watched dir (or for records not in walked
    // at all): mark gone.
    let current_rels: std::collections::BTreeSet<String> = walked_rels.clone();
    for rel in state.files.keys() {
        if !current_rels.contains(rel) {
            to_delete.push(rel.clone());
        }
    }
    for rel in &to_delete {
        state.files.remove(rel);
        outcomes.push(BatchPassOutcome {
            file: rel.clone(),
            state: "removed".into(),
            detail: "file no longer exists".into(),
        });
    }

    // Read + hash + classify — bounded parallel.
    let workers = monitor::parallel_workers();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(workers));
    let mut hash_tasks = Vec::new();
    for (rel, size, mtime_ns, path, ots_path) in candidates {
        let semaphore = semaphore.clone();
        let rel_clone = rel.clone();
        hash_tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore poisoned");
            let data = fs::read(&path).ok();
            let data_err = if data.is_none() { Some("cannot read file".to_string()) } else { None };
            let data_bytes = data.unwrap_or_default();
            let sha256 = if data_err.is_none() {
                hex::encode(ots::sha256_digest(&data_bytes))
            } else {
                String::new()
            };
            (rel_clone, size, mtime_ns, path, ots_path, data_bytes, sha256, data_err)
        }));
    }

    let mut stamp_items: Vec<(String, u64, i128, PathBuf, PathBuf, String, bool)> = Vec::new();

    for task in hash_tasks {
        match task.await {
            Ok((rel, size, mtime_ns, path, ots_path, data_bytes, sha256, data_err)) => {
                if let Some(err) = data_err {
                    outcomes.push(BatchPassOutcome {
                        file: rel,
                        state: "error".into(),
                        detail: err,
                    });
                    continue;
                }
                let prev_hash = state.files.get(&rel).map(|p| p.sha256.clone());
                let had_prior = state.files.contains_key(&rel);
                let content_changed = match &prev_hash {
                    Some(prev) => prev != &sha256,
                    None => true,
                };

                // Verify against the existing .ots.
                let verify = if ots_path.is_file() {
                    match fs::read(&ots_path) {
                        Ok(bytes) => match ots::inspect(&bytes, Some(&data_bytes)) {
                            Ok(st) => st.digest_matches == Some(true),
                            Err(_) => false,
                        },
                        Err(_) => false,
                    }
                } else {
                    false
                };

                if !content_changed && verify {
                    state.files.insert(
                        rel.clone(),
                        monitor::FileRecord { size, mtime_ns, sha256: sha256.clone() },
                    );
                    outcomes.push(BatchPassOutcome {
                        file: rel,
                        state: "unchanged".into(),
                        detail: "unchanged (mtime or size changed), .ots still valid".into(),
                    });
                    continue;
                }

                if content_changed && verify {
                    state.files.insert(
                        rel.clone(),
                        monitor::FileRecord { size, mtime_ns, sha256: sha256.clone() },
                    );
                    outcomes.push(BatchPassOutcome {
                        file: rel,
                        state: "verified".into(),
                        detail: "timestamp valid for current content".into(),
                    });
                    continue;
                }

                stamp_items.push((rel, size, mtime_ns, path, ots_path, sha256, had_prior));
            }
            Err(e) => {
                outcomes.push(BatchPassOutcome {
                    file: String::new(),
                    state: "error".into(),
                    detail: format!("task failed: {e}"),
                });
            }
        }
    }

    // Stamp: batch (>= threshold) or per-file.
    if stamp_items.len() >= threshold && !stamp_items.is_empty() {
        let paths: Vec<PathBuf> = stamp_items.iter().map(|(_, _, _, path, _, _, _)| path.clone()).collect();
        match create_batch(root, shadow, &paths, calendars, timeout).await {
            Ok(manifest) => {
                let batch_id = manifest.batch_id_utc.clone();
                for (rel, size, mtime_ns, _, _, sha256, _) in &stamp_items {
                    state.files.insert(rel.clone(), monitor::FileRecord { size: *size, mtime_ns: *mtime_ns, sha256: sha256.clone() });
                    outcomes.push(BatchPassOutcome {
                        file: rel.clone(),
                        state: "batched".into(),
                        detail: format!("stamped via batch {batch_id}"),
                    });
                }
            }
            Err(e) => {
                // Fall back to per-file stamping.
                eprintln!("batch: batch creation failed ({e}) — falling back to per-file stamps");
                stamp_per_file(stamp_items, &mut outcomes, state, calendars, timeout, root, shadow).await?;
            }
        }
    } else if !stamp_items.is_empty() {
        stamp_per_file(stamp_items, &mut outcomes, state, calendars, timeout, root, shadow).await?;
    }

    outcomes.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(outcomes)
}

/// Stamp files individually (bounded parallel) — the same flow as the
/// monitor. Used when the batch threshold isn't met, and as a fallback.
async fn stamp_per_file(
    stamp_items: Vec<(String, u64, i128, PathBuf, PathBuf, String, bool)>,
    outcomes: &mut Vec<BatchPassOutcome>,
    state: &mut monitor::MonitorState,
    calendars: &[String],
    timeout: Duration,
    root: &Path,
    shadow: Option<&str>,
) -> anyhow::Result<()> {
    let workers = monitor::parallel_workers();
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(workers));
    let _ = root;
    let _ = shadow;
    let mut tasks = Vec::new();
    for (rel, size, mtime_ns, path, ots_path, sha256, had_prior) in stamp_items {
        let semaphore = semaphore.clone();
        let rel_clone = rel.clone();
        let calendars_owned = calendars.to_vec();
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore poisoned");
            let data = match fs::read(&path) {
                Ok(d) => d,
                Err(e) => return (rel_clone.clone(), None, BatchPassOutcome { file: rel_clone.clone(), state: "error".into(), detail: format!("cannot read file: {e}") }),
            };
            let old_ots_exists = ots_path.exists();
            let mut backup_note = String::new();
            if old_ots_exists {
                match backup_ots(&ots_path, SystemTime::now()) {
                    Ok(backup) => backup_note = format!("; old .ots retained at {}", backup.display()),
                    Err(e) => return (rel_clone.clone(), None, BatchPassOutcome { file: rel_clone.clone(), state: "error".into(), detail: format!("cannot retain old .ots: {e}") }),
                }
            }
            let new_bytes = match ots::stamp(&data, &calendars_owned, timeout).await {
                Ok(b) => b,
                Err(e) => return (rel_clone.clone(), None, BatchPassOutcome { file: rel_clone.clone(), state: "error".into(), detail: format!("stamp failed: {e}") }),
            };
            if let Err(e) = watch::atomic_write(&ots_path, &new_bytes) {
                return (rel_clone.clone(), None, BatchPassOutcome { file: rel_clone.clone(), state: "error".into(), detail: format!("cannot write .ots: {e}") });
            }
            let record = monitor::FileRecord { size, mtime_ns, sha256: sha256.clone() };
            let state_name = if had_prior { "re-stamped" } else { "stamped" };
            (rel_clone.clone(), Some(record), BatchPassOutcome { file: rel_clone, state: state_name.into(), detail: format!("stamped{backup_note}") })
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
            Err(e) => outcomes.push(BatchPassOutcome { file: String::new(), state: "error".into(), detail: format!("task failed: {e}") }),
        }
    }
    Ok(())
}

/// Retain the old .ots file as a timestamped backup.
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
    fs::rename(ots_path, &candidate)
        .with_context(|| format!("cannot retain old .ots {}", ots_path.display()))?;
    Ok(candidate)
}
