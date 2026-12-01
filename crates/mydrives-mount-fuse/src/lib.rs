//! FUSE mount provider.
//!
//! Used for development and CI on Linux, and on macOS when the user has macFUSE
//! installed. The kext-free macOS path is [`mydrives-mount-nfs`].
//!
//! Threading: fuser 0.18 hands every callback `&self`, so the session can run
//! several reader threads (`Config::n_threads`). Each callback blocks on the
//! async VFS with `Handle::block_on`, which is safe because fuser's session
//! threads are plain OS threads, not tokio workers. This gives real parallelism
//! (N in-flight requests) without requiring the reply objects to be `Send`.

// On macOS, FUSE means macFUSE (a kernel extension, with licence strings
// attached), so it is opt-in at build time; see the `macfuse` feature.
#![cfg(any(target_os = "linux", all(target_os = "macos", feature = "macfuse")))]

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use fuser::{
    BackgroundSession, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType, FopenFlags,
    Generation, INodeNo, LockOwner, MountOption, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyLock, ReplyOpen, ReplyStatfs,
    ReplyWrite, Request, SessionACL, TimeOrNow, WriteFlags,
};
use parking_lot::Mutex;
use tokio::runtime::Handle;

#[cfg(target_os = "macos")]
use mydrives_core::fuse_t;
use mydrives_core::error::{Error, Result};
use mydrives_core::mount::{MountProvider, MountSession, MountSpec, MountTarget};
use mydrives_core::types::{Attr, FileKind, Ino, OpenOpts, SetAttr};
use mydrives_core::vfs::Vfs;

/// How long the kernel may cache an entry/attribute reply. Kept short because the
/// remote can change behind our back; the VFS cache absorbs the repeated calls.
const TTL: Duration = Duration::from_secs(1);
const SESSION_THREADS: usize = 4;
/// Marks a directory handle, keeping it out of the VFS's file handle numbers.
/// See `opendir`.
const DIR_HANDLE_BIT: u64 = 1 << 63;
/// How long FUSE-T's helper gets to put the volume on the mount point.
///
/// A second or two, once macOS has been told the app may look for devices on
/// the local network. Until that is answered - and it is asked the first time
/// a newly installed app mounts - the Bonjour lookup FUSE-T does sits for
/// about half a minute, so the limit has to be generously past that or the
/// first mount after an install reports a failure that then mounts anyway.
#[cfg(all(target_os = "macos", feature = "macfuse"))]
const MOUNT_TIMEOUT: Duration = Duration::from_secs(90);

/// How long to let Bonjour notice that a drive's name is free again before
/// reporting the disconnect as done. See [`end_fuse_t_helper`].
#[cfg(all(target_os = "macos", feature = "macfuse"))]
const NAME_RELEASE_GRACE: Duration = Duration::from_millis(1200);

pub struct FuseProvider;

impl FuseProvider {
    pub fn new() -> Self {
        FuseProvider
    }
}

