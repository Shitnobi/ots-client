//! ots-client — a small OpenTimestamps client.
//!
//! * [`ots`] — core protocol: stamp, inspect, upgrade.
//! * [`watch`] — the daemon loop that keeps completing pending timestamps.

pub mod ots;
pub mod watch;
