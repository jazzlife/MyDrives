//! SMB2/3 backend - the NAS case.
//!
//! Implemented on the pure-Rust `smb` crate so that one binary works on Windows,
//! macOS and Linux without Samba development packages.
//!
//! Things that bite when you map SMB onto a POSIX-ish VFS, and how they are
//! handled here:
//!
//! * **Reads past EOF** return `STATUS_END_OF_FILE` instead of zero bytes. A
//!   literal translation turns a normal `read()` at the end of a file into an I/O
//!   error, which makes `cp` and Finder copies fail on the last block.
//! * **Deletion** is not a verb. You open with DELETE access and
//!   `FILE_DELETE_ON_CLOSE`, then close. A failed close means the file is still
//!   there.
//! * **Rename** is a SET_INFO on an open handle with DELETE access, and the new
//!   name is share-relative, not absolute.
//! * **Timestamps** use FILETIME (100 ns ticks since 1601) and `0` means "leave
//!   unchanged" - passing a real zero wipes the timestamp.
//! * **Directory enumeration** holds a lock on the handle: SMB2 allows only one
//!   outstanding query per handle, so each `readdir` opens its own handle.
//! * **A NAS that has spun its disks down** answers late, not never. The server
//!   takes the request, blocks on the disk, and replies once it has spun up -
//!   on a QNAP even a new session waits, because its system volume lives on the
//!   same disks. A fixed 10 s deadline turns that into errors, and the errors
//!   are worse than the wait: Finder caches a failed lookup as "no such folder"
//!   and keeps hiding the folder after the server is back. So a slow reply
//!   raises a separate question - does the host still accept a TCP connection?
//!   - and only a host that does not is reported offline. See
//!   [`SmbBackend::patient`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use parking_lot::Mutex;

use smb::resource::{Directory, File, FileCreateArgs, GetLen, ReadAt, Resource, SetLen, WriteAt};
use smb::{Client, ClientConfig, UncPath};

use mydrives_core::backend::{BFile, Backend};
use mydrives_core::error::{Error, Result};
use mydrives_core::path::RPath;
use mydrives_core::types::{
    filetime_to_system_time, system_time_to_filetime, Attr, Caps, DirEntry, FileKind, FsStat,
    OpenOpts, SetAttr,
};

const STATUS_END_OF_FILE: u32 = 0xC000_0011;
/// Returned when the target carries the read-only attribute.
const STATUS_CANNOT_DELETE: u32 = 0xC000_0121;
/// The server no longer knows this file id - the handle died under us (idle
/// close on the server, a reconnect, or our own expiry racing an in-flight read).
const STATUS_FILE_CLOSED: u32 = 0xC000_0128;
const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
/// Session setup when only listing shares (the add-drive dialog).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// A request still unanswered after this is slow enough to ask whether the
/// server is there at all. A working LAN or WAN link answers well inside it; a
/// NAS waking its disks does not.
const SLOW_AFTER: Duration = Duration::from_secs(5);
/// How long a server that demonstrably still accepts connections gets to
/// answer. Spinning up a RAID set takes tens of seconds - several disks, often
/// started one after another to spare the power supply. On 2026-12-01 a QNAP
/// reached over the internet answered later than the old 10 s deadline the
/// first time it was used in the morning (the replies did arrive, after the
/// requests had already been given up on).
const WAKE_BUDGET: Duration = Duration::from_secs(90);
/// How often to re-ask, while waiting, whether the server is still reachable,
/// so a network that drops mid-wait is noticed without sitting out the budget.
const RECHECK_EVERY: Duration = Duration::from_secs(15);
/// How long a session with a late request gets to answer a trivial question
/// before it is compared with a new one.
const ASK_AGAIN: Duration = Duration::from_secs(3);
/// The same while file contents are on their way. Everything else queues behind
/// them, and 1 MiB on a slow uplink takes its time without anything being wrong.
const ASK_AGAIN_IN_TRANSFER: Duration = Duration::from_secs(10);
/// Minimum gap between replacing sessions that went silent, so a link too slow
/// for the rule above costs one reconnect and not a string of them.
const REPLACE_COOLDOWN: Duration = Duration::from_secs(90);
/// The client library's own per-reply deadline. Longer than [`WAKE_BUDGET`] so
/// the decision to give up is ours, made with the reachability answer in hand;
/// the library default (10 s) is exactly the deadline that failed.
const LIBRARY_TIMEOUT: Duration = Duration::from_secs(150);
/// TCP connect deadline for the reachability check. The server's kernel
/// answers it whatever state the disks are in.
const REACH_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one reachability answer is reused. Finder issues dozens of
/// requests at once; one TCP connect answers for all of them.
const REACH_REUSE: Duration = Duration::from_secs(5);
/// A polite CLOSE or LOGOFF is not worth more than this. The server releases
/// what it still holds when the session goes, and a dead connection never
/// answers at all - which used to add 10 s to every reconnect.
const CLOSE_WAIT: Duration = Duration::from_secs(5);
/// How long one session setup attempt may take before it is abandoned for a
/// fresh connection. See `connect`.
const CONNECT_ATTEMPT: Duration = Duration::from_secs(15);
/// How often a request that finds no session may try to set one up itself.
const LAZY_RECONNECT_EVERY: Duration = Duration::from_secs(3);
/// Minimum gap between re-opens of the same handle, so reading past the end of a
/// file that really is that long does not re-open on every request.
const REOPEN_COOLDOWN: Duration = Duration::from_millis(200);

#[derive(Clone, Debug)]
pub struct SmbTarget {
    pub host: String,
    pub port: u16,
    pub share: String,
    pub user: String,
    pub password: String,
    /// Expose only this subdirectory of the share as the mount root.
    pub subpath: Option<String>,
}