impl Default for FuseProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl MountProvider for FuseProvider {
    fn name(&self) -> &'static str {
        "fuse"
    }

    fn probe(&self) -> Result<()> {
        // macOS has two FUSE implementations and they are checked differently:
        // macFUSE is a kernel extension and shows up as `/dev/fuse`, while
        // FUSE-T runs entirely in user space - there is no device node, only
        // the library we are linked against.
        #[cfg(target_os = "macos")]
        {
            if fuse_t::is_installed() {
                return Ok(());
            }
            if !PathBuf::from("/dev/fuse").exists() {
                return Err(Error::Unsupported(format!(
                    "FUSE-T is not installed ({}); it is what puts a drive in Finder's sidebar. \
                     Until then the 'nfs' provider is used, which needs nothing installed",
                    fuse_t::LIBRARY
                )));
            }
            return Ok(());
        }

        #[cfg(not(target_os = "macos"))]
        {
            if !PathBuf::from("/dev/fuse").exists() {
                return Err(Error::Unsupported(
                    "/dev/fuse is missing; load the fuse module or run in a container with --device /dev/fuse".into(),
                ));
            }
            // Unprivileged mounts go through the setuid helper; root can mount directly.
            let euid = unsafe { libc::geteuid() };
            if euid != 0 && which("fusermount3").is_none() && which("fusermount").is_none() {
                return Err(Error::Unsupported(
                    "neither fusermount3 nor fusermount is on PATH, and we are not root".into(),
                ));
            }
            Ok(())
        }
    }

    fn supports(&self, target: &MountTarget) -> bool {
        matches!(target, MountTarget::Path(_))
    }

    fn mount(
        &self,
        spec: &MountSpec,
        vfs: Arc<Vfs>,
        rt: Handle,
    ) -> Result<Box<dyn MountSession>> {
        let path = match &spec.target {
            MountTarget::Path(p) => p.clone(),
            MountTarget::Drive(_) => {
                return Err(Error::InvalidArgument(
                    "FUSE cannot mount on a drive letter".into(),
                ))
            }
        };

        let mut options = vec![
            // Shows up as the device in `df` / Finder, so the user can tell which
            // remote a mount belongs to.
            MountOption::FSName(format!("mydrives-{}", spec.id)),
            MountOption::Subtype("mydrives".into()),
            MountOption::NoAtime,
            MountOption::NoSuid,
            MountOption::NoDev,
        ];
        options.push(if spec.readonly {
            MountOption::RO
        } else {
            MountOption::RW
        });

        // The two macOS FUSE implementations want different things, and they
        // are told apart by which one is installed.
        #[cfg(all(target_os = "macos", feature = "macfuse"))]
        if fuse_t::is_installed() {
            // FUSE-T mounts `fuse-t:/<volname>` over NFS by building the
            // `mount` command as one string and splitting it on spaces, so a
            // name like "거북이 NAS" tears the command in half and the mount
            // hangs. Measured: `mount_nfs ... fuse-t:/dev mount /Volumes/x`.
            // Leaving the name out makes Finder use the mount point's name,
            // which is the share name - exactly what the path already says.
            //
            // What the sidebar prints, though, is the *server* the volume came
            // from, and that defaults to "fuse-t" for every drive. `location`
            // renames it, so the row reads like the drive.
            options.push(MountOption::CUSTOM(format!(
                "location={}",
                location_name(&spec.volume_name)
            )));
            // Keeps macOS from littering the remote with `._` sidecar files.
            options.push(MountOption::CUSTOM("noappledouble".into()));
        } else {
            // macFUSE: `local` sets MNT_LOCAL, which is what puts a volume in
            // Finder's sidebar next to the external disks, and `volname` is
            // the name printed there.
            options.push(MountOption::CUSTOM("local".into()));
            if !spec.volume_name.trim().is_empty() {
                options.push(MountOption::CUSTOM(format!(
                    "volname={}",
                    spec.volume_name.trim()
                )));
            }
            // Keeps macOS from littering the remote with `._` sidecar files.
            options.push(MountOption::CUSTOM("noappledouble".into()));
        }

        let mut config = Config::default();
        config.mount_options = options;
        config.acl = SessionACL::Owner;
        // Extra reader threads need the FUSE device to be cloneable
        // (`FUSE_DEV_IOC_CLONE`). FUSE-T is not a device at all - the session
        // is a socket to its helper - so the clones read from a file
        // descriptor that is not theirs and requests go unanswered: the mount
        // hangs on the first STATFS. One reader is correct there; the work
        // still happens on the tokio runtime behind it.
        #[cfg(target_os = "macos")]
        let threads = if fuse_t::is_installed() { 1 } else { SESSION_THREADS };
        #[cfg(not(target_os = "macos"))]
        let threads = SESSION_THREADS;
        config.n_threads = Some(threads);

        let fs = FuseFs {
            vfs,
            rt,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            readonly: spec.readonly,
            locks: Locks::default(),
        };

        // Whatever is still serving this mount point from an agent that died
        // has to go first, or the new helper takes a numbered name and the
        // mount connects to the ghost.
        #[cfg(all(target_os = "macos", feature = "macfuse"))]
        if fuse_t::is_installed() {
            end_stray_fuse_t_helpers(&path);
        }

        let session = fuser::spawn_mount(fs, &path, &config).map_err(|e| {
            Error::Backend(format!("FUSE mount of {} failed: {e}", path.display()))
        })?;

        tracing::info!(mountpoint = %path.display(), "FUSE session started");

        // FUSE-T mounts the volume from its helper *after* the session is up,
        // which takes a second or two. Until then the path is still the empty
        // directory underneath, and whoever we just told "mounted" - the tray,
        // a script, the user - is looking at the wrong thing. Worse, files
        // written into that window disappear under the volume when it lands.
        #[cfg(all(target_os = "macos", feature = "macfuse"))]
        if fuse_t::is_installed() && !wait_until_mounted(&path, MOUNT_TIMEOUT) {
            let _ = session.umount_and_join();
            // The helper of a mount that never landed keeps the drive's name
            // just like one whose mount ended; the retry needs it gone.
            end_fuse_t_helper(&path);
            return Err(Error::Backend(format!(
                "FUSE-T did not finish mounting {} within {} s. If macOS asked \
                 whether MyDrives may find devices on the local network, the \
                 mount is waiting for that answer",
                path.display(),
                MOUNT_TIMEOUT.as_secs()
            )));
        }

        // Remembered now, while the helper still shows its arguments: one that
        // crashes turns into a nameless zombie that `end_fuse_t_helper` (which
        // finds helpers by their arguments) can no longer recognise or reap.
        #[cfg(all(target_os = "macos", feature = "macfuse"))]
        let helpers = if fuse_t::is_installed() {
            fuse_t_helpers(&path, false)
        } else {
            Vec::new()
        };
        #[cfg(not(all(target_os = "macos", feature = "macfuse")))]
        let helpers = Vec::new();

        Ok(Box::new(FuseMount {
            path,
            session: Mutex::new(Some(session)),
            helpers,
        }))
    }
}

