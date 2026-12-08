use log::{debug, info, warn, error};

use bytes::Bytes;
use crate::servers::Protocol;
use crate::servers::stats::{self, ServerStats};
use crate::servers::transfers::{self, TransferHandle};
use crate::utils::validation;
use http_body_util::{combinators::BoxBody, BodyExt, Full};

use hyper_util::rt::TokioIo;
use hyper::body::{Body, Frame, SizeHint};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper::server::conn::http1;
use hyper::service::service_fn;

use std::io::SeekFrom;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use super::server::{bind_error, Credentials, ServeConfig, Shutdown};
use crate::QuickServeResult;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

type HttpBody = BoxBody<Bytes, std::io::Error>;

/// Size of each chunk streamed to the client
const CHUNK_SIZE: usize = 64 * 1024;

////////////////////////////////////////////////////////////////////////
// Request handling
////////////////////////////////////////////////////////////////////////

/// What every request needs to know about the server
struct Site {
    root: PathBuf,
    allow_upload: bool,
    /// User and password clients must send, if any
    auth: Option<Credentials>,
    /// WebDAV, for the methods other than GET, HEAD and PUT
    dav: dav_server::DavHandler,
}

impl Site {
    fn new(root: PathBuf, allow_upload: bool, auth: Option<Credentials>) -> Site {
        use dav_server::DavMethodSet;
        let dav = dav_server::DavHandler::builder()
            .filesystem(dav_server::localfs::LocalFs::new(&root, true, false, false))
            .locksystem(dav_server::fakels::FakeLs::new())
            .methods(if allow_upload { DavMethodSet::WEBDAV_RW } else { DavMethodSet::WEBDAV_RO })
            .build_handler();
        Site { root, allow_upload, auth, dav }
    }

    fn allowed_methods(&self) -> &'static str {
        if self.allow_upload {
            "GET, HEAD, PUT, OPTIONS, PROPFIND, PROPPATCH, MKCOL, COPY, MOVE, DELETE, LOCK, UNLOCK"
        } else {
            "GET, HEAD, OPTIONS, PROPFIND"
        }
    }
}

/// Methods WebDAV adds to HTTP: they go to the WebDAV handler
fn is_webdav(method: &Method) -> bool {
    matches!(
        method.as_str(),
        "OPTIONS" | "PROPFIND" | "PROPPATCH" | "MKCOL" | "COPY" | "MOVE" | "DELETE" | "LOCK" | "UNLOCK"
    )
}

/// Lets a WebDAV client (a file manager, `davfs2`, Windows' "Map network
/// drive") see the folder, and change it when uploads are allowed
async fn webdav(req: Request<hyper::body::Incoming>, site: &Site, client: SocketAddr) -> Response<HttpBody> {
    // The same checks as for downloads, for the path and where it goes to
    let destination = req.headers().get("destination").and_then(|v| v.to_str().ok()).map(|d| {
        d.parse::<hyper::Uri>().map(|u| u.path().to_string()).unwrap_or_else(|_| d.to_string())
    });
    for path in std::iter::once(req.uri().path().to_string()).chain(destination) {
        if let Err(response) = resolve(&path, &site.root, client) {
            return response;
        }
    }
    let writes = !matches!(req.method().as_str(), "OPTIONS" | "PROPFIND");
    if writes && !site.allow_upload {
        let mut r = text_response(StatusCode::METHOD_NOT_ALLOWED, "Changes are not allowed (start quick-serve with --upload)");
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static(site.allowed_methods()));
        return r;
    }
    site.dav.handle(req).await.map(|body| SyncBody(std::sync::Mutex::new(body)).boxed())
}

/// A body that can be shared between threads, as a response body must: it
/// is only ever used through `&mut`, so the lock is never taken
struct SyncBody<B>(std::sync::Mutex<B>);

impl<B: Body + Unpin> Body for SyncBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<B::Data>, B::Error>>> {
        match self.get_mut().0.get_mut() {
            Ok(body) => Pin::new(body).poll_frame(cx),
            Err(poisoned) => Pin::new(poisoned.into_inner()).poll_frame(cx),
        }
    }

    fn size_hint(&self) -> SizeHint {
        self.0.lock().map(|b| b.size_hint()).unwrap_or_default()
    }
}

fn content_length(headers: &hyper::HeaderMap) -> u64 {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0)
}

