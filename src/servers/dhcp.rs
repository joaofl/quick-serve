use super::server::{bind_error, Protocol, ServeConfig, Shutdown};
use crate::servers::stats;
use crate::{QuickServeError, QuickServeResult};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use log::info;

use std::net::UdpSocket;
use dhcp4r::server as dhcp_server;
use crate::servers::dhcp_server::DhcpServer;

/// How often the blocking DHCP loop checks whether it should stop
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Lets the lease table outlive each call to `dhcp4r::server::Server::serve`,
/// which takes its handler by value and returns on every read timeout
struct BorrowedHandler<'a>(&'a mut DhcpServer);

impl dhcp_server::Handler for BorrowedHandler<'_> {
    fn handle_request(&mut self, server: &dhcp_server::Server, in_packet: dhcp4r::packet::Packet) {
        self.0.handle_request(server, in_packet);
    }
}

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

    let mut handler = DhcpServer::new(server_ip, config.dhcp_range);
    let (first, last) = handler.pool_range();
    info!("DHCP server serving on {} with IP {}, handing out {} to {}", bind, server_ip, first, last);
    stats::stats(&Protocol::Dhcp).mark_running();

    // dhcp4r's server loop is blocking, so it runs on its own thread
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = stop.clone();
    let task = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        while !stop_flag.load(Ordering::Relaxed) {
            let err = dhcp_server::Server::serve(socket.try_clone()?, server_ip, BorrowedHandler(&mut handler));
            match err.kind() {
                // Read timeout: check the stop flag and carry on
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => continue,
                _ => return Err(err),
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
