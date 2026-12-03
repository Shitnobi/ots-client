//! End-to-end tests for the monitor subcommand against an in-process mock
//! calendar: new-file detection, unchanged-file pass-through, content
//! change triggering re-stamp (with the old .ots retained), deletion.

use std::time::Duration;

use ots_client::monitor::{self, MonitorState};
use ots_client::ots;

mod common;
use common::MockCalendar;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ots-monitor-e2e-{}-{}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn ots_path_for(dir: &std::path::Path, rel: &str) -> std::path::PathBuf {
    dir.join(format!("{}.ots", rel))
}

#[tokio::test]
async fn new_file_in_empty_dir_is_stamped() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("new-file");
    let data = b"new content";
    std::fs::write(dir.join("note.txt"), data).unwrap();

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].state, "stamped");

    // A valid .ots was written for the CURRENT content.
    let ots_bytes = std::fs::read(ots_path_for(&dir, "note.txt")).unwrap();
    let status = ots::inspect(&ots_bytes, Some(data)).unwrap();
    assert_eq!(status.digest_matches, Some(true));

    // No leftover backup — nothing old existed to retain.
    assert!(std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .all(|e| !e.file_name().to_string_lossy().contains(".bak.")));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unchanged_file_passes_through_without_restamping() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("unchanged");
    let data = b"stable content";
    std::fs::write(dir.join("stable.txt"), data).unwrap();

    // First pass: stamps.
    let mut state = MonitorState::with_version();
    let o1 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o1[0].state, "stamped");
    monitor::save_state(&dir, None, &state).unwrap();

    // Simulate a restart: reload state from disk.
    let mut state = monitor::load_state(&dir, None).unwrap();
    let o2 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o2[0].state, "unchanged");

    // The mock was hit exactly once (one submission).
    assert_eq!(mock.known.lock().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn changed_file_is_restamped_and_old_ots_retained() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("changed");
    let data_v1 = b"version 1";
    std::fs::write(dir.join("doc.txt"), data_v1).unwrap();

    let mut state = MonitorState::with_version();
    let o1 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o1[0].state, "stamped");
    monitor::save_state(&dir, None, &state).unwrap();

    // Let the mtime change, then overwrite with new content.
    tokio::time::sleep(Duration::from_millis(5)).await;
    let data_v2 = b"version 2 changed";
    std::fs::write(dir.join("doc.txt"), data_v2).unwrap();

    let mut state = monitor::load_state(&dir, None).unwrap();
    let o2 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o2.len(), 1);
    assert_eq!(o2[0].state, "re-stamped");

    // The old .ots must have been retained as a backup.
    let bak = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().contains(".ots.bak."))
        .expect("expected an .ots.bak.* backup file");
    let bak_name = bak.file_name().to_string_lossy().to_string();
    assert!(bak_name.starts_with("doc.txt.ots.bak."));

    // The new .ots matches the new content.
    let status = ots::inspect(
        &std::fs::read(ots_path_for(&dir, "doc.txt")).unwrap(),
        Some(data_v2),
    )
    .unwrap();
    assert_eq!(status.digest_matches, Some(true));

    // State recorded the NEW content hash.
    assert_eq!(state.files["doc.txt"].sha256, hex::encode(ots::sha256_digest(data_v2)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deleted_file_is_dropped_from_state() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("deleted");
    std::fs::write(dir.join("gone.txt"), b"doomed").unwrap();

    let mut state = MonitorState::with_version();
    let o1 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o1[0].state, "stamped");
    monitor::save_state(&dir, None, &state).unwrap();
    assert!(state.files.contains_key("gone.txt"));

    std::fs::remove_file(dir.join("gone.txt")).unwrap();
    // The .ots remains — nothing is deleted silently.
    let mut state = monitor::load_state(&dir, None).unwrap();
    let o2 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(o2.len(), 1);
    assert_eq!(o2[0].state, "removed");
    assert!(!state.files.contains_key("gone.txt"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn new_file_with_already_valid_ots_is_verified_not_restamped() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("new-valid");
    let data = b"pre-timestamped";
    std::fs::write(dir.join("ready.txt"), data).unwrap();

    // Create a valid .ots directly (through the stamp path).
    let ots_bytes = ots::stamp(data, &cals, Duration::from_secs(10)).await.unwrap();
    std::fs::write(ots_path_for(&dir, "ready.txt"), &ots_bytes).unwrap();

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].state, "verified");

    // The file still carries the ORIGINAL timestamp (not re-created).
    assert_eq!(std::fs::read(ots_path_for(&dir, "ready.txt")).unwrap(), ots_bytes);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn corrupt_ots_is_replaced_and_retained() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("corrupt");
    let data = b"corrupt-victim";
    std::fs::write(dir.join("victim.txt"), data).unwrap();
    // A garbage .ots with the right name.
    let garbage = b"not a timestamp at all";
    std::fs::write(ots_path_for(&dir, "victim.txt"), garbage).unwrap();

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(outcomes[0].state, "stamped");

    // Old garbage retained as backup.
    let bak = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().contains(".ots.bak."))
        .expect("expected a backup");
    assert_eq!(std::fs::read(bak.path()).unwrap(), garbage);

    // New .ots valid.
    let status = ots::inspect(
        &std::fs::read(ots_path_for(&dir, "victim.txt")).unwrap(),
        Some(data),
    )
    .unwrap();
    assert_eq!(status.digest_matches, Some(true));
    let _ = std::fs::remove_dir_all(&dir);
}