async fn receive_request(
    req: Request<hyper::body::Incoming>,
    site: Arc<Site>,
    client: SocketAddr,
) -> Result<Response<HttpBody>, hyper::Error> {
    let stats = stats::stats(&Protocol::Http);
    stats.add_request();

    let method = req.method().clone();
    let uri_path = req.uri().path().to_string();
    let request_size = content_length(req.headers());

    let response = if !authorized(&req, &site) {
        let mut r = text_response(StatusCode::UNAUTHORIZED, "Log in to see this folder");
        r.headers_mut().insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic realm=\"quick-serve\", charset=\"UTF-8\""));
        r
    } else if method == Method::PUT {
        upload(req, &site, client).await
    } else if is_webdav(&method) {
        webdav(req, &site, client).await
    } else {
        handle(&req, &site, client).await
    };

    // The size logged is the one of the payload: sent, or uploaded
    let size = if method == Method::PUT { request_size } else { content_length(response.headers()) };
    let status = response.status();
    let line = format!("{} \"{} {}\" {} {}", client.ip(), method, uri_path, status.as_u16(), stats::human_bytes(size));
    if status.is_success() || status.is_redirection() {
        info!("{}", line);
    } else {
        warn!("{}", line);
    }

    Ok(response)
}

/// Whether the request may go on: no login is asked for, or it sends the
/// right user and password (HTTP Basic authentication)
fn authorized(req: &Request<hyper::body::Incoming>, site: &Site) -> bool {
    let Some(auth) = &site.auth else { return true };
    req.headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|b64| base64_decode(b64.trim()))
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .is_some_and(|login| match login.split_once(':') {
            Some((user, password)) => auth.check(user, password),
            None => false,
        })
}

/// Decodes standard base64 (with or without padding)
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim_end_matches('=').as_bytes();
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= value(*c)? << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// Maps a URL path to a path in the served folder: returns the decoded URL
/// path and the file path, or the error response to send
fn resolve(uri_path: &str, root: &Path, client: SocketAddr) -> Result<(String, PathBuf), Response<HttpBody>> {
    let decoded = percent_decode(uri_path)
        .ok_or_else(|| text_response(StatusCode::BAD_REQUEST, "Invalid URL encoding"))?;

    // Remove the leading slash so the path is not treated as absolute
    let rel_path = decoded.trim_start_matches('/');

    match validation::validate_file_path(&root.to_path_buf(), rel_path) {
        Ok(path) => Ok((decoded, path)),
        Err(e) => {
            warn!("Rejected path '{}' from {}: {}", decoded, client.ip(), e);
            Err(text_response(StatusCode::BAD_REQUEST, "Invalid path"))
        }
    }
}

