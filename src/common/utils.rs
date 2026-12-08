use std::process::exit;

use log::warn;
use tokio::sync::broadcast::Sender;

use crate::servers::{log_summary, stop_all};
use crate::CommandMsg;

/// Sets up the Ctrl+C signal handler for graceful shutdown
///
/// When Ctrl+C is received, sends stop messages to all running servers,
/// waits for them to shut down, prints what was served and exits.
///
/// # Arguments
/// * `sender` - The broadcast sender to send stop commands to all servers
pub fn setup_ctrlc_handler(sender: Sender<CommandMsg>) {
    ctrlc::set_handler(move || {
        warn!("Ctrl+C received. Stopping all servers and exiting...");
        stop_all(&sender);

        // Give servers a moment to shut down gracefully
        std::thread::sleep(std::time::Duration::from_millis(300));

        log_summary();
        exit(0);
    }).expect("Error setting Ctrl+C handler");
}

#[cfg(test)]
mod tests {
    use crate::{CommandMsg, DefaultChannel, PROTOCOL_LIST};
    use crate::servers::stop_all;
    use tokio::time::{timeout, Duration};

    #[tokio::test]
    async fn test_stop_all_sends_one_stop_per_protocol() {
        let channel: DefaultChannel<CommandMsg> = Default::default();
        let mut receiver = channel.sender.subscribe();

        stop_all(&channel.sender);

        let mut received = Vec::new();
        while let Ok(Ok(msg)) = timeout(Duration::from_millis(100), receiver.recv()).await {
            received.push(msg);
        }

        assert_eq!(received.len(), PROTOCOL_LIST.len());
        for msg in &received {
            assert!(!msg.start, "All messages should be stop signals");
        }
        for p in PROTOCOL_LIST {
            assert!(received.iter().any(|m| m.protocol == *p), "No stop message for {:?}", p);
        }
    }
}
