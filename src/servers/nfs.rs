//! NFSv3 server: the folder as a network file system, e.g. a board's root
//! file system (`nfsroot=`), or a folder to mount on another machine.
//!
//! Over TCP, with the mount protocol on the same port and no portmapper, so
//! clients are told the port: `mount -o vers=3,tcp,port=P,mountport=P,nolock`.
//! Read-only unless uploads are allowed. Symbolic links are shown to clients
//! as links, never followed here, so nothing outside the folder is reachable.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bytes::Bytes;
use log::{debug, info, warn};
use nfs3_server::nfs3_types::nfs3::{
    createverf3, fattr3, filename3, ftype3, nfspath3, nfsstat3, nfstime3, sattr3, set_atime, set_mtime, set_size3,
    specdata3, stable_how,
};
use nfs3_server::tcp::{NFSTcp, Builder};
use nfs3_server::vfs::{DirEntryPlus, FileHandleU64, NextResult, NfsFileSystem, NfsReadFileSystem, ReadDirPlusIterator, VFSCapabilities};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};

use super::server::{bind_error, Protocol, ServeConfig, Shutdown};
use crate::servers::stats;
use crate::{QuickServeError, QuickServeResult};

pub async fn serve(config: ServeConfig, shutdown: Shutdown) -> QuickServeResult<()> {
    let addr = SocketAddr::new(config.bind_ip, config.port);
    let fs = Mirror::new(config.path.clone(), config.allow_upload);
    let mut listener = Builder::new()
        .filesystem(fs)
        .bind(addr)
        .await
        .map_err(|e| bind_error(&Protocol::Nfs, addr, config.port, e))?;

    let (mounts_tx, mut mounts) = tokio::sync::mpsc::channel(8);
    listener.set_mount_listener(mounts_tx);

    info!("NFS server listening on {}", addr);
    let host = if config.bind_ip.is_unspecified() { "<this-ip>".to_string() } else { config.bind_ip.to_string() };
    info!("Mount it with: {}", mount_command(&host, config.port));
    stats::stats(&Protocol::Nfs).mark_running();

    let serving = listener.handle_forever();
    tokio::pin!(serving);
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            result = &mut serving => {
                return result.map_err(|e| QuickServeError::Network(format!("NFS server error: {}", e)));
            }
            _ = &mut shutdown => {
                debug!("Gracefully terminating the NFS server");
                return Ok(());
            }
            Some(mounted) = mounts.recv() => {
                if mounted {
                    info!("A client mounted the folder");
                } else {
                    info!("A client unmounted the folder");
                }
            }
        }
    }
}

/// How a Linux client mounts the folder: there is no portmapper to ask for
/// the ports, so they are given
pub fn mount_command(host: &str, port: u16) -> String {
    format!("sudo mount -t nfs -o vers=3,tcp,port={port},mountport={port},nolock {host}:/ /mnt", port = port, host = host)
}

/// The served folder, as NFS sees it: every file and folder gets an id, the
/// handle clients use from then on
struct Mirror {
    root: PathBuf,
    writable: bool,
    ids: Mutex<Ids>,
}

/// Paths (relative to the root) by id, and back. Id 1 is the root; 0 is
/// reserved by NFS.
#[derive(Default)]
struct Ids {
    paths: Vec<PathBuf>,
    by_path: HashMap<PathBuf, u64>,
}

impl Ids {
    fn id_of(&mut self, relative: &Path) -> u64 {
        if let Some(id) = self.by_path.get(relative) {
            return *id;
        }
        self.paths.push(relative.to_path_buf());
        let id = self.paths.len() as u64;
        self.by_path.insert(relative.to_path_buf(), id);
        id
    }

    fn path_of(&self, id: u64) -> Option<&PathBuf> {
        id.checked_sub(1).and_then(|i| self.paths.get(i as usize))
    }

