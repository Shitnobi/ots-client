//! ots-client — a small OpenTimestamps client.
//!
//! * [`ots`] — core protocol: stamp, inspect, upgrade.
//! * [`watch`] — the daemon loop that keeps completing pending timestamps.
//! * [`monitor`] — scan a directory for file changes and re-stamp/verify them.

pub mod monitor;
pub mod ots;
pub mod watch;
