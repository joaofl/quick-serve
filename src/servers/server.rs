//! Protocols, the server controller and the headless driver.
//!
//! Servers are controlled with [`CommandMsg`]s sent on a broadcast channel,
//! by the UI, the command line and the Ctrl+C handler alike. A single
//! controller task (see [`server_starter_receiver`]) owns the running servers:
//! for each protocol it spawns its `serve()` function, and stops it by
//! resolving the shutdown future that `serve()` was given.

use log::{debug, info, warn, error};
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::exit;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::servers::{dhcp, ftp, http, nfs, tftp};
use crate::servers::stats::{self, ServerState};
use crate::utils::{net, validation};
use crate::{Cli, CommandMsg, DefaultChannel, QuickServeError, QuickServeResult};

/// How long a server may take to shut down before it is aborted
const STOP_TIMEOUT: Duration = Duration::from_secs(8);


#[derive(Debug, Default, PartialEq, Eq, Hash, Clone)]
pub enum Protocol {
    Dhcp,
    Ftp,
    #[default]
    Http,
    Nfs,
    Tftp,
}

pub const PROTOCOL_LIST: [&Protocol; 5] = [&Protocol::Http, &Protocol::Tftp, &Protocol::Ftp, &Protocol::Nfs, &Protocol::Dhcp];

impl Protocol {
    /// Returns the protocol name as a string
    pub fn to_string(&self) -> &str {
        match self {
            Protocol::Dhcp => "dhcp",
            Protocol::Ftp  => "ftp",
            Protocol::Http => "http",
            Protocol::Nfs  => "nfs",
            Protocol::Tftp => "tftp",
        }
    }
    
    /// Returns the protocol name for display, e.g. `HTTP`
    pub fn display_name(&self) -> &'static str {
        match self {
            Protocol::Dhcp => "DHCP",
            Protocol::Ftp  => "FTP",
            Protocol::Http => "HTTP",
            Protocol::Nfs  => "NFS",
            Protocol::Tftp => "TFTP",
        }
    }

    /// A stable index, used to look up per-protocol state
    pub fn index(&self) -> usize {
        match self {
            Protocol::Http => 0,
            Protocol::Tftp => 1,
            Protocol::Ftp  => 2,
            Protocol::Dhcp => 3,
            Protocol::Nfs  => 4,
        }
    }

    /// Returns the address clients use to reach this server
    ///
    /// For file-serving protocols this is a URL (`http://10.0.0.2:8080/`);
    /// DHCP has no URL, so the plain `host:port` is returned.
    pub fn url(&self, host: &IpAddr, port: u16) -> String {
        let host = match host {
            IpAddr::V6(v6) => format!("[{}]", v6),
            IpAddr::V4(v4) => v4.to_string(),
        };
        match self {
            Protocol::Dhcp => format!("{}:{}/udp", host, port),
            _ => format!("{}://{}:{}/", self.to_string(), host, port),
        }
    }

    /// Returns the default port for the protocol
    pub fn get_default_port(&self) -> u16 {
        match self {
            Protocol::Dhcp => 6767,
            Protocol::Ftp  => 2121,
            Protocol::Http => 8080,
            Protocol::Tftp => 6969,
            Protocol::Nfs  => 11111,
        }
    }
}

/// What a server needs to run, validated
#[derive(Debug, Clone)]
pub struct ServeConfig {
    /// Absolute path of the directory to serve
    pub path: PathBuf,
    pub bind_ip: IpAddr,
    pub port: u16,
    /// Let clients upload files
    pub allow_upload: bool,
    /// First and last address the DHCP server hands out
    pub dhcp_range: Option<(Ipv4Addr, Ipv4Addr)>,
    /// File the DHCP server tells clients to boot
    pub boot_file: Option<String>,
    /// User and password HTTP and FTP clients must log in with
    pub auth: Option<Credentials>,
}

/// A user and password
#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

/// Never shows the password
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials").field("user", &self.user).field("password", &"***").finish()
    }
}

impl Credentials {
    /// Parses `USER:PASSWORD`; the password may contain `:`
    pub fn parse(s: &str) -> QuickServeResult<Credentials> {
        match s.split_once(':') {
            Some((user, password)) if !user.is_empty() && !password.is_empty() => {
                Ok(Credentials { user: user.to_string(), password: password.to_string() })
            }
            _ => Err(QuickServeError::validation("Use USER:PASSWORD for the login, both not empty")),
        }
    }

