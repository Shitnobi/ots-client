//! Dev utility: print a sample status frame (for visual/layout checking).
//!
//!   cargo run --example frame-preview -- [cols] [rows]
use ots_client::daemon::{DaemonMeta, Counts};

fn main() {
    let cols: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(100);
    let rows: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(24);
    ots_client::daemon::frame_preview_printed(cols, rows);
}
