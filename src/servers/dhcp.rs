use super::server::{bind_error, Protocol, ServeConfig, Shutdown};
use crate::servers::stats;
use crate::{QuickServeError, QuickServeResult};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};

use std::net::UdpSocket;
use crate::servers::dhcp_server::DhcpServer;

/// How often the blocking DHCP loop checks whether it should stop
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Runs the DHCP server until `shutdown` resolves
///
/// It listens on all interfaces (requests are broadcasts) and identifies
/// itself with `config.bind_ip`, which must be an IPv4 address.
pub async fn serve(config: ServeConfig, shutdown: Shutdown) -> QuickServeResult<()> {
    let server_ip = match config.bind_ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => return Err(QuickServeError::validation(format!("DHCP needs an IPv4 address, not {}", v6))),
    };
    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), config.port);

    let socket = UdpSocket::bind(bind)
        .and_then(|s| s.set_broadcast(true).map(|_| s))
        .and_then(|s| s.set_read_timeout(Some(STOP_POLL_INTERVAL)).map(|_| s))
        .map_err(|e| bind_error(&Protocol::Dhcp, bind, config.port, e))?;

    let mut handler = DhcpServer::new(server_ip, config.dhcp_range, config.boot_file.clone());
    let (first, last) = handler.pool_range();
    info!("DHCP server serving on {} with IP {}, handing out {} to {}", bind, server_ip, first, last);
    if let Some(file) = config.boot_file.as_deref().filter(|f| !f.trim().is_empty()) {
        info!("Clients are told to boot {} over TFTP from {}", file, server_ip);
        if !config.path.join(file.trim_start_matches('/')).is_file() {
            warn!("The boot file {} is not in {}", file, config.path.display());
        }
    }
    stats::stats(&Protocol::Dhcp).mark_running();

    // The socket is blocking, so the loop runs on its own thread
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let task = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let mut buf = [0u8; 1500];
        while !stop_flag.load(Ordering::Relaxed) {
            let (n, from) = match socket.recv_from(&mut buf) {
                Ok(received) => received,
                // Read timeout: check the stop flag and carry on
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(e) => return Err(e),
            };
            let Ok(request) = dhcp4r::packet::Packet::from(&buf[..n]) else { continue };
            if let Some(reply) = handler.handle(&request) {
                // Clients without an address yet can only get a broadcast
                let mut to = from;
                if reply.broadcast || from.ip().is_unspecified() {
                    to.set_ip(IpAddr::V4(Ipv4Addr::BROADCAST));
                }
                if let Err(e) = socket.send_to(&reply.bytes, to) {
                    warn!("Cannot answer {}: {}", to, e);
                }
            }
        }
        Ok(())
    });
    tokio::pin!(task);

    tokio::select! {
        _ = shutdown => {
            stop.store(true, Ordering::Relaxed);
            let _ = task.await;
            Ok(())
        }
        res = &mut task => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(QuickServeError::Network(format!("DHCP server error: {}", e))),
            Err(e) => Err(e.into()),
        },
    }
}
