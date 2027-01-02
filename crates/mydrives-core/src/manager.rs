//! Mount lifecycle: what the tray icon and the CLI actually drive.
//!
//! Owns one state machine per configured remote and a watchdog that notices when
//! the NAS went away (sleep/wake, Wi-Fi change, power cut) and brings the mount
//! back without the user having to re-add anything.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::backend::Backend;
use crate::config::{AppConfig, RemoteConfig};
use crate::error::{Error, Result};
use crate::mount::{self, MountProvider, MountSession, MountSpec, MountTarget};
use crate::path::RPath;
use crate::vfs::{Vfs, VfsOptions, VfsStats};

/// How long the watchdog and a mount attempt wait for one answer from a backend.
///
/// Backends keep their own, shorter deadlines - the longest is SMB, where a
/// reconnect may queue behind another one and take a good three minutes. This
/// is for the one that fails to: whatever keeps a drive alive is a loop that
/// asks again, and a single call that never returns ends it without a word.
const BACKEND_PATIENCE: Duration = Duration::from_secs(240);

/// How soon a remote that is away is tried again, at first and at most. Kept
/// short: an attempt on a server that is not there costs one TCP connect, and
/// this is how long a drive stays away after its server is back.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_AT_MOST: Duration = Duration::from_secs(10);

/// Runs one backend call, giving up on it after `limit`. Giving up drops the
/// call, and with it every lock it holds, so the next one starts clean.
async fn within<T>(
    limit: Duration,
    what: &str,
    call: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
        Err(Error::Timeout(format!(
            "{what} did not finish in {} s",
            limit.as_secs()
        )))
    })
}

/// Builds a backend from configuration. Implemented by the daemon, which is the
/// only component that knows which backend crates are linked in.
pub trait BackendFactory: Send + Sync + 'static {
    fn build(&self, cfg: &RemoteConfig) -> Result<Arc<dyn Backend>>;
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum MountState {
    Unmounted,
    Mounting,
    Mounted { mountpoint: String, provider: String },
    /// Mounted, but the remote is currently unreachable; the watchdog is retrying.
    Offline { mountpoint: String, reason: String },
    Failed { reason: String },
}

