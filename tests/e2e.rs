//! End-to-end tests against an in-process mock calendar.
//!
//! Uses the real client code path (stamp → inspect → upgrade) without
//! touching the network.

use std::time::Duration;

use ots_client::ots;

mod common;

use opentimestamps::attestation::Attestation;
use opentimestamps::timestamp::{Step, StepData, Timestamp};

use common::MockCalendar;

#[tokio::test]
async fn stamp_then_upgrade_end_to_end() {
    let mock = MockCalendar::start();
    let cals = vec![mock.base_url.clone()];
    let data = b"the quick brown fox";

    // Stamp via the real client code.
    let ots_bytes = ots::stamp(data, &cals, Duration::from_secs(10)).await.expect("stamp");

    let status = ots::inspect(&ots_bytes, Some(data)).expect("inspect");
    assert_eq!(status.digest_matches, Some(true));
    assert!(status.pending.contains(&mock.base_url));
    assert!(!status.is_complete());

    // Panicked-free check of the header: the .ots must record the file's
    // SHA-256 digest (the official verify path compares exactly this).
    assert_eq!(
        ots::inspect(&ots_bytes, Some(data)).unwrap().digest_hex,
        hex::encode(ots::sha256_digest(data))
    );

    // Upgrade against the same mock.
    let (new_bytes, new_status) = ots::upgrade(data, &ots_bytes, Duration::from_secs(10))
        .await
        .expect("upgrade");
    assert!(new_bytes != ots_bytes, "upgrade should change the .ots");
    assert!(new_status.is_complete(), "expected a bitcoin attestation, got {:?}", new_status);
    assert_eq!(new_status.digest_matches, Some(true));
    assert_eq!(new_status.bitcoin_heights, vec![900_123]);

    // The upgraded bytes must be canonical and still match the data.
    let re_status = ots::inspect(&new_bytes, Some(data)).expect("re-inspect upgraded");
    assert_eq!(re_status, new_status);
}

#[tokio::test]
async fn stamp_with_unreachable_calendar_fails_cleanly() {
    // Port 1 on 127.0.0.1 is not listening.
    let cals = vec!["http://127.0.0.1:1".to_string()];
    let data = b"data";
    let result = ots::stamp(data, &cals, Duration::from_secs(3)).await;
    assert!(result.is_err(), "expected no calendar to accept the commitment");
}

#[tokio::test]
async fn upgrade_of_bitcoin_anchored_file_is_a_noop() {
    let data = b"already anchored";
    let digest0 = ots::sha256_digest(data);
    let nonce = vec![0u8; ots::NONCE_BYTES];
    let commitment = ots::commitment_from(digest0, &nonce);
    let step = Step {
        data: StepData::Attestation(Attestation::Bitcoin { height: 888_888 }),
        output: commitment.to_vec(),
        next: vec![],
    };
    let first_step = ots::build_tree_root(digest0, nonce, vec![step]);
    let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
    let file = opentimestamps::ser::DetachedTimestampFile {
        digest_type: opentimestamps::ser::DigestType::Sha256,
        timestamp,
    };
    let mut ots_bytes = Vec::new();
    file.to_writer(&mut ots_bytes).expect("serialize");

    let (_new_bytes, new_status) = ots::upgrade(data, &ots_bytes, Duration::from_secs(5))
        .await
        .expect("upgrade");
    assert!(new_status.is_complete());
    assert_eq!(new_status.bitcoin_heights, vec![888_888]);
    assert!(new_status.pending.is_empty());
}

#[test]
fn inspect_rejects_bitcoin_attestation_over_wrong_digest() {
    let data = b"data";
    let digest0 = ots::sha256_digest(b"other");
    let nonce = vec![0u8; ots::NONCE_BYTES];
    let commitment = ots::commitment_from(digest0, &nonce);
    let step = Step {
        data: StepData::Attestation(Attestation::Bitcoin { height: 1 }),
        output: commitment.to_vec(),
        next: vec![],
    };
    let first_step = ots::build_tree_root(digest0, nonce, vec![step]);
    let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
    let file = opentimestamps::ser::DetachedTimestampFile {
        digest_type: opentimestamps::ser::DigestType::Sha256,
        timestamp,
    };
    let mut ots_bytes = Vec::new();
    file.to_writer(&mut ots_bytes).expect("serialize");

    let status = ots::inspect(&ots_bytes, Some(data)).expect("inspect");
    assert_eq!(status.digest_matches, Some(false));
}
