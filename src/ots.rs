//! Core OpenTimestamps client: stamp, inspect, upgrade.
//!
//! Faithful port of the official OpenTimestamps client's construction
//! (opentimestamps/opentimestamps-client) for the single-file case:
//!
//! 1. The file's SHA-256 digest (`msg0`) is the file digest recorded in
//!    the `.ots` header — this is what the official `ots verify` compares.
//! 2. A fresh 16-byte random nonce is appended (`Append(nonce)`), then
//!    SHA-256'd (`OpSHA256`) — exactly as the official client's
//!    `nonce_timestamp()` does, so identical files don't correlate.
//! 3. The resulting commitment (`sha256(digest || nonce)`) is submitted to
//!    one or more calendars. Each calendar response is merged into the
//!    `.ots` as a pending attestation branch.
//! 4. `upgrade` re-queries each pending attestation's calendar
//!    (`GET /timestamp/<commitment>`); once the calendar has anchored the
//!    commitment in Bitcoin it returns an upgraded timestamp containing a
//!    Bitcoin attestation, which is merged into the file.
//!
//! Wire format reference: python-opentimestamps `RemoteCalendar` and
//! `DetachedTimestampFile`. The `opentimestamps` crate does parsing and
//! serialization so files round-trip byte-for-byte.
//!
//! Chain verification (checking the Bitcoin block header itself) is out of
//! scope; the client reports Bitcoin attestations structurally, like the
//! official client's `--no-bitcoin` mode.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context};
use opentimestamps::attestation::Attestation;
use opentimestamps::op::Op;
use opentimestamps::ser::{DetachedTimestampFile, DigestType};
use opentimestamps::timestamp::{Step, StepData, Timestamp};

/// Calendar servers used by default (the canonical pool).
pub const DEFAULT_CALENDARS: &[&str] = &[
    "https://a.pool.opentimestamps.org",
    "https://b.pool.opentimestamps.org",
];

/// Size of the privacy nonce the official client adds to every file.
pub const NONCE_BYTES: usize = 16;

/// Upper bound on a calendar HTTP response body (bytes).
const MAX_RESPONSE_BYTES: usize = 10_000;

/// Maximum number of ops we will ever emit (file construction is tiny).
/// Not a limit on the .ots itself — verification of arbitrary files is left
/// to the crate's own recursion limit.

pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

/// Draw exactly `n` random bytes (used for the nonce).
fn random_bytes(n: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = vec![0u8; n];
    getrandom::fill(&mut out).map_err(|e| anyhow::anyhow!("failed to read random bytes: {e}"))?;
    Ok(out)
}

/// Build the nonce + op-chain for a file's raw SHA-256 digest.
///
/// Returns (`msg0`, step tree root). The tree is:
///   Append(nonce) → Sha256 → Fork(pending attestations)
/// where `msg0` = sha256(file) and the final output = sha256(msg0 || nonce).
pub fn build_tree_root(digest0: [u8; 32], nonce: Vec<u8>, attestations: Vec<Step>) -> Step {
    let mut msg1 = digest0.to_vec();
    msg1.extend_from_slice(&nonce);
    let msg2 = sha256_digest(&msg1);

    let fork = Step {
        data: StepData::Fork,
        output: msg2.to_vec(),
        next: attestations,
    };

    let sha256_step = Step {
        data: StepData::Op(Op::Sha256),
        output: msg2.to_vec(),
        next: vec![fork],
    };

    Step {
        data: StepData::Op(Op::Append(nonce)),
        output: msg1,
        next: vec![sha256_step],
    }
}

/// The commitment a file's ops reduce to: `sha256(sha256(file) || nonce)`.
pub fn commitment_from(digest0: [u8; 32], nonce: &[u8]) -> [u8; 32] {
    let mut msg1 = digest0.to_vec();
    msg1.extend_from_slice(nonce);
    sha256_digest(&msg1)
}

