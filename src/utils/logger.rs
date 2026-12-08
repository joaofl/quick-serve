use log::{Level, LevelFilter, Log, Metadata, Record};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::servers::Protocol;

/// Maximum number of log entries kept in memory for the UI
const MAX_LOGS: usize = 10_000;

/// A log line, as shown in the UI
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Local time, `HH:MM:SS`
    pub time: String,
    pub level: Level,
    /// The protocol the line is about, if any
    pub protocol: Option<Protocol>,
    pub message: String,
}

pub type LogBuffer = Arc<Mutex<VecDeque<LogEntry>>>;

pub struct MyLogger {
    /// Level of quick-serve's own messages
    pub log_level: LevelFilter,
    /// Level of the messages of other crates (libraries are chatty)
    pub external_level: LevelFilter,
    /// Entries kept for the UI; `None` when running headless
    pub logs: Option<LogBuffer>,
}

impl MyLogger {
    /// Creates a logger printing to stdout. With `keep_for_ui`, the entries
    /// from quick-serve itself are also kept in memory for the UI.
    ///
    /// Other crates only log warnings and errors, unless `log_level` is
    /// `Trace`, which shows everything.
    pub fn new(log_level: LevelFilter, keep_for_ui: bool) -> Self {
        MyLogger {
            logs: keep_for_ui.then(|| Arc::new(Mutex::new(VecDeque::new()))),
            log_level,
            external_level: if log_level == LevelFilter::Trace { LevelFilter::Trace } else { LevelFilter::Warn },
        }
    }

    /// The most verbose level shown: from the `-v` count
    pub fn level_for_verbosity(verbose: u8) -> LevelFilter {
        match verbose {
            0 => LevelFilter::Info,
            1 => LevelFilter::Debug,
            _ => LevelFilter::Trace,
        }
    }
}

/// Tells which protocol a log target (module path) belongs to
pub fn protocol_of_target(target: &str) -> Option<Protocol> {
    // Order matters: "tftp" contains "ftp"
    if target.contains("tftp") {
        Some(Protocol::Tftp)
    } else if target.contains("ftp") {
        Some(Protocol::Ftp)
    } else if target.contains("http") {
        Some(Protocol::Http)
    } else if target.contains("dhcp") {
        Some(Protocol::Dhcp)
    } else if target.contains("nfs") {
        Some(Protocol::Nfs)
    } else {
        None
    }
}

impl Log for MyLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        if metadata.target().starts_with("quick_serve") {
            metadata.level() <= self.log_level
        } else {
            metadata.level() <= self.external_level
        }
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }

        let now = chrono::Local::now();
        println!("{} [{}] {}: {}", now.format("%H:%M:%S"), record.level(), record.target(), record.args());

        // Only push logs from internal components to the UI
        let Some(logs) = &self.logs else { return };
        if !record.target().starts_with("quick_serve") {
            return;
        }

        let entry = LogEntry {
            time: now.format("%H:%M:%S").to_string(),
            level: record.level(),
            protocol: protocol_of_target(record.target()),
            message: record.args().to_string(),
        };

        if let Ok(mut logs) = logs.lock() {
            if logs.len() >= MAX_LOGS {
                logs.pop_front();
            }
            logs.push_back(entry);
        }
    }

    fn flush(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_of_target() {
        assert_eq!(protocol_of_target("quick_serve::servers::tftp"), Some(Protocol::Tftp));
        assert_eq!(protocol_of_target("quick_serve::servers::nfs"), Some(Protocol::Nfs));
        assert_eq!(protocol_of_target("nfs3_server::tcp"), Some(Protocol::Nfs));
        assert_eq!(protocol_of_target("quick_serve::servers::ftp"), Some(Protocol::Ftp));
        assert_eq!(protocol_of_target("quick_serve::servers::http"), Some(Protocol::Http));
        assert_eq!(protocol_of_target("quick_serve::servers::dhcp_server::dhcp_server"), Some(Protocol::Dhcp));
        assert_eq!(protocol_of_target("quick_serve::servers::server"), None);
    }

    #[test]
    fn test_ui_buffer_only_keeps_own_logs_and_is_bounded() {
        let logger = MyLogger::new(LevelFilter::Info, true);
        let record = |target: &'static str| {
            logger.log(&Record::builder().args(format_args!("hello")).level(Level::Info).target(target).build());
        };
        record("quick_serve::servers::http");
        record("hyper::proto");
        let logs = logger.logs.as_ref().unwrap();
        assert_eq!(logs.lock().unwrap().len(), 1);
        assert_eq!(logs.lock().unwrap()[0].protocol, Some(Protocol::Http));

        for _ in 0..MAX_LOGS + 5 {
            record("quick_serve::servers::ftp");
        }
        assert_eq!(logs.lock().unwrap().len(), MAX_LOGS);
    }

    #[test]
    fn test_other_crates_only_log_warnings() {
        let logger = MyLogger::new(LevelFilter::Debug, false);
        let meta = |target, level| Metadata::builder().target(target).level(level).build();
        assert!(logger.enabled(&meta("quick_serve::servers::http", Level::Debug)));
        assert!(!logger.enabled(&meta("zbus::connection", Level::Info)));
        assert!(logger.enabled(&meta("zbus::connection", Level::Warn)));

        let trace = MyLogger::new(LevelFilter::Trace, false);
        assert!(trace.enabled(&meta("zbus::connection", Level::Trace)));
    }

    #[test]
    fn test_headless_logger_keeps_nothing() {
        let logger = MyLogger::new(LevelFilter::Info, false);
        assert!(logger.logs.is_none());
    }
}
