//! Live, per-protocol server state and transfer statistics.
//!
//! Every server reports its lifecycle (starting, running, failed, stopped)
//! and its traffic here. The GUI reads it to draw status and counters, and the
//! headless mode reads it to implement `--timeout`, `--max-transfers` and the
//! summary printed on exit.

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use super::server::{Protocol, PROTOCOL_LIST};

/// Lifecycle state of a server
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerState {
    Stopped,
    Starting,
    Running,
    Failed,
}

impl ServerState {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => ServerState::Starting,
            2 => ServerState::Running,
            3 => ServerState::Failed,
            _ => ServerState::Stopped,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            ServerState::Stopped => 0,
            ServerState::Starting => 1,
            ServerState::Running => 2,
            ServerState::Failed => 3,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ServerState::Stopped => "Stopped",
            ServerState::Starting => "Starting",
            ServerState::Running => "Running",
            ServerState::Failed => "Failed",
        }
    }
}

/// Counters and state for one protocol
pub struct ServerStats {
    state: AtomicU8,
    error: Mutex<Option<String>>,
    started_at: Mutex<Option<Instant>>,
    /// Requests received (HTTP requests, TFTP read requests, FTP downloads, DHCP packets)
    requests: AtomicU64,
    /// Files fully transferred to clients
    transfers: AtomicU64,
    /// Payload bytes sent to clients
    bytes_sent: AtomicU64,
    /// Payload bytes received from clients (FTP uploads)
    bytes_received: AtomicU64,
}

/// A point-in-time copy of [`ServerStats`]
#[derive(Debug, Clone, Default)]
pub struct StatsSnapshot {
    pub requests: u64,
    pub transfers: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
}

impl StatsSnapshot {
    pub fn add(&mut self, other: &StatsSnapshot) {
        self.requests += other.requests;
        self.transfers += other.transfers;
        self.bytes_sent += other.bytes_sent;
        self.bytes_received += other.bytes_received;
    }
}

impl ServerStats {
    const fn new() -> Self {
        ServerStats {
            state: AtomicU8::new(0),
            error: Mutex::new(None),
            started_at: Mutex::new(None),
            requests: AtomicU64::new(0),
            transfers: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
        }
    }

    pub fn state(&self) -> ServerState {
        ServerState::from_u8(self.state.load(Ordering::Relaxed))
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|e| e.clone())
    }

    /// How long the server has been running, if it is running
    pub fn uptime(&self) -> Option<std::time::Duration> {
        if self.state() != ServerState::Running {
            return None;
        }
        self.started_at.lock().ok().and_then(|t| t.map(|t| t.elapsed()))
    }

    pub fn mark_starting(&self) {
        if let Ok(mut e) = self.error.lock() {
            *e = None;
        }
        self.state.store(ServerState::Starting.as_u8(), Ordering::Relaxed);
    }

    pub fn mark_running(&self) {
        if let Ok(mut t) = self.started_at.lock() {
            *t = Some(Instant::now());
        }
        self.state.store(ServerState::Running.as_u8(), Ordering::Relaxed);
    }

    pub fn mark_failed(&self, err: impl Into<String>) {
        if let Ok(mut e) = self.error.lock() {
            *e = Some(err.into());
        }
        self.state.store(ServerState::Failed.as_u8(), Ordering::Relaxed);
    }

    /// Marks the server as stopped, unless it failed: the failure (and its
    /// message) is kept so the user can still see why it is not running.
    pub fn mark_stopped(&self) {
        if self.state() != ServerState::Failed {
            self.state.store(ServerState::Stopped.as_u8(), Ordering::Relaxed);
        }
    }

    pub fn add_request(&self) {
        self.requests.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_transfer(&self) {
        self.transfers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_bytes_sent(&self, n: u64) {
        self.bytes_sent.fetch_add(n, Ordering::Relaxed);
    }

    pub fn add_bytes_received(&self, n: u64) {
        self.bytes_received.fetch_add(n, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            requests: self.requests.load(Ordering::Relaxed),
            transfers: self.transfers.load(Ordering::Relaxed),
            bytes_sent: self.bytes_sent.load(Ordering::Relaxed),
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
        }
    }

    pub fn reset_counters(&self) {
        self.requests.store(0, Ordering::Relaxed);
        self.transfers.store(0, Ordering::Relaxed);
        self.bytes_sent.store(0, Ordering::Relaxed);
        self.bytes_received.store(0, Ordering::Relaxed);
    }
}

static STATS: [ServerStats; 5] = [
    ServerStats::new(),
    ServerStats::new(),
    ServerStats::new(),
    ServerStats::new(),
    ServerStats::new(),
];

/// Returns the statistics of a protocol
pub fn stats(protocol: &Protocol) -> &'static ServerStats {
    &STATS[protocol.index()]
}

/// Sum of the counters of all protocols
pub fn totals() -> StatsSnapshot {
    let mut total = StatsSnapshot::default();
    for p in PROTOCOL_LIST {
        total.add(&stats(p).snapshot());
    }
    total
}

/// Formats a byte count for humans, e.g. `1.5 MiB`
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", n)
    } else {
        format!("{:.1} {}", v, UNITS[unit])
    }
}

/// Formats a duration as `1h02m03s`, `2m03s` or `3s`
pub fn human_duration(d: std::time::Duration) -> String {
    let s = d.as_secs();
    let (h, m, s) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{}h{:02}m{:02}s", h, m, s)
    } else if m > 0 {
        format!("{}m{:02}s", m, s)
    } else {
        format!("{}s", s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_human_bytes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536 * 1024), "1.5 MiB");
    }

    #[test]
    fn test_human_duration() {
        use std::time::Duration;
        assert_eq!(human_duration(Duration::from_secs(3)), "3s");
        assert_eq!(human_duration(Duration::from_secs(123)), "2m03s");
        assert_eq!(human_duration(Duration::from_secs(3723)), "1h02m03s");
    }

    #[test]
    fn test_state_transitions() {
        let s = ServerStats::new();
        assert_eq!(s.state(), ServerState::Stopped);
        s.mark_starting();
        assert_eq!(s.state(), ServerState::Starting);
        s.mark_running();
        assert_eq!(s.state(), ServerState::Running);
        assert!(s.uptime().is_some());
        s.mark_stopped();
        assert_eq!(s.state(), ServerState::Stopped);
    }

    #[test]
    fn test_failure_survives_stop() {
        let s = ServerStats::new();
        s.mark_starting();
        s.mark_failed("Address in use");
        s.mark_stopped();
        assert_eq!(s.state(), ServerState::Failed);
        assert_eq!(s.error().as_deref(), Some("Address in use"));
        // A new start clears the error
        s.mark_starting();
        assert_eq!(s.error(), None);
    }

    #[test]
    fn test_counters() {
        let s = ServerStats::new();
        s.add_request();
        s.add_transfer();
        s.add_bytes_sent(10);
        s.add_bytes_received(5);
        let snap = s.snapshot();
        assert_eq!((snap.requests, snap.transfers, snap.bytes_sent, snap.bytes_received), (1, 1, 10, 5));
        s.reset_counters();
        assert_eq!(s.snapshot().requests, 0);
    }
}
