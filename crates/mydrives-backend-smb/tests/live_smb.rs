//! Live SMB tests against a real server.
//!
//! Skipped unless `MYDRIVES_SMB_HOST` is set, so `cargo test` stays green on a
//! machine with no NAS. Point them at any SMB2+ server:
//!
//! ```sh
//! MYDRIVES_SMB_HOST=127.0.0.1 MYDRIVES_SMB_PORT=4455 \
//! MYDRIVES_SMB_SHARE=data MYDRIVES_SMB_USER=mdtest MYDRIVES_SMB_PASS=mdpass \
//!   cargo test -p mydrives-backend-smb --test live_smb -- --test-threads=1 --nocapture
//! ```
//!
//! Every test works inside its own directory under the share root and cleans up
//! after itself, so they can run against a real NAS without making a mess.

use std::sync::Arc;

use mydrives_backend_smb::{SmbBackend, SmbTarget};
use mydrives_core::types::{FileKind, OpenOpts, SetAttr};
use mydrives_core::{Backend, Error, RPath, Vfs, VfsOptions};

fn target() -> Option<SmbTarget> {
    let host = std::env::var("MYDRIVES_SMB_HOST").ok()?;
    Some(SmbTarget {
        host,
        port: std::env::var("MYDRIVES_SMB_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(445),
        share: std::env::var("MYDRIVES_SMB_SHARE").unwrap_or_else(|_| "data".into()),
        user: std::env::var("MYDRIVES_SMB_USER").unwrap_or_default(),
        password: std::env::var("MYDRIVES_SMB_PASS").unwrap_or_default(),
        subpath: None,
    })
}

/// Connects and creates a scratch directory; returns the backend and its path.
async fn setup(name: &str) -> Option<(Arc<SmbBackend>, RPath)> {
    let target = target()?;
    let backend = Arc::new(SmbBackend::new("live", target));
    backend.connect().await.expect("connect");
    let dir = RPath::new(&format!("/mydrives-test-{name}"));
    // Leftovers from an interrupted run must not fail the test.
    let _ = cleanup(&backend, &dir).await;
    backend.mkdir(&dir).await.expect("mkdir scratch");
    Some((backend, dir))
}

/// Recursive removal. `async fn` recursion needs an explicit box.
fn cleanup<'a>(
    backend: &'a SmbBackend,
    dir: &'a RPath,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = mydrives_core::Result<()>> + 'a>> {
    Box::pin(async move {
        if let Ok(entries) = backend.readdir(dir).await {
            for e in entries {
                let child = dir.join(&e.name);
                if e.attr.kind == FileKind::Dir {
                    let _ = cleanup(backend, &child).await;
                } else {
                    let _ = backend.unlink(&child).await;
                }
            }
        }
        backend.rmdir(dir).await
    })
}

macro_rules! live {
    ($name:ident) => {
        match setup(stringify!($name)).await {
            Some(x) => x,
            None => {
                eprintln!("skipping: MYDRIVES_SMB_HOST not set");
                return;
            }
        }
    };
}

#[tokio::test]
async fn connects_and_lists_the_share_root() {
    let (backend, dir) = live!(root);
    let entries = backend.readdir(&RPath::root()).await.expect("readdir root");
    assert!(
        entries.iter().any(|e| e.name == dir.name()),
        "scratch dir should show up in the root listing: {:?}",
        entries.iter().map(|e| &e.name).collect::<Vec<_>>()
    );
    // "." and ".." must never leak out of the backend.
    assert!(!entries.iter().any(|e| e.name == "." || e.name == ".."));
    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn write_read_roundtrip_including_large_file() {
    let (backend, dir) = live!(io);

    let path = dir.join("payload.bin");
    let f = backend.create(&path).await.expect("create");
    // 3 MiB of non-repeating data, written in 256 KiB pieces.
    let data: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let mut off = 0u64;
    for piece in data.chunks(256 * 1024) {
        let n = backend.write_at(f, off, piece).await.expect("write");
        assert_eq!(n as usize, piece.len());
        off += n as u64;
    }
    backend.flush(f).await.expect("flush");
    backend.close(f).await.expect("close");

    let attr = backend.stat(&path).await.expect("stat");
    assert_eq!(attr.size, data.len() as u64);
    assert_eq!(attr.kind, FileKind::File);

    let f = backend
        .open(&path, OpenOpts::read_only())
        .await
        .expect("open");
    let mut got = Vec::new();
    let mut off = 0u64;
    loop {
        let part = backend.read_at(f, off, 512 * 1024).await.expect("read");
        if part.is_empty() {
            break;
        }
        off += part.len() as u64;
        got.extend_from_slice(&part);
    }
    // Reading exactly at EOF must be an empty read, not an error.
    assert!(backend
        .read_at(f, data.len() as u64, 4096)
        .await
        .expect("read at EOF")
        .is_empty());
    backend.close(f).await.expect("close");
    assert_eq!(got.len(), data.len());
    assert_eq!(got, data);

    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn truncate_and_timestamps() {
    let (backend, dir) = live!(meta);
    let path = dir.join("meta.txt");

    let f = backend.create(&path).await.expect("create");
    backend.write_at(f, 0, b"0123456789").await.expect("write");
    backend.close(f).await.expect("close");

    backend.set_len(&path, None, 4).await.expect("set_len");
    assert_eq!(backend.stat(&path).await.expect("stat").size, 4);

    backend.set_len(&path, None, 9).await.expect("extend");
    let attr = backend.stat(&path).await.expect("stat");
    assert_eq!(attr.size, 9);

    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    backend
        .set_attr(
            &path,
            None,
            &SetAttr {
                mtime: Some(when),
                ..Default::default()
            },
        )
        .await
        .expect("set_attr");
    let attr = backend.stat(&path).await.expect("stat");
    let delta = attr
        .mtime
        .duration_since(when)
        .or_else(|_| when.duration_since(attr.mtime))
        .unwrap();
    assert!(
        delta < std::time::Duration::from_secs(2),
        "mtime should be the one we set, got {:?}",
        attr.mtime
    );

    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn rename_moves_files_and_directories() {
    let (backend, dir) = live!(rename);

    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    let f = backend.create(&a).await.expect("create");
    backend.write_at(f, 0, b"content").await.expect("write");
    backend.close(f).await.expect("close");

    backend.rename(&a, &b, false).await.expect("rename file");
    assert!(backend.stat(&a).await.is_err());
    assert_eq!(backend.stat(&b).await.expect("stat b").size, 7);

    let sub = dir.join("subdir");
    backend.mkdir(&sub).await.expect("mkdir");
    let inner = sub.join("inner.txt");
    let f = backend.create(&inner).await.expect("create inner");
    backend.close(f).await.expect("close");

    let moved = dir.join("moved");
    backend.rename(&sub, &moved, false).await.expect("rename dir");
    let entries = backend.readdir(&moved).await.expect("readdir moved");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "inner.txt");

    cleanup(&backend, &dir).await.expect("cleanup");
}

/// The `sed -i` / "save in Office" pattern: write a temp file, then rename it
/// over the original. If `replace_if_exists` does not work, the edit silently
/// has no effect - which is what a user would call data loss.
#[tokio::test]
async fn rename_over_an_existing_file_replaces_it() {
    let (backend, dir) = live!(replace);

    let target = dir.join("doc.txt");
    let temp = dir.join("doc.txt.tmp");

    let f = backend.create(&target).await.expect("create target");
    backend.write_at(f, 0, b"old content").await.expect("write");
    backend.close(f).await.expect("close");

    let f = backend.create(&temp).await.expect("create temp");
    backend.write_at(f, 0, b"new content").await.expect("write");
    backend.close(f).await.expect("close");

    backend
        .rename(&temp, &target, true)
        .await
        .expect("rename over the existing file");

    assert!(backend.stat(&temp).await.is_err(), "temp file should be gone");
    let attr = backend.stat(&target).await.expect("target still exists");
    assert_eq!(attr.size, 11);

    let f = backend
        .open(&target, OpenOpts::read_only())
        .await
        .expect("open");
    let data = backend.read_at(f, 0, 64).await.expect("read");
    backend.close(f).await.expect("close");
    assert_eq!(&data, b"new content", "the replacement must win");

    // Without `replace`, the same rename must fail instead of destroying data.
    let f = backend.create(&temp).await.expect("recreate temp");
    backend.close(f).await.expect("close");
    let err = backend.rename(&temp, &target, false).await.unwrap_err();
    assert!(
        matches!(err, Error::AlreadyExists(_)),
        "expected EEXIST, got {err}"
    );

    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn error_cases_map_to_the_right_errno() {
    let (backend, dir) = live!(errors);

    // missing file
    let err = backend.stat(&dir.join("nope.txt")).await.unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");
    assert_eq!(err.errno(), 2);

    // create twice
    let path = dir.join("dup.txt");
    let f = backend.create(&path).await.expect("create");
    backend.close(f).await.expect("close");
    let err = backend.create(&path).await.unwrap_err();
    assert!(matches!(err, Error::AlreadyExists(_)), "{err}");

    // rmdir on a non-empty directory
    let err = backend.rmdir(&dir).await.unwrap_err();
    assert!(
        matches!(err, Error::NotEmpty(_)),
        "expected ENOTEMPTY, got {err}"
    );

    // unlink on a directory / rmdir on a file
    let sub = dir.join("d");
    backend.mkdir(&sub).await.expect("mkdir");
    let err = backend.unlink(&sub).await.unwrap_err();
    assert!(matches!(err, Error::IsADirectory(_)), "{err}");
    let err = backend.rmdir(&path).await.unwrap_err();
    assert!(matches!(err, Error::NotADirectory(_)), "{err}");

    // opening a directory as a file
    let err = backend.open(&sub, OpenOpts::read_only()).await.unwrap_err();
    assert!(matches!(err, Error::IsADirectory(_)), "{err}");

    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn statfs_reports_real_numbers() {
    let (backend, dir) = live!(statfs);
    let st = backend.statfs().await.expect("statfs");
    assert!(st.total_bytes > 0, "{st:?}");
    assert!(st.free_bytes <= st.total_bytes, "{st:?}");
    assert!(st.block_size >= 512, "{st:?}");
    cleanup(&backend, &dir).await.expect("cleanup");
}

#[tokio::test]
async fn vfs_over_smb_behaves_like_a_filesystem() {
    let (backend, dir) = live!(vfs);
    let vfs = Vfs::new(
        backend.clone(),
        VfsOptions {
            read_chunk: 64 * 1024,
            ..Default::default()
        },
    );

    let path = dir.join("through-vfs.bin");
    let (fh, _ino, _attr) = vfs
        .create_path(&path, OpenOpts::read_write())
        .await
        .expect("create");
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 97) as u8).collect();
    let mut off = 0u64;
    for piece in data.chunks(32 * 1024) {
        vfs.write(fh, off, piece).await.expect("write");
        off += piece.len() as u64;
    }
    vfs.release(fh).await.expect("release");

    assert_eq!(vfs.stat_path(&path).await.expect("stat").size, data.len() as u64);

    // Small sequential reads must be served from the chunk cache.
    let fh = vfs
        .open_path(&path, OpenOpts::read_only())
        .await
        .expect("open");
    let mut got = Vec::new();
    let mut off = 0u64;
    loop {
        let part = vfs.read(fh, off, 4096).await.expect("read");
        if part.is_empty() {
            break;
        }
        off += part.len() as u64;
        got.extend_from_slice(&part);
    }
    vfs.release(fh).await.expect("release");
    assert_eq!(got, data);

    let stats = vfs.stats();
    assert!(
        stats.cache_hits > 20,
        "chunked reads should mostly hit the cache over the network: {stats:?}"
    );

    // Directory listing through the VFS, with inode identity.
    let (dir_ino, _) = vfs
        .lookup(mydrives_core::ROOT_INO, dir.name())
        .await
        .expect("lookup scratch dir");
    let entries = vfs.readdir(dir_ino).await.expect("readdir");
    assert!(entries.iter().any(|(_, e)| e.name == "through-vfs.bin"));

    cleanup(&backend, &dir).await.expect("cleanup");
}

/// A reconnect (the watchdog after a sleep, a dropped Wi-Fi) must not break the
/// files an application already has open. Before, every open handle was thrown
/// away with the old session and the next read came back as "Permission
/// denied" - an open document that could no longer be read or saved.
#[tokio::test]
async fn open_handles_survive_a_reconnect() {
    let (backend, dir) = live!(reconnect);
    let path = dir.join("kept-open.txt");

    let writer = backend.create(&path).await.expect("create");
    backend.write_at(writer, 0, b"before ").await.expect("write");
    let reader = backend
        .open(&path, OpenOpts::read_only())
        .await
        .expect("open for reading");

    backend.connect().await.expect("reconnect");

    // Both handles carry on, on the new session.
    backend.write_at(writer, 7, b"after").await.expect("write after reconnect");
    backend.flush(writer).await.expect("flush after reconnect");
    let got = backend.read_at(reader, 0, 64).await.expect("read after reconnect");
    assert_eq!(got, b"before after");

    backend.close(writer).await.expect("close writer");
    backend.close(reader).await.expect("close reader");
    cleanup(&backend, &dir).await.expect("cleanup");
}

/// A session setup the server never answers is abandoned for a new connection
/// instead of being waited on. On 2026-12-01 a QNAP left one NEGOTIATE
/// unanswered for 90 s while a fresh connection a minute later was up in 2 s.
///
/// A proxy in front of the server swallows the first connection that sends
/// anything (the reachability check connects and sends nothing) and passes the
/// rest through.
#[tokio::test]
async fn a_session_setup_that_goes_unanswered_is_retried_on_a_new_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let Some(real) = target() else {
        eprintln!("skipping: MYDRIVES_SMB_HOST not set");
        return;
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream = format!("{}:{}", real.host, real.port);
    let swallowed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = swallowed.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else { return };
            let upstream = upstream.clone();
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut first = vec![0u8; 4096];
                let n = match client.read(&mut first).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                if counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    // Never answered: read and drop until the client gives up.
                    let mut sink = vec![0u8; 4096];
                    while let Ok(n) = client.read(&mut sink).await {
                        if n == 0 {
                            break;
                        }
                    }
                    return;
                }
                let Ok(mut server) = tokio::net::TcpStream::connect(upstream).await else { return };
                if server.write_all(&first[..n]).await.is_ok() {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });

    let target = SmbTarget {
        host: "127.0.0.1".into(),
        port,
        ..real
    };
    let backend = SmbBackend::new("live", target);
    let started = std::time::Instant::now();
    backend
        .connect()
        .await
        .expect("connect after the first setup went unanswered");
    assert!(
        swallowed.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "the first setup should have been swallowed and a second one made"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(60), "{:?}", started.elapsed());
    backend.stat(&RPath::root()).await.expect("the session works");
    backend.disconnect().await.unwrap();
}

/// A proxy in front of the real server that can take away what a network takes
/// away: the connections that are open, without touching the server.
struct Line {
    port: u16,
    /// Connections up to this number are cut off.
    closed: tokio::sync::watch::Sender<usize>,
    /// Connections up to this number go on existing and carry nothing.
    silent: Arc<std::sync::atomic::AtomicUsize>,
    /// Nothing passes on any connection until this is false again.
    frozen: tokio::sync::watch::Sender<bool>,
    /// Connections that carried anything.
    used: Arc<std::sync::atomic::AtomicUsize>,
}

impl Line {
    /// `reset`: connections end with a reset (RST) instead of a goodbye (FIN).
    async fn to(upstream: String, reset: bool) -> Line {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let line = Line {
            port: listener.local_addr().unwrap().port(),
            closed: tokio::sync::watch::Sender::new(0),
            silent: Arc::new(AtomicUsize::new(0)),
            frozen: tokio::sync::watch::Sender::new(false),
            used: Arc::new(AtomicUsize::new(0)),
        };
        let (closed, silent) = (line.closed.subscribe(), line.silent.clone());
        let (frozen, used) = (line.frozen.subscribe(), line.used.clone());
        tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                if reset {
                    client.set_zero_linger().unwrap();
                }
                let upstream = upstream.clone();
                let (mut closed, silent) = (closed.clone(), silent.clone());
                let (frozen, used) = (frozen.clone(), used.clone());
                tokio::spawn(async move {
                    // A reachability check connects and sends nothing; it is
                    // not counted.
                    let mut first = vec![0u8; 65536];
                    let Ok(n @ 1..) = client.read(&mut first).await else { return };
                    let number = used.fetch_add(1, Ordering::SeqCst) + 1;
                    let Ok(server) = tokio::net::TcpStream::connect(upstream).await else { return };
                    let (mut from_client, mut to_client) = client.into_split();
                    let (mut from_server, mut to_server) = server.into_split();
                    let (mut thaw_up, mut thaw_down) = (frozen.clone(), frozen);
                    let (silent_up, silent_down) = (silent.clone(), silent);
                    let up = async move {
                        let mut buf = first;
                        let mut n = n;
                        while n > 0 {
                            let _ = thaw_up.wait_for(|f| !f).await;
                            if silent_up.load(Ordering::SeqCst) < number
                                && to_server.write_all(&buf[..n]).await.is_err()
                            {
                                break;
                            }
                            n = from_client.read(&mut buf).await.unwrap_or(0);
                        }
                    };
                    let down = async move {
                        let mut buf = vec![0u8; 65536];
                        while let Ok(n @ 1..) = from_server.read(&mut buf).await {
                            let _ = thaw_down.wait_for(|f| !f).await;
                            if silent_down.load(Ordering::SeqCst) < number
                                && to_client.write_all(&buf[..n]).await.is_err()
                            {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        _ = up => {}
                        _ = down => {}
                        _ = closed.wait_for(|c| *c >= number) => {}
                    }
                });
            }
        });
        line
    }

    fn connections(&self) -> usize {
        self.used.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn close_open_connections(&self) {
        self.closed.send_replace(self.connections());
    }
    fn silence_open_connections(&self) {
        self.silent.store(self.connections(), std::sync::atomic::Ordering::SeqCst);
    }
    /// The server notices that the silent connections are gone, and lets go of
    /// the files they had open. Until then a file deleted elsewhere stays.
    fn server_gives_up_silent_connections(&self) {
        self.closed.send_replace(self.silent.load(std::sync::atomic::Ordering::SeqCst));
    }
}

/// [`setup`], with a [`Line`] in between.
async fn setup_on_a_line(name: &str, reset: bool) -> Option<(Arc<SmbBackend>, RPath, Line)> {
    let real = target()?;
    let line = Line::to(format!("{}:{}", real.host, real.port), reset).await;
    let target = SmbTarget { host: "127.0.0.1".into(), port: line.port, ..real };
    let backend = Arc::new(SmbBackend::new("live", target));
    backend.connect().await.expect("connect");
    let dir = RPath::new(&format!("/mydrives-test-{name}"));
    let _ = cleanup(&backend, &dir).await;
    backend.mkdir(&dir).await.expect("mkdir scratch");
    Some((backend, dir, line))
}

/// The server or a router closed the connection. Whatever is asked next has to
/// work, on a new connection - up to 0.3.6 it failed with "Permission denied",
/// and so did everything after it until the watchdog came round.
#[tokio::test]
async fn a_closed_connection_is_replaced_without_an_error() {
    every_request_survives_losing_the_connection("closed", false).await;
}

/// The same with a reset. The library read a reset connection over and over
/// instead of ending it, so nobody was told and a CPU core was busy for good:
/// `vendor/smb-transport/README-MYDRIVES.md`.
#[tokio::test]
async fn a_reset_connection_is_replaced_without_an_error() {
    every_request_survives_losing_the_connection("reset", true).await;
}

async fn every_request_survives_losing_the_connection(name: &str, reset: bool) {
    let Some((backend, dir, line)) = setup_on_a_line(name, reset).await else { return };
    let started = std::time::Instant::now();
    let path = dir.join("open.txt");
    let file = backend.create(&path).await.expect("create");
    backend.write_at(file, 0, b"before ").await.expect("write");

    let cut = || async {
        line.close_open_connections();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    };
    // Requests that may be repeated, and ones that may not because they would
    // fail the second time: none of them was sent, so all can start over.
    cut().await;
    backend.write_at(file, 7, b"after").await.expect("write to an open file");
    cut().await;
    backend.flush(file).await.expect("flush an open file");
    cut().await;
    assert_eq!(backend.read_at(file, 0, 64).await.expect("read an open file"), b"before after");
    cut().await;
    backend.readdir(&dir).await.expect("list");
    cut().await;
    backend.mkdir(&dir.join("sub")).await.expect("mkdir");
    cut().await;
    backend.rename(&dir.join("sub"), &dir.join("sub2"), false).await.expect("rename");
    cut().await;
    backend.rmdir(&dir.join("sub2")).await.expect("rmdir");
    // Noticed at once, not after the 5 s a request may take before it is late.
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(20), "took {took:?}");

    backend.close(file).await.expect("close");
    cleanup(&backend, &dir).await.expect("cleanup");
}