async fn handle(req: &Request<hyper::body::Incoming>, site: &Site, client: SocketAddr) -> Response<HttpBody> {
    let head_only = match *req.method() {
        Method::GET => false,
        Method::HEAD => true,
        _ => {
            let mut r = text_response(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed");
            r.headers_mut().insert(header::ALLOW, HeaderValue::from_static(site.allowed_methods()));
            return r;
        }
    };

    let uri_path = req.uri().path();
    let (decoded, file_path) = match resolve(uri_path, &site.root, client) {
        Ok(p) => p,
        Err(response) => return response,
    };

    let metadata = match tokio::fs::metadata(&file_path).await {
        Ok(m) => m,
        Err(_) => return text_response(StatusCode::NOT_FOUND, "File not found"),
    };

    if metadata.is_dir() {
        // Directories are always addressed with a trailing slash, so that
        // relative links in the listing resolve correctly
        if !uri_path.ends_with('/') {
            let mut r = text_response(StatusCode::MOVED_PERMANENTLY, "Moved");
            if let Ok(v) = HeaderValue::from_str(&format!("{}/", uri_path)) {
                r.headers_mut().insert(header::LOCATION, v);
            }
            return r;
        }

        if req.uri().query() == Some("zip") {
            let name = decoded.trim_end_matches('/').rsplit('/').next().filter(|n| !n.is_empty()).map(str::to_string)
                .or_else(|| site.root.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "files".to_string());
            return serve_zip(file_path, name, decoded, client, head_only).await;
        }

        let index = file_path.join("index.html");
        if let Ok(m) = tokio::fs::metadata(&index).await {
            if m.is_file() {
                return serve_file(req, &index, &m, head_only, client).await;
            }
        }

        return match directory_listing(&file_path, &decoded, site.allow_upload).await {
            Ok(html) => {
                let mut r = full_response(StatusCode::OK, html, head_only);
                r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
                r
            }
            Err(e) => {
                error!("Failed to list directory {}: {}", file_path.display(), e);
                text_response(StatusCode::INTERNAL_SERVER_ERROR, "Cannot list directory")
            }
        };
    }

    serve_file(req, &file_path, &metadata, head_only, client).await
}

/// Stores the body of a PUT request as a file. The file is written under a
/// temporary name and renamed when complete, so an interrupted upload never
/// leaves a truncated file behind.
async fn upload(req: Request<hyper::body::Incoming>, site: &Site, client: SocketAddr) -> Response<HttpBody> {
    if !site.allow_upload {
        let mut r = text_response(StatusCode::METHOD_NOT_ALLOWED, "Uploads are not allowed (start quick-serve with --upload)");
        r.headers_mut().insert(header::ALLOW, HeaderValue::from_static(site.allowed_methods()));
        return r;
    }

    let (decoded, path) = match resolve(req.uri().path(), &site.root, client) {
        Ok(p) => p,
        Err(response) => return response,
    };
    let name = match path.file_name() {
        Some(name) if !decoded.ends_with('/') => name.to_string_lossy().to_string(),
        _ => return text_response(StatusCode::BAD_REQUEST, "PUT needs a file name, e.g. /folder/file.bin"),
    };
    let parent = path.parent().unwrap_or(&site.root);
    if !parent.is_dir() {
        return text_response(StatusCode::CONFLICT, "The folder does not exist");
    }
    if path.is_dir() {
        return text_response(StatusCode::CONFLICT, "A folder has that name");
    }
    let existed = path.exists();

    let partial = parent.join(format!(".{}.part", name));
    let mut file = match tokio::fs::File::create(&partial).await {
        Ok(f) => f,
        Err(e) => {
            error!("Cannot create {}: {}", partial.display(), e);
            return text_response(StatusCode::FORBIDDEN, "Cannot write the file");
        }
    };

    let stats = stats::stats(&Protocol::Http);
    let expected = Some(content_length(req.headers())).filter(|n| *n > 0);
    let transfer = transfers::begin(Protocol::Http, client.ip(), &decoded, true, expected);
    let mut received: u64 = 0;
    let mut body = req.into_body();
    while let Some(frame) = body.frame().await {
        let data = match frame {
            Ok(frame) => match frame.into_data() {
                Ok(data) => data,
                Err(_) => continue, // trailers
            },
            Err(e) => {
                warn!("Upload of {} from {} interrupted after {}: {}", decoded, client.ip(), stats::human_bytes(received), e);
                drop(file);
                let _ = tokio::fs::remove_file(&partial).await;
                return text_response(StatusCode::BAD_REQUEST, "Upload interrupted");
            }
        };
        if let Err(e) = file.write_all(&data).await {
            error!("Cannot write {}: {}", partial.display(), e);
            drop(file);
            let _ = tokio::fs::remove_file(&partial).await;
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Cannot write the file");
        }
        received += data.len() as u64;
        stats.add_bytes_received(data.len() as u64);
        transfer.add(data.len() as u64);
    }

    let finished = async {
        file.flush().await?;
        drop(file);
        tokio::fs::rename(&partial, &path).await
    };
    if let Err(e) = finished.await {
        error!("Cannot save {}: {}", path.display(), e);
        let _ = tokio::fs::remove_file(&partial).await;
        return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Cannot write the file");
    }

    info!("{} uploaded {} ({})", client.ip(), decoded, stats::human_bytes(received));
    if existed {
        text_response(StatusCode::OK, "Replaced")
    } else {
        text_response(StatusCode::CREATED, "Created")
    }
}

async fn serve_file(
    req: &Request<hyper::body::Incoming>,
    path: &Path,
    metadata: &std::fs::Metadata,
    head_only: bool,
    client: SocketAddr,
) -> Response<HttpBody> {
    let file_len = metadata.len();

    let range = match req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()) {
        None => None,
        Some(header) => match parse_range(header, file_len) {
            RangeResult::Satisfiable(ranges) if ranges.len() > 1 => {
                return serve_ranges(req, path, metadata, &ranges, head_only, client).await;
            }
            RangeResult::Satisfiable(ranges) => ranges.first().copied(),
            RangeResult::Ignore => None,
            RangeResult::Unsatisfiable => {
                let mut r = text_response(StatusCode::RANGE_NOT_SATISFIABLE, "Range not satisfiable");
                if let Ok(v) = HeaderValue::from_str(&format!("bytes */{}", file_len)) {
                    r.headers_mut().insert(header::CONTENT_RANGE, v);
                }
                return r;
            }
        },
    };

    let (start, len, status) = match range {
        Some((start, end)) => (start, end - start + 1, StatusCode::PARTIAL_CONTENT),
        None => (0, file_len, StatusCode::OK),
    };

    let body: HttpBody = if head_only || len == 0 {
        empty_body()
    } else {
        let mut file = match tokio::fs::File::open(path).await {
            Ok(f) => f,
            Err(e) => {
                error!("Failed to open {}: {}", path.display(), e);
                return text_response(StatusCode::FORBIDDEN, "Cannot read file");
            }
        };
        if start > 0 {
            if let Err(e) = file.seek(SeekFrom::Start(start)).await {
                error!("Failed to seek {}: {}", path.display(), e);
                return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        }
        let name = percent_decode(req.uri().path()).unwrap_or_else(|| req.uri().path().to_string());
        let transfer = transfers::begin(Protocol::Http, client.ip(), &name, false, Some(len));
        FileBody::new(file, len, name, transfer).boxed()
    };

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, content_type(path))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::SERVER, concat!("quick-serve/", env!("CARGO_PKG_VERSION")));

    if let Some((start, end)) = range {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, file_len));
    }
    if let Ok(modified) = metadata.modified() {
        builder = builder.header(header::LAST_MODIFIED, http_date(modified));
    }

    builder.body(body).unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"))
}

