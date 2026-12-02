//! Shared mock-calendar test helpers.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use opentimestamps::attestation::Attestation;
use opentimestamps::ser::Serializer;
use opentimestamps::timestamp::{Step, StepData, Timestamp};

/// Shared server state: the commitments the mock "knows".
type Known = Arc<Mutex<Vec<Vec<u8>>>>;

pub fn serialize_timestamp(ts: &Timestamp) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut ser = Serializer::new(&mut out);
        ts.serialize(&mut ser).expect("serialize timestamp");
    }
    out
}

pub fn pending_timestamp(commitment: &[u8], uri: &str) -> Timestamp {
    let step = Step {
        data: StepData::Attestation(Attestation::Pending { uri: uri.to_string() }),
        output: commitment.to_vec(),
        next: vec![],
    };
    Timestamp { start_digest: commitment.to_vec(), first_step: step }
}

pub fn bitcoin_timestamp(commitment: &[u8], height: usize) -> Timestamp {
    let step = Step {
        data: StepData::Attestation(Attestation::Bitcoin { height }),
        output: commitment.to_vec(),
        next: vec![],
    };
    Timestamp { start_digest: commitment.to_vec(), first_step: step }
}

pub struct MockCalendar {
    pub base_url: String,
    #[allow(dead_code)]
    pub known: Known,
}

impl MockCalendar {
    pub fn start() -> MockCalendar {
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

pub fn handle_conn(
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

pub fn respond(stream: &mut std::net::TcpStream, status: u16, body: &[u8]) -> std::io::Result<()> {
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

pub fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