/// Is `path` the root of a mounted volume right now?
///
/// `statfs` answers for the volume the path lives on, so a mount point that is
/// still a plain directory reports the volume underneath it instead of itself.
#[cfg(all(target_os = "macos", feature = "macfuse"))]
fn is_mount_point(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(real) = std::fs::canonicalize(path) else {
        return false;
    };
    let Ok(c_path) = std::ffi::CString::new(real.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
        return false;
    }
    let on = unsafe { std::ffi::CStr::from_ptr(st.f_mntonname.as_ptr()) };
    std::path::Path::new(OsStr::from_bytes(on.to_bytes())) == real
}

/// Waits for FUSE-T's helper to finish putting the volume on `path`.
#[cfg(all(target_os = "macos", feature = "macfuse"))]
fn wait_until_mounted(path: &std::path::Path, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if is_mount_point(path) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Only the Linux probe looks for the setuid mount helper; macOS has FUSE-T.
#[cfg(not(target_os = "macos"))]
fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(bin))
            .find(|p| p.is_file())
    })
}

struct FuseMount {
    path: PathBuf,
    session: Mutex<Option<BackgroundSession>>,
    /// FUSE-T helper pids serving this mount (our children), for reaping.
    helpers: Vec<i32>,
}

impl FuseMount {
    /// Collects the exit status of helpers that already ended - a crashed one
    /// stays a zombie for as long as the agent runs otherwise. Never blocks,
    /// and only ever touches this mount's own children.
    fn reap_helpers(&self) {
        #[cfg(unix)]
        for &pid in &self.helpers {
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        }
    }
}

impl MountSession for FuseMount {
    fn mountpoint(&self) -> String {
        self.path.display().to_string()
    }

    fn unmount(self: Box<Self>) -> Result<()> {
        // A FUSE-T mount is smbfs served by a loopback helper. fuser's plain
        // unmount(2) blocks in the kernel whenever the volume is busy - a
        // Finder window on it, Spotlight indexing, a `._` write - and if the
        // helper then stops while it waits, the mount wedges with no server
        // and nothing but `umount -f` clears it (measured: a disconnect left
        // the whole agent stuck in uninterruptible wait). So force it first:
        // the kernel tears the mount down even while busy, and the caller has
        // already flushed and released open files before reaching here.
        let forced = force_unmount_fuse_t(&self.path);
        // With the volume gone, the helper is ended *before* the session is
        // joined. fuser's join waits for its reader thread to see the channel
        // close, and on FUSE-T that channel is the socket to the helper: while
        // the helper lives the read never returns and the join hangs. Ending
        // it first closes the socket, so the thread exits and the join
        // returns at once. (On the unforced path - macFUSE, Linux - the mount
        // is gone the normal way and the helper, if any, is ended after.)
        if forced {
            end_fuse_t_helper(&self.path);
        }
        // A session whose thread already ended lost its volume before we got
        // here (see `is_alive`); there is nothing left to unmount, and the
        // "not mounted" that follows is not a reason to refuse the disconnect.
        let already_gone = !self.is_alive();
        let session = self.session.lock().take();
        let result = match session {
            Some(s) => match s.umount_and_join() {
                Ok(()) => Ok(()),
                // The forced unmount already cleared it, so fuser then finding
                // nothing mounted is the expected outcome, not a failure.
                Err(_) if forced || already_gone => Ok(()),
                Err(e) => Err(Error::Backend(format!(
                    "unmounting {} failed: {e}",
                    self.path.display()
                ))),
            },
            None => Ok(()),
        };
        if !forced {
            end_fuse_t_helper(&self.path);
        }
        self.reap_helpers();
        result
    }

    /// The session thread runs for as long as the kernel side is connected.
    /// When FUSE-T's helper dies the socket closes and the thread ends - while
    /// nothing else in the agent notices. Measured on 2026-12-01: the helper
    /// of a QNAP drive crashed, the volume vanished from Finder, and the agent
    /// went on reporting it mounted and probing the NAS for an hour.
    fn is_alive(&self) -> bool {
        self.session
            .lock()
            .as_ref()
            .is_some_and(|s| !s.guard.is_finished())
    }
}

/// Force-unmounts a FUSE-T volume, returning true when it did the unmount.
///
/// `MNT_FORCE` is what lets the kernel drop an smbfs mount that is busy or has
/// lost its server, where the ordinary unmount blocks indefinitely. Only used
/// for FUSE-T, and only on macOS; everywhere else the gentle unmount is right.
/// A later "not mounted" from fuser is then expected, so the caller is told
/// this ran.
#[cfg_attr(not(all(target_os = "macos", feature = "macfuse")), allow(dead_code))]
fn force_unmount_fuse_t(path: &std::path::Path) -> bool {
    #[cfg(all(target_os = "macos", feature = "macfuse"))]
    {
        if !fuse_t::is_installed() {
            return false;
        }
        use std::os::unix::ffi::OsStrExt;
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        unsafe { libc::unmount(c_path.as_ptr(), libc::MNT_FORCE) == 0 }
    }
    #[cfg(not(all(target_os = "macos", feature = "macfuse")))]
    {
        let _ = path;
        false
    }
}

