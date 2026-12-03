//! End-to-end tests for the batch subsystem against an in-process mock calendar.

use std::time::Duration;

use ots_client::batch::{self, BatchManifest, BatchManifest as BM};
use ots_client::ots;

mod common;
use common::MockCalendar;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("ots-batch-test-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn make_batch(dir: &std::path::Path, n: usize, cals: &[String]) -> BatchManifest {
    for i in 0..n {
        std::fs::write(dir.join(format!("f{i:02}.txt")), format!("content {i}")).unwrap();
    }
    let paths: Vec<std::path::PathBuf> = (0..n).map(|i| dir.join(format!("f{i:02}.txt"))).collect();
    let manifest = batch::create_batch(dir, Some(".ots-shadow"), &paths, cals, Duration::from_secs(10))
        .await
        .unwrap();
    manifest
}

#[tokio::test]
async fn create_batch_writes_ots_and_manifest() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("create");
    let manifest = make_batch(&dir, 12, &cals).await;

    let ots_path = manifest.batch_ots_path(&dir, Some(".ots-shadow"));
    assert!(ots_path.is_file(), "batch .ots written at {:?}", ots_path);

    let manifest_raw = std::fs::read_to_string(manifest.manifest_path(&dir, Some(".ots-shadow"))).unwrap();
    let manifest_loaded: BM = serde_json::from_str(&manifest_raw).unwrap();
    assert_eq!(manifest_loaded.leaves_hashed, 12);
    assert_eq!(manifest_loaded.leaves_total_files, 12);
    // Root matches recomputation.
    let (root_msg, _levels) = batch::build_tree_root(&manifest_loaded.contents);
    assert_eq!(hex::encode(&root_msg), manifest_loaded.root_hex);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn extract_proof_matches_file_and_verifies() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("extract");

    // Create 17 files — includes duplicate content (file-1 appears as 3 paths)
    std::fs::write(dir.join("f00.txt"), b"same").unwrap();
    std::fs::write(dir.join("f01.txt"), b"unique-01").unwrap();
    std::fs::write(dir.join("f02.txt"), b"unique-02").unwrap();
    std::fs::write(dir.join("dup-a.txt"), b"same").unwrap();
    std::fs::write(dir.join("dup-b.txt"), b"same").unwrap();
    let paths: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    let manifest = batch::create_batch(&dir, Some(".ots-shadow"), &paths, &cals, Duration::from_secs(10))
        .await
        .unwrap();

    // Manifest: 4 unique contents (same, unique-01, unique-02)
    assert_eq!(manifest.leaves_hashed, 3);
    assert_eq!(manifest.leaves_total_files, 5);

    // Extract for one file in the duplicate group.
    let attestations = batch::load_batch_attestations(&dir, Some(".ots-shadow"), &manifest.batch_id_utc).unwrap();
    let file_1_data = std::fs::read(dir.join("f00.txt")).unwrap();
    let proof = batch::extract_proof_bytes(&manifest, &dir.join("f00.txt"), &file_1_data, attestations)
        .expect("proof extracted");

    let status = ots::inspect(&proof, Some(&file_1_data)).unwrap();
    assert_eq!(status.digest_matches, Some(true));
    assert!(status.pending.contains(&mock.base_url));

    // Extraction by a second duplicate — works too.
    let file_dup_data = std::fs::read(dir.join("dup-b.txt")).unwrap();
    let att2 = batch::load_batch_attestations(&dir, Some(".ots-shadow"), &manifest.batch_id_utc).unwrap();
    let proof2 = batch::extract_proof_bytes(&manifest, &dir.join("dup-b.txt"), &file_dup_data, att2)
        .expect("second duplicate proof");
    let status2 = ots::inspect(&proof2, Some(&file_dup_data)).unwrap();
    assert_eq!(status2.digest_matches, Some(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn build_all_proofs_covers_all_paths() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("expand");
    let manifest = make_batch(&dir, 12, &cals).await;

    let (proofs, skipped, batches_checked, batches_errored) =
        batch::build_all_proofs(&dir, Some(".ots-shadow")).unwrap();
    assert_eq!(batches_checked, 1);
    assert_eq!(batches_errored, 0);
    assert_eq!(proofs.len(), 12);
    assert_eq!(skipped.len(), 0);
    let _ = manifest;
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_duration_secs_parses_all_units() {
    assert_eq!(batch::parse_duration_secs("30d").unwrap(), 30 * 86400);
    assert_eq!(batch::parse_duration_secs("24h").unwrap(), 24 * 3600);
    assert_eq!(batch::parse_duration_secs("8w").unwrap(), 8 * 604800);
    assert_eq!(batch::parse_duration_secs("60m").unwrap(), 3600);
    assert!(batch::parse_duration_secs("bogus").is_err());
}

#[test]
fn manifest_id_contains_canonical_timestamp() {
    let raw = r#"{"version":1,"created_at_utc":"2026-11-01T00:00:00Z","batch_id_utc":"2026-11-01T00:00:00Z","root_hex":"abcd","leaves_hashed":1,"leaves_total_files":1,"contents":[]}"#;
    let m: BatchManifest = serde_json::from_str(raw).unwrap();
    assert_eq!(m.batch_id_utc, "2026-11-01T00:00:00Z");
    assert!(batch::batch_is_older_than(&m, 1));
    assert!(!batch::batch_is_older_than(&m, 999_999_999));
}
