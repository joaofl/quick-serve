//! End-to-end tests: run the real `quick-serve` binary and talk to each
//! server with a small client written for the test. They need no external
//! tools, containers or privileges: everything happens on 127.0.0.1.

mod harness;
#[cfg(feature = "inspection")]
mod window_mode;

mod dhcp;
mod ftp;
mod http;
mod lifecycle;
mod nfs;
mod tftp;