impl MountState {
    pub fn is_live(&self) -> bool {
        matches!(self, MountState::Mounted { .. } | MountState::Offline { .. })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteStatus {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub source: String,
    pub readonly: bool,
    pub state: MountState,
    pub uptime_secs: u64,
    pub stats: Option<StatsSnapshot>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct StatsSnapshot {
    pub reads: u64,
    pub writes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub backend_calls: u64,
    pub cache_hits: u64,
    pub errors: u64,
    pub open_handles: u64,
}

impl From<VfsStats> for StatsSnapshot {
    fn from(s: VfsStats) -> Self {
        StatsSnapshot {
            reads: s.reads,
            writes: s.writes,
            bytes_read: s.bytes_read,
            bytes_written: s.bytes_written,
            backend_calls: s.backend_calls,
            cache_hits: s.cache_hits,
            errors: s.errors,
            open_handles: s.open_handles,
        }
    }
}

struct Remote {
    cfg: RemoteConfig,
    state: MountState,
    session: Option<Box<dyn MountSession>>,
    vfs: Option<Arc<Vfs>>,
    mounted_at: Option<Instant>,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}

pub struct MountManager {
    rt: tokio::runtime::Handle,
    providers: Vec<Arc<dyn MountProvider>>,
    factory: Arc<dyn BackendFactory>,
    remotes: Mutex<HashMap<String, Remote>>,
    order: Mutex<Vec<String>>,
    probe_interval: Duration,
    backend_patience: Duration,
    mount_root: std::path::PathBuf,
    sudo_mount: bool,
}

impl MountManager {
    pub fn new(
        rt: tokio::runtime::Handle,
        providers: Vec<Arc<dyn MountProvider>>,
        factory: Arc<dyn BackendFactory>,
        config: &AppConfig,
    ) -> Arc<Self> {
        let mount_root = config
            .general
            .mount_root
            .as_ref()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(crate::config::default_mount_root);
        let mgr = Arc::new(MountManager {
            rt,
            providers,
            factory,
            remotes: Mutex::new(HashMap::new()),
            order: Mutex::new(Vec::new()),
            probe_interval: Duration::from_secs(config.general.probe_secs.max(5)),
            backend_patience: BACKEND_PATIENCE,
            mount_root,
            sudo_mount: config.general.sudo_mount,
        });
        for cfg in &config.remotes {
            mgr.put(cfg.clone());
        }
        mgr
    }

    pub fn providers(&self) -> Vec<(&'static str, Option<String>)> {
        self.providers
            .iter()
            .map(|p| (p.name(), p.probe().err().map(|e| e.to_string())))
            .collect()
    }

    /// Adds or replaces a remote definition (does not mount it).
    pub fn put(&self, cfg: RemoteConfig) {
        let id = cfg.id.clone();
        let mut remotes = self.remotes.lock();
        match remotes.get_mut(&id) {
            Some(existing) if existing.state.is_live() => {
                existing.cfg = cfg;
            }
            _ => {
                remotes.insert(
                    id.clone(),
                    Remote {
                        cfg,
                        state: MountState::Unmounted,
                        session: None,
                        vfs: None,
                        mounted_at: None,
                        watchdog: None,
                    },
                );
                let mut order = self.order.lock();
                if !order.contains(&id) {
                    order.push(id);
                }
            }
        }
    }

    pub fn forget(&self, id: &str) -> Result<()> {
        if self.remotes.lock().get(id).map(|r| r.state.is_live()) == Some(true) {
            return Err(Error::InvalidArgument(format!(
                "{id} is still mounted; unmount it first"
            )));
        }
        self.remotes.lock().remove(id);
        self.order.lock().retain(|x| x != id);
        Ok(())
    }

    pub fn config_of(&self, id: &str) -> Option<RemoteConfig> {
        self.remotes.lock().get(id).map(|r| r.cfg.clone())
    }

    pub fn vfs_of(&self, id: &str) -> Option<Arc<Vfs>> {
        self.remotes.lock().get(id).and_then(|r| r.vfs.clone())
    }

    pub fn status(&self) -> Vec<RemoteStatus> {
        let order = self.order.lock().clone();
        let remotes = self.remotes.lock();
        order
            .iter()
            .filter_map(|id| remotes.get(id))
            .map(|r| RemoteStatus {
                id: r.cfg.id.clone(),
                label: r.cfg.display_label().to_string(),
                kind: r.cfg.backend.kind().to_string(),
                source: r
                    .vfs
                    .as_ref()
                    .map(|v| v.backend().describe())
                    .unwrap_or_else(|| describe_config(&r.cfg)),
                readonly: r.cfg.readonly,
                state: r.state.clone(),
                uptime_secs: r
                    .mounted_at
                    .map(|t| t.elapsed().as_secs())
                    .unwrap_or_default(),
                stats: r.vfs.as_ref().map(|v| v.stats().into()),
            })
            .collect()
    }

    /// Resolves where a remote should appear on this OS.
    pub fn target_for(&self, cfg: &RemoteConfig) -> Result<MountTarget> {
        if let Some(drive) = &cfg.drive {
            let letter = drive
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphabetic())
                .ok_or_else(|| Error::InvalidArgument(format!("bad drive letter '{drive}'")))?;
            if cfg!(windows) {
                return Ok(MountTarget::Drive(letter.to_ascii_uppercase()));
            }
            tracing::debug!(
                remote = %cfg.id,
                "drive letters only apply to Windows; using a directory mount"
            );
        }
        Ok(MountTarget::Path(self.mount_path_of(cfg)))
    }

    /// The directory a drive mounts on, whether the config names one or not.
    pub fn mount_path_of(&self, cfg: &RemoteConfig) -> std::path::PathBuf {
        match &cfg.mountpoint {
            Some(p) => expand_tilde(p),
            None => self.mount_root.join(&cfg.id),
        }
    }

    pub async fn mount(self: &Arc<Self>, id: &str) -> Result<String> {
        let cfg = self
            .config_of(id)
            .ok_or_else(|| Error::NotFound(format!("remote '{id}'")))?;

        if let Some(r) = self.remotes.lock().get(id) {
            if let MountState::Mounted { mountpoint, .. } = &r.state {
                return Ok(mountpoint.clone());
            }
        }
        self.set_state(id, MountState::Mounting);

        let result = self.mount_inner(&cfg).await;
        match result {
            Ok((mountpoint, provider, session, vfs)) => {
                {
                    let mut remotes = self.remotes.lock();
                    if let Some(r) = remotes.get_mut(id) {
                        r.session = Some(session);
                        r.vfs = Some(vfs);
                        r.mounted_at = Some(Instant::now());
                        r.state = MountState::Mounted {
                            mountpoint: mountpoint.clone(),
                            provider: provider.to_string(),
                        };
                    }
                }
                self.spawn_watchdog(id, &mountpoint);
                tracing::info!(remote = id, mountpoint = %mountpoint, provider, "mounted");
                pin_to_sidebar(id, cfg.display_label(), &mountpoint);
                Ok(mountpoint)
            }
            Err(e) => {
                self.set_state(
                    id,
                    MountState::Failed {
                        reason: e.to_string(),
                    },
                );
                Err(e)
            }
        }
    }

    async fn mount_inner(
        &self,
        cfg: &RemoteConfig,
    ) -> Result<(String, &'static str, Box<dyn MountSession>, Arc<Vfs>)> {
        let backend = self.factory.build(cfg)?;
        within(self.backend_patience, "connect", backend.connect()).await?;
        // Fail early and with a clear message rather than mounting an empty drive.
        // A network failure keeps its kind, so whoever retries mounts (the
        // automount, the watchdog) can tell it from a share that is wrong.
        let root = RPath::root();
        let probe = within(self.backend_patience, "stat", backend.stat(&root));
        probe.await.map_err(|e| {
            if e.is_retryable() {
                e
            } else {
                Error::Backend(format!("cannot read the root of {}: {e}", backend.describe()))
            }
        })?;

        let target = self.target_for(cfg)?;
        if let MountTarget::Path(path) = &target {
            // Crash recovery: if the agent was killed (or the machine lost power)
            // the kernel still has the old mount, and mounting over it would
            // either fail or stack a second mount on top. The only thing that can
            // be mounted at our own mount point is a previous instance of us.
            #[cfg(unix)]
            if is_mount_point(path) {
                tracing::warn!(
                    path = %path.display(),
                    "a stale mount is still here from an earlier run; unmounting it"
                );
                let _ = std::process::Command::new("umount")
                    .arg(if cfg!(target_os = "macos") { "-f" } else { "-l" })
                    .arg(path)
                    .output();
                // macOS removes the directory it made for the old volume a
                // moment *after* the unmount - which is after we would have
                // recreated it. The new mount then has no mount point and
                // fails ("exit status 66" out of mount_smbfs), so the tidying
                // up has to finish first.
                for _ in 0..20 {
                    if !is_mount_point(path) && !path.exists() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            create_mount_point(path, self.sudo_mount)?;
        }
        let provider = mount::select(&self.providers, cfg.provider.as_deref(), &target)?;

        // The backend knows how dear its metadata is to fetch; a cloud
        // service asks for a longer memory than a share on the LAN.
        let ttl = backend.caps().metadata_ttl;
        let vfs = Vfs::new(
            backend.clone(),
            VfsOptions {
                readonly: cfg.readonly,
                attr_ttl: ttl,
                dir_ttl: ttl,
                ..Default::default()
            },
        );
        let spec = MountSpec {
            id: cfg.id.clone(),
            label: cfg.display_label().to_string(),
            target: target.clone(),
            readonly: cfg.readonly,
            volume_name: cfg.display_label().to_string(),
            source: backend.describe(),
            sudo_mount: sudo_allowed(self.sudo_mount),
        };

        // Mounting blocks: FUSE waits for the kernel handshake, WinFsp waits for
        // its dispatcher thread, the NFS provider runs `mount(8)`. Doing that on a
        // runtime worker would stall other remotes - and `Handle::block_on` inside
        // a runtime thread panics outright.
        let session = {
            let provider = provider.clone();
            let spec = spec.clone();
            let vfs = vfs.clone();
            let rt = self.rt.clone();
            tokio::task::spawn_blocking(move || provider.mount(&spec, vfs, rt))
                .await
                .map_err(|e| Error::Backend(format!("the mount task failed: {e}")))??
        };
        Ok((session.mountpoint(), provider.name(), session, vfs))
    }

    pub async fn unmount(&self, id: &str) -> Result<()> {
        let (session, vfs, watchdog) = {
            let mut remotes = self.remotes.lock();
            let r = remotes
                .get_mut(id)
                .ok_or_else(|| Error::NotFound(format!("remote '{id}'")))?;
            (r.session.take(), r.vfs.take(), r.watchdog.take())
        };
        if let Some(w) = watchdog {
            w.abort();
        }
        if let Some(vfs) = &vfs {
            vfs.release_all().await;
        }
        let mut result = Ok(());
        if let Some(session) = session {
            // The unmount is a blocking syscall - on macOS it force-unmounts an
            // smbfs volume, which the kernel can take seconds over - so it runs
            // on a blocking thread, off the async workers. Otherwise one slow
            // disconnect would hold a runtime thread and, with few of them, stall
            // other work. `spawn_blocking` only fails if the runtime is shutting
            // down, in which case the unmount still ran.
            result = tokio::task::spawn_blocking(move || session.unmount())
                .await
                .unwrap_or_else(|e| {
                    Err(Error::Backend(format!("the unmount task did not finish: {e}")))
                });
        }
        if let Some(vfs) = vfs {
            if let Err(e) = vfs.backend().disconnect().await {
                tracing::warn!(remote = id, error = %e, "backend disconnect failed");
            }
        }
        {
            let mut remotes = self.remotes.lock();
            if let Some(r) = remotes.get_mut(id) {
                r.state = MountState::Unmounted;
                r.mounted_at = None;
            }
        }

        // Remove the (now empty) mount point.
        //
        // Otherwise the directory stays behind as an ordinary local folder, and
        // anything written to that path after an unmount silently lands on the
        // local disk instead of the NAS - the user believes the file is on the
        // share, and it is not. Only empty directories are removed, so a path the
        // user picked and filled themselves is left alone.
        if let Some(cfg) = self.config_of(id) {
            if let Ok(MountTarget::Path(path)) = self.target_for(&cfg) {
                if let Ok(mut entries) = std::fs::read_dir(&path) {
                    if entries.next().is_none() {
                        remove_mount_point(&path, self.sudo_mount);
                    }
                }
            }
        }

        tracing::info!(remote = id, "unmounted");
        result
    }

    pub async fn mount_automatics(self: &Arc<Self>) {
        let ids: Vec<String> = {
            let remotes = self.remotes.lock();
            self.order
                .lock()
                .iter()
                // A drive the user disconnected by hand stays that way; see
                // `RemoteConfig::detached`.
                .filter(|id| {
                    remotes
                        .get(*id)
                        .map(|r| r.cfg.automount && !r.cfg.detached)
                        == Some(true)
                })
                .cloned()
                .collect()
        };
        for id in ids {
            if let Err(e) = self.mount(&id).await {
                tracing::warn!(remote = %id, error = %e, "automount failed");
                // A remote that is slow or away right now - a NAS waking its
                // disks at login, Wi-Fi not up yet - is not a reason to leave
                // the drive off until the user notices. Measured on
                // 2026-12-01: the agent restarted while the QNAP was leaving
                // session setups unanswered, the automount gave up, and the
                // drive stayed "failed" although a mount a minute later took
                // two seconds.
                if e.is_retryable() {
                    let again = self.clone();
                    self.rt.spawn(async move { again.keep_mounting(id, Duration::from_secs(2)).await });
                }
            }
        }
    }

    pub async fn unmount_all(&self) {
        let ids: Vec<String> = self
            .remotes
            .lock()
            .iter()
            .filter(|(_, r)| r.state.is_live())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Err(e) = self.unmount(&id).await {
                tracing::warn!(remote = %id, error = %e, "unmount failed");
            }
        }
    }

    fn set_state(&self, id: &str, state: MountState) {
        if let Some(r) = self.remotes.lock().get_mut(id) {
            r.state = state;
        }
    }

    /// Probes the remote periodically. A network filesystem that silently hangs is
    /// worse than one that reports itself offline, so the state is published and
    /// the remote is reconnected - at once, and then every few seconds for as
    /// long as it is away.
    fn spawn_watchdog(self: &Arc<Self>, id: &str, mountpoint: &str) {
        let weak: Weak<MountManager> = Arc::downgrade(self);
        let owner_id = id.to_string();
        let id = owner_id.clone();
        let mountpoint = mountpoint.to_string();
        let interval = self.probe_interval;
        let patience = self.backend_patience;
        let handle = self.rt.spawn(async move {
            // Set while the remote is away: how long until it is tried again.
            let mut retry: Option<Duration> = None;
            loop {
                tokio::time::sleep(retry.unwrap_or(interval)).await;
                let Some(mgr) = weak.upgrade() else { return };
                let Some(vfs) = mgr.vfs_of(&id) else { return };

                // The volume itself can go while the remote is fine: the mount
                // layer stopped under us. Probing the remote says nothing
                // about that, so it is asked separately - and answered by
                // mounting again, from a task of its own, since tidying up the
                // old mount ends this watchdog.
                let lost = mgr
                    .remotes
                    .lock()
                    .get(&id)
                    .and_then(|r| r.session.as_ref())
                    .is_some_and(|s| !s.is_alive());
                if lost {
                    let again = mgr.clone();
                    let id = id.clone();
                    mgr.rt.spawn(async move { again.mount_again(id).await });
                    return;
                }

                let offline = |e: &Error| {
                    mgr.set_state(
                        &id,
                        MountState::Offline {
                            mountpoint: mountpoint.clone(),
                            reason: e.to_string(),
                        },
                    )
                };
                let root = RPath::root();
                let backend = vfs.backend();
                let mut answer = within(patience, "stat", backend.stat(&root)).await;
                if let Err(e) = &answer {
                    if retry.is_none() {
                        tracing::warn!(remote = %id, error = %e, "probe failed; reconnecting");
                    }
                    offline(e);
                    // What disconnecting and connecting by hand does, without
                    // the hand: a new session, asked at once whether it works.
                    // (Up to 0.3.6 the question waited for the next round, and
                    // a drive that was connected again went on being shown as
                    // disconnected for a minute on average, up to five.)
                    answer = match within(patience, "connect", backend.connect()).await {
                        Ok(()) => within(patience, "stat", backend.stat(&root)).await,
                        Err(e) => Err(e),
                    };
                }
                match answer {
                    Ok(_) => {
                        let was_offline = matches!(
                            mgr.remotes.lock().get(&id).map(|r| &r.state),
                            Some(MountState::Offline { .. })
                        );
                        if was_offline {
                            vfs.invalidate_all();
                            mgr.set_state(
                                &id,
                                MountState::Mounted {
                                    mountpoint: mountpoint.clone(),
                                    provider: "reconnected".to_string(),
                                },
                            );
                            tracing::info!(remote = %id, "remote is back");
                        }
                        retry = None;
                    }
                    Err(e) => {
                        offline(&e);
                        let wait = retry.map_or(RETRY_FIRST, |last| (last * 2).min(RETRY_AT_MOST));
                        tracing::warn!(remote = %id, error = %e, again_in_s = wait.as_secs(), "reconnect failed");
                        retry = Some(wait);
                    }
                }
            }
        });
        if let Some(r) = self.remotes.lock().get_mut(&owner_id) {
            r.watchdog = Some(handle);
        }
    }

    /// Brings back a drive whose volume went away while it was mounted.
    ///
    /// The old mount is taken down first (its session, helper and backend),
    /// then the drive is mounted afresh - see [`Self::keep_mounting`].
    async fn mount_again(self: Arc<Self>, id: String) {
        tracing::warn!(
            remote = %id,
            "the drive's volume went away (its mount layer stopped); mounting it again"
        );
        if let Err(e) = self.unmount(&id).await {
            tracing::debug!(remote = %id, error = %e, "taking down the lost mount reported an error");
        }
        self.keep_mounting(id, Duration::ZERO).await;
    }

    /// Mounts `id`, retrying with backoff for as long as the drive is still
    /// wanted: it stops once mounted, or when the user disconnects or removes
    /// the drive, or when something else mounts it. `first_wait` is how long to
    /// wait before the first attempt.
    async fn keep_mounting(self: Arc<Self>, id: String, first_wait: Duration) {
        tokio::time::sleep(first_wait).await;
        let mut delay = Duration::from_secs(2);
        let mut attempt = 0u32;
        loop {
            let wanted = self
                .remotes
                .lock()
                .get(&id)
                .map(|r| !r.cfg.detached && !r.state.is_live());
            if wanted != Some(true) {
                return;
            }
            attempt += 1;
            match self.mount(&id).await {
                Ok(mountpoint) => {
                    tracing::info!(remote = %id, mountpoint = %mountpoint, attempt, "mounted again");
                    return;
                }
                // Only a remote that is away for now is worth asking again; a
                // wrong password or a missing mount layer will not fix itself,
                // and the drive's state already says why it failed.
                Err(e) if !e.is_retryable() => {
                    tracing::warn!(remote = %id, attempt, error = %e, "mounting failed; not retrying");
                    return;
                }
                Err(e) => {
                    tracing::warn!(remote = %id, attempt, error = %e, "mounting failed; will retry")
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(60));
        }
    }
}

/// May the agent reach for `sudo -n` to make a mount point?
///
/// The setting lives in the config file because the agent is started four
/// different ways - launchd, Finder, the installer, its own updater - and only
/// one of them passes an environment along. `MYDRIVES_SUDO_MOUNT` stays as an
/// override for a developer running it from a shell.
fn sudo_allowed(sudo_mount: bool) -> bool {
    match std::env::var("MYDRIVES_SUDO_MOUNT") {
        Ok(v) => v == "1",
        Err(_) => sudo_mount,
    }
}

/// Creates the mount point, escalating only where the OS requires it.
///
/// `/Volumes` on macOS is root-owned, and that is exactly where a mount has to
/// live for Finder to treat it as a **volume** (sidebar entry, eject button,
/// desktop icon) instead of a folder that happens to be mounted. Everywhere else
/// an ordinary mkdir is enough and no privileges are involved.
fn create_mount_point(path: &std::path::Path, sudo_mount: bool) -> Result<()> {
    match std::fs::create_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() != std::io::ErrorKind::PermissionDenied => {
            return Err(Error::Backend(format!(
                "cannot create mount point {}: {e}",
                path.display()
            )))
        }
        Err(e) => {
            if !sudo_allowed(sudo_mount) {
                return Err(Error::PermissionDenied(format!(
                    "{} 을(를) 만들 수 없습니다: {e}. /Volumes 아래에 마운트하려면 권한이 필요합니다 \
                     (설정의 [general] sudo_mount = true 로 sudo 허용, 또는 홈 폴더 아래 경로를 쓰세요)",
                    path.display()
                )));
            }
        }
    }

    #[cfg(unix)]
    {
        let user = std::env::var("USER").unwrap_or_default();
        let made = std::process::Command::new("sudo")
            .args(["-n", "mkdir", "-p"])
            .arg(path)
            .output();
        match made {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                return Err(Error::PermissionDenied(format!(
                    "sudo mkdir {} 실패: {}",
                    path.display(),
                    String::from_utf8_lossy(&o.stderr).trim()
                )))
            }
            Err(e) => return Err(Error::Backend(format!("sudo 실행 실패: {e}"))),
        }
        // The mount itself runs as the user, so the directory has to be theirs.
        if !user.is_empty() {
            let _ = std::process::Command::new("sudo")
                .args(["-n", "chown", &user])
                .arg(path)
                .output();
        }
    }
    Ok(())
}

/// Put a freshly mounted drive in Finder's sidebar, off the mount's path.
///
/// Finder's own row for the drive is the SMB server FUSE-T presents, which
/// opens a list of shares rather than the files; a pinned volume opens the
/// files. Done after every successful mount because it is idempotent and
/// cheap when the drive is already there, and the first time it has to
/// happen while the volume is mounted or Finder files it as a folder. A
/// failure is logged, never fatal: the drive works without the row.
fn pin_to_sidebar(id: &str, label: &str, mountpoint: &str) {
    if !cfg!(target_os = "macos") || mountpoint.is_empty() {
        return;
    }
    let id = id.to_string();
    let label = label.to_string();
    let path = std::path::PathBuf::from(mountpoint);
    tokio::task::spawn_blocking(move || match crate::finder::pin_volume(&path, &label) {
        Ok(true) => tracing::info!(remote = %id, path = %path.display(), "pinned to Finder's sidebar"),
        Ok(false) => {}
        Err(e) => tracing::warn!(remote = %id, "could not pin to Finder's sidebar: {e}"),
    });
}

/// Removes an empty mount point, with the same privilege rules as creating it.
fn remove_mount_point(path: &std::path::Path, sudo_mount: bool) {
    if std::fs::remove_dir(path).is_ok() {
        return;
    }
    #[cfg(unix)]
    if sudo_allowed(sudo_mount) {
        let _ = std::process::Command::new("sudo")
            .args(["-n", "rmdir"])
            .arg(path)
            .output();
    }
}

/// True when `path` is a mount point: its device differs from its parent's.
#[cfg(unix)]
fn is_mount_point(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(parent) = path.parent() else {
        return false;
    };
    match (std::fs::metadata(path), std::fs::metadata(parent)) {
        (Ok(here), Ok(up)) => here.dev() != up.dev(),
        // A mount whose server is gone makes stat() fail; that is a stale mount
        // too, and worth trying to clear.
        (Err(e), Ok(_)) => e.kind() != std::io::ErrorKind::NotFound,
        _ => false,
    }
}

fn describe_config(cfg: &RemoteConfig) -> String {
    match &cfg.backend {
        crate::config::BackendConfig::Smb(s) => {
            format!("smb://{}:{}/{}", s.host, s.port, s.share)
        }
        crate::config::BackendConfig::Ftp(f) => {
            let scheme = if f.security.eq_ignore_ascii_case("plain") {
                "ftp"
            } else {
                "ftps"
            };
            format!(
                "{scheme}://{}:{}{}",
                f.host,
                f.port,
                f.subpath.as_deref().unwrap_or("")
            )
        }
        crate::config::BackendConfig::Mybox(m) => {
            format!("mybox://{}", m.subpath.as_deref().unwrap_or("/"))
        }
        crate::config::BackendConfig::Gdrive(g) => {
            format!("gdrive://{}", g.subpath.as_deref().unwrap_or("/"))
        }
        crate::config::BackendConfig::Onedrive(o) => {
            format!("onedrive://{}", o.subpath.as_deref().unwrap_or("/"))
        }
        crate::config::BackendConfig::Dropbox(d) => {
            format!("dropbox://{}", d.subpath.as_deref().unwrap_or("/"))
        }
        crate::config::BackendConfig::Mem(_) => "mem://".to_string(),
    }
}

fn expand_tilde(p: &str) -> std::path::PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(dirs) = directories::UserDirs::new() {
            return dirs.home_dir().join(rest);
        }
    }
    std::path::PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_is_off_until_the_config_asks_for_it() {
        // The environment override is a developer's, and tests share one
        // process, so this only covers the configured answer.
        if std::env::var_os("MYDRIVES_SUDO_MOUNT").is_some() {
            return;
        }
        assert!(!sudo_allowed(false));
        assert!(sudo_allowed(true));
        assert!(!AppConfig::default().general.sudo_mount);
    }

