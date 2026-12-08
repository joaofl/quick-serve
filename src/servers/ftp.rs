use std::fmt::Debug;
use std::net::SocketAddr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use log::{debug, info, warn};
use unftp_core::auth::DefaultUser;
use unftp_core::storage::{Error as StorageError, ErrorKind, Fileinfo, Metadata, StorageBackend};
use libunftp::notification::{DataEvent, DataListener, EventMeta};
use unftp_sbe_fs::Filesystem;
use std::time::Duration;
use super::server::{bind_error, Credentials as Login, Protocol, ServeConfig, Shutdown};
use std::sync::Arc;
use unftp_core::auth::{AuthenticationError, Authenticator, Credentials, Principal};
use crate::servers::stats;
use crate::servers::transfers::{self, TransferHandle};
use crate::{QuickServeError, QuickServeResult};
use tokio::net::TcpListener;

/// Ports used for passive-mode data connections
const PASSIVE_PORTS: RangeInclusive<u16> = 50000..=65535;


/// The local filesystem, read-only unless uploads are allowed
#[derive(Debug)]
struct Storage {
    fs: Filesystem,
    writable: bool,
}

impl Storage {
    fn check_writable(&self, what: &str, path: &Path) -> unftp_core::storage::Result<()> {
        if self.writable {
            Ok(())
        } else {
            warn!("Refused to {} {}: uploads are not allowed", what, path.display());
            Err(StorageError::from(ErrorKind::PermissionDenied))
        }
    }
}

#[async_trait::async_trait]
impl StorageBackend<DefaultUser> for Storage {
    type Metadata = <Filesystem as StorageBackend<DefaultUser>>::Metadata;

    fn supported_features(&self) -> u32 {
        StorageBackend::<DefaultUser>::supported_features(&self.fs)
    }

    async fn metadata<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<Self::Metadata> {
        self.fs.metadata(user, path).await
    }

    async fn list<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<Vec<Fileinfo<PathBuf, Self::Metadata>>>
    where
        Self::Metadata: Metadata,
    {
        self.fs.list(user, path).await
    }

    async fn get<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P, start_pos: u64)
        -> unftp_core::storage::Result<Box<dyn tokio::io::AsyncRead + Send + Sync + Unpin>>
    {
        let name = path.as_ref().display().to_string();
        let size = self.fs.metadata(user, path.as_ref()).await.ok().map(|m| m.len().saturating_sub(start_pos));
        let reader = self.fs.get(user, path, start_pos).await?;
        Ok(Box::new(Tracked { inner: reader, transfer: transfers::begin(Protocol::Ftp, FTP_CLIENT, name, false, size) }))
    }

    async fn put<P: AsRef<Path> + Send + Debug, R: tokio::io::AsyncRead + Send + Sync + Unpin + 'static>(
        &self,
        user: &DefaultUser,
        input: R,
        path: P,
        start_pos: u64,
    ) -> unftp_core::storage::Result<u64> {
        self.check_writable("store", path.as_ref())?;
        let transfer = transfers::begin(Protocol::Ftp, FTP_CLIENT, path.as_ref().display(), true, None);
        self.fs.put(user, Tracked { inner: input, transfer }, path, start_pos).await
    }

    async fn del<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<()> {
        self.check_writable("delete", path.as_ref())?;
        self.fs.del(user, path).await
    }

    async fn mkd<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<()> {
        self.check_writable("create", path.as_ref())?;
        self.fs.mkd(user, path).await
    }

    async fn rename<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, from: P, to: P) -> unftp_core::storage::Result<()> {
        self.check_writable("rename", from.as_ref())?;
        self.fs.rename(user, from, to).await
    }

    async fn rmd<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<()> {
        self.check_writable("remove", path.as_ref())?;
        self.fs.rmd(user, path).await
    }

    async fn cwd<P: AsRef<Path> + Send + Debug>(&self, user: &DefaultUser, path: P) -> unftp_core::storage::Result<()> {
        self.fs.cwd(user, path).await
    }
}