    /// After a rename: what was under `from` is now under `to`
    fn moved(&mut self, from: &Path, to: &Path) {
        for (i, path) in self.paths.iter_mut().enumerate() {
            if let Ok(rest) = path.strip_prefix(from) {
                let new = if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) };
                self.by_path.remove(path);
                self.by_path.insert(new.clone(), i as u64 + 1);
                *path = new;
            }
        }
    }
}

impl Mirror {
    fn new(root: PathBuf, writable: bool) -> Mirror {
        let mut ids = Ids::default();
        ids.id_of(Path::new(""));
        Mirror { root, writable, ids: Mutex::new(ids) }
    }

    fn relative(&self, id: &FileHandleU64) -> Result<PathBuf, nfsstat3> {
        let ids = self.ids.lock().map_err(|_| nfsstat3::NFS3ERR_SERVERFAULT)?;
        ids.path_of(id.as_u64()).cloned().ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn id_of(&self, relative: &Path) -> Result<FileHandleU64, nfsstat3> {
        let mut ids = self.ids.lock().map_err(|_| nfsstat3::NFS3ERR_SERVERFAULT)?;
        Ok(FileHandleU64::new(ids.id_of(relative)))
    }

    /// The folder `id` stands for, which must still be a folder
    async fn folder(&self, id: &FileHandleU64) -> Result<PathBuf, nfsstat3> {
        let relative = self.relative(id)?;
        let meta = tokio::fs::symlink_metadata(self.root.join(&relative)).await.map_err(io_error)?;
        if !meta.is_dir() {
            return Err(nfsstat3::NFS3ERR_NOTDIR);
        }
        Ok(relative)
    }

    /// `name` in the folder `dir`, for the write operations
    async fn entry(&self, dir: &FileHandleU64, name: &filename3<'_>) -> Result<PathBuf, nfsstat3> {
        self.check_writable()?;
        let folder = self.folder(dir).await?;
        Ok(folder.join(plain_name(name)?))
    }

    fn check_writable(&self) -> Result<(), nfsstat3> {
        if self.writable {
            Ok(())
        } else {
            Err(nfsstat3::NFS3ERR_ROFS)
        }
    }

    async fn attributes(&self, relative: &Path) -> Result<fattr3, nfsstat3> {
        let meta = tokio::fs::symlink_metadata(self.root.join(relative)).await.map_err(io_error)?;
        Ok(to_fattr3(self.id_of(relative)?.as_u64(), &meta))
    }

    async fn apply(&self, relative: &Path, attr: &sattr3) -> Result<(), nfsstat3> {
        let path = self.root.join(relative);
        if let set_size3::Some(size) = attr.size {
            let file = tokio::fs::OpenOptions::new().write(true).open(&path).await.map_err(io_error)?;
            file.set_len(size).await.map_err(io_error)?;
        }
        #[cfg(unix)]
        if let nfs3_server::nfs3_types::nfs3::set_mode3::Some(mode) = attr.mode {
            use std::os::unix::fs::PermissionsExt;
            // Keep it writable by us, or we could not serve it anymore
            let mode = (mode | 0o600) & 0o7777;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).await.map_err(io_error)?;
        }
        #[cfg(not(unix))]
        let _ = &attr.mode;

        let when = |t: nfstime3| std::time::UNIX_EPOCH + std::time::Duration::new(t.seconds as u64, t.nseconds);
        let mut times = std::fs::FileTimes::new();
        let mut change = false;
        match attr.atime {
            set_atime::SET_TO_SERVER_TIME => (times, change) = (times.set_accessed(std::time::SystemTime::now()), true),
            set_atime::SET_TO_CLIENT_TIME(t) => (times, change) = (times.set_accessed(when(t)), true),
            set_atime::DONT_CHANGE => {}
        }
        match attr.mtime {
            set_mtime::SET_TO_SERVER_TIME => (times, change) = (times.set_modified(std::time::SystemTime::now()), true),
            set_mtime::SET_TO_CLIENT_TIME(t) => (times, change) = (times.set_modified(when(t)), true),
            set_mtime::DONT_CHANGE => {}
        }
        if change {
            // Folders cannot be opened for writing everywhere: best effort
            let set = std::fs::File::options().write(true).open(&path).or_else(|_| std::fs::File::open(&path)).and_then(|f| f.set_times(times));
            if let Err(e) = set {
                debug!("Cannot set the times of {}: {}", path.display(), e);
            }
        }
        Ok(())
    }
}