    #[test]
    fn a_drive_with_no_mount_point_of_its_own_lands_under_the_root() {
        let mut config = AppConfig::default();
        config.general.mount_root = Some("/tmp/mydrives-test-root".into());
        let mgr = MountManager::new(
            tokio::runtime::Handle::try_current()
                .unwrap_or_else(|_| TEST_RT.handle().clone()),
            Vec::new(),
            Arc::new(NoFactory),
            &config,
        );
        let cfg = RemoteConfig {
            id: "nas".into(),
            label: String::new(),
            automount: false,
            detached: false,
            readonly: false,
            provider: None,
            drive: None,
            mountpoint: None,
            backend: crate::config::BackendConfig::Mem(crate::config::MemConfig { fixture: true }),
        };
        match mgr.target_for(&cfg).unwrap() {
            MountTarget::Path(p) => assert_eq!(p, std::path::Path::new("/tmp/mydrives-test-root/nas")),
            other => panic!("expected a path, got {other:?}"),
        }
    }

    struct NoFactory;
    impl BackendFactory for NoFactory {
        fn build(&self, _cfg: &RemoteConfig) -> Result<Arc<dyn Backend>> {
            Err(Error::Unsupported("test".into()))
        }
    }

    static TEST_RT: std::sync::LazyLock<tokio::runtime::Runtime> =
        std::sync::LazyLock::new(|| tokio::runtime::Runtime::new().expect("test runtime"));

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A mount layer that can die under its volume, as FUSE-T's helper does.
    struct Fragile {
        alive: Arc<AtomicBool>,
        mounts: Arc<AtomicUsize>,
    }