/// Ends the FUSE-T helper that was serving a mount point.
///
/// FUSE-T does not serve the volume from this process: `libfuse-t` starts
/// `/usr/local/bin/go-nfsv4` as a child of ours, which publishes the volume
/// over Bonjour under the name in `--location` and speaks NFS to us. Unmounting
/// ends our side of it, and the helper carries on running - still holding that
/// Bonjour name.
///
/// The effect is cumulative and very visible: connect and disconnect a drive
/// called "FTP" a few times and Finder shows FTP-1, FTP-2, FTP-5, FTP-6, each
/// mount taking the next free number because the previous helpers never let go
/// of theirs. Measured on one machine: two mounts, seven helpers.
///
/// Helpers are our own children and carry the mount point as their last
/// argument, which is enough to find exactly the one that belongs to this mount
/// and leave every other drive's alone.
#[cfg_attr(not(all(target_os = "macos", feature = "macfuse")), allow(dead_code))]
fn end_fuse_t_helper(mountpoint: &std::path::Path) {
    #[cfg(all(target_os = "macos", feature = "macfuse"))]
    {
        if !fuse_t::is_installed() {
            return;
        }
        let helpers = fuse_t_helpers(mountpoint, false);
        for &pid in &helpers {
            unsafe { libc::kill(pid, libc::SIGTERM) };
        }
        if helpers.is_empty() {
            return;
        }
        // The helper does not act on SIGTERM - measured: it was still running,
        // and still advertising, three seconds later - so the polite signal is
        // only a courtesy and SIGKILL is what actually ends it. The mount it
        // served is already gone by this point, so nothing is lost with it.
        std::thread::sleep(std::time::Duration::from_millis(300));
        for pid in helpers {
            if unsafe { libc::kill(pid, 0) } == 0 {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
            // They are our children: without reaping them they stay as zombies
            // in every process listing for as long as the agent runs.
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            tracing::info!(pid, mountpoint = %mountpoint.display(), "FUSE-T 헬퍼를 정리했습니다");
        }
        // Bonjour frees the drive's name a moment after the helper that
        // registered it exits, not the instant it does. Reconnecting inside
        // that window makes macOS hand out "<name>-2" to avoid clashing with a
        // registration that is on its way out - and the drive then keeps the
        // number. Measured: a reconnect two seconds after disconnect took the
        // suffix, one with a few seconds' gap did not. The wait is on the
        // disconnect side, where a moment costs nothing.
        std::thread::sleep(NAME_RELEASE_GRACE);
    }
    #[cfg(not(all(target_os = "macos", feature = "macfuse")))]
    let _ = mountpoint;
}

/// Ends helpers serving `mountpoint` that no agent owns any more.
///
/// An agent that is killed rather than stopped - launchd's grace period
/// running out, a crash, a developer's kill - leaves its helpers running under
/// launchd, each still advertising the drive's name and still holding the port
/// the kernel's SMB client connected to. The next mount of the same drive then
/// registers as "<name>-1", and `mount_smbfs` resolves the *old* name to the
/// dead helper and fails or hangs - measured three times in one evening. So
/// before a mount, whatever still serves that mount point is ended, whoever
/// started it. Nothing is lost: an unowned helper has no session behind it.
#[cfg(all(target_os = "macos", feature = "macfuse"))]
fn end_stray_fuse_t_helpers(mountpoint: &std::path::Path) {
    let strays = fuse_t_helpers(mountpoint, true);
    if strays.is_empty() {
        return;
    }
    for &pid in &strays {
        unsafe { libc::kill(pid, libc::SIGKILL) };
        // Reaps it if it happens to be ours; harmless otherwise.
        let mut status = 0;
        unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        tracing::warn!(pid, mountpoint = %mountpoint.display(), "주인 없는 FUSE-T 헬퍼를 정리했습니다");
    }
    std::thread::sleep(NAME_RELEASE_GRACE);
}

/// Pids of the `go-nfsv4` helpers serving `mountpoint` - this process's own
/// children, or with `any_parent` every process's.
#[cfg(all(target_os = "macos", feature = "macfuse"))]
fn fuse_t_helpers(mountpoint: &std::path::Path, any_parent: bool) -> Vec<i32> {
    let me = std::process::id().to_string();
    let listing = std::process::Command::new("/bin/ps")
        .args(["-o", "pid=,ppid=,args=", "-ax"])
        .output();
    let Ok(listing) = listing else {
        return Vec::new();
    };
    let wanted = mountpoint.to_string_lossy();
    String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let pid: i32 = parts.next()?.parse().ok()?;
            let ppid = parts.next()?;
            if !any_parent && ppid != me {
                return None;
            }
            let args = line.split_once(ppid)?.1;
            // The mount point is the helper's last argument; matching the whole
            // word keeps `/MyDrives/x` from matching `/MyDrives/x-2`.
            let last = args.split_whitespace().next_back()?;
            (args.contains("go-nfsv4") && last == wanted).then_some(pid)
        })
        .collect()
}

