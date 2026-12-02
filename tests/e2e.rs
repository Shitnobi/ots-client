//! End-to-end tests against an in-process mock calendar.
//!
//! The mock speaks just enough HTTP/1.1 to serve:
//!   POST /digest      — returns a Pending attestation over the submitted commitment
//!   GET  /timestamp/<hex> — returns a Bitcoin attestation once the calendar
//!                          "knows" the commitment (i.e. it was POSTed)
//!
//! This exercises the real client code path (stamp → inspect → upgrade)
//! without touching the network. The mock is a single, hermetic server.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ots_client::ots;

use opentimestamps::attestation::Attestation;
use opentimestamps::ser::Serializer;
use opentimestamps::timestamp::{Step, StepData, Timestamp};

/// Shared server state: the commitments (hex) the mock "knows".
type Known = Arc<Mutex<Vec<Vec<u8>>>>;

fn serialize_timestamp(ts: &Timestamp) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut ser = Serializer::new(&mut out);
        ts.serialize(&mut ser).expect("serialize timestamp");
    }
    out
}

fn pending_timestamp(commitment: &[u8], uri: &str) -> Timestamp {
    let step = Step {
        data: StepData::Attestation(Attestation::Pending { uri: uri.to_string() }),
        output: commitment.to_vec(),
        next: vec![],
    };
    Timestamp { start_digest: commitment.to_vec(), first_step: step }
}

fn bitcoin_timestamp(commitment: &[u8], height: usize) -> Timestamp {
    let step = Step {
        data: StepData::Attestation(Attestation::Bitcoin { height }),
        output: commitment.to_vec(),
        next: vec![],
    };
    Timestamp { start_digest: commitment.to_vec(), first_step: step }
}

struct MockCalendar {
    base_url: String,
    known: Known,
}

impl MockCalendar {
    fn start() -> MockCalendar {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock calendar");
        let port = listener.local_addr().unwrap().port();
        let known: Known = Arc::new(Mutex::new(Vec::new()));
        let known_thread = known.clone();
        let base_url = format!("http://127.0.0.1:{port}");
        let base_url_thread = base_url.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let base_url = base_url_thread.clone();
                let known = known_thread.clone();
                std::thread::spawn(move || {
                    let _ = handle_conn(&mut stream, &base_url, &known);
                });
            }
        });

        MockCalendar { base_url, known }
    }
}

fn handle_conn(
    stream: &mut std::net::TcpStream,
    base_url: &str,
    known: &Known,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            header_end = Some(pos + 4);
            break;
        }
    }
    let header_end = match header_end {
        Some(p) => p,
        None => return Ok(()),
    };
    let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_text.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let (status, response_body) = match (method, path) {
        ("POST", "/digest") => {
            let commitment: Vec<u8> = body.into_iter().collect();
            if commitment.len() != 32 {
                return respond(stream, 400, b"bad commitment");
            }
            known.lock().unwrap().push(commitment.clone());
            let ts = pending_timestamp(&commitment, base_url);
            let body = serialize_timestamp(&ts);
            (200, body)
        }
        ("GET", p) if p.starts_with("/timestamp/") => {
            let hex_commitment = &p["/timestamp/".len()..];
            let commitment = match hex::decode(hex_commitment) {
                Ok(c) => c,
                Err(_) => return respond(stream, 400, b"bad hex"),
            };
            let known_inner = known.lock().unwrap();
            if !known_inner.iter().any(|c| c == &commitment) {
                return respond(stream, 404, b"unknown commitment");
            }
            let ts = bitcoin_timestamp(&commitment, 900_123);
            let body = serialize_timestamp(&ts);
            (200, body)
        }
        _ => (404, b"not found".to_vec()),
    };

    respond(stream, status, &response_body)
}

fn respond(stream: &mut std::net::TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    let status_text = match status {
        200 => "200 OK",
        400 => "400 Bad Request",
        404 => "404 Not Found",
        _ => "500 Internal Server Error",
    };
    let header = format!(
        "HTTP/1.1 {status_text}\r\nContent-Type: application/vnd.opentimestamps.v1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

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