impl NfsReadFileSystem for Mirror {
    type Handle = FileHandleU64;

    fn root_dir(&self) -> FileHandleU64 {
        FileHandleU64::new(1)
    }

    async fn lookup(&self, dir: &FileHandleU64, name: &filename3<'_>) -> Result<FileHandleU64, nfsstat3> {
        let folder = self.folder(dir).await?;
        let relative = match name.as_ref() {
            b"." => folder,
            b".." => folder.parent().map(Path::to_path_buf).unwrap_or_default(),
            _ => folder.join(plain_name(name)?),
        };
        tokio::fs::symlink_metadata(self.root.join(&relative)).await.map_err(io_error)?;
        self.id_of(&relative)
    }

    async fn getattr(&self, id: &FileHandleU64) -> Result<fattr3, nfsstat3> {
        let relative = self.relative(id)?;
        self.attributes(&relative).await
    }

    async fn read(&self, id: &FileHandleU64, offset: u64, count: u32) -> Result<(Bytes, bool), nfsstat3> {
        let relative = self.relative(id)?;
        let path = self.root.join(&relative);
        let meta = tokio::fs::symlink_metadata(&path).await.map_err(io_error)?;
        if meta.is_dir() {
            return Err(nfsstat3::NFS3ERR_ISDIR);
        }
        if !meta.is_file() {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }

        let len = meta.len();
        let mut data = Vec::new();
        if offset < len && count > 0 {
            let mut file = tokio::fs::File::open(&path).await.map_err(io_error)?;
            file.seek(SeekFrom::Start(offset)).await.map_err(io_error)?;
            let want = u64::from(count).min(len - offset);
            file.take(want).read_to_end(&mut data).await.map_err(io_error)?;
        }
        let eof = offset + data.len() as u64 >= len;

        let stats = stats::stats(&Protocol::Nfs);
        stats.add_bytes_sent(data.len() as u64);
        if eof && !data.is_empty() {
            stats.add_transfer();
            info!("Read {} ({})", shown(&relative), stats::human_bytes(len));
        }
        Ok((data.into(), eof))
    }

    async fn readdirplus(&self, dir: &FileHandleU64, cookie: u64) -> Result<impl ReadDirPlusIterator<FileHandleU64>, nfsstat3> {
        let folder = self.folder(dir).await?;
        let mut names = Vec::new();
        let mut read_dir = tokio::fs::read_dir(self.root.join(&folder)).await.map_err(io_error)?;
        while let Some(entry) = read_dir.next_entry().await.map_err(io_error)? {
            names.push(entry.file_name());
        }
        // The cookie is a position in this order
        names.sort();

        let mut entries = Vec::new();
        for (i, name) in names.into_iter().enumerate().skip(cookie as usize) {
            let relative = folder.join(&name);
            let Ok(attributes) = self.attributes(&relative).await else { continue };
            entries.push(DirEntryPlus {
                fileid: attributes.fileid,
                name: filename3::from(os_bytes(&name)),
                cookie: i as u64 + 1,
                name_handle: Some(FileHandleU64::new(attributes.fileid)),
                name_attributes: Some(attributes),
            });
        }
        Ok(Listing(entries.into_iter()))
    }