/// The connection died without a word (sleep, another Wi-Fi, a router that
/// forgot it) and the server is fine. Up to 0.3.6 that was taken for a NAS
/// waking its disks: 90 s of waiting, then errors.
#[tokio::test]
async fn a_connection_that_died_silently_is_replaced_without_an_error() {
    let Some((backend, dir, line)) = setup_on_a_line("silent", false).await else { return };
    let path = dir.join("open.txt");
    let file = backend.create(&path).await.expect("create");
    backend.write_at(file, 0, b"before ").await.expect("write");

    line.silence_open_connections();
    let started = std::time::Instant::now();
    let (listed, written) = tokio::join!(
        backend.readdir(&dir),
        backend.write_at(file, 7, b"after"),
    );
    let took = started.elapsed();
    assert_eq!(listed.expect("list").len(), 1);
    written.expect("write to an open file");
    assert!(took < std::time::Duration::from_secs(25), "took {took:?}");
    assert_eq!(backend.read_at(file, 0, 64).await.expect("read"), b"before after");

    line.server_gives_up_silent_connections();
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    backend.close(file).await.expect("close");
    cleanup(&backend, &dir).await.expect("cleanup");
}

/// The opposite case: the whole server stands still for a while and then
/// answers what it was asked. Its session is not at fault and is kept.
#[tokio::test]
async fn a_server_that_stands_still_keeps_its_session() {
    let Some((backend, dir, line)) = setup_on_a_line("frozen", false).await else { return };
    let before = line.connections();
    line.frozen.send_replace(true);
    let thaw = async {
        tokio::time::sleep(std::time::Duration::from_secs(12)).await;
        line.frozen.send_replace(false);
    };
    let (listed, ()) = tokio::join!(backend.readdir(&dir), thaw);
    assert!(listed.expect("list").is_empty());

    let after = line.connections();
    backend.stat(&dir).await.expect("stat");
    assert_eq!(line.connections(), after, "no further connection is made");
    assert!(after <= before + 1, "{before} -> {after}: one comparison at most");
    cleanup(&backend, &dir).await.expect("cleanup");
}