/// Submit a commitment to one calendar and deserialize the response.
async fn submit_to_calendar(
    client: &reqwest::Client,
    uri: &str,
    commitment: &[u8; 32],
) -> anyhow::Result<Timestamp> {
    let url = format!("{}/digest", uri.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .header("Accept", "application/vnd.opentimestamps.v1")
        .header("Content-Type", "application/x-opentimestamps-digest")
        .body(commitment.to_vec())
        .send()
        .await
        .with_context(|| format!("POST {url}"))?;

    let status = resp.status();
    if !status.is_success() {
        bail!("calendar {uri} returned status {status}");
    }
    let body = resp.bytes().await?;
    if body.len() > MAX_RESPONSE_BYTES {
        bail!("calendar response too large ({} bytes)", body.len());
    }
    let mut deser = opentimestamps::ser::Deserializer::new(Cursor::new(&body[..]));
    Timestamp::deserialize(&mut deser, commitment.to_vec()).map_err(anyhow::Error::from)
}

/// Stamp an individual file: build the op chain, submit the commitment to
/// every calendar, and merge the responses into a single `.ots` file.
/// Returns the serialized `.ots` bytes.
pub async fn stamp(
    data: &[u8],
    calendars: &[String],
    timeout: std::time::Duration,
) -> anyhow::Result<Vec<u8>> {
    if calendars.is_empty() {
        bail!("no calendars provided");
    }
    let digest0 = sha256_digest(data);
    let nonce = random_bytes(NONCE_BYTES)?;
    let commitment = commitment_from(digest0, &nonce);

    let attestations = submit_to_calendars(&commitment, calendars, timeout).await?;

    let first_step = build_tree_root(digest0, nonce, attestations);
    let timestamp = Timestamp {
        start_digest: digest0.to_vec(),
        first_step,
    };
    let file = DetachedTimestampFile {
        digest_type: DigestType::Sha256,
        timestamp,
    };

    let mut out = Vec::new();
    file.to_writer(&mut out)?;
    Ok(out)
}

/// Submit a commitment to every calendar and collect the resulting
/// attestation steps (fork branches). This is the shared submission helper
/// used by `stamp` (file mode) and by the batch builder (tree root mode).
pub async fn submit_to_calendars(
    commitment: &[u8; 32],
    calendars: &[String],
    timeout: std::time::Duration,
) -> anyhow::Result<Vec<Step>> {
    if calendars.is_empty() {
        bail!("no calendars provided");
    }
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()?;

    let mut tasks = Vec::new();
    for uri in calendars {
        let client = client.clone();
        let uri = uri.clone();
        let commitment = *commitment;
        tasks.push(tokio::spawn(async move {
            submit_to_calendar(&client, &uri, &commitment).await
        }));
    }

    let mut attestations: Vec<Step> = Vec::new();
    let mut last_err: Option<String> = None;
    for task in tasks {
        match task.await.expect("calendar task panicked") {
            Ok(ts) => attestations.push(ts.first_step),
            Err(e) => last_err = Some(e.to_string()),
        }
    }

    if attestations.is_empty() {
        bail!(
            "no calendar server accepted the commitment{}",
            last_err.map(|e| format!(" ({e})")).unwrap_or_default()
        );
    }
    Ok(attestations)
}

/// Result of inspecting an `.ots` file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, Default)]
pub struct OtsStatus {
    /// File digest the file commits to (hex). Equals sha256 of the file —
    /// this is what the official `ots verify` compares.
    pub digest_hex: String,
    /// True/false if checked against data, None if not checked.
    pub digest_matches: Option<bool>,
    /// Pending (calendar) attestations — not yet anchored in Bitcoin.
    pub pending: Vec<String>,
    /// Bitcoin block heights anchoring the digest.
    pub bitcoin_heights: Vec<usize>,
    /// Unknown attestation tags (hex).
    pub unknown: Vec<String>,
}

impl OtsStatus {
    /// True once the file carries at least one Bitcoin attestation.
    pub fn is_confirmed(&self) -> bool {
        !self.bitcoin_heights.is_empty()
    }

    /// True once the file carries a Bitcoin attestation (same completion
    /// semantics as the official client: a Bitcoin attestation is proof).
    /// Stale pending attestations in the file do not block completion.
    pub fn is_complete(&self) -> bool {
        !self.bitcoin_heights.is_empty()
    }
}

/// Inspect an `.ots` file, optionally checking it against `data`.
///
/// `data` is checked by comparing the file digest recorded in the `.ots`
/// header with the SHA-256 of the data (the official verify path).
pub fn inspect(ots: &[u8], data: Option<&[u8]>) -> anyhow::Result<OtsStatus> {
    let file = DetachedTimestampFile::from_reader(Cursor::new(ots))
        .context("failed to parse .ots file")?;

    // Canonical-form check: re-serializing must reproduce the input exactly.
    let mut reser = Vec::new();
    file.to_writer(&mut reser)?;
    if reser != ots {
        bail!("ots file is not in canonical form");
    }

    let mut status = OtsStatus {
        digest_hex: hex::encode(&file.timestamp.start_digest),
        ..Default::default()
    };
    if let Some(data) = data {
        let digest = sha256_digest(data);
        status.digest_matches = Some(file.timestamp.start_digest == digest);
    }
    walk_step(&file.timestamp.first_step, &mut |step| {
        if let StepData::Attestation(attest) = &step.data {
            match attest {
                Attestation::Pending { uri } => status.pending.push(uri.clone()),
                Attestation::Bitcoin { height } => status.bitcoin_heights.push(*height),
                Attestation::Unknown { tag, .. } => {
                    status.unknown.push(hex::encode(tag));
                }
            }
        }
    });
    status.pending.sort();
    status.pending.dedup();
    status.bitcoin_heights.sort_unstable();
    status.bitcoin_heights.dedup();
    status.unknown.sort();
    status.unknown.dedup();
    Ok(status)
}

fn walk_step(step: &Step, f: &mut impl FnMut(&Step)) {
    f(step);
    match &step.data {
        StepData::Fork => {
            for next in &step.next {
                walk_step(next, f);
            }
        }
        StepData::Op(_) => walk_step(&step.next[0], f),
        StepData::Attestation(_) => {}
    }
}

/// Outcome of asking a calendar about a commitment.
enum CalendarLookup {
    /// The calendar returned a timestamp with at least one Bitcoin
    /// attestation anywhere in it.
    Upgraded(Timestamp),
    /// The calendar knows the commitment but it is not anchored yet
    /// (or the calendar returned 404 for it — the normal pending state).
    StillPending,
}

/// Collect every attestation step in a parsed timestamp tree, in tree order.
fn collect_attestations(step: &Step, out: &mut Vec<Step>) {
    match &step.data {
        StepData::Attestation(_) => out.push(step.clone()),
        StepData::Fork => {
            for next in &step.next {
                collect_attestations(next, out);
            }
        }
        StepData::Op(_) => collect_attestations(&step.next[0], out),
    }
}

/// Fetch an upgraded timestamp for `commitment` from a calendar.
async fn fetch_upgraded(
    client: &reqwest::Client,
    uri: &str,
    commitment: &[u8],
) -> anyhow::Result<CalendarLookup> {
    let url = format!(
        "{}/timestamp/{}",
        uri.trim_end_matches('/'),
        hex::encode(commitment)
    );
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.opentimestamps.v1")
        .send()
        .await
        .with_context(|| format!("GET {url}"))?;
    let status = resp.status();
    if status.as_u16() == 404 {
        // A not-found commitment is the normal state while pending: the
        // calendar serves the upgrade only once the commitment is anchored
        // in Bitcoin. Treat it as still-pending, not as an error.
        return Ok(CalendarLookup::StillPending);
    }
    if !status.is_success() {
        bail!("calendar {uri} returned status {status}");
    }
    let body = resp.bytes().await?;
    if body.len() > 100_000 {
        bail!("calendar response too large ({} bytes)", body.len());
    }
    let mut deser = opentimestamps::ser::Deserializer::new(Cursor::new(&body[..]));
    let ts = Timestamp::deserialize(&mut deser, commitment.to_vec())?;
    // Accept only the upgrade if it contains at least one Bitcoin attestation.
    let mut attestations = Vec::new();
    collect_attestations(&ts.first_step, &mut attestations);
    let mut has_bitcoin = false;
    for att in &attestations {
        if let StepData::Attestation(Attestation::Bitcoin { .. }) = &att.data {
            has_bitcoin = true;
            break;
        }
    }
    if has_bitcoin {
        Ok(CalendarLookup::Upgraded(ts))
    } else {
        Ok(CalendarLookup::StillPending)
    }
}

/// Upgrade an `.ots` file against `data`: replace pending attestations with
/// the calendars' latest timestamps. Returns the new bytes and the new status.
/// Never writes anything to disk itself.
pub async fn upgrade(
    data: &[u8],
    ots: &[u8],
    timeout: std::time::Duration,
) -> anyhow::Result<(Vec<u8>, OtsStatus)> {
    let digest = sha256_digest(data);
    let mut file = DetachedTimestampFile::from_reader(Cursor::new(ots))
        .context("failed to parse .ots file")?;
    if file.timestamp.start_digest != digest {
        bail!("ots file commits to a different digest than the data");
    }

    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()?;
    upgrade_step(&mut file.timestamp.first_step, &client).await;

    let mut out = Vec::new();
    file.to_writer(&mut out)?;
    let status = inspect(&out, Some(data))?;
    Ok((out, status))
}

fn upgrade_step<'a>(
    step: &'a mut Step,
    client: &'a reqwest::Client,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        match step.data.clone() {
            StepData::Attestation(Attestation::Pending { uri }) => {
                let commitment = step.output.clone();
                match fetch_upgraded(client, &uri, &commitment).await {
                    Ok(CalendarLookup::Upgraded(new_ts)) => {
                        // Keep every attestation the calendar returns (stale
                        // pending ones too) as the replacement branch.
                        let mut attestations = Vec::new();
                        collect_attestations(&new_ts.first_step, &mut attestations);
                        for att in &mut attestations {
                            att.output = commitment.clone();
                            att.next = vec![];
                        }
                        if attestations.is_empty() {
                            return;
                        }
                        match attestations.len() {
                            1 => *step = attestations.pop().unwrap(),
                            _ => {
                                *step = Step {
                                    data: StepData::Fork,
                                    output: commitment,
                                    next: attestations,
                                }
                            }
                        }
                    }
                    Ok(CalendarLookup::StillPending) => {}
                    Err(e) => {
                        eprintln!("warning: upgrade from {uri} failed: {e}");
                    }
                }
            }
            StepData::Attestation(_) => {}
            StepData::Fork => {
                for next in &mut step.next {
                    upgrade_step(next, client).await;
                }
            }
            StepData::Op(_) => {
                upgrade_step(&mut step.next[0], client).await;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a structurally valid pending `.ots` over `data` (no network),
    /// using the same nonce/op-chain construction as `stamp`.
    pub(crate) fn pending_fixture(data: &[u8]) -> Vec<u8> {
        let digest0 = sha256_digest(data);
        let nonce = random_bytes(NONCE_BYTES).unwrap();
        let commitment = commitment_from(digest0, &nonce);
        let attestation = Step {
            data: StepData::Attestation(Attestation::Pending {
                uri: "http://calendar.invalid".into(),
            }),
            output: commitment.to_vec(),
            next: vec![],
        };
        let first_step = build_tree_root(digest0, nonce, vec![attestation]);
        let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
        let file = DetachedTimestampFile {
            digest_type: DigestType::Sha256,
            timestamp,
        };
        let mut out = Vec::new();
        file.to_writer(&mut out).expect("serialize pending timestamp");
        out
    }

    #[test]
    fn inspect_matches_digest_and_reports_pending() {
        let data = b"hello world";
        let ots = pending_fixture(data);
        let status = inspect(&ots, Some(data)).unwrap();
        assert_eq!(status.digest_matches, Some(true));
        assert_eq!(status.pending, vec!["http://calendar.invalid".to_string()]);
        assert!(!status.is_confirmed());
        assert!(!status.is_complete());
        assert_eq!(status.digest_hex, hex::encode(sha256_digest(data)));
    }

    #[test]
    fn inspect_rejects_digest_mismatch() {
        let data = b"hello world";
        let ots = pending_fixture(b"different");
        let status = inspect(&ots, Some(data)).unwrap();
        assert_eq!(status.digest_matches, Some(false));
    }

    #[test]
    fn inspect_rejects_noncanonical_bytes() {
        let data = b"hello world";
        let mut ots = pending_fixture(data);
        ots.push(0x00);
        assert!(inspect(&ots, Some(data)).is_err());
    }

    #[test]
    fn tree_matches_official_construction() {
        // The root step must be Append(nonce) with output = msg0 || nonce,
        // followed by Sha256 with output = sha256(msg0 || nonce), followed
        // by a fork of attestations.
        let data = b"official construction";
        let digest0 = sha256_digest(data);
        let nonce = vec![0xabu8; NONCE_BYTES];
        let attestation = Step {
            data: StepData::Attestation(Attestation::Pending { uri: "http://a.invalid".into() }),
            output: commitment_from(digest0, &nonce).to_vec(),
            next: vec![],
        };
        let tree = build_tree_root(digest0, nonce.clone(), vec![attestation]);

        match &tree.data {
            StepData::Op(Op::Append(n)) => assert_eq!(n, &nonce),
            other => panic!("expected Append op, got {:?}", other),
        }
        let msg1 = {
            let mut v = digest0.to_vec();
            v.extend_from_slice(&nonce);
            v
        };
        assert_eq!(tree.output, msg1);

        let sha256_step = &tree.next[0];
        assert!(matches!(sha256_step.data, StepData::Op(Op::Sha256)));
        assert_eq!(sha256_step.output, commitment_from(digest0, &nonce).to_vec());

        let fork = &sha256_step.next[0];
        assert!(matches!(fork.data, StepData::Fork));
        assert_eq!(fork.next.len(), 1);
    }

    #[test]
    fn inspect_counts_attestations_across_fork_branches() {
        let data = b"forked";
        let digest0 = sha256_digest(data);
        let nonce = random_bytes(NONCE_BYTES).unwrap();
        let commitment = commitment_from(digest0, &nonce);
        let mk = |uri: &str| Step {
            data: StepData::Attestation(Attestation::Pending { uri: uri.into() }),
            output: commitment.to_vec(),
            next: vec![],
        };
        let first_step = build_tree_root(digest0, nonce, vec![mk("http://a.invalid"), mk("http://b.invalid")]);
        let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
        let file = DetachedTimestampFile {
            digest_type: DigestType::Sha256,
            timestamp,
        };
        let mut out = Vec::new();
        file.to_writer(&mut out).unwrap();

        let status = inspect(&out, Some(data)).unwrap();
        assert_eq!(status.pending, vec!["http://a.invalid".to_string(), "http://b.invalid".to_string()]);
    }

    #[test]
    fn inspect_reports_bitcoin_attestation_in_fork() {
        let data = b"anchored";
        let digest0 = sha256_digest(data);
        let nonce = random_bytes(NONCE_BYTES).unwrap();
        let commitment = commitment_from(digest0, &nonce);
        let attestation = Step {
            data: StepData::Attestation(Attestation::Bitcoin { height: 973018 }),
            output: commitment.to_vec(),
            next: vec![],
        };
        let first_step = build_tree_root(digest0, nonce, vec![attestation]);
        let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
        let file = DetachedTimestampFile {
            digest_type: DigestType::Sha256,
            timestamp,
        };
        let mut out = Vec::new();
        file.to_writer(&mut out).unwrap();

        let status = inspect(&out, Some(data)).unwrap();
        assert_eq!(status.bitcoin_heights, vec![973018]);
        assert!(status.is_complete());
    }
}

/// The directory that owns a data file for .ots placement.
pub fn managed_root_for(data: &Path) -> PathBuf {
    data.parent()
        .map(|p| p.to_path_buf())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Compute the `.ots` path for a data file. With `shadow = Some(name)`, the
/// timestamp is stored in `<managed-root>/<name>/<relative-path>.ots`
/// mirroring the tree; otherwise beside the file as `<file>.ots`.
pub fn ots_path_for(data: &Path, managed_root: &Path, shadow: Option<&str>) -> PathBuf {
    match shadow {
        Some(name) => {
            let rel = data.strip_prefix(managed_root).unwrap_or(data);
            let shadow_rel = managed_root.join(name).join(rel);
            shadow_rel.with_file_name(format!(
                "{}.ots",
                data.file_name().unwrap_or_default().to_string_lossy()
            ))
        }
        None => PathBuf::from(format!("{}.ots", data.display())),
    }
}

/// Default shadow directory name.
pub const SHADOW_DEFAULT: &str = ".ots-shadow";

/// Resolve the shadow directory option into a concrete name, or `None` when
/// the shadow mode is disabled (`no_shadow`).
pub fn resolve_shadow(no_shadow: bool, shadow_dir: &str) -> Option<String> {
    if no_shadow {
        None
    } else {
        Some(shadow_dir.to_string())
    }
}

#[cfg(test)]
mod shadow_helpers_tests {
    use super::*;

    #[test]
    fn beside_file_when_no_shadow() {
        let p = ots_path_for(Path::new("doc/report.pdf"), Path::new("doc"), None);
        assert_eq!(p, PathBuf::from("doc/report.pdf.ots"));
    }

    #[test]
    fn shadow_mirrors_relative_path() {
        let p = ots_path_for(Path::new("doc/sub/report.pdf"), Path::new("doc"), Some(".ots-shadow"));
        assert_eq!(p, PathBuf::from("doc/.ots-shadow/sub/report.pdf.ots"));
    }

    #[test]
    fn managed_root_for_file_in_plain_dir() {
        assert_eq!(managed_root_for(Path::new("report.pdf")), PathBuf::from("."));
        assert_eq!(managed_root_for(Path::new("a/b/report.pdf")), PathBuf::from("a/b"));
    }
}