impl SmbTarget {
    /// The `smb` crate takes `host` or `host:port` and resolves it itself.
    fn server(&self) -> String {
        if self.port == 445 {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn url(&self) -> String {
        let sub = self.subpath.as_deref().unwrap_or("");
        format!("smb://{}/{}{}", self.server(), self.share, sub)
    }
}

/// An open file, plus what we need to work around a stale EOF in the client.
///
/// `smb::resource::File` captures the file size when the handle is opened and
/// short-circuits `read_block` with `Ok(0)` for any offset at or past it - the
/// value is never refreshed after a write through the same handle. So reading
/// back data you just wrote returns nothing at all: `tar -x` then `cmp`, an
/// editor's save-then-reload, `cp` into a file it also reads. Observed as a
/// 27-byte file reading as 27 zero bytes while the server held the right data.
///
/// The fix is to notice when our own write grew the file past the size the
/// handle was opened with, and re-open before the next read.
struct OpenFile {
    path: RPath,
    opts: OpenOpts,
    file: Mutex<Arc<File>>,
    /// The session `file` was opened on. A reconnect starts a new session and
    /// every handle of the old one is worthless - but the application holding
    /// the file open did nothing wrong, so the handle is re-opened on the new
    /// session the next time it is used. (Dropping open handles on reconnect
    /// turned every open document into "Permission denied".)
    generation: AtomicU64,
    /// File size as of the current handle's open - the value `read_block`
    /// compares against before deciding a read is past the end.
    opened_eof: AtomicU64,
    /// Serializes re-opening, so a second reader cannot slip through with the
    /// stale handle while the first is still mid-reopen.
    reopen: tokio::sync::Mutex<()>,
    /// When the handle was last re-opened, to avoid reopening on every read of a
    /// file that genuinely ends where the handle thinks it does.
    last_reopen: Mutex<std::time::Instant>,
}

/// One connected session, and the number that tells its handles apart from
/// those of earlier sessions.
#[derive(Clone)]
struct Session {
    generation: u64,
    client: Arc<Client>,
    /// When the server last answered anything on this session.
    heard: Arc<Mutex<Instant>>,
}

/// How waiting for a request ended.
enum Outcome<T> {
    /// It finished, one way or the other.
    Done(Result<T>),
    /// It did not, and there is no better session to ask.
    GaveUp(Error),
    /// Its session has been replaced; no answer will come on the old one.
    SessionReplaced,
}

/// Counts one read or write of file contents for as long as it lives.
struct Transfer<'a>(&'a AtomicU64);

impl<'a> Transfer<'a> {
    fn begin(count: &'a AtomicU64) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Transfer(count)
    }
}

impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub struct SmbBackend {
    id: String,
    target: SmbTarget,
    session: Mutex<Option<Session>>,
    /// The number of the newest session. Watched by requests on older ones.
    newest: tokio::sync::watch::Sender<u64>,
    open: Mutex<HashMap<u64, Arc<OpenFile>>>,
    next_handle: AtomicU64,
    /// The last reachability answer and when it was given. Held across the
    /// check itself, so concurrent slow requests share one TCP connect.
    reach: tokio::sync::Mutex<Option<(Instant, std::result::Result<(), String>)>>,
    /// One session setup at a time, whether the watchdog or a request asked.
    connecting: tokio::sync::Mutex<()>,
    /// When a request last tried to reconnect by itself. See `live_session`.
    last_lazy_connect: tokio::sync::Mutex<Option<Instant>>,
    /// One request at a time asks whether the session is dead. See `is_dead`.
    examining: tokio::sync::Mutex<()>,
    /// When a silent session was last replaced.
    last_replaced: Mutex<Option<Instant>>,
    /// Reads and writes of file contents under way.
    transfers: AtomicU64,
}

/// What every session is configured with: the library's 10 s reply deadline
/// replaced by ours (see [`LIBRARY_TIMEOUT`]).
fn client_config() -> ClientConfig {
    let mut config = ClientConfig::default();
    config.connection.timeout = Some(LIBRARY_TIMEOUT);
    config
}

impl SmbBackend {
    pub fn new(id: impl Into<String>, target: SmbTarget) -> Self {
        SmbBackend {
            id: id.into(),
            target,
            session: Mutex::new(None),
            newest: tokio::sync::watch::Sender::new(0),
            open: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            reach: tokio::sync::Mutex::new(None),
            connecting: tokio::sync::Mutex::new(()),
            last_lazy_connect: tokio::sync::Mutex::new(None),
            examining: tokio::sync::Mutex::new(()),
            last_replaced: Mutex::new(None),
            transfers: AtomicU64::new(0),
        }
    }

    /// Does the server still accept a TCP connection? Its kernel answers that,
    /// so the answer is "yes" even while the disks are spinning up - exactly
    /// the distinction a slow reply needs.
    ///
    /// The second value says whether this call asked the network (rather than
    /// reusing a recent answer), so a caller can log once per check instead of
    /// once per waiting request.
    async fn reachable(&self) -> (std::result::Result<(), String>, bool) {
        let mut last = self.reach.lock().await;
        if let Some((at, answer)) = last.as_ref() {
            if at.elapsed() < REACH_REUSE {
                return (answer.clone(), false);
            }
        }
        let connect = tokio::net::TcpStream::connect((self.target.host.as_str(), self.target.port));
        let answer = match tokio::time::timeout(REACH_TIMEOUT, connect).await {
            Ok(Ok(_stream)) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(_) => Err(format!("no TCP answer in {} s", REACH_TIMEOUT.as_secs())),
        };
        if let Err(why) = &answer {
            tracing::warn!(server = %self.target.server(), why = %why, "the server does not accept connections");
        }
        *last = Some((Instant::now(), answer.clone()));
        (answer, true)
    }

    /// Runs one request, waiting out a server that is slow but there.
    ///
    /// Most requests finish inside [`SLOW_AFTER`] and this costs them nothing.
    /// One that does not raises the question a timeout alone cannot answer: is
    /// the server busy, or gone - or is it only this connection? See
    /// [`Self::overdue`].
    ///
    /// For requests that must not reach the server twice (create, delete,
    /// rename). Everything else goes through [`Self::patient_again`].
    async fn patient<T>(&self, what: &str, op: impl Future<Output = Result<T>>) -> Result<T> {
        let on = self.session.lock().clone();
        match self.attend(what, on.as_ref(), op).await {
            Outcome::Done(done) => {
                if let (Err(Error::Offline(_)), Some(on)) = (&done, &on) {
                    self.retire(on);
                }
                done
            }
            Outcome::GaveUp(e) => Err(e),
            Outcome::SessionReplaced => Err(self.lost(what)),
        }
    }

    /// [`Self::patient`] for a request that may be sent twice: one whose
    /// connection turns out to be gone is run again on a new one, and whoever
    /// asked sees a delay instead of an error.
    ///
    /// The connection going is not the server going. It happens when the
    /// machine slept, when the Wi-Fi changed, when a router forgot the
    /// connection or the NAS closed it - and in all of them a new connection
    /// works at once, which is why disconnecting and reconnecting by hand did.
    async fn patient_again<T, F>(&self, what: &str, make: impl Fn() -> F) -> Result<T>
    where
        F: Future<Output = Result<T>>,
    {
        let on = self.session.lock().clone();
        let first = match self.attend(what, on.as_ref(), make()).await {
            Outcome::Done(Err(e @ Error::Offline(_))) => Err(e),
            Outcome::Done(done) => return done,
            Outcome::GaveUp(e) => return Err(e),
            Outcome::SessionReplaced => Err(self.lost(what)),
        };
        // Without a session this request was the reconnect already.
        let Some(on) = on else { return first };
        self.retire(&on);
        tracing::debug!(what, "the connection was gone; asking again on a new one");
        self.patient(what, make()).await
    }

    fn lost(&self, what: &str) -> Error {
        Error::Offline(format!(
            "{what}: the connection to {} was lost",
            self.target.server()
        ))
    }

    /// Waits for `op`, which was started on the session `on`.
    ///
    /// The request is waited on, never restarted: a NAS answers the request it
    /// already holds as soon as its disks are up, and resending would only
    /// queue a second copy behind the first.
    ///
    /// It also keeps running while the server is being checked. It may need
    /// the same check itself - a request without a session sets one up, see
    /// [`Self::live_session`] - and then holds the `reach` lock, or is next in
    /// line for it. Left unpolled it would never let go, and this wait would
    /// never end: on 2027-01-01 that kept a drive offline for 21 hours, until
    /// the user disconnected it by hand.
    async fn attend<T>(
        &self,
        what: &str,
        on: Option<&Session>,
        op: impl Future<Output = Result<T>>,
    ) -> Outcome<T> {
        let mut op = std::pin::pin!(op);
        let done = match tokio::time::timeout(SLOW_AFTER, op.as_mut()).await {
            Ok(done) => done,
            Err(_) => tokio::select! {
                biased;
                done = op.as_mut() => done,
                verdict = self.overdue(what, on) => return match verdict {
                    Some(e) => Outcome::GaveUp(e),
                    None => Outcome::SessionReplaced,
                },
                _ = tokio::time::sleep(WAKE_BUDGET - SLOW_AFTER) => {
                    return Outcome::GaveUp(Error::Timeout(format!(
                        "{what}: {} accepts connections but has not answered in {} s",
                        self.target.server(),
                        WAKE_BUDGET.as_secs()
                    )))
                }
            },
        };
        // An error is an answer too, unless it says there was none.
        if let (Some(on), false) = (on, matches!(&done, Err(e) if e.is_retryable())) {
            *on.heard.lock() = Instant::now();
        }
        Outcome::Done(done)
    }

