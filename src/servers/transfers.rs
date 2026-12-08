//! The transfers in progress, across all servers, for the window to show

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::Protocol;

static ACTIVE: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Entry {
    id: u64,
    protocol: Protocol,
    client: String,
    name: String,
    upload: bool,
    size: Option<u64>,
    done: AtomicU64,
    started: Instant,
}

/// A transfer in progress, as shown
#[derive(Clone, Debug)]
pub struct Transfer {
    pub id: u64,
    pub protocol: Protocol,
    /// Who: an address, or an FTP user
    pub client: String,
    /// What: the path of the file or folder
    pub name: String,
    pub upload: bool,
    /// Bytes expected, when known
    pub size: Option<u64>,
    /// Bytes transferred so far
    pub done: u64,
    pub elapsed: Duration,
}

impl Transfer {
    /// Bytes per second since it started
    pub fn rate(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs > 0.0 { self.done as f64 / secs } else { 0.0 }
    }

    /// How far along, from 0 to 1, when the size is known
    pub fn progress(&self) -> Option<f32> {
        self.size.filter(|s| *s > 0).map(|s| (self.done as f64 / s as f64).min(1.0) as f32)
    }
}

/// Registers a transfer; it lasts until the returned handle is dropped
pub fn begin(protocol: Protocol, client: impl ToString, name: impl ToString, upload: bool, size: Option<u64>) -> TransferHandle {
    let entry = Arc::new(Entry {
        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        protocol,
        client: client.to_string(),
        name: name.to_string(),
        upload,
        size,
        done: AtomicU64::new(0),
        started: Instant::now(),
    });
    if let Ok(mut active) = ACTIVE.lock() {
        active.push(entry.clone());
    }
    TransferHandle(entry)
}

/// A client given by its address
pub fn client_of(ip: IpAddr) -> String {
    ip.to_string()
}

/// The transfers in progress, oldest first
pub fn active() -> Vec<Transfer> {
    let Ok(active) = ACTIVE.lock() else { return vec![] };
    active
        .iter()
        .map(|e| Transfer {
            id: e.id,
            protocol: e.protocol.clone(),
            client: e.client.clone(),
            name: e.name.clone(),
            upload: e.upload,
            size: e.size,
            done: e.done.load(Ordering::Relaxed),
            elapsed: e.started.elapsed(),
        })
        .collect()
}

/// Keeps a transfer listed; records its progress
pub struct TransferHandle(Arc<Entry>);

impl TransferHandle {
    pub fn add(&self, bytes: u64) {
        self.0.done.fetch_add(bytes, Ordering::Relaxed);
    }
}

impl Drop for TransferHandle {
    fn drop(&mut self) {
        if let Ok(mut active) = ACTIVE.lock() {
            active.retain(|e| e.id != self.0.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transfers_are_listed_while_in_progress() {
        let handle = begin(Protocol::Http, "10.0.0.2", "/zImage-test-entry", false, Some(1000));
        handle.add(250);
        let t = active().into_iter().find(|t| t.name == "/zImage-test-entry").expect("listed");
        assert_eq!(t.done, 250);
        assert_eq!(t.progress(), Some(0.25));
        assert_eq!(t.client, "10.0.0.2");

        drop(handle);
        assert!(active().iter().all(|t| t.name != "/zImage-test-entry"), "gone once done");
    }

    #[test]
    fn test_progress_is_unknown_without_a_size() {
        let handle = begin(Protocol::Tftp, "10.0.0.3", "upload-test-entry", true, None);
        handle.add(10);
        let t = active().into_iter().find(|t| t.name == "upload-test-entry").unwrap();
        assert_eq!(t.progress(), None);
        assert!(t.upload);
    }
}