    struct FragileSession {
        alive: Arc<AtomicBool>,
        path: String,
    }

    impl MountSession for FragileSession {
        fn mountpoint(&self) -> String {
            self.path.clone()
        }
        fn unmount(self: Box<Self>) -> Result<()> {
            Ok(())
        }
        fn is_alive(&self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
    }

    impl MountProvider for Fragile {
        fn name(&self) -> &'static str {
            "fragile"
        }
        fn probe(&self) -> Result<()> {
            Ok(())
        }
        fn supports(&self, target: &MountTarget) -> bool {
            matches!(target, MountTarget::Path(_))
        }
        fn mount(
            &self,
            spec: &MountSpec,
            _vfs: Arc<Vfs>,
            _rt: tokio::runtime::Handle,
        ) -> Result<Box<dyn MountSession>> {
            self.mounts.fetch_add(1, Ordering::SeqCst);
            self.alive.store(true, Ordering::SeqCst);
            Ok(Box::new(FragileSession {
                alive: self.alive.clone(),
                path: spec.target.display(),
            }))
        }
    }

    struct MemFactory;
    impl BackendFactory for MemFactory {
        fn build(&self, _cfg: &RemoteConfig) -> Result<Arc<dyn Backend>> {
            Ok(Arc::new(crate::backends::mem::fixture("m")))
        }
    }

