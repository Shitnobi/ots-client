//! ots-client — a small OpenTimestamps client.
//!
//! * [`ots`] — core protocol: stamp, inspect, upgrade.
//! * [`watch`] — the daemon loop that keeps completing pending timestamps.
//! * [`monitor`] — scan a directory for file changes and re-stamp/verify them.
//! * [`daemon`] — run the monitor as a background process with a live status board.

pub mod batch;
pub mod daemon;
pub mod monitor;
pub mod ots;
pub mod version;
pub mod watch;
