

use clap::Parser;
use clap::ArgAction;

use crate::Protocol;

pub const DEFAULT_BIND_IP: &str = "127.0.0.1";
pub const DEFAULT_SERVE_DIR: &str = ".";

#[derive(Parser, Debug)]
#[command(author, version, about = "Quick-Serve", long_about = "Instant file serving made easy")]
pub struct Cli {

    // TODO: Still have to figure a way to **not** show the 
    // headless option when running headless
    #[arg(
        help = "Headless",
        long, required = false,
        action = ArgAction::SetTrue,
    )] pub headless: bool,

    // No `default_value` for these two: the GUI uses them only when given
    #[arg(
        help = format!("Bind IP [default: {}]", DEFAULT_BIND_IP),
        short, long, required = false,
        value_name = "IP",
        require_equals = true,
    )] pub bind_ip: Option<String>,

    #[arg(
        help = format!("Directory to serve [default: {}]", DEFAULT_SERVE_DIR),
        short = 'd', long, required = false,
        value_name = "PATH",
        require_equals = true,
    )] pub serve_dir: Option<String>,

    #[arg(
        help = "Verbose logging (-vv to include libraries)",
        short, long, required = false,
        action = clap::ArgAction::Count,
    )] pub verbose: u8,

    #[arg(
        help = "Let clients upload files (HTTP PUT, WebDAV, FTP, TFTP, NFS); over WebDAV, FTP and NFS, also rename and delete",
        short, long, required = false,
        action = ArgAction::SetTrue,
    )] pub upload: bool,

    #[arg(
        help = "Addresses the DHCP server hands out, e.g. 100-150 or 10.0.0.100-10.0.0.150 [default: .100-.199 of the bind IP's /24]",
        long, required = false,
        value_name = "FIRST-LAST",
        require_equals = true,
    )] pub dhcp_range: Option<String>,

    #[arg(
        help = "File the DHCP server tells clients to boot (network boot), fetched over TFTP from the served folder",
        long, required = false,
        value_name = "FILE",
        require_equals = true,
    )] pub boot_file: Option<String>,

    #[arg(
        help = "Ask HTTP (and WebDAV) and FTP clients for this user and password (TFTP and NFS have no login)",
        long, required = false,
        value_name = "USER:PASSWORD",
        require_equals = true,
    )] pub auth: Option<String>,

    #[arg(
        help = "Stop serving and exit after SECS seconds",
        short, long, required = false,
        value_name = "SECS",
        require_equals = true,
    )] pub timeout: Option<u64>,

    #[arg(
        help = "Stop serving and exit after N files were transferred",
        short = 'n', long, required = false,
        value_name = "N",
        require_equals = true,
        value_parser = clap::value_parser!(u64).range(1..),
    )] pub max_transfers: Option<u64>,

    #[arg(
        default_missing_value = Protocol::Http.get_default_port().to_string(),
        help = format!("Start the HTTP server [default port: {}]", Protocol::Http.get_default_port().to_string()),
        long, required = false, 
        num_args = 0..=1,
        require_equals = true,
        value_name = "PORT",
    )] pub http: Option<u32>,

    #[arg(
        default_missing_value = Protocol::Ftp.get_default_port().to_string(),
        help = format!("Start the FTP server [default port: {}]", Protocol::Ftp.get_default_port().to_string()),
        long, required = false, 
        num_args = 0..=1,
        require_equals = true,
        value_name = "PORT",
    )] pub ftp: Option<u32>,

    #[arg(
        default_missing_value = Protocol::Tftp.get_default_port().to_string(),
        help = format!("Start the TFTP server [default port: {}]", Protocol::Tftp.get_default_port().to_string()),
        long, required = false, 
        num_args = 0..=1,
        require_equals = true,
        value_name = "PORT",
    )] pub tftp: Option<u32>,

    #[arg(
        default_missing_value = Protocol::Nfs.get_default_port().to_string(),
        help = format!("Start the NFS server (NFSv3 over TCP) [default port: {}]", Protocol::Nfs.get_default_port().to_string()),
        long, required = false,
        num_args = 0..=1,
        require_equals = true,
        value_name = "PORT",
    )] pub nfs: Option<u32>,

    #[arg(
        default_missing_value = Protocol::Dhcp.get_default_port().to_string(),
        help = format!("Start the DHCP server [default port: {}]", Protocol::Dhcp.get_default_port().to_string()),
        long, required = false,
        num_args = 0..=1,
        require_equals = true,
        value_name = "PORT",
    )] pub dhcp: Option<u32>,
}

impl Cli {
    pub fn bind_ip(&self) -> String {
        self.bind_ip.clone().unwrap_or_else(|| DEFAULT_BIND_IP.to_string())
    }

    pub fn serve_dir(&self) -> String {
        self.serve_dir.clone().unwrap_or_else(|| DEFAULT_SERVE_DIR.to_string())
    }
}