    async fn readlink(&self, id: &FileHandleU64) -> Result<nfspath3<'_>, nfsstat3> {
        let relative = self.relative(id)?;
        let target = tokio::fs::read_link(self.root.join(relative)).await.map_err(io_error)?;
        Ok(nfspath3::from(os_bytes(target.as_os_str())))
    }
}

impl NfsFileSystem for Mirror {
    fn capabilities(&self) -> VFSCapabilities {
        if self.writable { VFSCapabilities::ReadWrite } else { VFSCapabilities::ReadOnly }
    }

    async fn setattr(&self, id: &FileHandleU64, attr: sattr3) -> Result<fattr3, nfsstat3> {
        self.check_writable()?;
        let relative = self.relative(id)?;
        self.apply(&relative, &attr).await?;
        self.attributes(&relative).await
    }

    async fn write(&self, id: &FileHandleU64, offset: u64, data: Bytes, stable: stable_how) -> Result<(fattr3, stable_how), nfsstat3> {
        self.check_writable()?;
        let relative = self.relative(id)?;
        let path = self.root.join(&relative);
        if !tokio::fs::symlink_metadata(&path).await.map_err(io_error)?.is_file() {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        let mut file = tokio::fs::OpenOptions::new().write(true).open(&path).await.map_err(io_error)?;
        file.seek(SeekFrom::Start(offset)).await.map_err(io_error)?;
        file.write_all(&data).await.map_err(io_error)?;
        file.flush().await.map_err(io_error)?;
        if stable != stable_how::UNSTABLE {
            file.sync_data().await.map_err(io_error)?;
        }
        stats::stats(&Protocol::Nfs).add_bytes_received(data.len() as u64);
        Ok((self.attributes(&relative).await?, stable))
    }

    async fn create(&self, dir: &FileHandleU64, name: &filename3<'_>, attr: sattr3) -> Result<(FileHandleU64, fattr3), nfsstat3> {
        let relative = self.entry(dir, name).await?;
        tokio::fs::OpenOptions::new().write(true).create(true).truncate(false).open(self.root.join(&relative)).await.map_err(io_error)?;
        self.apply(&relative, &attr).await?;
        created(&relative);
        Ok((self.id_of(&relative)?, self.attributes(&relative).await?))
    }

    async fn create_exclusive(&self, dir: &FileHandleU64, name: &filename3<'_>, _verifier: createverf3) -> Result<FileHandleU64, nfsstat3> {
        let relative = self.entry(dir, name).await?;
        tokio::fs::OpenOptions::new().write(true).create_new(true).open(self.root.join(&relative)).await.map_err(io_error)?;
        created(&relative);
        self.id_of(&relative)
    }

    async fn mkdir(&self, dir: &FileHandleU64, name: &filename3<'_>, attr: sattr3) -> Result<(FileHandleU64, fattr3), nfsstat3> {
        let relative = self.entry(dir, name).await?;
        tokio::fs::create_dir(self.root.join(&relative)).await.map_err(io_error)?;
        self.apply(&relative, &sattr3 { size: set_size3::None, ..attr }).await?;
        info!("Created the folder {}", shown(&relative));
        Ok((self.id_of(&relative)?, self.attributes(&relative).await?))
    }

    async fn remove(&self, dir: &FileHandleU64, name: &filename3<'_>) -> Result<(), nfsstat3> {
        let relative = self.entry(dir, name).await?;
        let path = self.root.join(&relative);
        let meta = tokio::fs::symlink_metadata(&path).await.map_err(io_error)?;
        if meta.is_dir() {
            tokio::fs::remove_dir(&path).await.map_err(io_error)?;
        } else {
            tokio::fs::remove_file(&path).await.map_err(io_error)?;
        }
        info!("Removed {}", shown(&relative));
        Ok(())
    }

    async fn rename<'a>(&self, from_dir: &FileHandleU64, from_name: &filename3<'a>, to_dir: &FileHandleU64, to_name: &filename3<'a>) -> Result<(), nfsstat3> {
        let from = self.entry(from_dir, from_name).await?;
        let to = self.entry(to_dir, to_name).await?;
        if from == to {
            return Ok(());
        }
        tokio::fs::rename(self.root.join(&from), self.root.join(&to)).await.map_err(io_error)?;
        if let Ok(mut ids) = self.ids.lock() {
            ids.moved(&from, &to);
        }
        info!("Renamed {} to {}", shown(&from), shown(&to));
        Ok(())
    }

