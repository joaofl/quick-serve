//! Quick-Serve: zero-config file serving over HTTP, FTP and TFTP, plus a
//! minimal DHCP server, from the command line or a GUI.

pub mod common;
pub mod servers;
pub mod utils;

#[cfg(feature = "ui")]
pub mod ui;

pub use common::*;
pub use servers::*;
