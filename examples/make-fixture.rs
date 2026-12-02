//! Dev utility: build a pending (unanchored) .ots for a file.
//!
//! Usage:
//!   cargo run --example make-fixture -- <data-file> [<ots-out>]
//!
//! Defaults to writing the .ots into the shadow directory next to the file.
//! Pass an explicit <ots-out> to override (e.g. beside the file or another
//! directory).
//!
//! The .ots is structurally valid but carries no Bitcoin attestation. It is
//! useful for testing the CLI offline (status/verify).

use ots_client::ots;

use opentimestamps::attestation::Attestation;
use opentimestamps::ser::{DetachedTimestampFile, DigestType};
use opentimestamps::timestamp::{Step, StepData, Timestamp};

fn main() -> anyhow::Result<()> {
    let data_path = std::env::args().nth(1).expect("usage: make-fixture <data-file> [<ots-out>]");
    let ots_out = std::env::args().nth(2).unwrap_or_else(|| {
        let managed = ots::managed_root_for(std::path::Path::new(&data_path));
        ots::ots_path_for(std::path::Path::new(&data_path), &managed, Some(ots::SHADOW_DEFAULT))
            .to_string_lossy().into_owned()
    });
    let data = std::fs::read(&data_path)?;

    let digest0 = ots::sha256_digest(&data);
    let nonce = {
        let mut n = vec![0u8; ots::NONCE_BYTES];
        getrandom::fill(&mut n).map_err(|e| anyhow::anyhow!("failed to read random bytes: {e}"))?;
        n
    };
    let commitment = ots::commitment_from(digest0, &nonce);
    let attestation = Step {
        data: StepData::Attestation(Attestation::Pending {
            uri: "https://a.pool.opentimestamps.org".into(),
        }),
        output: commitment.to_vec(),
        next: vec![],
    };
    let first_step = ots::build_tree_root(digest0, nonce, vec![attestation]);
    let timestamp = Timestamp { start_digest: digest0.to_vec(), first_step };
    let file = DetachedTimestampFile {
        digest_type: DigestType::Sha256,
        timestamp,
    };
    let mut bytes = Vec::new();
    file.to_writer(&mut bytes)?;
    if let Some(parent) = std::path::Path::new(&ots_out).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&ots_out, &bytes)?;
    println!("wrote {ots_out} (pending, no Bitcoin attestation)");
    Ok(())
}