    async fn symlink<'a>(&self, dir: &FileHandleU64, name: &filename3<'a>, target: &nfspath3<'a>, _attr: &sattr3) -> Result<(FileHandleU64, fattr3), nfsstat3> {
        let relative = self.entry(dir, name).await?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let target = std::ffi::OsStr::from_bytes(target.as_ref()).to_os_string();
            tokio::fs::symlink(target, self.root.join(&relative)).await.map_err(io_error)?;
            Ok((self.id_of(&relative)?, self.attributes(&relative).await?))
        }
        #[cfg(not(unix))]
        {
            let _ = (relative, target);
            Err(nfsstat3::NFS3ERR_NOTSUPP)
        }
    }

    async fn commit(&self, id: &FileHandleU64, _offset: u64, _count: u32) -> Result<(), nfsstat3> {
        self.check_writable()?;
        let relative = self.relative(id)?;
        let path = self.root.join(&relative);
        if tokio::fs::symlink_metadata(&path).await.map_err(io_error)?.is_file() {
            let file = tokio::fs::OpenOptions::new().write(true).open(&path).await.map_err(io_error)?;
            file.sync_all().await.map_err(io_error)?;
        }
        Ok(())
    }
}

/// A path in the folder as clients see it: `/a/b`, on Windows too
fn shown(relative: &Path) -> String {
    let path: String = relative.components().map(|c| format!("/{}", c.as_os_str().to_string_lossy())).collect();
    if path.is_empty() { "/".to_string() } else { path }
}

fn created(relative: &Path) {
    stats::stats(&Protocol::Nfs).add_transfer();
    info!("Created {}", shown(relative));
}

/// The entries of a folder, from a cookie on
struct Listing(std::vec::IntoIter<DirEntryPlus<FileHandleU64>>);

impl ReadDirPlusIterator<FileHandleU64> for Listing {
    async fn next(&mut self) -> NextResult<DirEntryPlus<FileHandleU64>> {
        match self.0.next() {
            Some(entry) => NextResult::Ok(entry),
            None => NextResult::Eof,
        }
    }
}

/// A name within a folder: not a path, nor `.` or `..`
fn plain_name(name: &filename3<'_>) -> Result<PathBuf, nfsstat3> {
    let bytes = name.as_ref();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') || bytes.contains(&0) {
        return Err(nfsstat3::NFS3ERR_INVAL);
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let name = std::str::from_utf8(bytes).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        if name.contains(['\\', ':']) {
            return Err(nfsstat3::NFS3ERR_INVAL);
        }
        Ok(PathBuf::from(name))
    }
}