    /// Watches over a request that is late, and returns once waiting for it has
    /// no point any more: an error when the server itself is gone, `None` when
    /// only the session was and a new one has taken its place.
    ///
    /// - A host that no longer accepts TCP connections is gone.
    /// - A host that does may be a NAS waking its disks, and is waited for.
    /// - Unless a *new* session is answered while this one stays silent: then
    ///   the server is fine and the connection is dead. Up to 0.3.6 that looked
    ///   like the case before it, and every request sat out [`WAKE_BUDGET`].
    async fn overdue(&self, what: &str, on: Option<&Session>) -> Option<Error> {
        let started = Instant::now();
        let mut newest = self.newest.subscribe();
        loop {
            match self.reachable().await {
                (Err(why), _) => {
                    return Some(Error::Offline(format!(
                        "{what}: {} stopped answering ({why})",
                        self.target.server()
                    )))
                }
                (Ok(()), true) => tracing::info!(
                    server = %self.target.server(),
                    what,
                    waited_s = (SLOW_AFTER + started.elapsed()).as_secs(),
                    "the server is slow to answer but still accepts connections; waiting \
                     (a NAS spinning its disks up takes a while)"
                ),
                (Ok(()), false) => {}
            }
            let Some(on) = on else {
                // No session to compare: the request is setting one up, which
                // has its own deadlines.
                tokio::time::sleep(RECHECK_EVERY).await;
                continue;
            };
            let replaced = async {
                let _ = newest.wait_for(|n| *n > on.generation).await;
            };
            tokio::select! {
                _ = replaced => return None,
                _ = async {
                    self.replace_if_dead(on).await;
                    tokio::time::sleep(RECHECK_EVERY).await;
                } => {}
            }
        }
    }

    /// Puts a new session in the place of `on` if the server answers on a new
    /// one but not on `on`.
    async fn replace_if_dead(&self, on: &Session) {
        // One question for all the requests that are waiting; the others see
        // the new session when it is there.
        let Ok(_examining) = self.examining.try_lock() else { return };
        let ask = self.answers(&on.client);
        let mut ask = std::pin::pin!(ask);
        let patience = if self.transfers.load(Ordering::Relaxed) > 0 {
            ASK_AGAIN_IN_TRANSFER
        } else {
            ASK_AGAIN
        };
        let silent = match tokio::time::timeout(patience, ask.as_mut()).await {
            Ok(true) => {
                *on.heard.lock() = Instant::now();
                return;
            }
            Ok(false) => false,
            Err(_) => true,
        };
        if silent
            && (on.heard.lock().elapsed() < patience
                || self.last_replaced.lock().is_some_and(|at| at.elapsed() < REPLACE_COOLDOWN))
        {
            return;
        }
        let Ok(_connecting) = self.connecting.try_lock() else { return };
        let fresh = async {
            let client = self.set_up().await.ok()?;
            self.answers(&client).await.then_some(client)
        };
        let fresh = tokio::select! {
            biased;
            // It was only slow after all.
            true = ask.as_mut(), if silent => {
                *on.heard.lock() = Instant::now();
                return;
            }
            fresh = tokio::time::timeout(CONNECT_ATTEMPT, fresh) => fresh.ok().flatten(),
        };
        if let Some(client) = fresh {
            tracing::info!(
                target_url = %self.target.url(),
                "the connection was dead although the server is fine; continuing on a new one"
            );
            *self.last_replaced.lock() = Some(Instant::now());
            self.install(client);
        }
    }

    /// Does the server answer on this connection? Any answer counts.
    async fn answers(&self, client: &Client) -> bool {
        let args = FileCreateArgs::make_open_existing(
            smb::FileAccessMask::new().with_file_read_attributes(true),
        );
        let Ok(unc) = self.unc(&RPath::root()) else { return false };
        match client.create_file(&unc, &args).await {
            // Dropped, it closes itself on the side.
            Ok(_resource) => true,
            Err(e) => !map_smb_err(e, "/").is_retryable(),
        }
    }

    /// One attempt at a connection with a session on it.
    async fn set_up(&self) -> std::result::Result<Client, smb::Error> {
        let client = Client::new(client_config());
        let unc = UncPath::new(&self.target.server())
            .and_then(|u| u.with_share(&self.target.share))?;
        client
            .share_connect(&unc, &self.target.user, self.target.password.clone())
            .await?;
        Ok(client)
    }

    /// Sets up a session, for as long as the server is there and it takes.
    /// Callers hold `connecting`.
    async fn establish(&self) -> Result<()> {
        // Nothing listening at all is the one case that should fail fast. Asked
        // separately because a NAS with sleeping disks accepts the connection
        // at once and then takes its time over the session setup.
        if let (Err(why), _) = self.reachable().await {
            return Err(Error::Offline(format!("{}: {why}", self.target.url())));
        }

        // Session setup is retried on a fresh connection rather than waited out
        // on one. Unlike a request on a working session - which a busy NAS
        // answers late, but answers - a setup either completes in a second or
        // two or not at all: on 2026-12-01 a QNAP left one NEGOTIATE unanswered
        // for the whole 90 s, and a new connection a minute later was up in
        // 2 s. A disk that really is spinning up costs one extra attempt at
        // most; the next one goes through once the disks are up.
        let started = Instant::now();
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            // An attempt given up on closes its connection as it is dropped: one
            // that never answered the setup would not answer a LOGOFF either.
            match tokio::time::timeout(CONNECT_ATTEMPT, self.set_up()).await {
                Ok(Ok(client)) => {
                    self.install(client);
                    tracing::info!(target_url = %self.target.url(), attempt, "SMB session established");
                    return Ok(());
                }
                Ok(Err(e)) => return Err(map_smb_err(e, &self.target.url())),
                Err(_) => {}
            }
            if let (Err(why), _) = self.reachable().await {
                return Err(Error::Offline(format!("{}: {why}", self.target.url())));
            }
            if started.elapsed() + CONNECT_ATTEMPT > WAKE_BUDGET {
                return Err(Error::Timeout(format!(
                    "connect: {} accepts connections but did not set up a session in {} attempts ({} s)",
                    self.target.server(),
                    attempt,
                    started.elapsed().as_secs()
                )));
            }
            tracing::info!(
                target_url = %self.target.url(),
                attempt,
                "session setup got no answer; trying again on a new connection"
            );
        }
    }

    /// Makes `client` the session everything uses from now on.
    fn install(&self, client: Client) {
        let mut old = None;
        self.newest.send_modify(|newest| {
            *newest += 1;
            old = self.session.lock().replace(Session {
                generation: *newest,
                client: Arc::new(client),
                heard: Arc::new(Mutex::new(Instant::now())),
            });
        });
        if let Some(old) = old {
            abandon(old);
        }
    }

    /// Stops using `on`, whose connection is gone, so that the next request
    /// sets up a new one instead of failing on it as well.
    fn retire(&self, on: &Session) {
        let gone = {
            let mut session = self.session.lock();
            match &*session {
                Some(current) if current.generation == on.generation => session.take(),
                _ => None,
            }
        };
        if let Some(gone) = gone {
            tracing::info!(target_url = %self.target.url(), "the connection is gone; the next request makes a new one");
            abandon(gone);
        }
    }

    /// Lists the shares the server offers, so the user does not have to know the
    /// exact name. Uses its own IPC$ session and leaves the data connection
    /// untouched; administrative shares (`IPC$`, `ADMIN$`, `C$`) are filtered out.
    pub async fn list_shares(&self) -> Result<Vec<String>> {
        let server = self.target.server();
        let client = Client::new(client_config());
        let connect = client.ipc_connect(
            &server,
            &self.target.user,
            self.target.password.clone(),
        );
        match tokio::time::timeout(CONNECT_TIMEOUT, connect).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(map_smb_err(e, &server)),
            Err(_) => return Err(Error::Timeout(format!("connecting to {server}"))),
        }