impl Drop for FuseMount {
    fn drop(&mut self) {
        // Backstop: a dropped session must not leave a dangling mount point -
        // nor a helper still advertising the drive's name.
        if let Some(session) = self.session.lock().take() {
            tracing::warn!(mountpoint = %self.path.display(), "FUSE mount dropped without unmount()");
            drop(session);
            end_fuse_t_helper(&self.path);
        }
    }
}

struct FuseFs {
    vfs: Arc<Vfs>,
    rt: Handle,
    uid: u32,
    gid: u32,
    readonly: bool,
    locks: Locks,
}

/// One byte range a program has locked, `start..=end` as POSIX counts it.
#[derive(Clone, Copy, Debug)]
struct LockRange {
    owner: u64,
    start: u64,
    end: u64,
    write: bool,
    pid: u32,
}

impl LockRange {
    fn overlaps(&self, start: u64, end: u64) -> bool {
        self.start <= end && start <= self.end
    }

    fn conflicts_with(&self, owner: u64, start: u64, end: u64, write: bool) -> bool {
        self.owner != owner && (write || self.write) && self.overlaps(start, end)
    }
}

/// POSIX advisory locks, kept in this process.
///
/// A remote share speaks no lock protocol we can forward to, but every program
/// on this machine reaches the drive through this one server - so a table here
/// is real mutual exclusion between them, which is what sqlite and anything
/// else that locks a file is asking for. It is the same answer the kernel
/// gives a FUSE filesystem that does not implement locking itself; without it
/// `sqlite3` cannot so much as create a database on the mount.
#[derive(Default)]
struct Locks {
    by_inode: Mutex<std::collections::HashMap<u64, Vec<LockRange>>>,
}

impl Locks {
    /// The lock that would block this request, if any.
    fn conflict(&self, ino: u64, owner: u64, start: u64, end: u64, write: bool) -> Option<LockRange> {
        let table = self.by_inode.lock();
        table
            .get(&ino)?
            .iter()
            .find(|l| l.conflicts_with(owner, start, end, write))
            .copied()
    }

    /// Takes or releases a range. `Err(())` means another owner holds it.
    fn set(
        &self,
        ino: u64,
        owner: u64,
        start: u64,
        end: u64,
        typ: Option<bool>,
        pid: u32,
    ) -> std::result::Result<(), ()> {
        if let Some(write) = typ {
            if self.conflict(ino, owner, start, end, write).is_some() {
                return Err(());
            }
        }
        let mut table = self.by_inode.lock();
        let ranges = table.entry(ino).or_default();
        // The owner's own ranges give way: a new lock over them replaces them,
        // which is how an upgrade, a downgrade and an unlock all work.
        let mut kept: Vec<LockRange> = Vec::with_capacity(ranges.len() + 2);
        for range in ranges.iter() {
            if range.owner != owner || !range.overlaps(start, end) {
                kept.push(*range);
                continue;
            }
            if range.start < start {
                kept.push(LockRange { end: start - 1, ..*range });
            }
            if range.end > end {
                kept.push(LockRange { start: end + 1, ..*range });
            }
        }
        if let Some(write) = typ {
            kept.push(LockRange { owner, start, end, write, pid });
        }
        if kept.is_empty() {
            table.remove(&ino);
        } else {
            *ranges = kept;
        }
        Ok(())
    }

    /// Drops everything an owner holds on a file. POSIX releases a process's
    /// locks as soon as it closes any descriptor for the file.
    fn release_owner(&self, ino: u64, owner: u64) {
        let mut table = self.by_inode.lock();
        if let Some(ranges) = table.get_mut(&ino) {
            ranges.retain(|l| l.owner != owner);
            if ranges.is_empty() {
                table.remove(&ino);
            }
        }
    }
}

impl FuseFs {
    fn attr(&self, ino: Ino, attr: &Attr) -> FileAttr {
        file_attr(self.uid, self.gid, self.readonly, ino, attr)
    }

    /// The pieces a request needs once it has left this struct behind: the
    /// VFS and what goes into every `FileAttr`.
    fn detach(&self) -> (Arc<Vfs>, u32, u32, bool) {
        (self.vfs.clone(), self.uid, self.gid, self.readonly)
    }
}