    /// The volume went away while the drive counted as mounted (FUSE-T's
    /// helper crashed on 2026-12-01 and the agent reported the QNAP drive
    /// mounted for an hour after). The watchdog has to notice and mount again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_volume_that_goes_away_is_mounted_again() {
        let alive = Arc::new(AtomicBool::new(false));
        let mounts = Arc::new(AtomicUsize::new(0));
        let provider: Arc<dyn MountProvider> = Arc::new(Fragile {
            alive: alive.clone(),
            mounts: mounts.clone(),
        });
        let mut config = AppConfig::default();
        config.general.probe_secs = 5;
        let dir = std::env::temp_dir().join(format!("mydrives-remount-{}", std::process::id()));
        config.remotes.push(RemoteConfig {
            id: "m".into(),
            label: String::new(),
            automount: false,
            detached: false,
            readonly: false,
            provider: None,
            drive: None,
            mountpoint: Some(dir.display().to_string()),
            backend: crate::config::BackendConfig::Mem(crate::config::MemConfig { fixture: true }),
        });
        let mgr = MountManager::new(
            tokio::runtime::Handle::current(),
            vec![provider],
            Arc::new(MemFactory),
            &config,
        );
        mgr.mount("m").await.expect("first mount");
        assert_eq!(mounts.load(Ordering::SeqCst), 1);