        // Enumeration goes over DCE/RPC (srvsvc). Samba-based servers - which is
        // what QNAP, Synology and friends run - reject the NDR64 transfer syntax
        // this client proposes, so this fails against most NAS boxes even though
        // the session itself is fine. Report it as "unsupported" rather than as a
        // connection problem, so the caller just asks for the name instead.
        let shares = match client.list_shares(&server).await {
            Ok(shares) => shares,
            Err(e) => {
                let _ = client.close().await;
                let detail = e.to_string();
                return Err(if detail.contains("BindAck") || detail.contains("syntax") {
                    Error::Unsupported(format!(
                        "{server}: 이 서버는 공유 목록 조회를 지원하지 않습니다(Samba 계열). 공유 폴더 이름을 직접 입력하세요"
                    ))
                } else {
                    map_smb_err(e, &server)
                });
            }
        };
        let _ = client.close().await;

        Ok(shares
            .iter()
            .filter_map(|s| s.netname.as_ref().map(|n| n.value.to_string()))
            .filter(|name| !name.ends_with('$'))
            .collect())
    }

    fn session(&self) -> Result<Session> {
        self.session
            .lock()
            .clone()
            .ok_or_else(|| Error::Offline(format!("{} is not connected", self.target.url())))
    }

    /// The current session, setting one up first if there is none.
    ///
    /// No session means the watchdog's last reconnect failed, and it only tries
    /// again on its next round - with its backoff, up to a minute or more after
    /// the server is back. Measured: 21 s of "Permission denied" on a server
    /// that was already answering. The first request to notice tries itself,
    /// at most every [`LAZY_RECONNECT_EVERY`]; while the server is still away
    /// that costs one refused TCP connect.
    async fn live_session(&self) -> Result<Session> {
        if let Ok(session) = self.session() {
            return Ok(session);
        }
        let mut last = self.last_lazy_connect.lock().await;
        // Someone else may have connected while we waited for the lock.
        if let Ok(session) = self.session() {
            return Ok(session);
        }
        if last.is_some_and(|at| at.elapsed() < LAZY_RECONNECT_EVERY) {
            return self.session();
        }
        *last = Some(Instant::now());
        // The watchdog may be connecting already; what it gets is ours as well.
        let _one_at_a_time = self.connecting.lock().await;
        if let Ok(session) = self.session() {
            return Ok(session);
        }
        tracing::info!(target_url = %self.target.url(), "no session; reconnecting for a waiting request");
        self.establish().await?;
        // The limit is for a server that is away, not for one that answered.
        *last = None;
        self.session()
    }

    /// Path inside the share, SMB style, no leading separator.
    fn share_relative(&self, path: &RPath) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(sub) = &self.target.subpath {
            let sub = RPath::new(sub);
            if !sub.is_root() {
                parts.push(sub.to_backslash());
            }
        }
        if !path.is_root() {
            parts.push(path.to_backslash());
        }
        parts.join("\\")
    }

    fn unc(&self, path: &RPath) -> Result<UncPath> {
        let unc = UncPath::new(&self.target.server())
            .and_then(|u| u.with_share(&self.target.share))
            .map_err(|e| Error::InvalidArgument(format!("bad SMB target: {e}")))?;
        let rel = self.share_relative(path);
        Ok(if rel.is_empty() {
            unc.with_no_path()
        } else {
            unc.with_path(&rel)
        })
    }

    async fn open_resource(&self, path: &RPath, args: &FileCreateArgs) -> Result<Resource> {
        Ok(self.open_resource_on(path, args).await?.0)
    }

    /// Opens `path` and says which session the resource belongs to - what a
    /// handle that has to outlive a reconnect needs to know.
    async fn open_resource_on(
        &self,
        path: &RPath,
        args: &FileCreateArgs,
    ) -> Result<(Resource, u64)> {
        let session = self.live_session().await?;
        let unc = self.unc(path)?;
        let session = match session.client.create_file(&unc, args).await {
            Ok(resource) => return Ok((resource, session.generation)),
            // The connection was closed some time ago and this is the first
            // request to find out. It never left this machine, so even a
            // create or a delete can simply start over.
            Err(e) if never_sent(&e) => {
                self.retire(&session);
                self.live_session().await?
            }
            Err(e) => return Err(map_smb_err(e, path.as_str())),
        };
        let resource = session
            .client
            .create_file(&unc, args)
            .await
            .map_err(|e| map_smb_err(e, path.as_str()))?;
        Ok((resource, session.generation))
    }

    fn handle(&self, f: BFile) -> Result<Arc<OpenFile>> {
        self.open
            .lock()
            .get(&f.0)
            .cloned()
            .ok_or_else(|| Error::InvalidArgument(format!("bad SMB handle {}", f.0)))
    }

    async fn register(&self, path: &RPath, file: File, generation: u64, opts: OpenOpts) -> BFile {
        let id = self.next_handle.fetch_add(1, Ordering::Relaxed);
        // `get_len` returns the size the handle was opened with - exactly the
        // value `read_block` compares against - and costs no round trip.
        let eof = file.get_len().await.unwrap_or(0);
        self.open.lock().insert(
            id,
            Arc::new(OpenFile {
                path: path.clone(),
                opts,
                file: Mutex::new(Arc::new(file)),
                generation: AtomicU64::new(generation),
                opened_eof: AtomicU64::new(eof),
                reopen: tokio::sync::Mutex::new(()),
                last_reopen: Mutex::new(
                    std::time::Instant::now() - REOPEN_COOLDOWN,
                ),
            }),
        );
        BFile(id)
    }

    /// The handle's file, on the current session.
    ///
    /// A handle opened before a reconnect belongs to a connection that is gone;
    /// it is re-opened here, once, by whichever caller gets to it first.
    async fn current_file(&self, h: &OpenFile) -> Result<Arc<File>> {
        let current = self.live_session().await?.generation;
        if h.generation.load(Ordering::Acquire) == current {
            return Ok(h.file.lock().clone());
        }
        let _reopening = h.reopen.lock().await;
        if h.generation.load(Ordering::Acquire) == self.live_session().await?.generation {
            return Ok(h.file.lock().clone());
        }
        tracing::debug!(path = %h.path, "re-opening on the new session");
        self.reopen_handle(h).await
    }

    /// Returns a handle able to serve a read that ends at `needed_end`.
    ///
    /// The decision is made by the *read*, not by write bookkeeping: a flag set
    /// on write is always one step behind when reads and writes overlap, and the
    /// failure mode is silent (zeros). If the read would run past what this
    /// handle believes is the end of the file, re-open and ask again.
    async fn readable_file(&self, h: &OpenFile, needed_end: u64) -> Result<Arc<File>> {
        let file = self.current_file(h).await?;
        if needed_end <= h.opened_eof.load(Ordering::Acquire) {
            return Ok(file);
        }
        let _reopening = h.reopen.lock().await;
        // Someone may have refreshed it while we waited.
        if needed_end <= h.opened_eof.load(Ordering::Acquire) {
            return Ok(h.file.lock().clone());
        }
        // The file may genuinely end here; do not re-open on every read past EOF.
        if h.last_reopen.lock().elapsed() < REOPEN_COOLDOWN {
            return Ok(h.file.lock().clone());
        }
        tracing::debug!(path = %h.path, needed_end, "re-opening: the read runs past the handle's cached EOF");
        self.reopen_handle(h).await
    }

    /// Re-opens unconditionally (used when the server says the handle is gone).
    async fn force_reopen(&self, h: &OpenFile) -> Result<Arc<File>> {
        let _reopening = h.reopen.lock().await;
        tracing::debug!(path = %h.path, "re-opening: the server closed the handle");
        self.reopen_handle(h).await
    }

    /// Opens a fresh handle for `h` and swaps it in. Callers hold `h.reopen`.
    async fn reopen_handle(&self, h: &OpenFile) -> Result<Arc<File>> {
        let mut access = smb::FileAccessMask::new().with_file_read_attributes(true);
        if h.opts.read {
            access = access.with_generic_read(true);
        }
        if h.opts.write {
            access = access.with_generic_write(true);
        }
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Open,
            attributes: smb::FileAttributes::new(),
            options: smb::CreateOptions::new().with_non_directory_file(true),
            desired_access: access,
        };
        let (resource, generation) = self.open_resource_on(&h.path, &args).await?;
        if resource.is_dir() {
            let _ = close_resource(resource, &h.path).await;
            return Err(Error::IsADirectory(h.path.to_string()));
        }
        let fresh = Arc::new(resource.unwrap_file());
        h.opened_eof
            .store(fresh.get_len().await.unwrap_or(0), Ordering::Release);
        *h.last_reopen.lock() = std::time::Instant::now();

        let previous = {
            let mut slot = h.file.lock();
            std::mem::replace(&mut *slot, fresh.clone())
        };
        let previous_generation = h.generation.swap(generation, Ordering::AcqRel);
        // Closing the old handle releases it on the server; a failure here is not
        // worth failing the read for. One from an earlier session has nobody to
        // close it with - that server-side state went with the session.
        if previous_generation == generation {
            if let Ok(Err(e)) = tokio::time::timeout(CLOSE_WAIT, previous.close()).await {
                tracing::debug!(path = %h.path, error = %e, "closing the superseded handle failed");
            }
        }
        Ok(fresh)
    }

    async fn attr_of(&self, path: &RPath) -> Result<Attr> {
        let args = FileCreateArgs::make_open_existing(
            smb::FileAccessMask::new()
                .with_file_read_attributes(true)
                .with_read_control(true),
        );
        let resource = self.open_resource(path, &args).await?;
        let is_dir = resource.is_dir();
        // One query, not two: FileNetworkOpenInformation carries the times,
        // the attributes *and* the size, so a stat is create + query + close
        // rather than create + basic + standard + close. Over a WAN every
        // round trip is a noticeable share of a Finder refresh.
        let info: smb::FileNetworkOpenInformation = match &resource {
            Resource::File(f) => f.query_info().await,
            Resource::Directory(d) => d.query_info().await,
            Resource::Pipe(_) => {
                return Err(Error::Unsupported(format!("{path} is a named pipe")))
            }
        }
        .map_err(|e| map_smb_err(e, path.as_str()))?;
        close_resource(resource, path).await?;

        Ok(Attr {
            kind: if is_dir { FileKind::Dir } else { FileKind::File },
            size: if is_dir { 0 } else { info.end_of_file },
            crtime: filetime_to_system_time(*info.creation_time),
            atime: filetime_to_system_time(*info.last_access_time),
            mtime: filetime_to_system_time(*info.last_write_time),
            ctime: filetime_to_system_time(*info.change_time),
            readonly: info.file_attributes.readonly(),
            hidden: info.file_attributes.hidden(),
        })
    }

    /// Deletion, SMB style.
    ///
    /// Done with SET_INFO(FileDispositionInformation) rather than
    /// FILE_DELETE_ON_CLOSE on purpose: the server validates immediately and
    /// returns STATUS_DIRECTORY_NOT_EMPTY / STATUS_ACCESS_DENIED from the
    /// SET_INFO, whereas with delete-on-close the failure only shows up at close
    /// time, where it is easy to lose. Reporting a failed delete as success is
    /// the worst possible outcome: Explorer removes the item from its view and
    /// the user believes the file is gone.
    async fn delete(&self, path: &RPath, directory: bool) -> Result<()> {
        let options = if directory {
            smb::CreateOptions::new().with_directory_file(true)
        } else {
            smb::CreateOptions::new().with_non_directory_file(true)
        };
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Open,
            attributes: smb::FileAttributes::new(),
            options,
            desired_access: smb::FileAccessMask::new()
                .with_delete(true)
                .with_file_read_attributes(true)
                // Needed to clear a read-only attribute that would otherwise
                // block the delete (see below).
                .with_file_write_attributes(true),
        };
        let resource = self.open_resource(path, &args).await?;

        // Servers are supposed to reject the open on a kind mismatch, but not all
        // of them do (Samba 4.12 happily opens a file with FILE_DIRECTORY_FILE).
        if resource.is_dir() != directory {
            let kind_err = if directory {
                Error::NotADirectory(path.to_string())
            } else {
                Error::IsADirectory(path.to_string())
            };
            let _ = close_resource(resource, path).await;
            return Err(kind_err);
        }

        if let Resource::Pipe(_) = resource {
            let _ = close_resource(resource, path).await;
            return Err(Error::Unsupported(format!("deleting pipe {path}")));
        }

        let mut attempt = mark_deleted(&resource).await;

        // STATUS_CANNOT_DELETE means the file carries the read-only attribute.
        // POSIX says otherwise: permission to unlink comes from the *directory*,
        // so `rm` on a 0444 file succeeds - and tools rely on it (git chmods its
        // loose objects to 0444 and then has to be able to replace them). Clear
        // the attribute and try once more.
        if matches!(
            &attempt,
            Err(smb::Error::ReceivedErrorMessage(STATUS_CANNOT_DELETE, _))
        ) {
            tracing::debug!(%path, "file is marked read-only; clearing it to delete");
            let normal = smb::FileBasicInformation {
                creation_time: 0u64.into(),
                last_access_time: 0u64.into(),
                last_write_time: 0u64.into(),
                change_time: 0u64.into(),
                file_attributes: smb::FileAttributes::new().with_normal(true),
            };
            let cleared = match &resource {
                Resource::File(f) => f.set_info(normal).await,
                Resource::Directory(d) => d.set_info(normal).await,
                Resource::Pipe(_) => unreachable!("handled above"),
            };
            if cleared.is_ok() {
                attempt = mark_deleted(&resource).await;
            }
        }

        let marked = attempt.map_err(|e| map_smb_err(e, path.as_str()));

        let closed = close_resource(resource, path).await;
        marked.and(closed)
    }
}