/// Who transfers, as far as the storage knows: it is not told the address
const FTP_CLIENT: &str = "FTP client";

/// Records the progress of a transfer as it is read
struct Tracked<R> {
    inner: R,
    transfer: TransferHandle,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Tracked<R> {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = buf.filled().len() - before;
        if n > 0 {
            self.transfer.add(n as u64);
        }
        res
    }
}

/// Logs FTP file operations and records them in the statistics
#[derive(Debug)]
struct StatsListener;

#[async_trait::async_trait]
impl DataListener for StatsListener {
    async fn receive_data_event(&self, e: DataEvent, m: EventMeta) {
        let stats = stats::stats(&Protocol::Ftp);
        match e {
            DataEvent::Got { path, bytes } => {
                stats.add_request();
                stats.add_transfer();
                stats.add_bytes_sent(bytes);
                info!("{} downloaded {} ({})", m.username, path, stats::human_bytes(bytes));
            }
            DataEvent::Put { path, bytes } => {
                stats.add_request();
                stats.add_bytes_received(bytes);
                info!("{} uploaded {} ({})", m.username, path, stats::human_bytes(bytes));
            }
            DataEvent::Deleted { path } => info!("{} deleted {}", m.username, path),
            DataEvent::MadeDir { path } => info!("{} created directory {}", m.username, path),
            DataEvent::RemovedDir { path } => info!("{} removed directory {}", m.username, path),
            DataEvent::Renamed { from, to } => info!("{} renamed {} to {}", m.username, from, to),
        }
    }
}


/// Lets anyone in, or only with the user and password given
#[derive(Debug)]
struct LoginCheck(Option<Login>);

#[async_trait::async_trait]
impl Authenticator for LoginCheck {
    async fn authenticate(&self, username: &str, creds: &Credentials) -> Result<Principal, AuthenticationError> {
        let Some(login) = &self.0 else {
            return Ok(Principal { username: username.to_string() });
        };
        if login.check(username, creds.password.as_deref().unwrap_or("")) {
            Ok(Principal { username: username.to_string() })
        } else {
            warn!("{} failed to log in as {}", creds.source_ip, username);
            Err(AuthenticationError::BadPassword)
        }
    }
}

/// Serves `config.path` over FTP until `shutdown` resolves: to anyone, or
/// only with `config.auth`. Clients can only write if `config.allow_upload`
/// is set.
pub async fn serve(config: ServeConfig, shutdown: Shutdown) -> QuickServeResult<()> {
    let addr = SocketAddr::new(config.bind_ip, config.port);

    // Bind first, so that a port already in use is reported as a failure
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| bind_error(&Protocol::Ftp, addr, config.port, e))?;

    let root = config.path.clone();
    let writable = config.allow_upload;
    let storage = Box::new(move || Storage {
        fs: Filesystem::new(&root).expect("Failed to create FTP filesystem backend"),
        writable,
    });
    let server = libunftp::ServerBuilder::with_authenticator(storage, Arc::new(LoginCheck(config.auth.clone())))
        .greeting("Welcome to quick-serve")
        .passive_ports(PASSIVE_PORTS)
        .notify_data(StatsListener)
        .shutdown_indicator(async move {
            shutdown.await;
            debug!("Gracefully terminating the FTP server");
            // Give ongoing transfers a moment to finish
            libunftp::options::Shutdown::new().grace_period(Duration::from_secs(2))
        })
        .build()
        .map_err(|e| QuickServeError::server_lifecycle(format!("Cannot create FTP server: {}", e)))?;

    info!("FTP server listening on {}", addr);
    stats::stats(&Protocol::Ftp).mark_running();

    server
        .listen_with_listener(listener)
        .await
        .map_err(|e| QuickServeError::Network(format!("FTP server error: {}", e)))
}
