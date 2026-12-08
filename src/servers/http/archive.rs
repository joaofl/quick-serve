//! Folders downloaded as zip files, streamed as they are written

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::header;
use hyper::{Response, StatusCode};
use log::{error, info, warn};

use super::{empty_body, is_partial_upload, ChannelBody, text_response, HttpBody, CHUNK_SIZE};
use crate::servers::stats::{self, ServerStats};
use crate::servers::transfers::{self, TransferHandle};
use crate::servers::Protocol;

/// A file or folder to put in a zip: its path in the zip, on disk, its size
/// and when it was modified
struct ZipEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

/// Everything under `dir`, folders before their content. Symbolic links are
/// left out, so nothing outside `dir` gets in, and there are no loops.
fn zip_entries(dir: &Path) -> std::io::Result<Vec<ZipEntry>> {
    let mut entries = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = pending.pop() {
        let mut children: Vec<_> = std::fs::read_dir(&folder)?.flatten().collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let Ok(meta) = child.path().symlink_metadata() else { continue };
            let file_name = child.file_name().to_string_lossy().into_owned();
            if is_partial_upload(&file_name) {
                continue;
            }
            let name = format!("{}{}", prefix, file_name);
            if meta.is_dir() {
                entries.push(ZipEntry { name: format!("{}/", name), path: child.path(), is_dir: true, size: 0, modified: meta.modified().ok() });
                pending.push((child.path(), format!("{}/", name)));
            } else if meta.is_file() {
                entries.push(ZipEntry { name, path: child.path(), is_dir: false, size: meta.len(), modified: meta.modified().ok() });
            }
        }
    }
    Ok(entries)
}

/// Sends what is written to it as body chunks
struct ChannelWriter {
    tx: tokio::sync::mpsc::Sender<std::io::Result<Bytes>>,
    stats: &'static ServerStats,
    transfer: TransferHandle,
    sent: u64,
}

impl std::io::Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tx
            .blocking_send(Ok(Bytes::copy_from_slice(buf)))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the client went away"))?;
        self.sent += buf.len() as u64;
        self.stats.add_bytes_sent(buf.len() as u64);
        self.transfer.add(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn zip_time(t: Option<std::time::SystemTime>) -> zip::DateTime {
    use chrono::{Datelike, Timelike};
    t.map(chrono::DateTime::<chrono::Local>::from)
        .and_then(|t| zip::DateTime::from_date_and_time(t.year() as u16, t.month() as u8, t.day() as u8, t.hour() as u8, t.minute() as u8, t.second() as u8).ok())
        .unwrap_or_default()
}

/// Writes the zip of `entries`, files stored as they are: what is served is
/// mostly images and archives, which do not compress, and storing is fast
fn write_zip(entries: &[ZipEntry], out: impl std::io::Write) -> zip::result::ZipResult<()> {
    let mut zip = zip::ZipWriter::new_stream(std::io::BufWriter::with_capacity(CHUNK_SIZE, out));
    for entry in entries {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zip_time(entry.modified))
            .large_file(entry.size >= u32::MAX as u64);
        if entry.is_dir {
            zip.add_directory(entry.name.as_str(), options)?;
        } else {
            zip.start_file(entry.name.as_str(), options)?;
            let mut file = std::fs::File::open(&entry.path)?;
            std::io::copy(&mut file, &mut zip)?;
        }
    }
    let mut out = zip.finish()?.into_inner();
    std::io::Write::flush(&mut out)?;
    Ok(())
}

/// Streams the folder `dir` as `name.zip`
pub(super) async fn serve_zip(dir: PathBuf, name: String, url_path: String, client: SocketAddr, head_only: bool) -> Response<HttpBody> {
    let listing = { let dir = dir.clone(); tokio::task::spawn_blocking(move || zip_entries(&dir)).await };
    let entries = match listing.map_err(std::io::Error::other).and_then(|r| r) {
        Ok(entries) => entries,
        Err(e) => {
            error!("Cannot list {}: {}", dir.display(), e);
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Cannot read the folder");
        }
    };

    let file_name = format!("{}.zip", name.replace(['"', '\\', '/'], "_"));
    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", file_name));
    if head_only {
        return builder.body(empty_body()).unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"));
    }

    let files = entries.iter().filter(|e| !e.is_dir).count();
    let total: u64 = entries.iter().map(|e| e.size).sum();
    let label = format!("{} (zip)", url_path);
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    let transfer = transfers::begin(Protocol::Http, client.ip(), &label, false, Some(total));
    tokio::task::spawn_blocking(move || {
        let stats = stats::stats(&Protocol::Http);
        let mut writer = ChannelWriter { tx: tx.clone(), stats, transfer, sent: 0 };
        let result = write_zip(&entries, &mut writer);
        let sent = stats::human_bytes(writer.sent);
        match result {
            Ok(()) => {
                stats.add_transfer();
                info!("{} downloaded {} as {} ({} files, {})", client.ip(), url_path, file_name, files, sent);
            }
            Err(e) => {
                warn!("Zip of {} for {} interrupted after {}: {}", url_path, client.ip(), sent, e);
                let _ = tx.blocking_send(Err(std::io::Error::other(e.to_string())));
            }
        }
    });
    builder.body(ChannelBody(rx).boxed()).unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"))
}