// ── Shadow directory mode ───────────────────────────────────────────────

#[tokio::test]
async fn shadow_mode_new_file_is_stamped_into_shadow_dir() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("shadow-new");
    let data = b"shadowed content";
    std::fs::write(dir.join("note.txt"), data).unwrap();

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), Some(".ots-shadow"), None, None)
        .await
        .unwrap();
    assert_eq!(outcomes[0].state, "stamped");

    // .ots must live in the shadow dir, NOT beside the file.
    assert!(!dir.join("note.txt.ots").exists(), ".ots must not live beside the file");
    let ots_path = dir.join(".ots-shadow").join("note.txt.ots");
    assert!(ots_path.is_file(), ".ots must live in the shadow dir");

    let status = ots::inspect(&std::fs::read(&ots_path).unwrap(), Some(data)).unwrap();
    assert_eq!(status.digest_matches, Some(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shadow_mode_change_restamps_with_backup_in_shadow_dir() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("shadow-change");
    let v1 = b"v1";
    std::fs::write(dir.join("doc.txt"), v1).unwrap();

    let mut state = MonitorState::with_version();
    let o1 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), Some(".ots-shadow"), None, None)
        .await
        .unwrap();
    assert_eq!(o1[0].state, "stamped");
    monitor::save_state(&dir, Some(".ots-shadow"), &state).unwrap();

    let v2 = b"v2 shadow changed";
    tokio::time::sleep(Duration::from_millis(5)).await;
    std::fs::write(dir.join("doc.txt"), v2).unwrap();

    let mut state = monitor::load_state(&dir, Some(".ots-shadow")).unwrap();
    let o2 = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), Some(".ots-shadow"), None, None)
        .await
        .unwrap();
    assert_eq!(o2[0].state, "re-stamped");

    // Old .ots must be retained inside the shadow dir as a backup.
    let bak = std::fs::read_dir(dir.join(".ots-shadow"))
        .unwrap()
        .filter_map(|e| e.ok())
        .find(|e| e.file_name().to_string_lossy().contains(".ots.bak."))
        .expect("expected an .ots.bak.* backup inside the shadow dir");
    assert!(bak.file_name().to_string_lossy().starts_with("doc.txt.ots.bak."));

    // No .ots beside the file.
    assert!(!dir.join("doc.txt.ots").exists());
    let v2_status = ots::inspect(
        &std::fs::read(dir.join(".ots-shadow").join("doc.txt.ots")).unwrap(),
        Some(v2),
    )
    .unwrap();
    assert_eq!(v2_status.digest_matches, Some(true));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shadow_mode_state_lives_inside_shadow_dir() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("shadow-state");
    std::fs::write(dir.join("a.txt"), b"x").unwrap();

    let mut state = MonitorState::with_version();
    let _ = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), Some(".ots-shadow"), None, None)
        .await
        .unwrap();
    monitor::save_state(&dir, Some(".ots-shadow"), &state).unwrap();

    // State file must be inside the shadow dir, not beside the data.
    assert!(dir.join(".ots-shadow").join(".ots-monitor-state.json").is_file());
    assert!(!dir.join(".ots-monitor-state.json").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn shadow_mode_nested_files_mirror_paths() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("shadow-nested");
    let nested = dir.join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("deep.txt"), b"nested").unwrap();

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), Some(".ots-shadow"), None, None)
        .await
        .unwrap();
    assert_eq!(outcomes[0].state, "stamped");

    let ots = dir.join(".ots-shadow").join("a").join("b").join("deep.txt.ots");
    assert!(ots.is_file(), "expected nested shadow path: {:?}", ots);
    assert!(!nested.join("deep.txt.ots").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

// ── Parallel batch stamping (functional coverage of Phase 4) ─────────────

#[tokio::test]
async fn many_files_stamped_in_parallel_pass_through_all() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let dir = temp_dir("parallel-stamp");
    let names: Vec<String> = (0..20).map(|i| format!("f{i:02}.txt")).collect();
    for (i, name) in names.iter().enumerate() {
        std::fs::write(dir.join(name), format!("content {i}")).unwrap();
    }

    let mut state = MonitorState::with_version();
    let outcomes = monitor::run_pass(&dir, &mut state, &cals, Duration::from_secs(10), None, None, None)
        .await
        .unwrap();
    assert_eq!(outcomes.len(), 20);
    for (i, name) in names.iter().enumerate() {
        let outcome = outcomes.iter().find(|o| o.file == *name).expect("outcome per file");
        assert_eq!(outcome.state, "stamped", "file {name}: {:?}", outcome.detail);
        let ots_bytes = std::fs::read(ots_path_for(&dir, name)).unwrap();
        let status = ots::inspect(&ots_bytes, Some(format!("content {i}").as_bytes())).unwrap();
        assert_eq!(status.digest_matches, Some(true));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