/// Builds the attributes the kernel sees. A free function so a request handled
/// on the runtime, after the callback has returned, can build them too.
fn file_attr(uid: u32, gid: u32, readonly: bool, ino: Ino, attr: &Attr) -> FileAttr {
    {
        FileAttr {
            ino: INodeNo(ino),
            size: attr.size,
            blocks: attr.size.div_ceil(512),
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
            crtime: attr.crtime,
            kind: match attr.kind {
                FileKind::Dir => FileType::Directory,
                FileKind::File => FileType::RegularFile,
            },
            perm: if readonly {
                attr.unix_mode() & 0o555
            } else {
                attr.unix_mode()
            },
            nlink: if attr.is_dir() { 2 } else { 1 },
            uid,
            gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }
}

/// POSIX errno for a core error, in the shape fuser wants.
/// The name FUSE-T announces the mount under, which is what Finder prints in
/// the sidebar.
///
/// The name ends up inside a Bonjour service name (`<name>._smb._tcp.local`)
/// that macOS has to resolve before it can mount, so it is **ASCII only**:
/// `거북이-NAS` is accepted by FUSE-T and then never resolves, and the mount
/// dies with "Short read of FUSE request header". Whitespace becomes `-`
/// (FUSE-T splits the mount command on spaces), everything outside
/// `A-Za-z0-9._-` is dropped, and a DNS label has 63 bytes to spend.
///
/// What the user named the drive is what the sidebar says. An earlier version
/// put the application's name in front of every one of them, in case a drive
/// called "거북이 NAS" came out as plain "NAS" and collided with a real NAS on
/// the network. That traded a rare collision for a name nobody asked for on
/// *every* drive - and Bonjour resolves collisions by itself anyway, by
/// appending a number. Only a name with nothing usable left in it falls back to
/// the application's.
// Only the FUSE-T branch calls it; the tests cover it everywhere.
#[cfg_attr(
    not(all(target_os = "macos", feature = "macfuse")),
    allow(dead_code)
)]
fn location_name(volume_name: &str) -> String {
    const APP: &str = "MyDrives";
    const LABEL_MAX: usize = 63;

    let mut out = String::new();
    for ch in volume_name.trim().chars() {
        let ch = if ch.is_whitespace() { '-' } else { ch };
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')) {
            continue;
        }
        if ch == '-' && out.ends_with('-') {
            continue;
        }
        if out.len() == LABEL_MAX {
            break;
        }
        out.push(ch);
    }
    match out.trim_matches(['-', '.', '_']) {
        "" => APP.to_string(),
        name => name.to_string(),
    }
}

fn errno(e: &Error) -> Errno {
    match e.errno() {
        2 => Errno::ENOENT,
        5 => Errno::EIO,
        13 => Errno::EACCES,
        16 => Errno::EBUSY,
        17 => Errno::EEXIST,
        20 => Errno::ENOTDIR,
        21 => Errno::EISDIR,
        22 => Errno::EINVAL,
        30 => Errno::EROFS,
        38 => Errno::ENOSYS,
        // Network trouble: ETIMEDOUT/EHOSTDOWN are the honest answers, and both
        // make applications report "the server is not responding" rather than
        // "the file is corrupt".
        110 => Errno::ETIMEDOUT,
        112 => Errno::EIO,
        39 => Errno::ENOTEMPTY,
        _ => Errno::EIO,
    }
}

fn name_of(name: &OsStr) -> String {
    // Remote stores are UTF-16 (SMB) or UTF-8 (everything else); a lossy
    // conversion is the only sane option for the rare invalid sequence, and it
    // must not panic the session thread.
    name.to_string_lossy().to_string()
}

fn time_or_now(t: TimeOrNow) -> SystemTime {
    match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    }
}