#[async_trait]
impl Backend for SmbBackend {
    fn id(&self) -> &str {
        &self.id
    }

    fn describe(&self) -> String {
        self.target.url()
    }

    fn caps(&self) -> Caps {
        Caps {
            write: true,
            set_times: true,
            truncate: true,
            rename_replace: true,
            // SMB servers are case-insensitive in practice (and Windows clients
            // assume it), even when the underlying filesystem is not.
            case_sensitive: false,
            max_io: 1 << 20,
            // A share on the local network is cheap to re-read, and someone
            // else may change it at any moment.
            metadata_ttl: std::time::Duration::from_secs(10),
        }
    }

    async fn connect(&self) -> Result<()> {
        // The watchdog and a waiting request (`live_session`) may both decide
        // to reconnect; two sessions set up side by side would only replace
        // each other. Whoever had to wait takes what the other one got.
        let known = *self.newest.borrow();
        let _one_at_a_time = self.connecting.lock().await;
        if *self.newest.borrow() > known && self.session().is_ok() {
            return Ok(());
        }

        // Drop any previous session first: after a sleep/wake the old TCP
        // connection is dead. Its open handles are kept; each is re-opened on
        // the new session when next used (see `current_file`).
        //
        // Logging off is done on the side. A dead connection never answers the
        // LOGOFF, and waiting for it here used to add the library's whole reply
        // deadline to every reconnect.
        let old = self.session.lock().take();
        if let Some(old) = old {
            abandon(old);
        }
        self.establish().await
    }

    async fn disconnect(&self) -> Result<()> {
        // Unmounting is often what a user does *because* the server stopped
        // answering, so nothing here may wait on it for long.
        let handles: Vec<Arc<OpenFile>> = self.open.lock().drain().map(|(_, v)| v).collect();
        let closes = handles.into_iter().map(|h| async move {
            let file = h.file.lock().clone();
            let _ = tokio::time::timeout(CLOSE_WAIT, file.close()).await;
        });
        futures_util::future::join_all(closes).await;
        let old = self.session.lock().take();
        if let Some(old) = old {
            let _ = tokio::time::timeout(CLOSE_WAIT, old.client.close()).await;
        }
        Ok(())
    }