    /// Whether `user` and `password` match, in a time that does not tell how
    /// much of them matched
    pub fn check(&self, user: &str, password: &str) -> bool {
        fn same(a: &[u8], b: &[u8]) -> bool {
            a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
        }
        // Not short-circuiting, so both are compared
        same(user.as_bytes(), self.user.as_bytes()) & same(password.as_bytes(), self.password.as_bytes())
    }
}

/// Parses a DHCP range: `100-150` (host numbers in the server's /24) or
/// `10.0.0.100-10.0.0.150`. The range must be in the server's /24.
pub fn parse_dhcp_range(range: &str, server_ip: Ipv4Addr) -> QuickServeResult<(Ipv4Addr, Ipv4Addr)> {
    let invalid = || QuickServeError::validation(format!(
        "Invalid DHCP range '{}': use FIRST-LAST, e.g. 100-150 or 10.0.0.100-10.0.0.150", range
    ));
    let (first, last) = range.trim().split_once('-').ok_or_else(invalid)?;
    let o = server_ip.octets();
    let parse = |s: &str| -> QuickServeResult<Ipv4Addr> {
        let s = s.trim();
        if let Ok(host) = s.parse::<u8>() {
            return Ok(Ipv4Addr::new(o[0], o[1], o[2], host));
        }
        s.parse::<Ipv4Addr>().map_err(|_| invalid())
    };
    let (first, last) = (parse(first)?, parse(last)?);

    if first.octets()[..3] != o[..3] || last.octets()[..3] != o[..3] {
        return Err(QuickServeError::validation(format!(
            "DHCP range {}-{} must be in the subnet of {} ({}.{}.{}.0/24)", first, last, server_ip, o[0], o[1], o[2]
        )));
    }
    if u32::from(first) > u32::from(last) {
        return Err(invalid());
    }
    Ok((first, last))
}

/// Resolves when the server must stop
pub struct Shutdown(oneshot::Receiver<()>);

impl Future for Shutdown {
    type Output = ();
    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<()> {
        // A dropped sender also means "stop"
        std::pin::Pin::new(&mut self.0).poll(cx).map(|_| ())
    }
}

impl Shutdown {
    /// Creates a shutdown future and the handle that triggers it
    pub fn new() -> (oneshot::Sender<()>, Shutdown) {
        let (tx, rx) = oneshot::channel();
        (tx, Shutdown(rx))
    }
}

/// Validates a start command and turns it into a [`ServeConfig`]
pub fn prepare(msg: &CommandMsg) -> QuickServeResult<ServeConfig> {
    validation::validate_ip_port(&msg.bind_ip, msg.port)?;
    let bind_ip = IpAddr::from_str(msg.bind_ip.trim())
        .map_err(|e| QuickServeError::validation(format!("Invalid IP address '{}': {}", msg.bind_ip, e)))?;

    // Serve an absolute path, so that logs and URLs are unambiguous
    let path = std::path::absolute(msg.path.trim()).unwrap_or_else(|_| PathBuf::from(msg.path.trim()));

    let mut dhcp_range = None;
    match msg.protocol {
        // DHCP serves no files, but identifies itself with its address and
        // hands out addresses in its subnet, so it needs a concrete IPv4
        Protocol::Dhcp => match bind_ip {
            IpAddr::V4(v4) if !v4.is_unspecified() => {
                if !msg.dhcp_range.trim().is_empty() {
                    dhcp_range = Some(parse_dhcp_range(&msg.dhcp_range, v4)?);
                }
            }
            _ => return Err(QuickServeError::validation(format!(
                "DHCP needs the IPv4 address of the interface to serve on, not {}", bind_ip
            ))),
        },
        _ => validation::validate_path(&path)?,
    }

    let auth = match msg.protocol {
        Protocol::Http | Protocol::Ftp if !msg.auth.is_empty() => Some(Credentials::parse(&msg.auth)?),
        _ => None,
    };
    let boot_file = Some(msg.boot_file.trim().to_string()).filter(|f| !f.is_empty());

    Ok(ServeConfig { path, bind_ip, port: msg.port, allow_upload: msg.allow_upload, dhcp_range, boot_file, auth })
}