fn os_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn to_fattr3(fileid: u64, meta: &std::fs::Metadata) -> fattr3 {
    let time = |t: std::io::Result<std::time::SystemTime>| t.ok().and_then(|t| nfstime3::try_from(t).ok()).unwrap_or_default();
    let size = meta.len();

    #[cfg(unix)]
    let (type_, mode, nlink, uid, gid, rdev, ctime) = {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let ft = meta.file_type();
        let type_ = if ft.is_dir() {
            ftype3::NF3DIR
        } else if ft.is_symlink() {
            ftype3::NF3LNK
        } else if ft.is_block_device() {
            ftype3::NF3BLK
        } else if ft.is_char_device() {
            ftype3::NF3CHR
        } else if ft.is_fifo() {
            ftype3::NF3FIFO
        } else if ft.is_socket() {
            ftype3::NF3SOCK
        } else {
            ftype3::NF3REG
        };
        let rdev = specdata3 { specdata1: ((meta.rdev() >> 8) & 0xfff) as u32, specdata2: (meta.rdev() & 0xff) as u32 };
        let ctime = nfstime3 { seconds: meta.ctime() as u32, nseconds: meta.ctime_nsec() as u32 };
        (type_, meta.mode() & 0o7777, meta.nlink() as u32, meta.uid(), meta.gid(), rdev, ctime)
    };
    #[cfg(not(unix))]
    let (type_, mode, nlink, uid, gid, rdev, ctime) = {
        let ft = meta.file_type();
        let (type_, mode) = if ft.is_dir() {
            (ftype3::NF3DIR, 0o755)
        } else if ft.is_symlink() {
            (ftype3::NF3LNK, 0o777)
        } else if meta.permissions().readonly() {
            (ftype3::NF3REG, 0o444)
        } else {
            (ftype3::NF3REG, 0o644)
        };
        (type_, mode, 1, 0, 0, specdata3::default(), time(meta.modified()))
    };

    fattr3 {
        type_,
        mode,
        nlink,
        uid,
        gid,
        size,
        used: size,
        rdev,
        fsid: 0,
        fileid,
        atime: time(meta.accessed()),
        mtime: time(meta.modified()),
        ctime,
    }
}

fn io_error(e: std::io::Error) -> nfsstat3 {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::NotFound => nfsstat3::NFS3ERR_NOENT,
        ErrorKind::PermissionDenied => nfsstat3::NFS3ERR_ACCES,
        ErrorKind::AlreadyExists => nfsstat3::NFS3ERR_EXIST,
        ErrorKind::IsADirectory => nfsstat3::NFS3ERR_ISDIR,
        ErrorKind::NotADirectory => nfsstat3::NFS3ERR_NOTDIR,
        ErrorKind::DirectoryNotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        ErrorKind::ReadOnlyFilesystem => nfsstat3::NFS3ERR_ROFS,
        ErrorKind::StorageFull => nfsstat3::NFS3ERR_NOSPC,
        ErrorKind::InvalidFilename => nfsstat3::NFS3ERR_NAMETOOLONG,
        ErrorKind::CrossesDevices => nfsstat3::NFS3ERR_XDEV,
        _ => {
            warn!("NFS: {}", e);
            nfsstat3::NFS3ERR_IO
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ids_follow_renames() {
        let mut ids = Ids::default();
        assert_eq!(ids.id_of(Path::new("")), 1);
        let dir = ids.id_of(Path::new("a"));
        let file = ids.id_of(Path::new("a/f.txt"));
        let other = ids.id_of(Path::new("ab"));
        assert_eq!(ids.id_of(Path::new("a/f.txt")), file, "the same path keeps its id");

        ids.moved(Path::new("a"), Path::new("b"));
        assert_eq!(ids.path_of(dir).unwrap(), Path::new("b"));
        assert_eq!(ids.path_of(file).unwrap(), Path::new("b/f.txt"));
        assert_eq!(ids.path_of(other).unwrap(), Path::new("ab"), "only what was under a/ moved");
        assert_eq!(ids.id_of(Path::new("b/f.txt")), file);
        assert_eq!(ids.path_of(0), None);
    }

    #[test]
    fn test_paths_are_shown_with_slashes() {
        assert_eq!(shown(Path::new("")), "/");
        assert_eq!(shown(&Path::new("logs").join("boot.log")), "/logs/boot.log");
    }

    #[test]
    fn test_names_cannot_leave_the_folder() {
        for bad in [&b""[..], b".", b"..", b"a/b", b"../etc", b"a\0b"] {
            assert!(plain_name(&filename3::from(bad)).is_err(), "{:?}", bad);
        }
        assert_eq!(plain_name(&filename3::from(&b"zImage"[..])).unwrap(), PathBuf::from("zImage"));
    }
}