    async fn stat(&self, path: &RPath) -> Result<Attr> {
        self.patient_again("stat", || self.attr_of(path)).await
    }

    // Everything that talks to the server waits out a slow one the same way;
    // the work itself is in the `*_now` methods below.

    async fn readdir(&self, path: &RPath) -> Result<Vec<DirEntry>> {
        self.patient_again("readdir", || self.readdir_now(path)).await
    }

    async fn open(&self, path: &RPath, opts: OpenOpts) -> Result<BFile> {
        self.patient_again("open", || self.open_now(path, opts)).await
    }

    async fn create(&self, path: &RPath) -> Result<BFile> {
        self.patient("create", self.create_now(path)).await
    }

    async fn read_at(&self, f: BFile, offset: u64, len: u32) -> Result<Vec<u8>> {
        let _under_way = Transfer::begin(&self.transfers);
        self.patient_again("read", || self.read_at_now(f, offset, len)).await
    }

    async fn write_at(&self, f: BFile, offset: u64, data: &[u8]) -> Result<u32> {
        let _under_way = Transfer::begin(&self.transfers);
        self.patient_again("write", || self.write_at_now(f, offset, data)).await
    }

    async fn flush(&self, f: BFile) -> Result<()> {
        self.patient_again("flush", || self.flush_now(f)).await
    }

    async fn close(&self, f: BFile) -> Result<()> {
        let h = match self.open.lock().remove(&f.0) {
            Some(h) => h,
            None => return Ok(()),
        };
        // A handle from an earlier session has nothing left to close: the
        // server let go of it when that session ended.
        let current = self.session.lock().as_ref().map(|s| s.generation);
        if current != Some(h.generation.load(Ordering::Acquire)) {
            return Ok(());
        }
        let file = h.file.lock().clone();
        // Bounded, and a timeout is not a failure: every write already has its
        // own answer, and the CLOSE is on its way to the server. Release paths
        // (and an unmount) must not hang on a server that stopped answering.
        match tokio::time::timeout(CLOSE_WAIT, file.close()).await {
            Ok(r) => r.map_err(|e| map_smb_err(e, h.path.as_str())),
            Err(_) => {
                tracing::debug!(path = %h.path, "no answer to CLOSE in time; leaving it to the server");
                Ok(())
            }
        }
    }

    async fn set_len(&self, path: &RPath, f: Option<BFile>, len: u64) -> Result<()> {
        self.patient_again("truncate", || self.set_len_now(path, f, len)).await
    }

    async fn set_attr(&self, path: &RPath, f: Option<BFile>, set: &SetAttr) -> Result<()> {
        self.patient_again("setattr", || self.set_attr_now(path, f, set)).await
    }

    async fn mkdir(&self, path: &RPath) -> Result<()> {
        self.patient("mkdir", self.mkdir_now(path)).await
    }

    async fn unlink(&self, path: &RPath) -> Result<()> {
        self.patient("unlink", self.delete(path, false)).await
    }

    async fn rmdir(&self, path: &RPath) -> Result<()> {
        self.patient("rmdir", self.delete(path, true)).await
    }

    async fn rename(&self, from: &RPath, to: &RPath, replace: bool) -> Result<()> {
        self.patient("rename", self.rename_now(from, to, replace)).await
    }

    async fn statfs(&self) -> Result<FsStat> {
        self.patient_again("statfs", || self.statfs_now()).await
    }
}

impl SmbBackend {
    async fn readdir_now(&self, path: &RPath) -> Result<Vec<DirEntry>> {
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Open,
            attributes: smb::FileAttributes::new(),
            options: smb::CreateOptions::new().with_directory_file(true),
            desired_access: smb::FileAccessMask::new()
                .with_generic_read(true)
                .with_file_read_attributes(true),
        };
        let resource = self.open_resource(path, &args).await?;
        if !resource.is_dir() {
            let _ = close_resource(resource, path).await;
            return Err(Error::NotADirectory(path.to_string()));
        }
        let dir = Arc::new(resource.unwrap_dir());