/// Runs the server of a protocol until `shutdown` resolves
pub async fn serve(protocol: &Protocol, config: ServeConfig, shutdown: Shutdown) -> QuickServeResult<()> {
    match protocol {
        Protocol::Http => http::serve(config, shutdown).await,
        Protocol::Ftp => ftp::serve(config, shutdown).await,
        Protocol::Tftp => tftp::serve(config, shutdown).await,
        Protocol::Nfs => nfs::serve(config, shutdown).await,
        Protocol::Dhcp => dhcp::serve(config, shutdown).await,
    }
}

/// Wraps a bind failure in a helpful error
pub fn bind_error(protocol: &Protocol, addr: impl std::fmt::Display, port: u16, e: std::io::Error) -> QuickServeError {
    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied && port < 1024 {
        " (ports below 1024 usually need root/administrator rights)"
    } else {
        ""
    };
    QuickServeError::Network(format!("{} cannot bind {}: {}{}", protocol.display_name(), addr, e, hint))
}


struct Running {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

/// Starts the controller task, which starts and stops servers as commands
/// arrive on `channel`
pub fn server_starter_receiver(channel: &DefaultChannel<CommandMsg>) {
    let mut rcv = channel.sender.subscribe();

    tokio::spawn(async move {
        debug!("Server controller started");
        let mut running: HashMap<Protocol, Running> = HashMap::new();

        loop {
            let msg = match rcv.recv().await {
                Ok(msg) => msg,
                Err(RecvError::Lagged(n)) => {
                    warn!("Server controller skipped {} commands", n);
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            let protocol = msg.protocol.clone();
            let st = stats::stats(&protocol);

            // Forget servers that already ended on their own (e.g. failed)
            running.retain(|_, r| !r.task.is_finished());

            if msg.start {
                if running.contains_key(&protocol) {
                    warn!("{} server is already running; stop it before starting it again", protocol.display_name());
                    continue;
                }
                st.mark_starting();

                let config = match prepare(&msg) {
                    Ok(c) => c,
                    Err(e) => {
                        error!("Cannot start {} server: {}", protocol.display_name(), e);
                        st.mark_failed(e.to_string());
                        continue;
                    }
                };

                let mut notes = vec![];
                if config.allow_upload && protocol != Protocol::Dhcp {
                    notes.push("uploads allowed".to_string());
                }
                if let Some(login) = &config.auth {
                    notes.push(format!("login as {}", login.user));
                }
                info!("Starting {} server on {}:{}{}{}", protocol.display_name(), config.bind_ip, config.port,
                    match protocol {
                        Protocol::Dhcp => String::new(),
                        _ => format!(", serving {}", config.path.display()),
                    },
                    if notes.is_empty() { String::new() } else { format!(" ({})", notes.join(", ")) });

                let (stop, shutdown) = Shutdown::new();
                let p = protocol.clone();
                let task = tokio::spawn(async move {
                    match serve(&p, config, shutdown).await {
                        Ok(()) => {
                            stats::stats(&p).mark_stopped();
                            info!("{} server stopped", p.display_name());
                        }
                        Err(e) => {
                            error!("{} server failed: {}", p.display_name(), e);
                            stats::stats(&p).mark_failed(e.to_string());
                        }
                    }
                });
                running.insert(protocol, Running { stop, task });
            } else if let Some(r) = running.remove(&protocol) {
                debug!("Stopping {} server", protocol.display_name());
                let _ = r.stop.send(());
                // Wait until it let go of its port, so it can be started again
                let abort = r.task.abort_handle();
                if tokio::time::timeout(STOP_TIMEOUT, r.task).await.is_err() {
                    warn!("{} server did not stop in time; aborting it", protocol.display_name());
                    abort.abort();
                    st.mark_stopped();
                }
            } else {
                st.mark_stopped();
            }
        }
    });
}


/// Logs the addresses clients can use to reach a server
///
/// When bound to all interfaces (`0.0.0.0` or `::`), one address per local
/// interface is listed.
pub fn log_reachable_urls(protocol: &Protocol, bind_ip: &str, port: u16) {
    for host in net::reachable_hosts(bind_ip) {
        info!("{} available at {}", protocol.display_name(), protocol.url(&host, port));
    }
}

/// Prints a summary of what was served, per protocol
pub fn log_summary() {
    let mut any = false;
    for p in PROTOCOL_LIST {
        let s = stats::stats(p).snapshot();
        if s.requests == 0 && s.transfers == 0 {
            continue;
        }
        any = true;
        info!(
            "Summary {}: {} requests, {} files, {} sent, {} received",
            p.display_name(), s.requests, s.transfers,
            stats::human_bytes(s.bytes_sent), stats::human_bytes(s.bytes_received),
        );
    }
    if !any {
        info!("Summary: nothing was served");
    }
}

/// Sends a stop command to every protocol
pub fn stop_all(sender: &broadcast::Sender<CommandMsg>) {
    for protocol in PROTOCOL_LIST {
        let _ = sender.send(CommandMsg {
            start: false,
            protocol: (*protocol).clone(),
            ..Default::default()
        });
    }
}

/// Waits until no server is running or starting, up to `timeout`
pub fn wait_until_stopped(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let busy = PROTOCOL_LIST.iter().any(|p| {
            matches!(stats::stats(p).state(), ServerState::Running | ServerState::Starting)
        });
        if !busy {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}


/// Processes CLI arguments and sends start commands for requested servers
///
/// Then it waits until one of these happens:
/// - a server fails to start (exit code 1)
/// - `--timeout` seconds have passed
/// - `--max-transfers` files have been transferred
/// - Ctrl+C (handled by the Ctrl+C handler)
///
/// # Arguments
/// * `cli_args` - Parsed command-line arguments
/// * `channel` - The broadcast channel for sending commands to servers
pub fn server_starter_sender(cli_args: &Cli, channel: &DefaultChannel<CommandMsg>) {
    info!("Press Ctrl+C to exit.");
    let requested: Vec<(Protocol, u16)> = [
        (Protocol::Http, cli_args.http),
        (Protocol::Ftp, cli_args.ftp),
        (Protocol::Tftp, cli_args.tftp),
        (Protocol::Nfs, cli_args.nfs),
        (Protocol::Dhcp, cli_args.dhcp),
    ]
    .into_iter()
    .filter_map(|(p, port)| port.map(|port| (p, port as u16)))
    .collect();

    if requested.is_empty() {
        println!("No server specified. Use -h for help");
        exit(2);
    }

    for (protocol, port) in &requested {
        // Mark it now, so the loop below doesn't see the initial "Stopped"
        stats::stats(protocol).mark_starting();
        let cmd = CommandMsg {
            start: true,
            protocol: protocol.clone(),
            port: *port,
            bind_ip: cli_args.bind_ip(),
            path: cli_args.serve_dir(),
            allow_upload: cli_args.upload,
            dhcp_range: cli_args.dhcp_range.clone().unwrap_or_default(),
            boot_file: cli_args.boot_file.clone().unwrap_or_default(),
            auth: cli_args.auth.clone().unwrap_or_default(),
        };
        if let Err(e) = channel.sender.send(cmd) {
            error!("Failed to send {} start command: {}", protocol.display_name(), e);
        }
    }

    let started_at = Instant::now();
    let timeout = cli_args.timeout.map(Duration::from_secs);
    let mut announced = false;

    loop {
        std::thread::sleep(Duration::from_millis(50));

        // Fail loudly if any of the requested servers could not start or died
        if requested.iter().any(|(p, _)| stats::stats(p).state() == ServerState::Failed) {
            stop_all(&channel.sender);
            wait_until_stopped(STOP_TIMEOUT);
            exit(1);
        }

        if !announced && requested.iter().all(|(p, _)| stats::stats(p).state() == ServerState::Running) {
            announced = true;
            for (p, port) in &requested {
                log_reachable_urls(p, &cli_args.bind_ip(), *port);
            }
            match (timeout, cli_args.max_transfers) {
                (Some(t), Some(n)) => info!("Exiting after {} or {} transferred files, whichever comes first", stats::human_duration(t), n),
                (Some(t), None) => info!("Exiting after {}", stats::human_duration(t)),
                (None, Some(n)) => info!("Exiting after {} transferred files", n),
                (None, None) => {}
            }
        }

        if let Some(t) = timeout {
            if started_at.elapsed() >= t {
                info!("Timeout of {} reached", stats::human_duration(t));
                break;
            }
        }

        if let Some(n) = cli_args.max_transfers {
            if stats::totals().transfers >= n {
                info!("{} files transferred", n);
                break;
            }
        }
    }

    stop_all(&channel.sender);
    wait_until_stopped(STOP_TIMEOUT);
    log_summary();
    exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_to_string() {
        assert_eq!(Protocol::Http.to_string(), "http");
        assert_eq!(Protocol::Ftp.to_string(), "ftp");
        assert_eq!(Protocol::Tftp.to_string(), "tftp");
        assert_eq!(Protocol::Dhcp.to_string(), "dhcp");
    }

    #[test]
    fn test_protocol_default_ports() {
        assert_eq!(Protocol::Http.get_default_port(), 8080);
        assert_eq!(Protocol::Ftp.get_default_port(), 2121);
        assert_eq!(Protocol::Tftp.get_default_port(), 6969);
        assert_eq!(Protocol::Dhcp.get_default_port(), 6767);
    }

    #[test]
    fn test_protocol_default_is_http() {
        assert_eq!(Protocol::default(), Protocol::Http);
    }

    #[test]
    fn test_protocol_clone_and_eq() {
        for proto in &[Protocol::Http, Protocol::Ftp, Protocol::Tftp, Protocol::Nfs, Protocol::Dhcp] {
            let cloned = proto.clone();
            assert_eq!(proto, &cloned);
        }
        assert_ne!(Protocol::Http, Protocol::Ftp);
        assert_ne!(Protocol::Tftp, Protocol::Dhcp);
    }

    #[test]
    fn test_protocol_list_is_complete() {
        // Every variant should appear exactly once in PROTOCOL_LIST
        let all = [Protocol::Http, Protocol::Ftp, Protocol::Tftp, Protocol::Nfs, Protocol::Dhcp];
        for variant in &all {
            assert!(
                PROTOCOL_LIST.contains(&variant),
                "Protocol {:?} missing from PROTOCOL_LIST", variant
            );
        }
        assert_eq!(PROTOCOL_LIST.len(), all.len());
    }

    #[test]
    fn test_protocol_to_string_is_lowercase_ascii() {
        for proto in PROTOCOL_LIST {
            let s = proto.to_string();
            assert!(s.chars().all(|c| c.is_ascii_lowercase()),
                "Protocol string '{}' should be lowercase ASCII", s);
            assert!(!s.is_empty());
        }
    }

    #[test]
    fn test_protocol_default_ports_are_nonzero() {
        for proto in PROTOCOL_LIST {
            assert!(proto.get_default_port() > 0,
                "Protocol {} has port 0", proto.to_string());
        }
    }


    // ── prepare ───────────────────────────────────────────────────────────────

    fn cmd(protocol: Protocol, ip: &str, port: u16, path: &str) -> CommandMsg {
        CommandMsg { start: true, protocol, bind_ip: ip.into(), port, path: path.into(), ..Default::default() }
    }

    #[test]
    fn test_credentials() {
        let c = Credentials::parse("board:s3cr:t").unwrap();
        assert_eq!((c.user.as_str(), c.password.as_str()), ("board", "s3cr:t"), "the password may contain ':'");
        assert!(c.check("board", "s3cr:t"));
        assert!(!c.check("board", "s3cr"));
        assert!(!c.check("Board", "s3cr:t"));
        assert!(!c.check("", ""));
        assert!(Credentials::parse("board").is_err());
        assert!(Credentials::parse(":pass").is_err());
        assert!(Credentials::parse("user:").is_err());
        assert!(!format!("{:?}", c).contains("s3cr"), "the password never shows");
    }

    #[test]
    fn test_parse_dhcp_range() {
        let server = Ipv4Addr::new(10, 0, 0, 1);
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        assert_eq!(parse_dhcp_range("100-150", server).unwrap(), (ip("10.0.0.100"), ip("10.0.0.150")));
        assert_eq!(parse_dhcp_range(" 10.0.0.20 - 10.0.0.30 ", server).unwrap(), (ip("10.0.0.20"), ip("10.0.0.30")));
        assert!(parse_dhcp_range("150-100", server).is_err());
        assert!(parse_dhcp_range("100", server).is_err());
        assert!(parse_dhcp_range("100-300", server).is_err());
        let err = parse_dhcp_range("10.0.1.5-10.0.1.9", server).unwrap_err();
        assert!(err.to_string().contains("must be in the subnet"), "{}", err);
    }

    #[test]
    fn test_prepare_validates_dhcp_range() {
        let mut msg = cmd(Protocol::Dhcp, "10.0.0.1", 6767, "");
        msg.dhcp_range = "bogus".into();
        assert!(prepare(&msg).is_err());
        msg.dhcp_range = "50-60".into();
        assert_eq!(prepare(&msg).unwrap().dhcp_range.unwrap().0, Ipv4Addr::new(10, 0, 0, 50));
    }

    #[test]
    fn test_prepare_makes_path_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = prepare(&cmd(Protocol::Http, "127.0.0.1", 8080, dir.path().to_str().unwrap())).unwrap();
        assert!(cfg.path.is_absolute());
        assert_eq!(cfg.port, 8080);
    }

    #[test]
    fn test_prepare_rejects_missing_dir() {
        let err = prepare(&cmd(Protocol::Tftp, "127.0.0.1", 6969, "/does/not/exist")).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{}", err);
    }

    #[test]
    fn test_prepare_dhcp_needs_concrete_ipv4() {
        assert!(prepare(&cmd(Protocol::Dhcp, "0.0.0.0", 6767, "")).is_err());
        assert!(prepare(&cmd(Protocol::Dhcp, "::1", 6767, "")).is_err());
        // DHCP serves no files, so the path is not checked
        assert!(prepare(&cmd(Protocol::Dhcp, "10.0.0.1", 6767, "/does/not/exist")).is_ok());
    }

    // ── controller ────────────────────────────────────────────────────────────

    async fn wait_for_state(p: &Protocol, want: ServerState) -> ServerState {
        for _ in 0..200 {
            let s = stats::stats(p).state();
            if s == want {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        stats::stats(p).state()
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// One test for all controller scenarios: they share the global stats
    #[tokio::test(flavor = "multi_thread")]
    async fn test_controller_lifecycle() {
        let channel: DefaultChannel<CommandMsg> = Default::default();
        server_starter_receiver(&channel);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let (http_port, ftp_port) = (free_port(), free_port());

        // Starting a second server must not stop the first one
        channel.sender.send(cmd(Protocol::Http, "127.0.0.1", http_port, path)).unwrap();
        assert_eq!(wait_for_state(&Protocol::Http, ServerState::Running).await, ServerState::Running);
        channel.sender.send(cmd(Protocol::Ftp, "127.0.0.1", ftp_port, path)).unwrap();
        assert_eq!(wait_for_state(&Protocol::Ftp, ServerState::Running).await, ServerState::Running);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stats::stats(&Protocol::Http).state(), ServerState::Running);
        assert!(std::net::TcpStream::connect(("127.0.0.1", http_port)).is_ok());

        // Stopping releases the port, so the server can be started again at once
        stop_all(&channel.sender);
        assert_eq!(wait_for_state(&Protocol::Http, ServerState::Stopped).await, ServerState::Stopped);
        assert_eq!(wait_for_state(&Protocol::Ftp, ServerState::Stopped).await, ServerState::Stopped);
        channel.sender.send(cmd(Protocol::Http, "127.0.0.1", http_port, path)).unwrap();
        assert_eq!(wait_for_state(&Protocol::Http, ServerState::Running).await, ServerState::Running);
        stop_all(&channel.sender);
        assert_eq!(wait_for_state(&Protocol::Http, ServerState::Stopped).await, ServerState::Stopped);

        // A port in use is reported as a failure, with the reason
        let blocker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = blocker.local_addr().unwrap().port();
        channel.sender.send(cmd(Protocol::Http, "127.0.0.1", busy, path)).unwrap();
        assert_eq!(wait_for_state(&Protocol::Http, ServerState::Failed).await, ServerState::Failed);
        assert!(stats::stats(&Protocol::Http).error().unwrap().contains("cannot bind"));

        // An invalid command fails without starting anything
        channel.sender.send(cmd(Protocol::Tftp, "127.0.0.1", 6969, "/does/not/exist")).unwrap();
        assert_eq!(wait_for_state(&Protocol::Tftp, ServerState::Failed).await, ServerState::Failed);
    }
}