/// Answers a request for several ranges of a file with a
/// `multipart/byteranges` body: one part per range, each with its own
/// `Content-Range`
async fn serve_ranges(
    req: &Request<hyper::body::Incoming>,
    path: &Path,
    metadata: &std::fs::Metadata,
    ranges: &[(u64, u64)],
    head_only: bool,
    client: SocketAddr,
) -> Response<HttpBody> {
    let file_len = metadata.len();
    let part_type = content_type(path);
    let boundary = format!(
        "quick-serve-{:x}",
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos()
    );
    let headers: Vec<Bytes> = ranges
        .iter()
        .map(|(start, end)| {
            Bytes::from(format!(
                "\r\n--{}\r\nContent-Type: {}\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
                boundary, part_type, start, end, file_len
            ))
        })
        .collect();
    let closing = Bytes::from(format!("\r\n--{}--\r\n", boundary));
    let data_len: u64 = ranges.iter().map(|(start, end)| end - start + 1).sum();
    let len = data_len + headers.iter().map(|h| h.len() as u64).sum::<u64>() + closing.len() as u64;

    let body = if head_only {
        empty_body()
    } else {
        let mut file = match tokio::fs::File::open(path).await {
            Ok(f) => f,
            Err(e) => {
                error!("Failed to open {}: {}", path.display(), e);
                return text_response(StatusCode::FORBIDDEN, "Cannot read file");
            }
        };
        let name = percent_decode(req.uri().path()).unwrap_or_else(|| req.uri().path().to_string());
        let transfer = transfers::begin(Protocol::Http, client.ip(), &name, false, Some(data_len));
        let ranges = ranges.to_vec();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tokio::spawn(async move {
            let stats = stats::stats(&Protocol::Http);
            let mut buf = vec![0u8; CHUNK_SIZE];
            let count = ranges.len();
            for ((start, end), header) in ranges.into_iter().zip(headers) {
                if tx.send(Ok(header)).await.is_err() {
                    return;
                }
                if let Err(e) = file.seek(SeekFrom::Start(start)).await {
                    let _ = tx.send(Err(e)).await;
                    return;
                }
                let mut remaining = end - start + 1;
                while remaining > 0 {
                    let want = (remaining as usize).min(CHUNK_SIZE);
                    let n = match file.read(&mut buf[..want]).await {
                        Ok(0) => {
                            let e = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "file shrank while being served");
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                        Ok(n) => n,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    };
                    if tx.send(Ok(Bytes::copy_from_slice(&buf[..n]))).await.is_err() {
                        warn!("Transfer of {} interrupted", name);
                        return;
                    }
                    remaining -= n as u64;
                    stats.add_bytes_sent(n as u64);
                    transfer.add(n as u64);
                }
            }
            if tx.send(Ok(closing)).await.is_ok() {
                stats.add_transfer();
                debug!("Finished sending {} ranges of {}", count, name);
            }
        });
        ChannelBody(rx).boxed()
    };

    let mut builder = Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, format!("multipart/byteranges; boundary={}", boundary))
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::SERVER, concat!("quick-serve/", env!("CARGO_PKG_VERSION")));
    if let Ok(modified) = metadata.modified() {
        builder = builder.header(header::LAST_MODIFIED, http_date(modified));
    }
    builder.body(body).unwrap_or_else(|_| text_response(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"))
}

////////////////////////////////////////////////////////////////////////
// Bodies
////////////////////////////////////////////////////////////////////////

fn empty_body() -> HttpBody {
    Full::new(Bytes::new()).map_err(|never| match never {}).boxed()
}

fn full_response(status: StatusCode, content: String, head_only: bool) -> Response<HttpBody> {
    let len = content.len();
    let body = if head_only { empty_body() } else {
        Full::new(Bytes::from(content)).map_err(|never| match never {}).boxed()
    };
    let mut r = Response::new(body);
    *r.status_mut() = status;
    r.headers_mut().insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    r
}

fn text_response(status: StatusCode, msg: &str) -> Response<HttpBody> {
    let mut r = full_response(status, format!("{}\n", msg), false);
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    r
}

/// Streams `remaining` bytes of a file to the client, recording progress in
/// the HTTP statistics.
struct FileBody {
    file: tokio::fs::File,
    remaining: u64,
    sent: u64,
    buf: Vec<u8>,
    name: String,
    stats: &'static ServerStats,
    transfer: TransferHandle,
}

impl FileBody {
    fn new(file: tokio::fs::File, len: u64, name: String, transfer: TransferHandle) -> Self {
        FileBody {
            file,
            remaining: len,
            sent: 0,
            buf: vec![0u8; CHUNK_SIZE],
            name,
            stats: stats::stats(&Protocol::Http),
            transfer,
        }
    }
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }

        let to_read = (this.remaining as usize).min(CHUNK_SIZE);
        let mut read_buf = ReadBuf::new(&mut this.buf[..to_read]);
        match Pin::new(&mut this.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let n = read_buf.filled().len();
                if n == 0 {
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "file shrank while being served",
                    ))));
                }
                let chunk = Bytes::copy_from_slice(read_buf.filled());
                this.remaining -= n as u64;
                this.sent += n as u64;
                this.stats.add_bytes_sent(n as u64);
                this.transfer.add(n as u64);
                if this.remaining == 0 {
                    this.stats.add_transfer();
                    debug!("Finished sending {} ({})", this.name, stats::human_bytes(this.sent));
                }
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