        let mut out = Vec::new();
        {
            let mut stream =
                Directory::query::<smb::FileDirectoryInformation>(&dir, "*")
                    .await
                    .map_err(|e| map_smb_err(e, path.as_str()))?;
            while let Some(item) = stream.next().await {
                let info = item.map_err(|e| map_smb_err(e, path.as_str()))?;
                let name = String::try_from(info.file_name)
                    .map_err(|e| Error::Backend(format!("bad file name in {path}: {e}")))?;
                if name == "." || name == ".." {
                    continue;
                }
                let is_dir = info.file_attributes.directory();
                out.push(DirEntry {
                    name,
                    attr: Attr {
                        kind: if is_dir { FileKind::Dir } else { FileKind::File },
                        size: if is_dir { 0 } else { info.end_of_file },
                        crtime: filetime_to_system_time(*info.creation_time),
                        atime: filetime_to_system_time(*info.last_access_time),
                        mtime: filetime_to_system_time(*info.last_write_time),
                        ctime: filetime_to_system_time(*info.change_time),
                        readonly: info.file_attributes.readonly(),
                        hidden: info.file_attributes.hidden(),
                    },
                });
            }
        }
        dir.close().await.map_err(|e| map_smb_err(e, path.as_str()))?;
        Ok(out)
    }

    async fn open_now(&self, path: &RPath, opts: OpenOpts) -> Result<BFile> {
        let mut access = smb::FileAccessMask::new().with_file_read_attributes(true);
        if opts.read {
            access = access.with_generic_read(true);
        }
        if opts.write {
            access = access.with_generic_write(true);
        }
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Open,
            attributes: smb::FileAttributes::new(),
            options: smb::CreateOptions::new().with_non_directory_file(true),
            desired_access: access,
        };
        let (resource, generation) = self.open_resource_on(path, &args).await?;
        if resource.is_dir() {
            let _ = close_resource(resource, path).await;
            return Err(Error::IsADirectory(path.to_string()));
        }
        Ok(self.register(path, resource.unwrap_file(), generation, opts).await)
    }

    async fn create_now(&self, path: &RPath) -> Result<BFile> {
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Create,
            attributes: smb::FileAttributes::new(),
            options: smb::CreateOptions::new().with_non_directory_file(true),
            desired_access: smb::FileAccessMask::new()
                .with_generic_read(true)
                .with_generic_write(true)
                .with_file_read_attributes(true)
                .with_delete(true),
        };
        let (resource, generation) = self.open_resource_on(path, &args).await?;
        Ok(self
            .register(path, resource.unwrap_file(), generation, OpenOpts::read_write())
            .await)
    }

    async fn read_at_now(&self, f: BFile, offset: u64, len: u32) -> Result<Vec<u8>> {
        let h = self.handle(f)?;
        let file = self.readable_file(&h, offset + len as u64).await?;
        let mut buf = vec![0u8; len as usize];
        match file.read_at(&mut buf, offset).await {
            Ok(n) => {
                buf.truncate(n);
                Ok(buf)
            }
            // Reading at or past EOF is not an error for the layers above us.
            Err(smb::Error::ReceivedErrorMessage(STATUS_END_OF_FILE, _)) => Ok(Vec::new()),
            // The handle died under us. Re-open and try once more rather than
            // handing the application an I/O error for a recoverable condition.
            Err(smb::Error::ReceivedErrorMessage(
                STATUS_FILE_CLOSED | STATUS_INVALID_HANDLE,
                _,
            )) => {
                let fresh = self.force_reopen(&h).await?;
                let mut buf = vec![0u8; len as usize];
                match fresh.read_at(&mut buf, offset).await {
                    Ok(n) => {
                        buf.truncate(n);
                        Ok(buf)
                    }
                    Err(smb::Error::ReceivedErrorMessage(STATUS_END_OF_FILE, _)) => {
                        Ok(Vec::new())
                    }
                    Err(e) => Err(map_smb_err(e, h.path.as_str())),
                }
            }
            Err(e) => Err(map_smb_err(e, h.path.as_str())),
        }
    }

    async fn write_at_now(&self, f: BFile, offset: u64, data: &[u8]) -> Result<u32> {
        let h = self.handle(f)?;
        let file = self.current_file(&h).await?;
        let n = file
            .write_at(data, offset)
            .await
            .map_err(|e| map_smb_err(e, h.path.as_str()))?;
        Ok(n as u32)
    }

    async fn flush_now(&self, f: BFile) -> Result<()> {
        let h = self.handle(f)?;
        let file = self.current_file(&h).await?;
        file.flush()
            .await
            .map_err(|e| map_smb_err(smb::Error::IoError(e), h.path.as_str()))
    }

    async fn set_len_now(&self, path: &RPath, f: Option<BFile>, len: u64) -> Result<()> {
        let info = smb::FileEndOfFileInformation { end_of_file: len };
        if let Some(f) = f {
            let h = self.handle(f)?;
            // The handle may not have been opened with write access.
            let file = self.current_file(&h).await?;
            match file.set_info(info).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::debug!(%path, error = %e, "set_len on existing handle failed; reopening");
                }
            }
        }
        let args = FileCreateArgs::make_open_existing(
            smb::FileAccessMask::new()
                .with_generic_write(true)
                .with_file_read_attributes(true),
        );
        let resource = self.open_resource(path, &args).await?;
        let file = resource.unwrap_file();
        let r = file
            .set_len(len)
            .await
            .map_err(|e| map_smb_err(e, path.as_str()));
        let _ = file.close().await;
        r
    }

    async fn set_attr_now(&self, path: &RPath, _f: Option<BFile>, set: &SetAttr) -> Result<()> {
        // FILETIME 0 means "do not change", so only the requested fields are set.
        let attributes = match set.readonly {
            Some(true) => smb::FileAttributes::new().with_readonly(true),
            // Clearing read-only needs an explicit NORMAL, not an empty mask
            // (an empty mask is the "leave as is" encoding).
            Some(false) => smb::FileAttributes::new().with_normal(true),
            None => smb::FileAttributes::new(),
        };
        let info = smb::FileBasicInformation {
            creation_time: 0u64.into(),
            last_access_time: set.atime.map(system_time_to_filetime).unwrap_or(0).into(),
            last_write_time: set.mtime.map(system_time_to_filetime).unwrap_or(0).into(),
            change_time: 0u64.into(),
            file_attributes: attributes,
        };
        let args = FileCreateArgs::make_open_existing(
            smb::FileAccessMask::new()
                .with_file_write_attributes(true)
                .with_file_read_attributes(true),
        );
        let resource = self.open_resource(path, &args).await?;
        let r = match &resource {
            Resource::File(f) => f.set_info(info).await,
            Resource::Directory(d) => d.set_info(info).await,
            Resource::Pipe(_) => return Err(Error::Unsupported("set_attr on a pipe".into())),
        }
        .map_err(|e| map_smb_err(e, path.as_str()));
        close_resource(resource, path).await?;
        r
    }

    async fn mkdir_now(&self, path: &RPath) -> Result<()> {
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Create,
            attributes: smb::FileAttributes::new().with_directory(true),
            options: smb::CreateOptions::new().with_directory_file(true),
            desired_access: smb::FileAccessMask::new()
                .with_generic_read(true)
                .with_file_read_attributes(true),
        };
        let resource = self.open_resource(path, &args).await?;
        close_resource(resource, path).await
    }

    async fn rename_now(&self, from: &RPath, to: &RPath, replace: bool) -> Result<()> {
        let args = FileCreateArgs::make_open_existing(
            smb::FileAccessMask::new()
                .with_delete(true)
                .with_file_read_attributes(true),
        );
        let resource = self.open_resource(from, &args).await?;
        let info = smb::FileRenameInformation {
            replace_if_exists: replace.into(),
            root_directory: 0,
            // Share-relative, with no leading separator.
            file_name: self.share_relative(to).as_str().into(),
        };
        let r = match &resource {
            Resource::File(f) => f.set_info(info).await,
            Resource::Directory(d) => d.set_info(info).await,
            Resource::Pipe(_) => return Err(Error::Unsupported("rename of a pipe".into())),
        }
        .map_err(|e| map_smb_err(e, from.as_str()));
        close_resource(resource, from).await?;
        r
    }

    async fn statfs_now(&self) -> Result<FsStat> {
        let args = FileCreateArgs {
            disposition: smb::CreateDisposition::Open,
            attributes: smb::FileAttributes::new(),
            options: smb::CreateOptions::new().with_directory_file(true),
            desired_access: smb::FileAccessMask::new().with_file_read_attributes(true),
        };
        let root = RPath::root();
        let resource = self.open_resource(&root, &args).await?;
        let dir = resource.unwrap_dir();
        let info: smb::FileFsFullSizeInformation = dir
            .query_fs_info()
            .await
            .map_err(|e| map_smb_err(e, "statfs"))?;
        let _ = dir.close().await;

        let unit = info.sectors_per_allocation_unit as u64 * info.bytes_per_sector as u64;
        Ok(FsStat {
            total_bytes: info.total_allocation_units * unit,
            free_bytes: info.caller_available_allocation_units * unit,
            block_size: info.bytes_per_sector.max(512),
            total_files: 0,
            free_files: 0,
        })
    }
}

/// Marks an open resource for deletion (SMB has no "delete" verb).
async fn mark_deleted(resource: &Resource) -> std::result::Result<(), smb::Error> {
    let disposition = smb::FileDispositionInformation {
        delete_pending: true.into(),
    };
    match resource {
        Resource::File(f) => f.set_info(disposition).await,
        Resource::Directory(d) => d.set_info(disposition).await,
        Resource::Pipe(_) => Ok(()),
    }
}

async fn close_resource(resource: Resource, path: &RPath) -> Result<()> {
    match resource {
        Resource::File(f) => f.close().await,
        Resource::Directory(d) => d.close().await,
        Resource::Pipe(p) => p.close().await,
    }
    .map_err(|e| map_smb_err(e, path.as_str()))
}

/// Lets go of a session that is no longer used. On the side, and not for long:
/// a dead connection never answers the LOGOFF.
fn abandon(session: Session) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(CLOSE_WAIT, session.client.close()).await;
    });
}

/// The library's words for "this connection had already ended, so the request
/// was not sent". It has no error of its own for that.
const NEVER_SENT: &str = "Failed to send message to worker";

fn never_sent(e: &smb::Error) -> bool {
    matches!(e, smb::Error::MessageProcessingError(m) if m.contains(NEVER_SENT))
}

/// The same for errors of file reads, writes and flushes, which the library
/// only passes on as text.
fn says_connection_lost(text: &str) -> bool {
    [NEVER_SENT, "Failed to receive message", "Client connection is stopped", "Transport error"]
        .iter()
        .any(|known| text.contains(known))
}

