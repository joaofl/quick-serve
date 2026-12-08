//! NFS: mounting, reading, listing and writing, with a real NFSv3 client
//! (nfs3_client), as a board or a Linux machine would

use std::time::Duration;

use nfs3_client::nfs3_types::nfs3::{
    self, cookie3, cookieverf3, createhow3, diropargs3, filename3, ftype3, nfs_fh3, nfsstat3, sattr3, stable_how, Nfs3Option, Nfs3Result,
};
use nfs3_client::nfs3_types::rpc::{auth_unix, opaque_auth};
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::tokio::{TokioConnector, TokioIo};
use nfs3_client::{Nfs3Connection, Nfs3ConnectionBuilder};

use crate::harness::{arg, free_tcp_port, Fixture, Server};

type Connection = Nfs3Connection<TokioIo<tokio::net::TcpStream>>;

fn start(fixture: &Fixture, extra: &[&str]) -> (Server, u16) {
    let port = free_tcp_port();
    let mut args = vec![arg("nfs", port)];
    args.extend(extra.iter().map(|a| a.to_string()));
    (Server::start(fixture.path(), &args), port)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

/// Mounts the folder, the way `mount -o port=P,mountport=P` does: no portmapper
async fn mount(port: u16) -> Connection {
    let user = auth_unix::new(1000, b"e2e", 1000, 1000, vec![]).unwrap();
    Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/")
        .mount_port(port)
        .nfs3_port(port)
        .connect_from_privileged_port(false)
        .credential(opaque_auth::auth_unix(&user).unwrap())
        .mount()
        .await
        .expect("cannot mount")
}

fn name(n: &str) -> filename3<'_> {
    filename3(Opaque::borrowed(n.as_bytes()))
}

fn at<'a>(dir: &nfs_fh3, n: &'a str) -> diropargs3<'a> {
    diropargs3 { dir: dir.clone(), name: name(n) }
}

async fn lookup(c: &mut Connection, dir: &nfs_fh3, n: &str) -> Result<(nfs_fh3, ftype3), nfsstat3> {
    match c.lookup(&nfs3::LOOKUP3args { what: at(dir, n) }).await.unwrap() {
        Nfs3Result::Ok(ok) => {
            let Nfs3Option::Some(attr) = ok.obj_attributes else { panic!("no attributes for {}", n) };
            Ok((ok.object, attr.type_))
        }
        Nfs3Result::Err((code, _)) => Err(code),
    }
}

async fn read_all(c: &mut Connection, file: &nfs_fh3) -> Result<Vec<u8>, nfsstat3> {
    let mut data = Vec::new();
    loop {
        let args = nfs3::READ3args { file: file.clone(), offset: data.len() as u64, count: 128 * 1024 };
        match c.read(&args).await.unwrap() {
            Nfs3Result::Ok(ok) => {
                data.extend_from_slice(&ok.data);
                if ok.eof {
                    return Ok(data);
                }
            }
            Nfs3Result::Err((code, _)) => return Err(code),
        }
    }
}

async fn list(c: &mut Connection, dir: &nfs_fh3) -> Vec<String> {
    let mut names = Vec::new();
    let mut cookie = cookie3::default();
    loop {
        let args = nfs3::READDIRPLUS3args { dir: dir.clone(), cookie, cookieverf: cookieverf3::default(), dircount: 512, maxcount: 4096 };
        let ok = c.readdirplus(&args).await.unwrap().unwrap();
        let entries = ok.reply.entries.into_inner();
        for e in &entries {
            names.push(String::from_utf8_lossy(&e.name.0).into_owned());
            cookie = e.cookie;
        }
        if ok.reply.eof {
            names.sort();
            return names;
        }
    }
}

async fn create(c: &mut Connection, dir: &nfs_fh3, n: &str) -> Result<nfs_fh3, nfsstat3> {
    let args = nfs3::CREATE3args { where_: at(dir, n), how: createhow3::UNCHECKED(sattr3::default()) };
    match c.create(&args).await.unwrap() {
        Nfs3Result::Ok(ok) => match ok.obj {
            Nfs3Option::Some(fh) => Ok(fh),
            Nfs3Option::None => Ok(lookup(c, dir, n).await?.0),
        },
        Nfs3Result::Err((code, _)) => Err(code),
    }
}