impl Drop for FileBody {
    fn drop(&mut self) {
        if self.remaining > 0 {
            warn!("Transfer of {} interrupted after {}", self.name, stats::human_bytes(self.sent));
        }
    }
}

////////////////////////////////////////////////////////////////////////
// Folders as zip files
////////////////////////////////////////////////////////////////////////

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
            // Uploads in progress
            if file_name.starts_with('.') && file_name.ends_with(".part") {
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

/// A body made of the chunks received on a channel
struct ChannelBody(tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>);

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        self.0.poll_recv(cx).map(|chunk| chunk.map(|r| r.map(Frame::data)))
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
async fn serve_zip(dir: PathBuf, name: String, url_path: String, client: SocketAddr, head_only: bool) -> Response<HttpBody> {
    let listing = { let dir = dir.clone(); tokio::task::spawn_blocking(move || zip_entries(&dir)).await };
    let entries = match listing {
        Ok(Ok(entries)) => entries,
        Ok(Err(e)) => {
            error!("Cannot list {}: {}", dir.display(), e);
            return text_response(StatusCode::INTERNAL_SERVER_ERROR, "Cannot read the folder");
        }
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

////////////////////////////////////////////////////////////////////////
// Helpers
////////////////////////////////////////////////////////////////////////

#[derive(Debug, PartialEq)]
enum RangeResult {
    /// Inclusive byte ranges, sorted, with overlapping and adjacent ones merged
    Satisfiable(Vec<(u64, u64)>),
    /// Malformed header: serve the whole file
    Ignore,
    Unsatisfiable,
}

/// More ranges than this in one request are not worth a multipart answer
const MAX_RANGES: usize = 64;

/// Parses a `Range` header: one range or more (`bytes=0-99`, `bytes=100-`,
/// `bytes=-100`, `bytes=0-99,200-299`)
fn parse_range(header: &str, len: u64) -> RangeResult {
    let Some(specs) = header.trim().strip_prefix("bytes=") else { return RangeResult::Ignore };
    let specs: Vec<&str> = specs.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    if specs.is_empty() || specs.len() > MAX_RANGES {
        return RangeResult::Ignore;
    }

    let mut ranges = Vec::new();
    for spec in specs {
        let Some((start, end)) = spec.split_once('-') else { return RangeResult::Ignore };
        let range = match (start.trim(), end.trim()) {
            ("", "") => return RangeResult::Ignore,
            ("", suffix) => match suffix.parse::<u64>() {
                Ok(0) => None,
                Ok(n) => Some((len.saturating_sub(n), len.saturating_sub(1))),
                Err(_) => return RangeResult::Ignore,
            },
            (start, "") => match start.parse::<u64>() {
                Ok(s) => Some((s, len.saturating_sub(1))),
                Err(_) => return RangeResult::Ignore,
            },
            (start, end) => match (start.parse::<u64>(), end.parse::<u64>()) {
                (Ok(s), Ok(e)) if s <= e => Some((s, e.min(len.saturating_sub(1)))),
                _ => return RangeResult::Ignore,
            },
        };
        // Ranges past the end are left out; the others are still served
        if let Some((start, end)) = range.filter(|(start, _)| len > 0 && *start < len) {
            ranges.push((start, end));
        }
    }
    if ranges.is_empty() {
        return RangeResult::Unsatisfiable;
    }

    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    RangeResult::Satisfiable(merged)
}

/// Decodes `%XX` sequences of a URL path. Returns `None` if the result is not
/// valid UTF-8 or an escape is malformed.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Encodes a path segment for use in a URL
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn http_date(t: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t)
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string()
}

/// Guesses the content type from the file extension
fn content_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "xml" => "application/xml",
        "txt" | "log" | "md" | "csv" | "sh" | "py" | "rs" | "c" | "h" | "cpp" | "hpp"
        | "yaml" | "yml" | "toml" | "ini" | "conf" | "cfg" | "dts" | "dtsi" => "text/plain; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "pdf" => "application/pdf",
        "wasm" => "application/wasm",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "xz" => "application/x-xz",
        "bz2" => "application/x-bzip2",
        "zst" => "application/zstd",
        "tar" => "application/x-tar",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

/// Upload button for directory listings: each file is sent with a PUT
const UPLOAD_HTML: &str = r#"<div class="upload">
  <label>Upload files<input id="upload" type="file" multiple hidden></label>
  <span id="status">or drop files on this page</span>
</div>
<script>
const statusLine = document.getElementById('status');
async function send(files) {
  files = [...files];
  for (const [i, f] of files.entries()) {
    statusLine.textContent = `Uploading ${f.name} (${i + 1}/${files.length})…`;
    const r = await fetch(encodeURIComponent(f.name), { method: 'PUT', body: f });
    if (!r.ok) { statusLine.textContent = `${f.name}: ${r.status} ${await r.text()}`; return; }
  }
  location.reload();
}
document.getElementById('upload').addEventListener('change', e => send(e.target.files));
addEventListener('dragover', e => { e.preventDefault(); document.body.classList.add('drag'); });
addEventListener('dragleave', () => document.body.classList.remove('drag'));
addEventListener('drop', e => { e.preventDefault(); document.body.classList.remove('drag'); send(e.dataTransfer.files); });
</script>
"#;

/// Renders an HTML index of a directory
async fn directory_listing(dir: &Path, url_path: &str, allow_upload: bool) -> std::io::Result<String> {
    let mut entries = Vec::new();
    let mut rd = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata().await.ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta.and_then(|m| m.modified().ok());
        entries.push((is_dir, name, size, modified));
    }
    // Directories first, then case-insensitive by name
    // Hide uploads in progress
    entries.retain(|(_, name, _, _)| !(name.starts_with('.') && name.ends_with(".part")));
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));

    let title = html_escape(url_path);
    let mut rows = String::new();
    if url_path != "/" {
        rows.push_str("<tr><td><a href=\"../\">../</a></td><td></td><td></td></tr>\n");
    }
    for (is_dir, name, size, modified) in &entries {
        let href = percent_encode(name) + if *is_dir { "/" } else { "" };
        let label = html_escape(name) + if *is_dir { "/" } else { "" };
        let size = if *is_dir { "—".to_string() } else { stats::human_bytes(*size) };
        let modified = modified
            .map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let class = if *is_dir { "dir" } else { "file" };
        rows.push_str(&format!(
            "<tr class=\"{class}\"><td><a href=\"{href}\">{label}</a></td><td class=\"num\">{size}</td><td>{modified}</td></tr>\n"
        ));
    }

    Ok(format!(r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Index of {title}</title>
<style>
  :root {{ color-scheme: light dark; --fg:#1f2328; --muted:#656d76; --bg:#fff; --row:#f6f8fa; --link:#0969da; }}
  @media (prefers-color-scheme: dark) {{ :root {{ --fg:#e6edf3; --muted:#8d96a0; --bg:#0d1117; --row:#161b22; --link:#4493f8; }} }}
  body {{ font: 14px/1.5 system-ui, sans-serif; margin: 2rem auto; max-width: 960px; padding: 0 1rem; color: var(--fg); background: var(--bg); }}
  h1 {{ font-size: 1.25rem; font-weight: 600; word-break: break-all; }}
  table {{ width: 100%; border-collapse: collapse; }}
  th {{ text-align: left; color: var(--muted); font-weight: 500; border-bottom: 1px solid var(--row); padding: .4rem .6rem; }}
  td {{ padding: .35rem .6rem; font-family: ui-monospace, monospace; }}
  tr:nth-child(even) td {{ background: var(--row); }}
  td.num {{ text-align: right; white-space: nowrap; }}
  a {{ color: var(--link); text-decoration: none; }}
  a:hover {{ text-decoration: underline; }}
  tr.dir a {{ font-weight: 600; }}
  footer {{ margin-top: 1.5rem; color: var(--muted); font-size: 12px; }}
  .actions a {{ display: inline-block; padding: .3rem .8rem; border: 1px solid var(--link); border-radius: 6px; font-size: 13px; }}
  .upload {{ margin-top: 1.25rem; display: flex; gap: .75rem; align-items: center; color: var(--muted); }}
  .upload label {{ padding: .4rem .9rem; border-radius: 6px; background: var(--link); color: #fff; cursor: pointer; }}
  body.drag {{ outline: 3px dashed var(--link); outline-offset: -10px; }}
</style>
</head>
<body>
<h1>Index of {title}</h1>
{zip}<table>
<thead><tr><th>Name</th><th style="text-align:right">Size</th><th>Modified</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
{upload}<footer>{count} entries · served by quick-serve {version}</footer>
</body>
</html>
"#, count = entries.len(), version = env!("CARGO_PKG_VERSION"), upload = if allow_upload { UPLOAD_HTML } else { "" },
    zip = if entries.is_empty() { "" } else { "<p class=\"actions\"><a href=\"?zip\" download>Download all as zip</a></p>\n" }))
}

////////////////////////////////////////////////////////////////////////
// Server
////////////////////////////////////////////////////////////////////////

/// Serves `config.path` over HTTP until `shutdown` resolves
pub async fn serve(config: ServeConfig, mut shutdown: Shutdown) -> QuickServeResult<()> {
    let addr = SocketAddr::new(config.bind_ip, config.port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| bind_error(&Protocol::Http, addr, config.port, e))?;
    info!("HTTP server listening on {}", addr);
    info!(
        "It is also a WebDAV share, to mount as a network drive ({})",
        if config.allow_upload { "read-write" } else { "read-only" }
    );
    stats::stats(&Protocol::Http).mark_running();

    let site = Arc::new(Site::new(config.path, config.allow_upload, config.auth.clone()));
    let mut connections = JoinSet::new();

    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, client)) => {
                    debug!("New HTTP connection from {}", client);
                    let site = site.clone();
                    connections.spawn(async move {
                        let service = service_fn(move |req| receive_request(req, site.clone(), client));
                        if let Err(err) = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await {
                            debug!("HTTP connection from {} ended with error: {}", client, err);
                        }
                    });
                }
                Err(e) => warn!("Failed to accept HTTP connection: {}", e),
            },
        }
        // Forget the connections that are done
        while connections.try_join_next().is_some() {}
    }

    // Close the connections still open
    connections.abort_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_range() {
        let ok = |r: &[(u64, u64)]| RangeResult::Satisfiable(r.to_vec());
        assert_eq!(parse_range("bytes=0-99", 1000), ok(&[(0, 99)]));
        assert_eq!(parse_range("bytes=100-", 1000), ok(&[(100, 999)]));
        assert_eq!(parse_range("bytes=-100", 1000), ok(&[(900, 999)]));
        assert_eq!(parse_range("bytes=-5000", 1000), ok(&[(0, 999)]));
        assert_eq!(parse_range("bytes=900-5000", 1000), ok(&[(900, 999)]));
        assert_eq!(parse_range("bytes=1000-", 1000), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1", 0), RangeResult::Unsatisfiable);
        // Several ranges: sorted, merged when they touch, those past the end left out
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), ok(&[(0, 1), (5, 6)]));
        assert_eq!(parse_range("bytes=500-599, 0-9", 1000), ok(&[(0, 9), (500, 599)]));
        assert_eq!(parse_range("bytes=0-9,10-19,15-30", 1000), ok(&[(0, 30)]));
        assert_eq!(parse_range("bytes=0-9,2000-", 1000), ok(&[(0, 9)]));
        assert_eq!(parse_range("bytes=2000-,3000-", 1000), RangeResult::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1,x", 1000), RangeResult::Ignore);
        assert_eq!(parse_range("items=0-1", 1000), RangeResult::Ignore);
        assert_eq!(parse_range("bytes=abc", 1000), RangeResult::Ignore);
        assert_eq!(parse_range("bytes=9-1", 1000), RangeResult::Ignore);
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("/a%20b.txt").as_deref(), Some("/a b.txt"));
        assert_eq!(percent_decode("/caf%C3%A9").as_deref(), Some("/café"));
        assert_eq!(percent_decode("/plain").as_deref(), Some("/plain"));
        assert_eq!(percent_decode("/bad%2"), None);
        assert_eq!(percent_decode("/bad%zz"), None);
        assert_eq!(percent_decode("/%FF"), None);
    }

    #[test]
    fn test_percent_encode_roundtrip() {
        for name in ["a b.txt", "café", "100%.bin", "x#y?z"] {
            assert_eq!(percent_decode(&percent_encode(name)).as_deref(), Some(name));
        }
        assert_eq!(percent_encode("image-1.2_final~.bin"), "image-1.2_final~.bin");
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("<a href=\"x\">&'"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
    }

    #[test]
    fn test_content_type() {
        assert_eq!(content_type(Path::new("index.HTML")), "text/html; charset=utf-8");
        assert_eq!(content_type(Path::new("rootfs.tar")), "application/x-tar");
        assert_eq!(content_type(Path::new("zImage")), "application/octet-stream");
    }

    #[tokio::test]
    async fn test_directory_listing_escapes_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("b<script>.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("A file.bin"), b"xy").unwrap();
        std::fs::create_dir(dir.path().join("zdir")).unwrap();

        let html = directory_listing(dir.path(), "/sub/", false).await.unwrap();
        assert!(html.contains("b&lt;script&gt;.txt"));
        assert!(!html.contains("b<script>"));
        assert!(html.contains("href=\"A%20file.bin\""));
        assert!(html.contains("href=\"../\""));
        // Directories are listed before files
        assert!(html.find("zdir/").unwrap() < html.find("A file.bin").unwrap());
    }

    #[test]
    fn test_base64_decode() {
        assert_eq!(base64_decode("dXNlcjpwYXNz").unwrap(), b"user:pass");
        assert_eq!(base64_decode("YQ==").unwrap(), b"a");
        assert_eq!(base64_decode("YWI=").unwrap(), b"ab");
        assert_eq!(base64_decode("YWJj").unwrap(), b"abc");
        assert_eq!(base64_decode("").unwrap(), b"");
        assert!(base64_decode("a").is_none());
        assert!(base64_decode("ab!c").is_none());
    }
}