/// Translates SMB failures into the core error space. Connection-level problems
/// must become `Offline`/`Timeout` so the mount manager retries instead of
/// reporting a permanent failure to the user.
pub fn map_smb_err(e: smb::Error, ctx: &str) -> Error {
    use smb::Error as E;
    match e {
        E::ReceivedErrorMessage(status, _) | E::UnexpectedMessageStatus(status) => {
            Error::from_nt_status(status, ctx)
        }
        E::NotFound(what) => Error::NotFound(format!("{ctx}: {what}")),
        E::SspiError(e) => Error::AuthFailed(format!("{ctx}: {e}")),
        E::UnsupportedAuthenticationMechanism(m) => {
            Error::AuthFailed(format!("{ctx}: unsupported auth mechanism {m}"))
        }
        E::IoError(e) => match e.kind() {
            std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof => Error::Offline(format!("{ctx}: {e}")),
            std::io::ErrorKind::TimedOut => Error::Timeout(format!("{ctx}: {e}")),
            _ if says_connection_lost(&e.to_string()) => Error::Offline(format!("{ctx}: {e}")),
            _ => Error::Io(e),
        },
        E::TransportError(e) => Error::Offline(format!("{ctx}: {e}")),
        E::MessageProcessingError(m) if says_connection_lost(&m) => {
            Error::Offline(format!("{ctx}: {m}"))
        }
        // The session this handle belonged to has been closed (a reconnect, or
        // the connection dropped): the remote is not there for it any more.
        E::ConnectionStopped => Error::Offline(format!("{ctx}: the connection was closed")),
        E::OperationTimeout(task, d) => {
            Error::Timeout(format!("{ctx}: {task:?} after {}s", d.as_secs()))
        }
        E::NegotiationError(m) => Error::Backend(format!("{ctx}: SMB negotiation failed: {m}")),
        E::InvalidArgument(m) => Error::InvalidArgument(format!("{ctx}: {m}")),
        E::UnsupportedOperation(m) => Error::Unsupported(format!("{ctx}: {m}")),
        other => Error::Backend(format!("{ctx}: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> SmbTarget {
        SmbTarget {
            host: "nas.local".into(),
            port: 445,
            share: "data".into(),
            user: "u".into(),
            password: "p".into(),
            subpath: None,
        }
    }

    #[test]
    fn share_relative_paths_are_smb_shaped() {
        let b = SmbBackend::new("t", target());
        assert_eq!(b.share_relative(&RPath::root()), "");
        assert_eq!(b.share_relative(&RPath::new("/a/b.txt")), "a\\b.txt");

        let mut t = target();
        t.subpath = Some("/team/docs".into());
        let b = SmbBackend::new("t", t);
        assert_eq!(b.share_relative(&RPath::root()), "team\\docs");
        assert_eq!(
            b.share_relative(&RPath::new("/a/b.txt")),
            "team\\docs\\a\\b.txt"
        );
    }

    #[test]
    fn non_default_port_goes_into_the_server_name() {
        let mut t = target();
        t.port = 4455;
        assert_eq!(t.server(), "nas.local:4455");
        assert_eq!(target().server(), "nas.local");
    }

    #[test]
    fn unc_paths_are_built_for_root_and_children() {
        let b = SmbBackend::new("t", target());
        let unc = b.unc(&RPath::root()).unwrap();
        assert_eq!(unc.server(), "nas.local");
        assert_eq!(unc.share(), Some("data"));
        assert_eq!(unc.path(), None);

        let unc = b.unc(&RPath::new("/dir/f.txt")).unwrap();
        assert_eq!(unc.path(), Some("dir\\f.txt"));
    }

    #[test]
    fn errors_are_classified_for_the_retry_logic() {
        let offline = map_smb_err(
            smb::Error::IoError(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
            "x",
        );
        assert!(offline.is_retryable(), "{offline}");

        let denied = map_smb_err(
            smb::Error::UnexpectedMessageStatus(0xC000_0022),
            "x",
        );
        assert_eq!(denied.errno(), 13);
    }

    #[tokio::test]
    async fn operations_before_connect_report_offline() {
        let b = SmbBackend::new("t", target());
        let err = b.stat(&RPath::root()).await.unwrap_err();
        assert!(err.is_retryable(), "{err}");
    }

    fn local_target(port: u16) -> SmbTarget {
        SmbTarget {
            host: "127.0.0.1".into(),
            port,
            ..target()
        }
    }

    /// A NAS spinning its disks up: the host takes connections, the reply to
    /// the request it already has just takes longer than usual. That must be
    /// waited for, not turned into an error after a fixed deadline.
    #[tokio::test]
    async fn a_slow_reply_from_a_server_that_is_there_is_waited_for() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        let b = SmbBackend::new("t", local_target(port));
        let slow = SLOW_AFTER + Duration::from_secs(2);
        let started = Instant::now();
        let got = b
            .patient("test", async {
                tokio::time::sleep(slow).await;
                Ok(42)
            })
            .await;
        assert_eq!(got.unwrap(), 42);
        assert!(started.elapsed() >= slow);
    }

    /// Nothing listening any more: report it as offline as soon as the reply is
    /// late, without sitting out the whole wake-up budget.
    #[tokio::test]
    async fn a_server_that_is_gone_is_reported_offline_without_the_long_wait() {
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let b = SmbBackend::new("t", local_target(port));
        let started = Instant::now();
        let err = b
            .patient("test", std::future::pending::<Result<()>>())
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Offline(_)), "{err}");
        assert!(
            started.elapsed() < SLOW_AFTER + REACH_TIMEOUT + Duration::from_secs(2),
            "took {:?}",
            started.elapsed()
        );
    }

    /// A local server that takes every connection and says nothing.
    async fn silent_server() -> SmbBackend {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                drop(sock);
            }
        });
        SmbBackend::new("t", local_target(port))
    }

    /// A request that finds no session sets one up, and that checks whether the
    /// server is there - with the very lock `patient` needs for its own check.
    /// On 2027-01-01 `patient` stopped polling the request while it waited for
    /// that lock, the request held it, and the watchdog hung for 21 hours on a
    /// NAS that was back after one minute.
    #[tokio::test]
    async fn a_request_that_is_itself_checking_the_server_is_not_frozen() {
        let b = silent_server().await;
        let request = b.patient("test", async {
            let _checking = b.reach.lock().await;
            tokio::time::sleep(SLOW_AFTER + Duration::from_secs(1)).await;
            Ok(42)
        });
        let got = tokio::time::timeout(SLOW_AFTER + RECHECK_EVERY, request).await;
        assert_eq!(got.expect("the request and the wait for it blocked each other").unwrap(), 42);
    }

    /// The same, one step removed: the request only queues for the lock. The
    /// lock is handed to waiters in order, so one that is not being polled
    /// when its turn comes keeps everybody behind it waiting.
    #[tokio::test]
    async fn a_request_queued_for_the_server_check_is_not_frozen() {
        let b = Arc::new(silent_server().await);
        let other = b.clone();
        tokio::spawn(async move {
            let _checking = other.reach.lock().await;
            tokio::time::sleep(SLOW_AFTER + Duration::from_secs(1)).await;
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        let request = b.patient("test", async {
            let _ = b.reachable().await;
            Ok(42)
        });
        let got = tokio::time::timeout(SLOW_AFTER + RECHECK_EVERY, request).await;
        assert_eq!(got.expect("the request and the wait for it blocked each other").unwrap(), 42);
    }

    #[test]
    fn the_library_deadline_leaves_the_decision_to_us() {
        assert_eq!(client_config().connection.timeout, Some(LIBRARY_TIMEOUT));
        assert!(LIBRARY_TIMEOUT > WAKE_BUDGET);
        assert!(SLOW_AFTER < WAKE_BUDGET);
    }

    /// The library ends a connection only for `NotConnected`; any other error
    /// makes it read again, and a reset comes back on every read. Fails with
    /// the published `smb-transport` 0.12.1, see `vendor/smb-transport`.
    #[tokio::test]
    async fn a_reset_connection_is_reported_as_gone() {
        use smb::transport::{SmbTransport, SmbTransportRead, TcpTransport, TransportError};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut transport = Box::new(TcpTransport::new(Duration::from_secs(5)));
        let (connected, accepted) = tokio::join!(
            SmbTransport::connect(transport.as_mut(), "nas", listener.local_addr().unwrap()),
            listener.accept()
        );
        connected.unwrap();
        let (server, _) = accepted.unwrap();
        server.set_zero_linger().unwrap();
        drop(server);

        let (mut read, _write) = transport.split().unwrap();
        let got = SmbTransportRead::receive_exact(read.as_mut(), &mut [0u8; 4]).await;
        assert!(matches!(got, Err(TransportError::NotConnected)), "{got:?}");
    }
}