        alive.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(20);
        while mounts.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert_eq!(mounts.load(Ordering::SeqCst), 2, "the lost volume was not mounted again");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !matches!(mgr.status()[0].state, MountState::Mounted { .. }) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(matches!(mgr.status()[0].state, MountState::Mounted { .. }), "{:?}", mgr.status()[0].state);

        mgr.unmount("m").await.unwrap();
        let _ = std::fs::remove_dir(&dir);
    }

    /// A remote that is away for now when it is first asked for.
    struct AwayAtFirst {
        refusals: AtomicUsize,
        permanent: bool,
    }
    impl BackendFactory for AwayAtFirst {
        fn build(&self, _cfg: &RemoteConfig) -> Result<Arc<dyn Backend>> {
            if self.permanent {
                return Err(Error::AuthFailed("wrong password".into()));
            }
            if self.refusals.load(Ordering::SeqCst) > 0 {
                self.refusals.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::Offline("not answering yet".into()));
            }
            Ok(Arc::new(crate::backends::mem::fixture("m")))
        }
    }

    fn automount_config(dir: &std::path::Path) -> AppConfig {
        let mut config = AppConfig::default();
        config.remotes.push(RemoteConfig {
            id: "m".into(),
            label: String::new(),
            automount: true,
            detached: false,
            readonly: false,
            provider: None,
            drive: None,
            mountpoint: Some(dir.display().to_string()),
            backend: crate::config::BackendConfig::Mem(crate::config::MemConfig { fixture: true }),
        });
        config
    }

    /// The agent started while the NAS was not answering (2026-12-01, right
    /// after an update): the automount gave up and the drive stayed "failed"
    /// although the NAS was back a minute later. It has to keep trying - but
    /// only for a remote that is away, not one that refused us.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_automount_keeps_trying_a_remote_that_is_away_but_not_one_that_refused() {
        let provider = || -> Arc<dyn MountProvider> {
            Arc::new(Fragile {
                alive: Arc::new(AtomicBool::new(true)),
                mounts: Arc::new(AtomicUsize::new(0)),
            })
        };
        let dir = std::env::temp_dir().join(format!("mydrives-automount-{}", std::process::id()));

        let mgr = MountManager::new(
            tokio::runtime::Handle::current(),
            vec![provider()],
            Arc::new(AwayAtFirst { refusals: AtomicUsize::new(2), permanent: false }),
            &automount_config(&dir),
        );
        mgr.mount_automatics().await;
        assert!(matches!(mgr.status()[0].state, MountState::Failed { .. }));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !matches!(mgr.status()[0].state, MountState::Mounted { .. }) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        assert!(matches!(mgr.status()[0].state, MountState::Mounted { .. }), "{:?}", mgr.status()[0].state);
        mgr.unmount("m").await.unwrap();

        let refused = MountManager::new(
            tokio::runtime::Handle::current(),
            vec![provider()],
            Arc::new(AwayAtFirst { refusals: AtomicUsize::new(0), permanent: true }),
            &automount_config(&dir),
        );
        refused.mount_automatics().await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            matches!(refused.status()[0].state, MountState::Failed { .. }),
            "a refused drive is left alone: {:?}",
            refused.status()[0].state
        );
        let _ = std::fs::remove_dir(&dir);
    }

    /// A remote whose answers can be made to never come, as a bug in a backend
    /// or a server that holds a connection open and says nothing would.
    struct Mute {
        inner: crate::backends::mem::MemBackend,
        mute: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Backend for Mute {
        fn id(&self) -> &str {
            self.inner.id()
        }
        fn describe(&self) -> String {
            self.inner.describe()
        }
        fn caps(&self) -> crate::types::Caps {
            self.inner.caps()
        }
        async fn connect(&self) -> Result<()> {
            self.inner.connect().await
        }
        async fn disconnect(&self) -> Result<()> {
            self.inner.disconnect().await
        }
        async fn stat(&self, p: &RPath) -> Result<crate::types::Attr> {
            if self.mute.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.inner.stat(p).await
        }
        async fn readdir(&self, p: &RPath) -> Result<Vec<crate::types::DirEntry>> {
            self.inner.readdir(p).await
        }
        async fn open(&self, p: &RPath, o: crate::types::OpenOpts) -> Result<crate::BFile> {
            self.inner.open(p, o).await
        }
        async fn create(&self, p: &RPath) -> Result<crate::BFile> {
            self.inner.create(p).await
        }
        async fn read_at(&self, f: crate::BFile, off: u64, len: u32) -> Result<Vec<u8>> {
            self.inner.read_at(f, off, len).await
        }
        async fn write_at(&self, f: crate::BFile, off: u64, data: &[u8]) -> Result<u32> {
            self.inner.write_at(f, off, data).await
        }
        async fn flush(&self, f: crate::BFile) -> Result<()> {
            self.inner.flush(f).await
        }
        async fn close(&self, f: crate::BFile) -> Result<()> {
            self.inner.close(f).await
        }
        async fn set_len(&self, p: &RPath, f: Option<crate::BFile>, len: u64) -> Result<()> {
            self.inner.set_len(p, f, len).await
        }
        async fn set_attr(
            &self,
            p: &RPath,
            f: Option<crate::BFile>,
            attr: &crate::types::SetAttr,
        ) -> Result<()> {
            self.inner.set_attr(p, f, attr).await
        }
        async fn mkdir(&self, p: &RPath) -> Result<()> {
            self.inner.mkdir(p).await
        }
        async fn unlink(&self, p: &RPath) -> Result<()> {
            self.inner.unlink(p).await
        }
        async fn rmdir(&self, p: &RPath) -> Result<()> {
            self.inner.rmdir(p).await
        }
        async fn rename(&self, from: &RPath, to: &RPath, replace: bool) -> Result<()> {
            self.inner.rename(from, to, replace).await
        }
        async fn statfs(&self) -> Result<crate::types::FsStat> {
            self.inner.statfs().await
        }
    }

    struct MuteFactory(Arc<AtomicBool>);
    impl BackendFactory for MuteFactory {
        fn build(&self, _cfg: &RemoteConfig) -> Result<Arc<dyn Backend>> {
            Ok(Arc::new(Mute {
                inner: crate::backends::mem::fixture("m"),
                mute: self.0.clone(),
            }))
        }
    }

    /// One probe that never came back used to be the last one (2027-01-01: 21
    /// hours offline on a NAS that was up). The watchdog has to report the
    /// drive offline, keep asking, and notice when it is back - with nobody
    /// disconnecting and reconnecting it by hand.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_probe_that_never_returns_does_not_end_the_watchdog() {
        let mute = Arc::new(AtomicBool::new(false));
        let provider: Arc<dyn MountProvider> = Arc::new(Fragile {
            alive: Arc::new(AtomicBool::new(true)),
            mounts: Arc::new(AtomicUsize::new(0)),
        });
        let dir = std::env::temp_dir().join(format!("mydrives-mute-{}", std::process::id()));
        let mut config = automount_config(&dir);
        config.general.probe_secs = 5;
        let mut mgr = MountManager::new(
            tokio::runtime::Handle::current(),
            vec![provider],
            Arc::new(MuteFactory(mute.clone())),
            &config,
        );
        Arc::get_mut(&mut mgr).expect("not shared yet").backend_patience = Duration::from_secs(1);
        mgr.mount("m").await.expect("mount");

        let wait_for = |want_offline: bool| {
            let mgr = mgr.clone();
            async move {
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let state = mgr.status()[0].state.clone();
                    if matches!(state, MountState::Offline { .. }) == want_offline {
                        return;
                    }
                    assert!(Instant::now() < deadline, "still {state:?}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        };
        mute.store(true, Ordering::SeqCst);
        wait_for(true).await;
        mute.store(false, Ordering::SeqCst);
        wait_for(false).await;
        assert!(matches!(mgr.status()[0].state, MountState::Mounted { .. }));

        mgr.unmount("m").await.unwrap();
        let _ = std::fs::remove_dir(&dir);
    }
}
