use log::{info, warn};

use super::server::{Protocol, ServeConfig, Shutdown};
use crate::{QuickServeError, QuickServeResult};
use crate::servers::stats::{self, ServerStats};
use crate::servers::transfers::{self, TransferHandle};

// Create the TFTP server.
use async_tftp::packet;
use async_tftp::server::handlers::{DirHandler, DirHandlerMode};
use async_tftp::server::{Handler, TftpServerBuilder};

/// The largest block that fits in a UDP datagram on macOS
#[cfg(target_os = "macos")]
pub const MACOS_MAX_BLOCK_SIZE: u16 = 8192;
use futures_lite::{AsyncRead, AsyncWrite};
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::net::IpAddr;


/// Directory handler that logs requests and records statistics
struct StatsHandler {
    inner: DirHandler,
    allow_upload: bool,
}

impl Handler for StatsHandler {
    type Reader = CountingReader<<DirHandler as Handler>::Reader>;
    type Writer = CountingWriter<<DirHandler as Handler>::Writer>;

    async fn read_req_open(
        &mut self,
        client: &SocketAddr,
        path: &Path,
    ) -> Result<(Self::Reader, Option<u64>), packet::Error> {
        let stats = stats::stats(&Protocol::Tftp);
        stats.add_request();

        match self.inner.read_req_open(client, path).await {
            Ok((reader, size)) => {
                info!("{} RRQ {} ({})", client.ip(), path.display(),
                    size.map(stats::human_bytes).unwrap_or_else(|| "unknown size".into()));
                Ok((CountingReader::new(reader, client.ip(), path.display().to_string(), size), size))
            }
            Err(e) => {
                warn!("{} RRQ {} failed: {:?}", client.ip(), path.display(), e);
                Err(e)
            }
        }
    }

    async fn write_req_open(
        &mut self,
        client: &SocketAddr,
        path: &Path,
        size: Option<u64>,
    ) -> Result<Self::Writer, packet::Error> {
        if !self.allow_upload {
            warn!("{} WRQ {} refused: uploads are not allowed", client.ip(), path.display());
            return Err(packet::Error::IllegalOperation);
        }
        stats::stats(&Protocol::Tftp).add_request();
        match self.inner.write_req_open(client, path, size).await {
            Ok(writer) => {
                info!("{} WRQ {}", client.ip(), path.display());
                Ok(CountingWriter::new(writer, client.ip(), path.display().to_string(), size))
            }
            Err(e) => {
                warn!("{} WRQ {} failed: {:?}", client.ip(), path.display(), e);
                Err(e)
            }
        }
    }
}

/// Counts the bytes read from a file, and records a transfer when it is read
/// to the end
struct CountingReader<R> {
    inner: R,
    sent: u64,
    done: bool,
    client: IpAddr,
    name: String,
    stats: &'static ServerStats,
    transfer: TransferHandle,
}

impl<R> CountingReader<R> {
    fn new(inner: R, client: IpAddr, name: String, size: Option<u64>) -> Self {
        let transfer = transfers::begin(Protocol::Tftp, client, &name, false, size);
        CountingReader { inner, sent: 0, done: false, client, name, stats: stats::stats(&Protocol::Tftp), transfer }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(n)) = res {
            if n == 0 {
                if !self.done {
                    self.done = true;
                    self.stats.add_transfer();
                    info!("{} finished {} ({})", self.client, self.name, stats::human_bytes(self.sent));
                }
            } else {
                self.sent += n as u64;
                self.stats.add_bytes_sent(n as u64);
                self.transfer.add(n as u64);
            }
        }
        res
    }
}

impl<R> Drop for CountingReader<R> {
    fn drop(&mut self) {
        if !self.done {
            warn!("{} transfer of {} interrupted after {}", self.client, self.name, stats::human_bytes(self.sent));
        }
    }
}


/// Counts the bytes written to an uploaded file, and logs the upload when the
/// file is closed
struct CountingWriter<W> {
    inner: W,
    received: u64,
    closed: bool,
    client: IpAddr,
    name: String,
    stats: &'static ServerStats,
    transfer: TransferHandle,
}

impl<W> CountingWriter<W> {
    fn new(inner: W, client: IpAddr, name: String, size: Option<u64>) -> Self {
        let transfer = transfers::begin(Protocol::Tftp, client, &name, true, size);
        CountingWriter { inner, received: 0, closed: false, client, name, stats: stats::stats(&Protocol::Tftp), transfer }
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for CountingWriter<W> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = res {
            self.received += n as u64;
            self.stats.add_bytes_received(n as u64);
            self.transfer.add(n as u64);
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_close(cx);
        if let Poll::Ready(Ok(())) = res {
            if !self.closed {
                self.closed = true;
                info!("{} uploaded {} ({})", self.client, self.name, stats::human_bytes(self.received));
            }
        }
        res
    }
}

/// Serves `config.path` over TFTP until `shutdown` resolves. Clients can only
/// write if `config.allow_upload` is set.
pub async fn serve(config: ServeConfig, shutdown: Shutdown) -> QuickServeResult<()> {
    let addr = SocketAddr::new(config.bind_ip, config.port);

    let mode = if config.allow_upload { DirHandlerMode::ReadWrite } else { DirHandlerMode::ReadOnly };
    let inner = DirHandler::new(&config.path, mode)
        .map_err(|e| QuickServeError::validation(format!("TFTP cannot serve {}: {}", config.path.display(), e)))?;

    let builder = TftpServerBuilder::with_handler(StatsHandler { inner, allow_upload: config.allow_upload }).bind(addr);
    // macOS sends no UDP datagram over 9216 bytes (net.inet.udp.maxdgram):
    // bigger blocks are offered this size instead
    #[cfg(target_os = "macos")]
    let builder = builder.block_size_limit(MACOS_MAX_BLOCK_SIZE);
    let tftpd = builder
        .build()
        .await
        .map_err(|e| QuickServeError::Network(format!("TFTP cannot bind {}: {}", addr, e)))?;

    info!("TFTP server listening on {}", addr);
    stats::stats(&Protocol::Tftp).mark_running();

    tokio::select! {
        _ = shutdown => Ok(()),
        res = tftpd.serve() => res.map_err(|e| QuickServeError::Network(format!("TFTP server error: {}", e))),
    }
}