#[test]
fn reads_and_lists_the_folder() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture, &[]);
    server.wait_for("mountport=", Duration::from_secs(5));

    runtime().block_on(async {
        let mut c = mount(port).await;
        let root = c.root_nfs_fh3();
        assert_eq!(list(&mut c, &root).await, ["data.bin", "exact.bin", "small.txt", "sub dir"]);

        let (file, kind) = lookup(&mut c, &root, "data.bin").await.unwrap();
        assert_eq!(kind, ftype3::NF3REG);
        assert!(read_all(&mut c, &file).await.unwrap() == fixture.read("data.bin"), "data.bin differs");

        let (dir, kind) = lookup(&mut c, &root, "sub dir").await.unwrap();
        assert_eq!(kind, ftype3::NF3DIR);
        assert_eq!(list(&mut c, &dir).await, ["nested file.bin"]);
        let (nested, _) = lookup(&mut c, &dir, "nested file.bin").await.unwrap();
        assert!(read_all(&mut c, &nested).await.unwrap() == fixture.read("sub dir/nested file.bin"));

        // `..` of the root is the root: there is no way out
        let (up, _) = lookup(&mut c, &root, "..").await.unwrap();
        assert_eq!(list(&mut c, &up).await, list(&mut c, &root).await);
        assert_eq!(lookup(&mut c, &root, "missing").await.unwrap_err(), nfsstat3::NFS3ERR_NOENT);
        c.unmount().await.unwrap();
    });
    server.wait_for("Read /data.bin (3.0 MiB)", Duration::from_secs(5));
    server.wait_for("A client mounted the folder", Duration::from_secs(5));
}

#[test]
fn refuses_writes_by_default() {
    let fixture = Fixture::new();
    let (_server, port) = start(&fixture, &[]);

    runtime().block_on(async {
        let mut c = mount(port).await;
        let root = c.root_nfs_fh3();
        assert_eq!(create(&mut c, &root, "new.txt").await.unwrap_err(), nfsstat3::NFS3ERR_ROFS);
        let remove = c.remove(&nfs3::REMOVE3args { object: at(&root, "small.txt") }).await.unwrap();
        assert!(matches!(remove, Nfs3Result::Err((nfsstat3::NFS3ERR_ROFS, _))));
    });
    assert!(!fixture.path().join("new.txt").exists());
    assert!(fixture.path().join("small.txt").exists());
}

#[test]
fn accepts_writes_when_allowed() {
    let fixture = Fixture::new();
    let (mut server, port) = start(&fixture, &["--upload"]);
    let content = crate::harness::test_data(300_000, 9);

    runtime().block_on(async {
        let mut c = mount(port).await;
        let root = c.root_nfs_fh3();

        // A file, written in pieces, then committed
        let file = create(&mut c, &root, "log.bin").await.unwrap();
        for (i, chunk) in content.chunks(64 * 1024).enumerate() {
            let args = nfs3::WRITE3args {
                file: file.clone(),
                offset: (i * 64 * 1024) as u64,
                count: chunk.len() as u32,
                stable: stable_how::UNSTABLE,
                data: Opaque::borrowed(chunk),
            };
            c.write(&args).await.unwrap().unwrap();
        }
        c.commit(&nfs3::COMMIT3args { file: file.clone(), offset: 0, count: 0 }).await.unwrap().unwrap();

        // A folder, a rename into it, and a removal
        let mkdir = nfs3::MKDIR3args { where_: at(&root, "logs"), attributes: sattr3::default() };
        c.mkdir(&mkdir).await.unwrap().unwrap();
        let (logs, _) = lookup(&mut c, &root, "logs").await.unwrap();
        let rename = nfs3::RENAME3args { from: at(&root, "log.bin"), to: at(&logs, "boot.log") };
        c.rename(&rename).await.unwrap().unwrap();
        // The handle still works after the rename
        assert!(read_all(&mut c, &file).await.unwrap() == content);
        c.remove(&nfs3::REMOVE3args { object: at(&root, "small.txt") }).await.unwrap().unwrap();

        // Names cannot climb out of the folder
        assert_eq!(create(&mut c, &root, "../escape.txt").await.unwrap_err(), nfsstat3::NFS3ERR_INVAL);
    });

    assert!(fixture.read("logs/boot.log") == content, "the file differs on disk");
    assert!(!fixture.path().join("small.txt").exists());
    assert!(!fixture.path().parent().unwrap().join("escape.txt").exists());
    server.wait_for("Renamed /log.bin to /logs/boot.log", Duration::from_secs(5));
}

#[cfg(unix)]
#[test]
fn shows_symlinks_without_following_them() {
    let fixture = Fixture::new();
    std::os::unix::fs::symlink("/etc", fixture.path().join("etc")).unwrap();
    std::os::unix::fs::symlink("small.txt", fixture.path().join("link.txt")).unwrap();
    let (_server, port) = start(&fixture, &[]);

    runtime().block_on(async {
        let mut c = mount(port).await;
        let root = c.root_nfs_fh3();

        // The client sees links, and resolves them itself
        let (etc, kind) = lookup(&mut c, &root, "etc").await.unwrap();
        assert_eq!(kind, ftype3::NF3LNK);
        let target = c.readlink(&nfs3::READLINK3args { symlink: etc.clone() }).await.unwrap().unwrap();
        assert_eq!(&target.data.0[..], b"/etc");

        // The server never goes through them
        assert_eq!(lookup(&mut c, &etc, "passwd").await.unwrap_err(), nfsstat3::NFS3ERR_NOTDIR);
        let (link, _) = lookup(&mut c, &root, "link.txt").await.unwrap();
        assert_eq!(read_all(&mut c, &link).await.unwrap_err(), nfsstat3::NFS3ERR_INVAL);
    });
}