impl fuser::Filesystem for FuseFs {
    // Lookups, attribute reads, listings and reads are answered from a task on
    // the runtime rather than inline. FUSE-T hands us requests on a single
    // thread (its channel is a socket that cannot be cloned), so answering
    // inline meant one network round trip at a time: a folder of forty
    // entries that Finder stats one by one took forty round trips in a row.
    // Spawned, the requests overlap and the kernel still sees each reply as
    // soon as it is ready. Writes and everything that changes state stay
    // inline, in the order the kernel sent them.
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name_of(name);
        let (vfs, uid, gid, ro) = self.detach();
        self.rt.spawn(async move {
            match vfs.lookup(parent.0, &name).await {
                Ok((ino, attr)) => {
                    reply.entry(&TTL, &file_attr(uid, gid, ro, ino, &attr), Generation(0))
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    fn forget(&self, _req: &Request, ino: INodeNo, _nlookup: u64) {
        self.vfs.forget(ino.0);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let (vfs, uid, gid, ro) = self.detach();
        self.rt.spawn(async move {
            match vfs.getattr(ino.0).await {
                Ok(attr) => reply.attr(&TTL, &file_attr(uid, gid, ro, ino.0, &attr)),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        // chmod/chown are accepted and ignored: network shares have no POSIX
        // ownership of their own, and failing them breaks `cp -p`, rsync and
        // Finder copies for no benefit.
        let set = SetAttr {
            size,
            mtime: mtime.map(time_or_now),
            atime: atime.map(time_or_now),
            readonly: None,
        };
        match self.rt.block_on(self.vfs.setattr(ino.0, set)) {
            Ok(attr) => reply.attr(&TTL, &self.attr(ino.0, &attr)),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let name = name_of(name);
        match self.rt.block_on(self.vfs.mkdir(parent.0, &name)) {
            Ok((ino, attr)) => reply.entry(&TTL, &self.attr(ino, &attr), Generation(0)),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name_of(name);
        match self.rt.block_on(self.vfs.unlink(parent.0, &name)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let name = name_of(name);
        match self.rt.block_on(self.vfs.rmdir(parent.0, &name)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let name = name_of(name);
        let newname = name_of(newname);
        // POSIX rename replaces the destination; RENAME_NOREPLACE would be the
        // exception, but the kernel only sends it when we advertise support.
        match self.rt.block_on(
            self.vfs
                .rename(parent.0, &name, newparent.0, &newname, true),
        ) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        let opts = OpenOpts::from_unix_flags(flags.0);
        match self.rt.block_on(self.vfs.open(ino.0, opts)) {
            Ok(fh) => reply.opened(FileHandle(fh), FopenFlags::empty()),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let name = name_of(name);
        let opts = OpenOpts::from_unix_flags(flags);
        match self.rt.block_on(self.vfs.create(parent.0, &name, opts)) {
            Ok((fh, ino, attr)) => reply.created(
                &TTL,
                &self.attr(ino, &attr),
                Generation(0),
                FileHandle(fh),
                FopenFlags::empty(),
            ),
            Err(e) => reply.error(errno(&e)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let vfs = self.vfs.clone();
        self.rt.spawn(async move {
            match vfs.read(fh.0, offset, size).await {
                Ok(data) => reply.data(&data),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.rt.block_on(self.vfs.write(fh.0, offset, data)) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        // A close releases that program's locks on the file, and flush is where
        // the kernel tells us a descriptor is going away.
        self.locks.release_owner(ino.0, lock_owner.0);
        match self.rt.block_on(self.vfs.flush(fh.0)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn getlk(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        lock_owner: LockOwner,
        start: u64,
        end: u64,
        typ: i32,
        pid: u32,
        reply: ReplyLock,
    ) {
        let write = typ == libc::F_WRLCK as i32;
        match self.locks.conflict(ino.0, lock_owner.0, start, end, write) {
            Some(l) => reply.locked(
                l.start,
                l.end,
                if l.write { libc::F_WRLCK } else { libc::F_RDLCK } as i32,
                l.pid,
            ),
            None => reply.locked(start, end, libc::F_UNLCK as i32, pid),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn setlk(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        lock_owner: LockOwner,
        start: u64,
        end: u64,
        typ: i32,
        pid: u32,
        _sleep: bool,
        reply: ReplyEmpty,
    ) {
        // `sleep` asks us to wait for the range instead of failing. Answering
        // EAGAIN is the honest reply we can give today: the callers that matter
        // (sqlite, git) retry a busy lock themselves.
        let typ = match typ as i32 {
            t if t == libc::F_UNLCK as i32 => None,
            t if t == libc::F_WRLCK as i32 => Some(true),
            _ => Some(false),
        };
        match self.locks.set(ino.0, lock_owner.0, start, end, typ, pid) {
            Ok(()) => reply.ok(),
            Err(()) => reply.error(Errno::EAGAIN),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        match self.rt.block_on(self.vfs.flush(fh.0)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(owner) = lock_owner {
            self.locks.release_owner(ino.0, owner.0);
        }
        match self.rt.block_on(self.vfs.release(fh.0)) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(&e)),
        }
    }

    /// FUSE-T's SMB backend rejects a directory handle of 0 with "bad file
    /// descriptor", so one is handed out even though we do not need it:
    /// `readdir` works from the inode. The kernel never looks at the value.
    ///
    /// It has to stay clear of the VFS's file handles, which start at 1:
    /// FUSE-T keeps one handle table for both, so the root directory's handle
    /// and the first file's handle were the same number. The first copy into a
    /// fresh mount then failed with "fcopyfile failed: Bad file descriptor"
    /// and left a truncated file behind. The top bit is free - the VFS counts
    /// up from 1 - so directories live above it.
    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(DIR_HANDLE_BIT | ino.0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let vfs = self.vfs.clone();
        self.rt.spawn(async move {
            let entries = match vfs.readdir(ino.0).await {
                Ok(e) => e,
                Err(e) => return reply.error(errno(&e)),
            };
            // "." and ".." are ours to synthesize; the VFS never reports them.
            let parent_ino = match vfs.path_of(ino.0).ok().and_then(|p| p.parent()) {
                Some(parent) => vfs.intern(&parent, FileKind::Dir),
                None => ino.0,
            };
            let mut all: Vec<(Ino, FileType, String)> = vec![
                (ino.0, FileType::Directory, ".".to_string()),
                (parent_ino, FileType::Directory, "..".to_string()),
            ];
            for (child_ino, entry) in entries {
                all.push((
                    child_ino,
                    match entry.attr.kind {
                        FileKind::Dir => FileType::Directory,
                        FileKind::File => FileType::RegularFile,
                    },
                    entry.name,
                ));
            }
            for (i, (child, kind, name)) in all.into_iter().enumerate().skip(offset as usize) {
                // The offset the kernel sends back is "where to resume", so it
                // is the index *after* this entry.
                if reply.add(INodeNo(child), i as u64 + 1, kind, &name) {
                    break;
                }
            }
            reply.ok();
        });
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // From a task, like the other remote-bound requests: answered inline,
        // a slow server held FUSE-T's one reader thread and with it every other
        // request on the volume. `Vfs::statfs` never fails (an error here takes
        // a FUSE-T volume down), so the error arm is only a formality.
        let vfs = self.vfs.clone();
        self.rt.spawn(async move {
            match vfs.statfs().await {
                Ok(st) => {
                    let bsize = st.block_size.max(512);
                    let blocks = st.total_bytes / bsize as u64;
                    let free = st.free_bytes / bsize as u64;
                    reply.statfs(blocks, free, free, st.total_files, st.free_files, bsize, 255, bsize)
                }
                Err(e) => reply.error(errno(&e)),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_reports_why_it_cannot_mount() {
        let p = FuseProvider::new();
        assert_eq!(p.name(), "fuse");
        assert!(p.supports(&MountTarget::Path("/tmp/x".into())));
        assert!(!p.supports(&MountTarget::Drive('Z')));
        // probe() may legitimately fail (no /dev/fuse in a sandbox); it must
        // always explain itself rather than panic.
        if let Err(e) = p.probe() {
            assert!(!e.to_string().is_empty());
        }
    }

    #[test]
    fn location_name_survives_the_mount_command_and_bonjour() {
        // The name the user gave the drive is the name the sidebar shows.
        assert_eq!(location_name("QNAP"), "QNAP");
        assert_eq!(location_name("FTP"), "FTP");
        // The space is what used to tear FUSE-T's mount command in half.
        assert_eq!(location_name("  Office  NAS  "), "Office-NAS");
        assert_eq!(location_name("backup/2025:주말"), "backup2025");
        // Bonjour has to resolve the name, and a non-ASCII one never does.
        assert_eq!(location_name("거북이 NAS"), "NAS");
        // Only a name with nothing left in it falls back to the app's own.
        assert_eq!(location_name("거북이"), "MyDrives");
        assert_eq!(location_name("   "), "MyDrives");
        assert_eq!(location_name("///"), "MyDrives");
        assert_eq!(location_name(&"n".repeat(100)).len(), 63);
    }

    #[test]
    fn locks_keep_two_programs_off_the_same_bytes() {
        let locks = Locks::default();
        // sqlite locks a handful of bytes high up in the file, not the whole thing.
        assert!(locks.set(7, 0xa, 1024, 1024, Some(true), 1).is_ok());
        assert!(locks.conflict(7, 0xb, 1024, 1024, false).is_some());
        assert!(locks.conflict(7, 0xb, 1025, 2048, true).is_none());
        // The holder may take the same range again, and two readers share it.
        assert!(locks.set(7, 0xa, 1024, 1024, Some(false), 1).is_ok());
        assert!(locks.set(7, 0xb, 1024, 1024, Some(false), 2).is_ok());
        // A writer has to wait for both readers.
        assert!(locks.set(7, 0xc, 1024, 1024, Some(true), 3).is_err());
        // Unlocking takes the middle out of a range and leaves the ends.
        assert!(locks.set(9, 0xa, 0, 99, Some(true), 1).is_ok());
        assert!(locks.set(9, 0xa, 40, 49, None, 1).is_ok());
        assert!(locks.conflict(9, 0xb, 40, 49, true).is_none());
        assert!(locks.conflict(9, 0xb, 39, 39, true).is_some());
        assert!(locks.conflict(9, 0xb, 50, 50, true).is_some());
        // Closing the file drops what that program held, and nothing else.
        locks.release_owner(7, 0xa);
        assert!(locks.conflict(7, 0xc, 1024, 1024, true).is_some());
        locks.release_owner(7, 0xb);
        assert!(locks.conflict(7, 0xc, 1024, 1024, true).is_none());
    }

    #[test]
    fn errno_mapping_covers_the_cases_the_shell_shows() {
        assert_eq!(errno(&Error::NotFound("x".into())), Errno::ENOENT);
        assert_eq!(errno(&Error::NotEmpty("x".into())), Errno::ENOTEMPTY);
        assert_eq!(errno(&Error::ReadOnly("x".into())), Errno::EROFS);
        assert_eq!(errno(&Error::IsADirectory("x".into())), Errno::EISDIR);
        assert_eq!(errno(&Error::Timeout("x".into())), Errno::ETIMEDOUT);
    }
}
