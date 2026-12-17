//! Engine thread: owns the `SearchCache`, applies FSEvents and serves requests.
//!
//! One thread owns the index; every caller (Swift UI through FFI, CLI through the
//! local socket) sends a command and waits for the reply. Searches carry a global
//! cancellation token, so a newer keystroke makes queued older searches return
//! immediately instead of running.

use crate::config::Config;
use crate::dups::{self, Listing, ResolvedScope};
use crate::query::SearchOutcome;
use crate::recovery::{BackgroundPriority, HostLoad, RecoverySchedule, Waiting, repair_pool, writer_lock};
use anyhow::{Context, Result};
use cardinal_sdk::{EventFlag, EventWatcher, FsEvent, current_event_id, last_event_id_before_time};
use crossbeam_channel::{Receiver, Sender, bounded, never, select, tick, unbounded};
use search_cache::{
    SearchCache, SearchOptions, SearchQuery, SearchResultNode, SlabIndex,
    SlabNodeMetadataCompact, WalkData,
};
use search_cancel::CancellationToken;
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tracing::{info, warn};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimePolicy {
    pub paused: bool,
    pub auto_repair: bool,
    pub auto_snapshot: bool,
}
impl Default for RuntimePolicy {
    fn default() -> Self { Self { paused: false, auto_repair: true, auto_snapshot: true } }
}

/// Set when the process is quitting; the walker and loaders poll it.
pub static QUIT: AtomicBool = AtomicBool::new(false);

/// FSEvents coalescing window. Cardinal uses 0.1s; a wider window batches bursts
/// (builds, git checkouts) into fewer wakeups while keeping results fresh.
const FSE_LATENCY_SECS: f64 = 0.5;
/// Replays that make no progress (the same loss again) before the full background repair.
const MAX_REPLAYS: u32 = 2;
/// Upper bound on replays in one loss episode even while each one makes progress.
const MAX_EPISODE_REPLAYS: u32 = 64;
/// Housekeeping tick.
const TICK: Duration = Duration::from_secs(30);
/// Only flush a changed index after this long without searches…
const FLUSH_IDLE: Duration = Duration::from_secs(60);
/// …and at most this often. A stale snapshot is safe: on next launch FSEvents
/// replays everything since the snapshot's event id.
const FLUSH_MIN_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Metadata for sorting is fetched in chunks so a sort stays cancellable.
const SORT_CHUNK: usize = 8192;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineState {
    Starting = 0,
    Loading = 1,
    Scanning = 2,
    Updating = 3,
    Ready = 4,
    Stopped = 5,
    RebuildRequired = 6,
}

impl EngineState {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Loading,
            2 => Self::Scanning,
            3 => Self::Updating,
            4 => Self::Ready,
            5 => Self::Stopped,
            6 => Self::RebuildRequired,
            _ => Self::Starting,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Loading => "loading",
            Self::Scanning => "scanning",
            Self::Updating => "updating",
            Self::Ready => "ready",
            Self::Stopped => "stopped",
            Self::RebuildRequired => "rebuild_required",
        }
    }
}

#[derive(Default)]
pub struct Status {
    state: AtomicU8,
    pub files: AtomicUsize,
    pub events: AtomicUsize,
    pub rescans: AtomicU64,
    pub flushes: AtomicU64,
    /// Unix seconds of the last snapshot written by this process (0 = none).
    pub last_flush: AtomicU64,
    pub dirty: AtomicBool,
    /// Incremental history was lost. Never persist a later event watermark until rebuilt.
    pub rebuild_required: AtomicBool,
    /// Flag names only; never exposes filesystem paths in diagnostics.
    pub rebuild_reason: Mutex<String>,
    /// A background repair walk is running; searches keep using the last snapshot.
    pub repairing: AtomicBool,
    /// The last background repair did not finish or could not be saved; it will be
    /// retried with backoff. The window only turns its notice orange for this.
    pub repair_failed: AtomicBool,
    /// FSEvents batches that carried a history loss since launch (every one, not
    /// only the first of an episode that `rebuild.log` records).
    pub history_losses: AtomicU64,
    /// Delivery losses recovered by replaying FSEvents history instead of a walk.
    pub history_replays: AtomicU64,
    /// FSEvents batches delivered but not yet applied. Counts, file totals and loss
    /// figures read while this is above zero are mid-catch-up, not results.
    pub pending_event_batches: AtomicU64,
    /// Completed full walks (first index, manual rescan, settings change, background repair).
    /// `rescans` counts only FSEvents rescan requests, so waiting for a rebuild watches this.
    pub walks: AtomicU64,
    /// Unix seconds when the last full walk finished (0 = none in this process).
    pub last_walk: AtomicU64,
    /// The last daily audit walk: when it finished (Unix seconds, 0 = never) and the
    /// entry count just before and just after the audited index replaced the live one.
    /// The two differ by ordinary churn; a jump is a loss nothing reported. Kept in
    /// the support folder (`last-audit`), so it outlives the process.
    pub audit_at: AtomicU64,
    pub audit_before: AtomicU64,
    pub audit_after: AtomicU64,
    /// Folders a walk could not read (or listed only in part) where the index kept the
    /// entries it had instead of dropping the subtree, since launch; the entries kept;
    /// when the last one was, and its error kinds. No paths.
    pub unread_dirs: AtomicU64,
    pub unread_kept: AtomicU64,
    pub unread_at: AtomicU64,
    pub unread_error: Mutex<String>,
    /// When `rebuild.log` last got an `unread` line (at most one an hour).
    unread_logged: AtomicU64,
    pub paused: AtomicBool,
    pub auto_repair: AtomicBool,
    pub auto_snapshot: AtomicBool,
    pub scan_stop: AtomicBool,
    pub index_revision: AtomicU64,
    pub configuration_error: Mutex<String>,
    pub runtime_error: Mutex<String>,
}

impl Status {
    pub fn state(&self) -> EngineState {
        EngineState::from_u8(self.state.load(Ordering::Relaxed))
    }

    fn set_state(&self, state: EngineState) {
        self.state.store(state as u8, Ordering::Relaxed);
    }

    fn record_walk(&self) {
        self.walks.fetch_add(1, Ordering::Relaxed);
        self.last_walk.store(unix_now(), Ordering::Relaxed);
    }

    /// Counts folders kept across a failed read; true when `rebuild.log` should get a line.
    fn record_unread(&self, unread: &[search_cache::UnreadDir], at: u64) -> Option<String> {
        if unread.is_empty() {
            return None;
        }
        let kept: usize = unread.iter().map(|u| u.kept).sum();
        let mut kinds: Vec<String> = unread.iter().map(|u| format!("{:?}", u.kind)).collect();
        kinds.sort();
        kinds.dedup();
        let kinds = kinds.join(",");
        self.unread_dirs.fetch_add(unread.len() as u64, Ordering::Relaxed);
        self.unread_kept.fetch_add(kept as u64, Ordering::Relaxed);
        self.unread_at.store(at, Ordering::Relaxed);
        *self.unread_error.lock().unwrap() = kinds.clone();
        let logged = self.unread_logged.load(Ordering::Relaxed);
        (logged == 0 || at.saturating_sub(logged) >= 3600).then(|| {
            self.unread_logged.store(at, Ordering::Relaxed);
            format!("unread: {} folder(s) could not be read ({kinds}); kept the {kept} entries the index had", unread.len())
        })
    }

    fn record_audit(&self, at: u64, before: u64, after: u64) {
        self.audit_at.store(at, Ordering::Relaxed);
        self.audit_before.store(before, Ordering::Relaxed);
        self.audit_after.store(after, Ordering::Relaxed);
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    Name = 0,
    Path = 1,
    Size = 2,
    Modified = 3,
    Created = 4,
}

impl SortKey {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Self::Name,
            1 => Self::Path,
            2 => Self::Size,
            3 => Self::Modified,
            4 => Self::Created,
            _ => return None,
        })
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "name" => Self::Name,
            "path" => Self::Path,
            "size" => Self::Size,
            "mtime" | "modified" => Self::Modified,
            "ctime" | "created" => Self::Created,
            _ => return None,
        })
    }
}

enum Cmd {
    Page {
        query: SearchQuery,
        options: SearchOptions,
        sort: Option<SortKey>,
        descending: bool,
        offset: usize,
        limit: usize,
        reply: Sender<Result<SearchPage>>,
    },
    Search {
        query: SearchQuery,
        options: SearchOptions,
        token: CancellationToken,
        user_initiated: bool,
        /// The outcome and the time the search itself took (not time spent queued).
        reply: Sender<Result<(SearchOutcome, Duration, u64)>>,
    },
    Nodes {
        indices: Vec<SlabIndex>,
        revision: Option<u64>,
        reply: Sender<Vec<SearchResultNode>>,
    },
    /// The files `sift dups` may look at, and the paths of some of them (index only).
    Files { scope: ResolvedScope, reply: Sender<Listing> },
    Paths { indices: Vec<SlabIndex>, reply: Sender<Vec<PathBuf>> },
    Locate { indices: Vec<SlabIndex>, paths: Vec<PathBuf>, revision: u64, reply: Sender<Vec<usize>> },
    Sort {
        indices: Vec<SlabIndex>,
        revision: Option<u64>,
        key: SortKey,
        descending: bool,
        token: CancellationToken,
        reply: Sender<Option<Vec<SlabIndex>>>,
    },
    Rescan,
    Reconfigure(Config),
    PolicyChanged(bool),
    Flush {
        reply: Sender<Result<bool>>,
    },
    Shutdown {
        reply: Sender<()>,
    },
}

/// One bounded CLI page resolved under one index ownership interval. Large
/// exports retain the existing chunked/revision-checked path.
pub struct SearchPage {
    pub total: usize,
    pub offset: usize,
    pub took: Duration,
    pub loosened: Option<String>,
    pub rows: Vec<SearchResultNode>,
}

pub struct Engine {
    tx: Sender<Cmd>,
    pub status: Arc<Status>,
    /// The settings in effect. Whoever changes them (the `Service`) holds this lock
    /// while it saves and queues the change; the engine thread puts the previous
    /// settings back when that change's walk did not complete, so status never
    /// reports settings the index is not built with.
    settings: Arc<Mutex<Config>>,
    policy: Mutex<RuntimePolicy>,
    thread: Mutex<Option<JoinHandle<()>>>,
    _writer_lock: Option<std::fs::File>,
}

impl Engine {
    pub fn search_page(&self, directory: Option<String>, query: Option<String>,
        case_insensitive: bool, sort: Option<SortKey>, descending: bool,
        offset: usize, limit: usize) -> Result<SearchPage> {
        anyhow::ensure!(limit <= 4096, "atomic search pages are limited to 4096 rows");
        let (reply, rx) = bounded(1);
        self.send(Cmd::Page {
            query: SearchQuery {
                directory_query: directory.filter(|s| !s.trim().is_empty()),
                query: query.filter(|s| !s.trim().is_empty()).map(crate::query::normalize),
            }, options: SearchOptions { case_insensitive }, sort, descending, offset, limit, reply,
        })?;
        let _waiting = self.waiting();
        rx.recv()?
    }
    pub fn start(config: Config) -> Arc<Self> {
        Self::try_start(config).expect("cannot acquire Sift index ownership")
    }

    pub fn try_start(config: Config) -> Result<Arc<Self>> {
        let lock = writer_lock(&config)?;
        let (tx, rx) = unbounded();
        let status = Arc::new(Status::default());
        let policy = match std::fs::read(config.support_dir.join("runtime.json")) {
            Ok(bytes) => match serde_json::from_slice::<RuntimePolicy>(&bytes) {
                Ok(policy) => policy,
                Err(error) => {
                    *status.runtime_error.lock().unwrap() = format!("索引运行选项损坏，已暂停；请在设置中确认运行选项：{error}");
                    RuntimePolicy { paused:true, auto_repair:false, auto_snapshot:false }
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => RuntimePolicy::default(),
            Err(error) => {
                *status.runtime_error.lock().unwrap() = format!("无法读取索引运行选项，已暂停：{error}");
                RuntimePolicy { paused:true, auto_repair:false, auto_snapshot:false }
            }
        };
        status.paused.store(policy.paused, Ordering::Relaxed);
        status.auto_repair.store(policy.auto_repair, Ordering::Relaxed);
        status.auto_snapshot.store(policy.auto_snapshot, Ordering::Relaxed);
        let thread_status = status.clone();
        let settings = Arc::new(Mutex::new(config.clone()));
        let thread_settings = settings.clone();
        let thread = std::thread::Builder::new()
            .name("sift-engine".into())
            .spawn(move || run(config, rx, thread_status, thread_settings))
            .expect("spawn engine thread");
        Ok(Arc::new(Self {
            tx,
            status,
            settings,
            policy: Mutex::new(policy),
            thread: Mutex::new(Some(thread)),
            _writer_lock: lock,
        }))
    }

    /// Returns `Ok(None)` when a newer search superseded this one.
    /// `interactive` searches (the UI) cancel older interactive ones; CLI
    /// searches never cancel or get cancelled.
    pub fn search(
        &self,
        directory: Option<String>,
        query: Option<String>,
        case_insensitive: bool,
        interactive: bool,
    ) -> Result<Option<(SearchOutcome, Duration)>> {
        Ok(self.search_versioned(directory, query, case_insensitive, interactive)?.map(|(o,t,_)| (o,t)))
    }

    pub fn search_versioned(
        &self, directory: Option<String>, query: Option<String>, case_insensitive: bool, interactive: bool,
    ) -> Result<Option<(SearchOutcome, Duration, u64)>> {
        self.search_versioned_with_activity(directory, query, case_insensitive, interactive, true)
    }

    /// Automatic GUI result refreshes use the same query/cancellation path, but
    /// must not defer idle repair or snapshots as if the owner had typed again.
    pub(crate) fn search_versioned_with_activity(
        &self, directory: Option<String>, query: Option<String>, case_insensitive: bool,
        interactive: bool, user_initiated: bool,
    ) -> Result<Option<(SearchOutcome, Duration, u64)>> {
        let token = token(interactive);
        let (reply, rx) = bounded(1);
        self.send(Cmd::Search {
            query: SearchQuery {
                directory_query: directory.filter(|s| !s.trim().is_empty()),
                query: query.filter(|s| !s.trim().is_empty()).map(crate::query::normalize),
            },
            options: SearchOptions { case_insensitive },
            token,
            user_initiated,
            reply,
        })?;
        let _waiting = self.waiting();
        let (outcome, took, revision) = rx.recv()??;
        Ok(outcome.nodes.is_some().then_some((outcome, took, revision)))
    }

    pub fn nodes(&self, indices: Vec<SlabIndex>) -> Vec<SearchResultNode> {
        self.nodes_at(indices, None)
    }

    pub fn nodes_at(&self, indices: Vec<SlabIndex>, revision: Option<u64>) -> Vec<SearchResultNode> {
        if indices.is_empty() {
            return Vec::new();
        }
        let (reply, rx) = bounded(1);
        if self.send(Cmd::Nodes { indices, revision, reply }).is_err() {
            return Vec::new();
        }
        let _waiting = self.waiting();
        rx.recv().unwrap_or_default()
    }
    pub fn locate(&self, indices: Vec<SlabIndex>, paths: Vec<PathBuf>, revision: u64) -> Vec<usize> {
        let (reply, rx) = bounded(1);
        if self.send(Cmd::Locate { indices, paths, revision, reply }).is_err() { return vec![]; }
        let _waiting = self.waiting();
        rx.recv().unwrap_or_default()
    }

    /// For `sift dups`: excluded subtrees are left out on the index thread, nothing is
    /// read from the disk.
    pub fn list_files(&self, scope: ResolvedScope) -> Result<Listing> {
        let (reply, rx) = bounded(1);
        self.send(Cmd::Files { scope, reply })?;
        let _waiting = self.waiting();
        Ok(rx.recv()?)
    }

    /// Paths only (no metadata is fetched). An entry that left the index is left out; a
    /// slot that was reused meanwhile yields its new path, so callers check paths again.
    pub fn paths(&self, indices: Vec<SlabIndex>) -> Result<Vec<PathBuf>> {
        let (reply, rx) = bounded(1);
        self.send(Cmd::Paths { indices, reply })?;
        let _waiting = self.waiting();
        Ok(rx.recv()?)
    }

    /// Sorts under the current search token: a newer search cancels it (`None`).
    pub fn sort(
        &self,
        indices: Vec<SlabIndex>,
        key: SortKey,
        descending: bool,
        interactive: bool,
    ) -> Option<Vec<SlabIndex>> {
        self.sort_at(indices, key, descending, interactive, None)
    }

    pub fn sort_at(&self, indices: Vec<SlabIndex>, key: SortKey, descending: bool, interactive: bool, revision: Option<u64>) -> Option<Vec<SlabIndex>> {
        let token = token(interactive);
        let (reply, rx) = bounded(1);
        self.send(Cmd::Sort {
            indices,
            revision,
            key,
            descending,
            token,
            reply,
        })
        .ok()?;
        let _waiting = self.waiting();
        rx.recv().ok().flatten()
    }

    pub fn rescan(&self) {
        self.status.scan_stop.store(false, Ordering::Relaxed);
        let _ = self.send(Cmd::Rescan);
    }

    pub fn policy(&self) -> RuntimePolicy { self.policy.lock().unwrap().clone() }

    pub fn set_policy(&self, policy: RuntimePolicy) -> Result<()> {
        self.edit_policy(|p| *p = policy)
    }

    pub fn edit_policy(&self, edit: impl FnOnce(&mut RuntimePolicy)) -> Result<()> {
        let mut saved = self.policy.lock().unwrap();
        let mut policy = saved.clone();edit(&mut policy);
        let directory = self.settings.lock().unwrap().support_dir.clone();
        std::fs::create_dir_all(&directory)?;
        let temporary = directory.join("runtime.json.tmp");
        std::fs::write(&temporary, serde_json::to_vec_pretty(&policy)?)?;
        std::fs::rename(temporary, directory.join("runtime.json"))?;
        self.status.runtime_error.lock().unwrap().clear();
        // Resume only on the index thread, after its paused watcher is replaced:
        // otherwise a new batch could advance the watermark past changes skipped while paused.
        if policy.paused { self.status.paused.store(true, Ordering::Relaxed); }
        self.status.auto_repair.store(policy.auto_repair, Ordering::Relaxed);
        self.status.auto_snapshot.store(policy.auto_snapshot, Ordering::Relaxed);
        if policy.paused { self.status.scan_stop.store(true, Ordering::Relaxed); }
        let paused = policy.paused;*saved = policy;
        self.send(Cmd::PolicyChanged(paused))
    }

    pub fn cancel_scan(&self) {
        self.status.scan_stop.store(true, Ordering::Relaxed);
        let _ = self.send(Cmd::PolicyChanged(self.policy().paused));
    }

    /// The settings in effect (see the field). Hold the lock across a check-and-change.
    pub fn settings(&self) -> &Mutex<Config> {
        &self.settings
    }

    /// Queues a settings change. Callers set `settings()` to `config` under its lock
    /// first (the `Service` does), so a failed walk can restore the previous ones.
    pub fn reconfigure(&self, config: Config) {
        let _ = self.send(Cmd::Reconfigure(config));
    }

    /// Writes the snapshot now if the index changed. Returns whether it wrote.
    pub fn flush(&self) -> Result<bool> {
        let (reply, rx) = bounded(1);
        self.send(Cmd::Flush { reply })?;
        rx.recv()?
    }

    /// Flushes a changed index and stops the engine thread.
    pub fn shutdown(&self) {
        QUIT.store(true, Ordering::Relaxed);
        let (reply, rx) = bounded(1);
        if self.send(Cmd::Shutdown { reply }).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(30));
        }
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    fn send(&self, cmd: Cmd) -> Result<()> {
        self.tx
            .send(cmd)
            .map_err(|_| anyhow::anyhow!("engine stopped"))
    }

    /// Hold while waiting for the index thread's reply (see `Waiting`).
    fn waiting(&self) -> Waiting {
        use std::os::unix::thread::JoinHandleExt;
        // The lock keeps `shutdown` from joining the thread while its handle is read.
        match self.thread.lock().unwrap().as_ref() {
            Some(thread) => Waiting::on(thread.as_pthread_t() as usize),
            None => Waiting::nobody(),
        }
    }
}

fn token(interactive: bool) -> CancellationToken {
    if interactive {
        CancellationToken::new_search()
    } else {
        CancellationToken::noop()
    }
}

struct Loop {
    config: Config,
    /// `Engine::settings`, restored here when a reconfigure walk does not complete.
    settings: Arc<Mutex<Config>>,
    cache: SearchCache,
    watcher: EventWatcher,
    status: Arc<Status>,
    history_done: bool,
    last_activity: Instant,
    last_flush: Option<Instant>,
    recovery: RecoverySchedule,
    pending_rebuild_commit: bool,
    repair: Option<Repair>,
    host: HostLoad,
    /// Event ID and wall-clock second the current FSEvents stream replays from;
    /// written into every rebuild reason so a history loss can be traced later.
    watcher_since: (u64, u64),
    /// Highest event ID up to which every event was delivered (no loss in or before
    /// its batch); a replay restarts here.
    last_clean_id: u64,
    /// Replays that met a loss at or before the previous one (no progress): a gap
    /// stored in the history. `MAX_REPLAYS` of them fall back to the full repair.
    replays: u32,
    /// All replays in the current loss episode; sustained overload keeps losing at
    /// later IDs and keeps replaying, up to `MAX_EPISODE_REPLAYS`.
    episode_replays: u32,
    /// Highest event ID of the last loss replayed in this episode.
    last_loss_id: u64,
}

/// A repair walk on its own thread and the small background pool, so the loop keeps
/// answering searches from the last snapshot (a throttled walk of the whole disk takes
/// minutes). Dropping it cancels the walk.
struct Repair {
    done: Receiver<Option<SearchCache>>,
    cancel: Arc<AtomicBool>,
    /// Entries in the index when a daily audit (no loss reported) began; `None` for
    /// a repair of a known loss.
    audit: Option<usize>,
}

impl Repair {
    fn start(config: Config, audit: Option<usize>) -> Self {
        let (tx, done) = bounded(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let spawned = std::thread::Builder::new().name("sift-repair".into()).spawn(move || {
            let _priority = BackgroundPriority::enter();
            // Never falls back to the all-core global pool; a failed start is retried later.
            let cache = repair_pool().and_then(|pool| pool.install(|| walk_counting(&config, None, &stop)));
            let _ = tx.send(cache.filter(|_| !stop.load(Ordering::Relaxed)));
        });
        if let Err(e) = spawned {
            warn!("cannot start background repair: {e}");
        }
        Self { done, cancel, audit }
    }
}

impl Drop for Repair {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Present while the index is known to be incomplete (survives restarts).
pub fn rebuild_marker(config: &Config) -> PathBuf {
    config.support_dir.join("rebuild-required")
}

/// Unix second of the last completed full walk, next to the index it describes.
fn walk_stamp(config: &Config) -> PathBuf {
    config.support_dir.join("last-walk")
}

fn audit_stamp(config: &Config) -> PathBuf { config.support_dir.join("last-audit") }

/// `at before after`, as `stamp_audit` wrote it.
fn read_audit(config: &Config) -> Option<(u64, u64, u64)> {
    let text = std::fs::read_to_string(audit_stamp(config)).ok()?;
    let mut n = text.split_whitespace().map(|v| v.parse::<u64>().ok());
    Some((n.next()??, n.next()??, n.next()??))
}

fn stamp_audit(config: &Config, status: &Status, before: u64, after: u64) {
    let at = unix_now();
    status.record_audit(at, before, after);
    if std::env::var_os("SIFT_READONLY").is_some() { return; }
    if let Err(e) = std::fs::write(audit_stamp(config), format!("{at} {before} {after}\n")) {
        warn!("cannot record the audit: {e}");
    }
}

fn stamp_walk(config: &Config) {
    if std::env::var_os("SIFT_READONLY").is_some() { return; }
    if let Err(e) = std::fs::write(walk_stamp(config), format!("{}\n", unix_now())) {
        warn!("cannot record the walk time: {e}");
    }
}

/// Why FSEvents cannot replay from a saved index's event ID, when it cannot.
///
/// Event IDs count within one stored history. After a power cut fseventsd discards
/// that history and counts from the start again (macOS 27, 2026-12-09: 11 of 12
/// restarts in a week on a Mac that runs off a power bank). A stream opened at an
/// ID from the old history reports HistoryDone at once and replays nothing, so
/// everything changed between the last snapshot and the power cut stayed out of
/// the index with nothing reported: 19% of the files created that week. The ID
/// only ever moved up, so it also stayed at the old history's value for good and a
/// later delivery loss "replayed" from there, recovering nothing either.
///
/// `watermark` is the snapshot's event ID, `current` the system's newest, and
/// `before_saved` the newest ID the history holds from before the snapshot was
/// written (`None` when the volume keeps no history that can be asked).
fn history_gap(watermark: u64, current: u64, before_saved: Option<u64>) -> Option<String> {
    if watermark > current {
        Some(format!("snapshot event id {watermark} is ahead of the system's {current}"))
    } else if watermark > 0 && before_saved == Some(0) {
        Some(format!("the system's event history starts after the snapshot was saved (snapshot event id {watermark}, system {current})"))
    } else {
        None
    }
}

fn snapshot_history_gap(config: &Config, cache: &mut SearchCache) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // A verification run answers from a frozen snapshot on purpose and repairs nothing.
    if std::env::var_os("SIFT_READONLY").is_some() { return None; }
    let before_saved = (|| {
        let dev = std::fs::metadata(&config.root).ok()?.dev() as i32;
        let saved = std::fs::metadata(config.db_path()).ok()?.mtime();
        // A volume that answers 0 for this very moment keeps no history to ask.
        (last_event_id_before_time(dev, unix_now() as i64) > 0).then(|| last_event_id_before_time(dev, saved))
    })();
    history_gap(cache.last_event_id(), current_event_id(), before_saved)
}

fn requires_rebuild(event: &FsEvent, root: &std::path::Path) -> bool {
    event.flag.intersects(EventFlag::UserDropped | EventFlag::KernelDropped | EventFlag::EventIdsWrapped)
        || event.should_rescan(root)
}

fn run(config: Config, rx: Receiver<Cmd>, status: Arc<Status>, settings: Arc<Mutex<Config>>) {
    status.rebuild_required.store(rebuild_marker(&config).exists(), Ordering::Relaxed);
    *status.rebuild_reason.lock().unwrap() = std::fs::read_to_string(rebuild_marker(&config)).unwrap_or_default();
    let (cache, history_gap) = load_or_walk(&config, &status);
    if let Some((at, before, after)) = read_audit(&config) { status.record_audit(at, before, after); }
    // A walk at launch is the newest there is; a loaded snapshot says when its was.
    let last_walk = if history_gap.is_none() && status.walks.load(Ordering::Relaxed) > 0 {
        stamp_walk(&config);
        unix_now()
    } else {
        std::fs::read_to_string(walk_stamp(&config)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0)
    };
    let mut state = Loop {
        watcher: EventWatcher::noop(),
        cache,
        config,
        settings,
        status,
        history_done: false,
        last_activity: Instant::now(),
        last_flush: None,
        recovery: RecoverySchedule::default(),
        pending_rebuild_commit: false,
        watcher_since: (0, 0),
        last_clean_id: 0,
        replays: 0,
        episode_replays: 0,
        last_loss_id: 0,
        repair: None,
        host: HostLoad::default(),
    };
    if !state.cache.is_noop() { state.recovery.audit_from(last_walk); }
    if let Some(gap) = history_gap { state.history_restarted(gap); }
    state.start_watcher();
    // An index already known to be incomplete is repaired from the first second,
    // not from the first housekeeping tick.
    state.maybe_recover();
    let ticker = tick(TICK);

    loop {
        let repair_done = state.repair.as_ref().map_or_else(never, |r| r.done.clone());
        select! {
            recv(rx) -> cmd => {
                let Ok(cmd) = cmd else { break };
                if let Some(reply) = state.handle(cmd) {
                    state.flush_if_dirty(true);
                    state.status.set_state(EngineState::Stopped);
                    let _ = reply.send(());
                    return;
                }
            }
            recv(state.watcher) -> events => {
                if let Ok(events) = events {
                    state.apply_events(events);
                }
                state.status.pending_event_batches.store(state.watcher.len() as u64, Ordering::Relaxed);
            }
            recv(repair_done) -> cache => state.finish_repair(cache.ok().flatten()),
            recv(ticker) -> _ => {
                state.status.pending_event_batches.store(state.watcher.len() as u64, Ordering::Relaxed);
                state.maybe_recover();
                state.maybe_idle_flush();
            },
        }
    }
    state.flush_if_dirty(true);
    state.status.set_state(EngineState::Stopped);
}

/// The index, and why FSEvents cannot bring a loaded one up to date (`history_gap`).
fn load_or_walk(config: &Config, status: &Status) -> (SearchCache, Option<String>) {
    status.set_state(EngineState::Loading);
    let started = Instant::now();
    match SearchCache::try_read_persistent_cache(
        &config.root,
        &config.db_path(),
        &config.ignore_paths,
        &config.include_paths,
        &QUIT,
    ) {
        Ok(mut cache) => {
            info!(
                "loaded snapshot: {} nodes in {:?}",
                cache.get_total_files(),
                started.elapsed()
            );
            status.files.store(cache.get_total_files(), Ordering::Relaxed);
            let gap = snapshot_history_gap(config, &mut cache);
            (cache, gap)
        }
        Err(e) => {
            info!("no usable snapshot ({e:#}); walking {:?}", config.root);
            let cache = if status.paused.load(Ordering::Relaxed) { None } else { walk(config, status) }.unwrap_or_else(|| {
                SearchCache::noop(
                    config.root.clone(),
                    config.ignore_paths.clone(),
                    config.include_paths.clone(),
                    &QUIT,
                )
            });
            // A fresh walk has never been saved.
            status.dirty.store(!cache.is_noop(), Ordering::Relaxed);
            (cache, None)
        }
    }
}

fn walk(config: &Config, status: &Status) -> Option<SearchCache> {
    status.set_state(EngineState::Scanning);
    let cache = walk_counting(config, Some(&status.files), &status.scan_stop);
    if cache.is_some() {
        status.record_walk();
    }
    cache
}

/// Walks the index root on the current rayon pool. `progress` receives live counts;
/// `stop` (like QUIT) ends the walk early.
fn walk_counting(config: &Config, progress: Option<&AtomicUsize>, stop: &AtomicBool) -> Option<SearchCache> {
    let started = Instant::now();
    let walk_data = WalkData::new(
        &config.root,
        &config.ignore_paths,
        &config.include_paths,
        false,
        || QUIT.load(Ordering::Relaxed) || stop.load(Ordering::Relaxed),
    );
    let done = AtomicBool::new(false);
    let cache = std::thread::scope(|s| {
        if let Some(files) = progress {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let n = walk_data.num_files.load(Ordering::Relaxed)
                        + walk_data.num_dirs.load(Ordering::Relaxed);
                    files.store(n, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(200));
                }
            });
        }
        let cache = SearchCache::walk_fs_with_walk_data(&walk_data, &QUIT);
        done.store(true, Ordering::Relaxed);
        cache
    });
    if let Some(cache) = &cache {
        if let Some(files) = progress {
            files.store(cache.get_total_files(), Ordering::Relaxed);
        }
        info!(
            "walked {} nodes in {:?}",
            cache.get_total_files(),
            started.elapsed()
        );
    }
    let cache = cache.filter(|_| !stop.load(Ordering::Relaxed) && !QUIT.load(Ordering::Relaxed));
    // The parallel walk's temporary Node tree has now been dropped, on success
    // or cancellation. Each worker must drain its own remote-free queue before
    // purging the unused pages; collecting only the index thread misses them.
    rayon::broadcast(|_| crate::alloc::collect_unused());
    crate::alloc::collect_unused();
    cache
}

impl Loop {
    fn require_rebuild(&self) {
        let was_required = self.status.rebuild_required.swap(true, Ordering::Relaxed);
        self.status.set_state(EngineState::RebuildRequired);
        if !was_required && std::env::var_os("SIFT_READONLY").is_none() {
            if let Err(e) = std::fs::write(rebuild_marker(&self.config),
                format!("FSEvents history requires rebuilding. Background repair is scheduled after query inactivity; sift rescan repairs immediately. The last snapshot is preserved.\n{}\n",
                    self.status.rebuild_reason.lock().unwrap())) {
                warn!("cannot persist rebuild marker: {e}");
            }
        }
    }

    /// The loaded snapshot is older than the system's event history (`history_gap`):
    /// nothing can replay what changed in between, so the disk is walked again in the
    /// background, at once, while searches keep answering from the snapshot. The
    /// event ID drops to the system's so live events move it again and a delivery
    /// loss has a real place to replay from.
    fn history_restarted(&mut self, gap: String) { self.walk_at_once("history_restarted", gap) }

    /// Walk the disk again now, in the background, and name why in `rebuild.log`:
    /// `history_restarted` when the index holds an event ID the system no longer knows,
    /// `loss_behind` when a loss in the current history cannot be replayed.
    fn walk_at_once(&mut self, kind: &str, gap: String) {
        self.cache.rewind_last_event_id(current_event_id());
        let reason = format!("{kind}: {gap}; at={}", unix_now());
        warn!("FSEvents history cannot bring the index up to date: {reason}");
        self.log_rebuild(&reason);
        *self.status.rebuild_reason.lock().unwrap() = reason;
        self.require_rebuild();
        self.recovery.hurry();
    }

    /// A full walk of this index just completed.
    fn walked(&mut self) {
        stamp_walk(&self.config);
        self.recovery.walked(unix_now());
    }

    /// FSEvents reports `UserDropped` when events did not reach this process in time
    /// (its delivery buffer overflowed under load); fseventsd's on-disk history still
    /// holds them. Replaying from the last clean event ID recovers them in seconds,
    /// where a full walk takes minutes and a 130 MB snapshot. Losses recorded in the
    /// history itself (kernel drops, a dirty shutdown) come back on every replay, so
    /// after `MAX_REPLAYS` the caller falls back to the full repair.
    fn can_replay(&self, rebuild: &[FsEvent]) -> bool {
        rebuild.iter().all(|e| e.flag.contains(EventFlag::UserDropped)
            && !e.flag.intersects(EventFlag::KernelDropped | EventFlag::EventIdsWrapped | EventFlag::RootChanged))
            && (self.loss_id(rebuild) > self.last_loss_id || self.replays < MAX_REPLAYS)
            && self.episode_replays < MAX_EPISODE_REPLAYS
            && !self.status.rebuild_required.load(Ordering::Relaxed) && !self.pending_rebuild_commit
    }

    fn loss_id(&self, rebuild: &[FsEvent]) -> u64 { rebuild.iter().map(|e| e.id).max().unwrap_or(0) }

    /// A replay starts at the last ID applied and so recovers what was dropped after it.
    /// A loss numbered below that point is outside what such a replay covers. Two cases,
    /// told apart in `apply_events` by the system's current ID, both answered by walking:
    /// the index carries a watermark from a history the system has thrown away (a stream
    /// opened there ends at once with nothing replayed: 81 of the 84 "replays" logged
    /// between 2026-11-28 and 12-09 were this, each dropping the changes it was meant to
    /// recover); or, rarely and under heavy load, a loss in the current history carries
    /// an ID a little below events already applied (seen once, about 1,000 behind, on
    /// 2026-12-10), and where the dropped events begin is then unknown.
    /// Root changes carry no ID and say nothing either way.
    fn replay_point_is_stale(&self, rebuild: &[FsEvent]) -> bool {
        let loss = self.loss_id(rebuild);
        loss > 0 && self.last_clean_id > loss && !self.status.rebuild_required.load(Ordering::Relaxed)
    }

    fn replay_after_delivery_loss(&mut self, rebuild: &[FsEvent], incremental: Vec<FsEvent>) {
        let resume = self.last_clean_id;
        // Changes delivered in this batch are applied now; the replay re-applies them
        // (scanning a path is idempotent) together with whatever was dropped.
        let cache = &mut self.cache;
        let _ = crate::recovery::incremental(|| cache.handle_fs_events(incremental));
        self.cache.rewind_last_event_id(resume);
        let loss = self.loss_id(rebuild);
        // A loss past the previous one means the last replay got further before the
        // load overtook it again; the same loss again is a gap stored in the history.
        self.replays = if loss > self.last_loss_id { 1 } else { self.replays + 1 };
        self.last_loss_id = self.last_loss_id.max(loss);
        self.episode_replays += 1;
        self.status.history_losses.fetch_add(1, Ordering::Relaxed);
        self.status.history_replays.fetch_add(1, Ordering::Relaxed);
        let first = rebuild.first().map_or(0, |e| e.id);
        let line = format!("replay {} from={resume} after flags={:?} id={first}; stream_since={}@{}",
            self.replays, rebuild[0].flag, self.watcher_since.0, self.watcher_since.1);
        info!("FSEvents delivery loss, {line}");
        if self.episode_replays == 1 { self.log_rebuild(&line); }
        self.watcher = EventWatcher::noop();
        self.start_watcher();
        self.note_unread();
        self.status.files.store(self.cache.get_total_files(), Ordering::Relaxed);
        self.status.index_revision.fetch_add(1, Ordering::Relaxed);
    }

    /// Appends one line per history loss to `rebuild.log` (kept under 64 KiB), so
    /// the cause survives the marker being cleared by a successful repair.
    fn log_rebuild(&self, reason: &str) {
        if std::env::var_os("SIFT_READONLY").is_some() { return; }
        let path = self.config.support_dir.join("rebuild.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > 64 * 1024) {
            let _ = std::fs::rename(&path, self.config.support_dir.join("rebuild.log.1"));
        }
        let line = format!("{} pid={} {reason}\n", unix_now(), std::process::id());
        if let Err(e) = std::fs::OpenOptions::new().create(true).append(true).open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes())) {
            warn!("cannot append rebuild log: {e}");
        }
    }

    fn set_active_state(&self, state: EngineState) {
        self.status.set_state(if self.status.rebuild_required.load(Ordering::Relaxed) {
            EngineState::RebuildRequired
        } else { state });
    }

    fn start_watcher(&mut self) {
        self.history_done = false;
        if self.status.paused.load(Ordering::Relaxed) {
            self.watcher = EventWatcher::noop();
            self.set_active_state(EngineState::Ready);
            return;
        }
        if self.cache.is_noop() {
            self.watcher = EventWatcher::noop();
            self.set_active_state(EngineState::Ready);
            return;
        }
        self.set_active_state(EngineState::Updating);
        self.watcher_since = (self.cache.last_event_id(), unix_now());
        self.last_clean_id = self.watcher_since.0;
        self.watcher = EventWatcher::spawn(
            self.config.root.to_string_lossy().into_owned(),
            self.cache.last_event_id(),
            FSE_LATENCY_SECS,
            self.cache.ignore_paths(),
            self.cache.include_paths(),
        )
        .1;
    }

    /// Returns the shutdown reply channel when asked to stop.
    fn handle(&mut self, cmd: Cmd) -> Option<Sender<()>> {
        match cmd {
            Cmd::Page { query, options, sort, descending, offset, limit, reply } => {
                self.last_activity = Instant::now();
                let started = Instant::now();
                let result = crate::query::search(&mut self.cache, query, options, token(false)).and_then(|outcome| {
                    let took = started.elapsed();
                    let mut indices = outcome.nodes.context("search was superseded")?;
                    if let Some(key) = sort {
                        indices = self.sort(indices, key, descending, token(false)).context("sorting was superseded")?;
                    } else if descending { indices.reverse(); }
                    let total = indices.len();
                    let offset = offset.min(total);
                    let end = offset.saturating_add(limit).min(total);
                    let rows = self.cache.expand_file_nodes(&indices[offset..end]);
                    Ok(SearchPage { total, offset, took, loosened: outcome.loosened, rows })
                });
                let _ = reply.send(result);
            }
            Cmd::Search {
                query,
                options,
                token,
                user_initiated,
                reply,
            } => {
                if user_initiated { self.last_activity = Instant::now(); }
                let started = Instant::now();
                let outcome = crate::query::search(&mut self.cache, query, options, token);
                let revision = self.status.index_revision.load(Ordering::Relaxed);
                let _ = reply.send(outcome.map(|o| (o, started.elapsed(), revision)));
            }
            Cmd::Nodes { indices, revision, reply } => {
                let current = self.status.index_revision.load(Ordering::Relaxed);
                let rows = if revision.is_none_or(|r| r == current) { self.cache.expand_file_nodes(&indices) } else { vec![] };
                let _ = reply.send(rows);
            }
            Cmd::Files { scope, reply } => {
                self.last_activity = Instant::now();
                let _ = reply.send(dups::list(&self.cache, &scope));
            }
            Cmd::Paths { indices, reply } => {
                let _ = reply.send(indices.iter().filter_map(|&index| self.cache.node_path(index)).collect());
            }
            Cmd::Locate { indices, paths, revision, reply } => {
                if self.status.index_revision.load(Ordering::Relaxed) != revision { let _ = reply.send(vec![]); return None; }
                let names: std::collections::HashSet<_> = paths.iter().filter_map(|p| p.file_name().and_then(|n| n.to_str())).collect();
                let wanted: std::collections::HashSet<_> = paths.iter().collect();
                let found = indices.iter().enumerate().filter_map(|(position,index)| {
                    if !self.cache.node_name(*index).is_some_and(|n| names.contains(n)) { return None; }
                    self.cache.node_path(*index).filter(|p| wanted.contains(p)).map(|_| position)
                }).collect();
                let _ = reply.send(found);
            }
            Cmd::Sort {
                indices,
                revision,
                key,
                descending,
                token,
                reply,
            } => {
                // The preceding user search already records activity. Sorting
                // an automatic refresh must not keep idle repair postponed.
                let current = self.status.index_revision.load(Ordering::Relaxed);
                let sorted = if revision.is_none_or(|r| r == current) { self.sort(indices, key, descending, token) } else { None };
                let _ = reply.send(sorted);
            }
            Cmd::Rescan => { self.rescan(); }
            Cmd::PolicyChanged(paused) => {
                let was_paused = self.status.paused.load(Ordering::Relaxed);
                let canceled = self.status.scan_stop.load(Ordering::Relaxed);
                if self.status.scan_stop.load(Ordering::Relaxed) { self.cancel_repair(); }
                if !self.status.auto_repair.load(Ordering::Relaxed) { self.cancel_repair(); }
                if paused {
                    self.watcher = EventWatcher::noop();
                    self.set_active_state(EngineState::Ready);
                } else {
                    self.status.paused.store(false, Ordering::Relaxed);
                    self.status.scan_stop.store(false, Ordering::Relaxed);
                    if self.cache.is_noop() && self.status.configuration_error.lock().unwrap().is_empty() { self.rescan(); }
                    else if was_paused || canceled { self.start_watcher(); }
                }
            }
            Cmd::Reconfigure(config) => {
                if config.same_index(&self.config) {
                    self.config = config;
                } else {
                    self.watcher = EventWatcher::noop();
                    let previous = std::mem::replace(&mut self.config, config);
                    if !self.rescan() {
                        let failed = std::mem::replace(&mut self.config, previous);
                        // Report what the index is built with again, unless a newer
                        // change is already queued behind this one.
                        let mut settings = self.settings.lock().unwrap();
                        if settings.same_index(&failed) {
                            // Not part of the index: it may have been edited since this walk began.
                            self.config.dups_exclude = settings.dups_exclude.clone();
                            *settings = self.config.clone();
                            if let Err(e) = self.config.save() {
                                *self.status.configuration_error.lock().unwrap() = format!("扫描未完成，原范围已恢复，但配置回滚写入失败：{e:#}");
                            }
                        }
                        drop(settings);
                        self.start_watcher();
                    }
                }
            }
            Cmd::Flush { reply } => {
                let _ = reply.send(self.flush_now_if_dirty());
            }
            Cmd::Shutdown { reply } => return Some(reply),
        }
        None
    }

    fn apply_events(&mut self, events: Vec<FsEvent>) {
        if self.status.paused.load(Ordering::Relaxed) { return; }
        self.status
            .events
            .fetch_add(events.len(), Ordering::Relaxed);
        if events.iter().any(|e| e.flag == EventFlag::HistoryDone) {
            self.history_done = true;
            self.set_active_state(EngineState::Ready);
        }
        if events.iter().any(|e| e.flag != EventFlag::HistoryDone) {
            self.status.dirty.store(true, Ordering::Relaxed);
        }
        // A root/history-loss event cannot be repaired cheaply. Keep applying the
        // other paths, but retain the last known snapshot and expose the gap.
        let (rebuild, incremental): (Vec<_>, Vec<_>) = events.into_iter()
            .partition(|e| requires_rebuild(e, &self.config.root));
        let lost = !rebuild.is_empty();
        let stale = lost && self.replay_point_is_stale(&rebuild);
        if lost && !stale && self.can_replay(&rebuild) {
            self.replay_after_delivery_loss(&rebuild, incremental);
            return;
        }
        if stale {
            self.pending_rebuild_commit = false;
            self.status.history_losses.fetch_add(1, Ordering::Relaxed);
            let (point, loss, system) = (self.last_clean_id, self.loss_id(&rebuild), current_event_id());
            let _ = self.cache.handle_fs_events(rebuild);
            if point > system {
                self.history_restarted(format!("the replay point {point} is past the loss at event id {loss}"));
            } else {
                self.walk_at_once("loss_behind", format!(
                    "the loss at event id {loss} is numbered below the replay point {point}, in the same history (system at {system})"));
            }
            self.last_clean_id = self.cache.last_event_id();
        } else if lost {
            self.pending_rebuild_commit = false;
            let reason = rebuild.iter().map(|e|
                format!("flags={:?}; at_root={}; ancestor_of_root={}; id={}; stream_since={}@{}; at={}", e.flag,
                    e.path == self.config.root, self.config.root.starts_with(&e.path),
                    e.id, self.watcher_since.0, self.watcher_since.1, unix_now()))
                .collect::<Vec<_>>().join(" | ");
            self.status.history_losses.fetch_add(1, Ordering::Relaxed);
            // One line per episode: a burst delivers dozens of root losses in a second.
            if !self.status.rebuild_required.load(Ordering::Relaxed) {
                warn!("FSEvents history loss: {reason}");
                self.log_rebuild(&reason);
            }
            *self.status.rebuild_reason.lock().unwrap() = reason;
            let _ = self.cache.handle_fs_events(rebuild);
            self.require_rebuild();
        }
        let cache = &mut self.cache;
        if crate::recovery::incremental(|| cache.handle_fs_events(incremental)).is_err() {
            self.pending_rebuild_commit = false;
            self.require_rebuild();
        }
        // A completed disk walk is not enough: catch up from its starting event
        // ID, and only commit after HistoryDone without any new history loss.
        if self.pending_rebuild_commit && self.history_done {
            self.commit_rebuilt_cache();
        }
        if !lost {
            self.last_clean_id = self.cache.last_event_id();
            if self.history_done { self.replays = 0; self.episode_replays = 0; self.last_loss_id = 0; }
        }
        self.note_unread();
        self.status
            .files
            .store(self.cache.get_total_files(), Ordering::Relaxed);
        self.status
            .rescans
            .store(self.cache.rescan_count(), Ordering::Relaxed);
        self.status.index_revision.fetch_add(1, Ordering::Relaxed);
    }

    fn rescan(&mut self) -> bool {
        if self.status.paused.load(Ordering::Relaxed) { return false; }
        self.cancel_repair();
        self.recovery.attempted(Instant::now());
        self.pending_rebuild_commit = false;
        self.watcher = EventWatcher::noop();
        if let Some(cache) = walk(&self.config, &self.status) {
            self.accept_rebuilt_cache(cache);
            self.walked();
            self.start_watcher();
            true
        } else {
            self.status.files.store(self.cache.get_total_files(), Ordering::Relaxed);
            self.require_rebuild();
            if !QUIT.load(Ordering::Relaxed) { self.start_watcher(); }
            false
        }
    }

    /// A walk could not read some folders and the index kept what it had there:
    /// count it in status and, at most hourly, leave a line in `rebuild.log`.
    fn note_unread(&mut self) {
        let unread = self.cache.take_unread();
        if let Some(line) = self.status.record_unread(&unread, unix_now()) {
            info!("{line}");
            self.log_rebuild(&line);
        }
    }

    fn accept_rebuilt_cache(&mut self, cache: SearchCache) {
        let mut cache = cache;
        // Folders this walk could not read come over from the index it replaces.
        cache.keep_unread_from(&self.cache);
        self.cache = cache;
        self.note_unread();
        // The previous index has just been dropped. Its freed small blocks must
        // not remain charged to the resident app until the next full walk.
        crate::alloc::collect_unused();
        self.status.dirty.store(true, Ordering::Relaxed);
        self.pending_rebuild_commit = self.status.rebuild_required.load(Ordering::Relaxed);
        self.history_done = false;
        self.status.index_revision.fetch_add(1, Ordering::Relaxed);
    }

    fn commit_rebuilt_cache(&mut self) {
        // Clear a durable warning only after its replacement snapshot is durable.
        if self.status.rebuild_required.load(Ordering::Relaxed)
            && std::env::var_os("SIFT_READONLY").is_none()
            && !QUIT.load(Ordering::Relaxed) {
            let repaired = self.cache.flush_snapshot_to_file(&self.config.db_path())
                .and_then(|_| match std::fs::remove_file(rebuild_marker(&self.config)) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e.into()),
                });
            match repaired {
                Ok(()) => {
                        self.status.rebuild_required.store(false, Ordering::Relaxed);
                        self.status.repair_failed.store(false, Ordering::Relaxed);
                        self.status.rebuild_reason.lock().unwrap().clear();
                    self.record_flush();
                    self.pending_rebuild_commit = false;
                    self.status.set_state(EngineState::Ready);
                }
                Err(e) => {
                    self.pending_rebuild_commit = false;
                    self.status.repair_failed.store(true, Ordering::Relaxed);
                    warn!("rebuilt index could not be committed; recovery will retry: {e:#}");
                }
            }
        }
    }

    fn maybe_recover(&mut self) {
        let host_busy = self.host.sample();
        if QUIT.load(Ordering::Relaxed) || std::env::var_os("SIFT_READONLY").is_some()
            || self.status.paused.load(Ordering::Relaxed) || !self.status.auto_repair.load(Ordering::Relaxed)
            || self.pending_rebuild_commit || self.repair.is_some() { return; }
        let required = self.status.rebuild_required.load(Ordering::Relaxed);
        if self.recovery.due(Instant::now(), required, host_busy) {
            info!("repairing lost filesystem history on background threads");
            self.recovery.attempted(Instant::now());
            self.status.repairing.store(true, Ordering::Relaxed);
            self.repair = Some(Repair::start(self.config.clone(), None));
        } else if !required && !self.cache.is_noop() && self.recovery.audit_due(Instant::now(), unix_now(), host_busy) {
            // Same walk as a repair, with no loss reported and nothing shown: the
            // index answers as before and is replaced when the walk is done.
            info!("daily audit: walking the disk on background threads");
            self.recovery.attempted(Instant::now());
            self.repair = Some(Repair::start(self.config.clone(), Some(self.cache.get_total_files())));
        }
    }

    /// Swaps in a finished repair, then catches up from the event ID its walk started
    /// at; the marker clears only after HistoryDone without new loss (see apply_events).
    fn finish_repair(&mut self, cache: Option<SearchCache>) {
        let audit = self.repair.as_ref().and_then(|r| r.audit);
        self.cancel_repair();
        let Some(cache) = cache.filter(|_| !QUIT.load(Ordering::Relaxed)) else {
            // An audit that did not finish is not a failure to show: nothing was
            // known to be missing, and it comes round again in an hour.
            if !QUIT.load(Ordering::Relaxed) && audit.is_none() {
                self.status.repair_failed.store(true, Ordering::Relaxed);
                warn!("background repair did not finish; it will be retried");
            }
            return;
        };
        let mut cache = cache;
        cache.keep_unread_from(&self.cache);
        if let Some(before) = audit {
            // The count moves with ordinary churn during the walk; a jump is a loss
            // nothing reported. Kept so that can be read back later.
            let after = cache.get_total_files();
            self.log_rebuild(&format!("audit entries {before} -> {after}"));
            stamp_audit(&self.config, &self.status, before as u64, after as u64);
        }
        self.watcher = EventWatcher::noop();
        self.accept_rebuilt_cache(cache);
        self.status.record_walk();
        self.walked();
        self.start_watcher();
    }

    fn cancel_repair(&mut self) {
        self.repair = None;
        self.status.repairing.store(false, Ordering::Relaxed);
    }

    fn maybe_idle_flush(&mut self) {
        if !self.status.auto_snapshot.load(Ordering::Relaxed) { return; }
        if self.last_activity.elapsed() < FLUSH_IDLE {
            return;
        }
        if self
            .last_flush
            .is_some_and(|at| at.elapsed() < FLUSH_MIN_INTERVAL)
        {
            return;
        }
        self.flush_if_dirty(false);
    }

    fn flush_if_dirty(&mut self, final_flush: bool) {
        match self.flush_now_if_dirty() {
            Ok(true) => info!("snapshot written (final={final_flush})"),
            Ok(false) => {}
            Err(e) => warn!("snapshot write failed: {e:#}"),
        }
    }

    fn flush_now_if_dirty(&mut self) -> Result<bool> {
        anyhow::ensure!(!self.status.rebuild_required.load(Ordering::Relaxed),
            "index needs rebuilding; last snapshot preserved (run sift rescan)");
        // Verification runs (`SIFT_READONLY=1`) never write the index.
        if std::env::var_os("SIFT_READONLY").is_some() {
            return Ok(false);
        }
        if !self.status.dirty.load(Ordering::Relaxed) || self.cache.is_noop() {
            return Ok(false);
        }
        let started = Instant::now();
        self.cache.flush_snapshot_to_file(&self.config.db_path())?;
        self.record_flush();
        info!("snapshot flush took {:?}", started.elapsed());
        Ok(true)
    }

    fn record_flush(&mut self) {
        self.status.dirty.store(false, Ordering::Relaxed);
        self.status.flushes.fetch_add(1, Ordering::Relaxed);
        self.status.last_flush.store(unix_now(), Ordering::Relaxed);
        self.last_flush = Some(Instant::now());
    }

    fn sort(
        &mut self,
        indices: Vec<SlabIndex>,
        key: SortKey,
        descending: bool,
        token: CancellationToken,
    ) -> Option<Vec<SlabIndex>> {
        sort_indices(&mut self.cache, indices, key, descending, token)
    }
}

/// The one result ordering: the app (FFI), the live CLI (socket) and the offline
/// CLI (saved snapshot) all sort through here. Names compare ASCII-case-insensitively
/// first, then by bytes; size and dates fill in metadata the walk skipped. `None`
/// when a newer search cancelled it.
pub fn sort_indices(
    cache: &mut SearchCache,
    mut indices: Vec<SlabIndex>,
    key: SortKey,
    descending: bool,
    token: CancellationToken,
) -> Option<Vec<SlabIndex>> {
    token.is_cancelled()?;
    match key {
        SortKey::Name => {
            let cache = &*cache;
            indices.sort_by(|a, b| {
                let (na, nb) = (
                    cache.node_name(*a).unwrap_or(""),
                    cache.node_name(*b).unwrap_or(""),
                );
                cmp_ignore_ascii_case(na, nb).then_with(|| na.cmp(nb))
            });
        }
        SortKey::Path => {
            // Large path sorts materialise one temporary PathBuf per result.
            // Declared before keyed so cancellation also drops all paths first.
            let _collect = if indices.len() >= 8192 { Some(crate::alloc::CollectOnDrop) } else { None };
            let mut keyed = Vec::with_capacity(indices.len());
            for (i, index) in indices.iter().enumerate() {
                token.is_cancelled_sparse(i)?;
                keyed.push((cache.node_path(*index).unwrap_or_default(), *index));
            }
            token.is_cancelled()?;
            keyed.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            indices = keyed.into_iter().map(|(_, index)| index).collect();
        }
        SortKey::Size | SortKey::Modified | SortKey::Created => {
            // Fill in metadata the walk skipped, chunk by chunk.
            for chunk in indices.chunks(SORT_CHUNK) {
                token.is_cancelled()?;
                let missing: Vec<_> = chunk
                    .iter()
                    .copied()
                    .filter(|i| cache.node_metadata(*i).is_some_and(|m| m.is_none()))
                    .collect();
                if !missing.is_empty() {
                    cache.expand_file_nodes(&missing);
                }
            }
            token.is_cancelled()?;
            let cache = &*cache;
            let value = |i: SlabIndex| -> i64 {
                numeric(cache.node_metadata(i).unwrap_or_else(SlabNodeMetadataCompact::none), key)
            };
            indices.sort_by_cached_key(|i| value(*i));
        }
    }
    if descending {
        indices.reverse();
    }
    token.is_cancelled()?;
    Some(indices)
}

fn numeric(meta: SlabNodeMetadataCompact, key: SortKey) -> i64 {
    let Some(m) = meta.as_ref() else {
        return i64::MIN;
    };
    match key {
        SortKey::Size => m.size(),
        SortKey::Modified => m.mtime().map_or(i64::MIN, |v| v.get() as i64),
        SortKey::Created => m.ctime().map_or(i64::MIN, |v| v.get() as i64),
        SortKey::Name | SortKey::Path => 0,
    }
}

fn cmp_ignore_ascii_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Plain row data shared by the FFI and socket layers.
pub struct Row {
    pub path: PathBuf,
    pub kind: u8,
    pub size: i64,
    pub mtime: u32,
    pub ctime: u32,
    /// 0 = metadata known, 1 = not fetched, 2 = inaccessible.
    pub state: u8,
}

impl From<SearchResultNode> for Row {
    fn from(node: SearchResultNode) -> Self {
        let meta = node.metadata;
        let state = if meta.is_some() {
            0
        } else if meta.is_unaccessible() {
            2
        } else {
            1
        };
        let (size, mtime, ctime) = meta.as_ref().map_or((-1, 0, 0), |m| {
            (
                m.size(),
                m.mtime().map_or(0, |v| v.get()),
                m.ctime().map_or(0, |v| v.get()),
            )
        });
        Row {
            path: node.path,
            kind: meta.file_type_hint() as u8,
            size,
            mtime,
            ctime,
            state,
        }
    }
}

#[cfg(test)]
mod rebuild_tests {
    use super::*;

    #[test]
    fn dropped_batch_keeps_other_changes_and_preserves_replay_snapshot() {
        let dir = std::env::temp_dir().join(format!("sift-rebuild-test-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let mut cache = SearchCache::walk_fs(&root);
        cache.flush_snapshot_to_file(&config.db_path()).unwrap();
        let original = std::fs::read(config.db_path()).unwrap();
        let status = Arc::new(Status::default());
        let settings = Arc::new(Mutex::new(config.clone()));
        let mut state = Loop { config, settings, cache, watcher: EventWatcher::noop(), status: status.clone(),
            history_done: false, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        let added = root.join("added.txt");
        std::fs::write(&added, "new").unwrap();
        state.apply_events(vec![
            FsEvent { path: root.clone(), flag: EventFlag::RootChanged, id: 100 },
            FsEvent { path: added.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: 101 },
            FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: 102 },
        ]);
        assert!(state.cache.node_index_for_path(&added).is_some());
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert_eq!(status.state(), EngineState::RebuildRequired);
        assert!(rebuild_marker(&state.config).exists());
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: 103 }]);
        assert_eq!(status.state(), EngineState::RebuildRequired);
        assert!(state.flush_now_if_dirty().is_err());
        assert_eq!(original, std::fs::read(state.config.db_path()).unwrap());

        // Repair uses only this tiny fixture, never the user's index or watcher.
        state.accept_rebuilt_cache(SearchCache::walk_fs(&root));
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert_eq!(original, std::fs::read(state.config.db_path()).unwrap());
        // A new drop during catch-up invalidates that completed walk, even if
        // HistoryDone occurs in the same batch. The old snapshot must survive.
        state.apply_events(vec![
            FsEvent { path: root.clone(), flag: EventFlag::UserDropped, id: 104 },
            FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: 105 },
        ]);
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert!(!state.pending_rebuild_commit);
        assert_eq!(original, std::fs::read(state.config.db_path()).unwrap());
        state.accept_rebuilt_cache(SearchCache::walk_fs(&root));
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: 106 }]);
        assert!(!status.rebuild_required.load(Ordering::Relaxed));
        assert!(!rebuild_marker(&state.config).exists());
        let reloaded = SearchCache::try_read_persistent_cache(&root, &state.config.db_path(), &vec![], &vec![], &QUIT).unwrap();
        assert!(reloaded.node_index_for_path(&added).is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn background_repair_walks_off_the_loop_and_commits_after_catch_up() {
        let dir = std::env::temp_dir().join(format!("sift-repair-test-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/kept.txt"), "x").unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let mut state = Loop { config: config.clone(), settings: Arc::new(Mutex::new(config.clone())),
            cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(),
            status: status.clone(), history_done: false, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::KernelDropped, id: 1 }]);
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        // Only a fresh walk knows a file created after the loss.
        let late = root.join("sub/late.txt");
        std::fs::write(&late, "y").unwrap();
        assert!(state.cache.node_index_for_path(&late).is_none());

        status.auto_repair.store(true, Ordering::Relaxed);
        let old_activity = Instant::now() - Duration::from_secs(90);
        state.last_activity = old_activity;
        let command = |user_initiated, reply| Cmd::Search {
            query: SearchQuery { directory_query: None, query: Some("kept".into()) },
            options: SearchOptions { case_insensitive: false }, token: token(false), user_initiated, reply,
        };
        let (reply, rx) = bounded(1);
        state.handle(command(true, reply));
        let _ = rx.recv().unwrap().unwrap();
        assert!(state.last_activity > old_activity);

        state.last_activity = old_activity;
        let (reply, rx) = bounded(1);
        state.handle(command(false, reply));
        let (outcome, _, revision) = rx.recv().unwrap().unwrap();
        let (reply, rx) = bounded(1);
        state.handle(Cmd::Sort { indices: outcome.nodes.unwrap(), revision: Some(revision),
            key: SortKey::Name, descending: false, token: token(false), reply });
        assert!(rx.recv().unwrap().is_some());
        assert_eq!(state.last_activity, old_activity, "automatic refresh and sort are not user activity");
        state.host = HostLoad::default(); // unknown first host sample permits repair
        state.handle(command(true, bounded(1).0));
        state.maybe_recover();
        assert!(state.repair.is_some(), "repair runs off the loop and does not wait for searches to stop");
        let cache = state.repair.as_ref().unwrap().done.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(cache.as_ref().is_some_and(|c| c.node_index_for_path(&late).is_some()));
        // Until the swap the loop still answers from the old snapshot.
        assert!(state.cache.node_index_for_path(&root.join("sub/kept.txt")).is_some());
        state.finish_repair(cache);
        assert!(state.repair.is_none() && !status.repairing.load(Ordering::Relaxed));
        assert!(state.pending_rebuild_commit && rebuild_marker(&state.config).exists());
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: 2 }]);
        assert!(!status.rebuild_required.load(Ordering::Relaxed));
        assert!(!rebuild_marker(&state.config).exists());
        assert!(state.cache.node_index_for_path(&late).is_some());
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_snapshot_older_than_the_event_history_is_walked_again_at_once() {
        // The 2026-12-09 case: saved at 26108497, the system counting from 0 again.
        assert!(history_gap(26_108_497, 472_484, Some(0)).is_some());
        assert!(history_gap(26_108_497, 472_484, None).is_some());
        // The new count has passed the saved ID, but nothing in the history is as
        // old as the snapshot.
        assert!(history_gap(100, 472_484, Some(0)).is_some());
        // One continuous history: replay as before.
        assert!(history_gap(400_000, 472_484, Some(399_000)).is_none());
        assert!(history_gap(472_484, 472_484, Some(472_000)).is_none());
        // A volume without a history to ask, and an index that never saw an event.
        assert!(history_gap(400_000, 472_484, None).is_none());
        assert!(history_gap(0, 472_484, Some(0)).is_none());

        let dir = std::env::temp_dir().join(format!("sift-history-restart-test-{}", std::process::id()));
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let mut cache = SearchCache::walk_fs(&root);
        // A snapshot from the old history: its event ID is ahead of anything the
        // system will hand out for a long time.
        let stale = current_event_id() + 25_000_000;
        cache.handle_fs_events(vec![FsEvent { path: root.join("gone"), flag: EventFlag::ItemCreated, id: stale }]).unwrap();
        cache.flush_snapshot_to_file(&config.db_path()).unwrap();
        let status = Arc::new(Status::default());
        let (cache, gap) = load_or_walk(&config, &status);
        assert!(gap.as_ref().is_some_and(|g| g.contains(&stale.to_string())), "{gap:?}");
        let settings = Arc::new(Mutex::new(config.clone()));
        let mut state = Loop { config, settings, cache, watcher: EventWatcher::noop(), status: status.clone(),
            history_done: false, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        state.history_restarted(gap.unwrap());
        // Shown, kept across a restart, logged with its cause, and not saved over.
        assert!(status.rebuild_required.load(Ordering::Relaxed) && rebuild_marker(&state.config).exists());
        assert!(std::fs::read_to_string(dir.join("rebuild.log")).unwrap().contains("history_restarted"));
        assert!(state.flush_now_if_dirty().is_err());
        // The event ID is the system's again, so live events advance it.
        let now = state.cache.last_event_id();
        assert!(now <= current_event_id());
        state.start_watcher();
        assert_eq!((state.watcher_since.0, state.last_clean_id), (now, now));
        state.watcher = EventWatcher::noop();
        // The repair does not wait for a quiet Mac: logging in is when this is found.
        assert!(state.recovery.due(Instant::now(), true, Some(0.99)));
        // A file made before the power cut, never reported: the repair walk finds it.
        let missed = root.join("made-before-the-power-cut.txt");
        std::fs::write(&missed, "x").unwrap();
        let rebuilt = walk_counting(&state.config, None, &AtomicBool::new(false)).unwrap();
        state.repair = Some(Repair::start(state.config.clone(), None));
        state.finish_repair(Some(rebuilt));
        state.watcher = EventWatcher::noop();
        let found = crate::query::search(&mut state.cache, SearchQuery { directory_query: None, query: Some("made-before-the-power-cut".into()) }, SearchOptions::default(), CancellationToken::noop()).unwrap();
        assert_eq!(found.nodes.unwrap().len(), 1);
        assert!(std::fs::read_to_string(walk_stamp(&state.config)).unwrap().trim().parse::<u64>().is_ok());
        // The marker goes once the new index has caught up and is on disk.
        let caught_up = state.cache.last_event_id();
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: caught_up }]);
        assert!(!status.rebuild_required.load(Ordering::Relaxed) && !rebuild_marker(&state.config).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_that_cannot_be_read_stays_searchable_and_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sift-unread-test-{}", std::process::id()));
        let root = dir.join("root");
        let folder = root.join("folder");
        let locked = folder.join("locked");
        std::fs::create_dir_all(locked.join("sub")).unwrap();
        std::fs::write(locked.join("sub/still-here.txt"), "x").unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let settings = Arc::new(Mutex::new(config.clone()));
        let mut state = Loop { config, settings, cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(), status: status.clone(),
            history_done: true, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        let id = state.cache.last_event_id() + 1;
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let readable = std::fs::read_dir(&locked).is_ok();
        if !readable {
            state.apply_events(vec![FsEvent { path: folder.clone(), flag: EventFlag::ItemIsDir | EventFlag::ItemCreated, id }]);
        }
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        if !readable {
            let search = |state: &mut Loop| crate::query::search(&mut state.cache, SearchQuery { directory_query: None, query: Some("still-here".into()) },
                SearchOptions::default(), CancellationToken::noop()).unwrap().nodes.unwrap().len();
            assert_eq!(search(&mut state), 1, "an unreadable folder keeps its entries");
            assert_eq!((status.unread_dirs.load(Ordering::Relaxed), status.unread_kept.load(Ordering::Relaxed)), (1, 1));
            assert_eq!(*status.unread_error.lock().unwrap(), "PermissionDenied");
            let log = std::fs::read_to_string(dir.join("rebuild.log")).unwrap();
            assert!(log.contains("unread: 1 folder(s)") && !log.contains("locked"), "{log}");
            // Deleted for real: gone.
            std::fs::remove_dir_all(&locked).unwrap();
            state.apply_events(vec![FsEvent { path: folder.clone(), flag: EventFlag::ItemIsDir | EventFlag::ItemCreated, id: id + 1 }]);
            assert_eq!(search(&mut state), 0);
            assert_eq!(status.unread_dirs.load(Ordering::Relaxed), 1);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_last_audit_is_kept_for_status_across_restarts() {
        let dir = std::env::temp_dir().join(format!("sift-audit-stamp-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = Config { root: dir.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        assert_eq!(read_audit(&config), None, "no audit has run");
        let status = Status::default();
        stamp_audit(&config, &status, 6_142_763, 6_142_766);
        let at = status.audit_at.load(Ordering::Relaxed);
        assert!(at > 0);
        assert_eq!((status.audit_before.load(Ordering::Relaxed), status.audit_after.load(Ordering::Relaxed)), (6_142_763, 6_142_766));
        // The next process reads the same three numbers back.
        assert_eq!(read_audit(&config), Some((at, 6_142_763, 6_142_766)));
        std::fs::write(audit_stamp(&config), "not numbers").unwrap();
        assert_eq!(read_audit(&config), None, "a damaged file is no audit, not a crash");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_loss_a_little_behind_in_the_same_history_is_walked_and_not_called_a_restart() {
        let dir = std::env::temp_dir().join(format!("sift-loss-behind-test-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let mut state = Loop { config: config.clone(), settings: Arc::new(Mutex::new(config)),
            cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(),
            status: status.clone(), history_done: true, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        let first = root.join("first.txt");
        std::fs::write(&first, "1").unwrap();
        let applied = state.cache.last_event_id().max(2_000);
        state.apply_events(vec![FsEvent { path: first.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: applied }]);
        assert_eq!(state.last_clean_id, applied);
        assert!(applied <= current_event_id(), "an ID the system's current history has handed out");

        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: applied - 1_000 }]);
        assert_eq!(status.history_replays.load(Ordering::Relaxed), 0, "a replay from the applied ID would not reach back to the loss");
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        let log = std::fs::read_to_string(dir.join("rebuild.log")).unwrap();
        assert!(log.contains("loss_behind: the loss at event id") && !log.contains("history_restarted"), "{log}");
        assert!(state.recovery.due(Instant::now(), true, Some(1.0)), "does not wait for a quiet Mac");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_loss_numbered_below_the_replay_point_is_walked_not_replayed() {
        let dir = std::env::temp_dir().join(format!("sift-stale-replay-test-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let mut state = Loop { config: config.clone(), settings: Arc::new(Mutex::new(config)),
            cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(),
            status: status.clone(), history_done: true, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        // The index carries an event ID from a history the system has since thrown
        // away: far above anything the current one will hand out.
        let stale = current_event_id() + 100_000_000;
        let first = root.join("first.txt");
        std::fs::write(&first, "1").unwrap();
        state.apply_events(vec![FsEvent { path: first.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: stale }]);
        assert_eq!(state.last_clean_id, stale);

        // A delivery loss arrives numbered in the current history, below that point.
        let second = root.join("second.txt");
        std::fs::write(&second, "2").unwrap();
        let loss = current_event_id();
        state.apply_events(vec![
            FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: loss },
            FsEvent { path: second.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: loss + 1 },
        ]);
        // No replay from an ID the system does not know: the disk is to be walked,
        // now, and the watermark is back in the current history.
        assert_eq!(status.history_replays.load(Ordering::Relaxed), 0);
        assert_eq!(status.history_losses.load(Ordering::Relaxed), 1);
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert!(rebuild_marker(&state.config).exists());
        assert!(state.cache.last_event_id() < stale);
        // Taken at the loss, before the rest of its batch (here `loss + 1`) moves the index on.
        assert!((loss..=state.cache.last_event_id()).contains(&state.last_clean_id), "the next replay starts at the loss, inside the current history");
        assert!(state.cache.node_index_for_path(&second).is_some(), "the batch's own changes are kept");
        let log = std::fs::read_to_string(dir.join("rebuild.log")).unwrap();
        assert!(log.contains("history_restarted: the replay point") && !log.contains("replay 1 from="), "{log}");
        assert!(state.recovery.due(Instant::now(), true, Some(1.0)), "does not wait for a quiet Mac");

        // More losses before the walk lands add no lines and start no replay.
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: loss + 5 }]);
        assert_eq!(status.history_replays.load(Ordering::Relaxed), 0);
        assert_eq!(std::fs::read_to_string(dir.join("rebuild.log")).unwrap().lines().count(), 1);
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delivery_loss_replays_history_and_falls_back_to_repair_when_the_history_has_the_gap() {
        let dir = std::env::temp_dir().join(format!("sift-replay-test-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let mut state = Loop { config: config.clone(), settings: Arc::new(Mutex::new(config)),
            cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(),
            status: status.clone(), history_done: true, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        let base = state.cache.last_event_id();
        let first = root.join("first.txt");
        std::fs::write(&first, "1").unwrap();
        state.apply_events(vec![FsEvent { path: first.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: base + 10 }]);
        assert_eq!(state.last_clean_id, base + 10);

        // Delivery loss: no rebuild, watermark rewound to the last clean ID, same-batch
        // changes kept, and a replay stream started from there.
        let second = root.join("second.txt");
        std::fs::write(&second, "2").unwrap();
        state.apply_events(vec![
            FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: base + 20 },
            FsEvent { path: second.clone(), flag: EventFlag::ItemCreated | EventFlag::ItemIsFile, id: base + 21 },
        ]);
        assert!(!status.rebuild_required.load(Ordering::Relaxed));
        assert!(!rebuild_marker(&state.config).exists());
        assert_eq!(state.cache.last_event_id(), base + 10);
        assert_eq!(state.watcher_since.0, base + 10);
        assert!(state.cache.node_index_for_path(&second).is_some());
        assert_eq!((state.replays, status.history_replays.load(Ordering::Relaxed)), (1, 1));
        assert!(std::fs::read_to_string(dir.join("rebuild.log")).unwrap().contains("replay 1 from="));
        // A snapshot taken now records the pre-gap watermark, so a restart replays too.
        assert!(state.flush_now_if_dirty().unwrap());

        // The replay completes cleanly: the retry budget resets.
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::HistoryDone, id: base + 30 }]);
        assert_eq!(state.replays, 0);

        // A gap stored in the history itself comes back on every replay: after two
        // replays the background repair takes over.
        for attempt in 1..=MAX_REPLAYS {
            state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: base + 40 }]);
            assert_eq!(state.replays, attempt);
            assert!(!status.rebuild_required.load(Ordering::Relaxed));
        }
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: base + 40 }]);
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert!(rebuild_marker(&state.config).exists());

        // Sustained overload: every replay loses again but further on, so it keeps
        // replaying past MAX_REPLAYS instead of walking the disk.
        state.status.rebuild_required.store(false, Ordering::Relaxed);
        state.replays = 0; state.episode_replays = 0; state.last_loss_id = 0;
        for step in 0..(MAX_REPLAYS as u64 + 3) {
            state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped, id: base + 100 + step }]);
            assert!(!status.rebuild_required.load(Ordering::Relaxed), "step {step}");
            assert_eq!(state.replays, 1);
        }
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn kernel_loss_goes_straight_to_repair() {
        let dir = std::env::temp_dir().join(format!("sift-kernel-loss-{}", std::process::id()));
        let root = dir.join("files");
        std::fs::create_dir_all(&root).unwrap();
        let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: dir.clone() };
        let status = Arc::new(Status::default());
        let mut state = Loop { config: config.clone(), settings: Arc::new(Mutex::new(config)),
            cache: SearchCache::walk_fs(&root), watcher: EventWatcher::noop(),
            status: status.clone(), history_done: true, last_activity: Instant::now(), last_flush: None,
            recovery: RecoverySchedule::default(), pending_rebuild_commit: false, watcher_since: (0, 0), last_clean_id: 0, replays: 0, episode_replays: 0, last_loss_id: 0,
            repair: None, host: HostLoad::default() };
        state.apply_events(vec![FsEvent { path: root.clone(), flag: EventFlag::MustScanSubDirs | EventFlag::UserDropped | EventFlag::KernelDropped, id: 5 }]);
        assert!(status.rebuild_required.load(Ordering::Relaxed));
        assert_eq!(status.history_replays.load(Ordering::Relaxed), 0);
        drop(state);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn event_loss_cannot_be_mistaken_for_history_completion() {
        for flag in [EventFlag::UserDropped, EventFlag::KernelDropped, EventFlag::EventIdsWrapped] {
            assert!(requires_rebuild(&FsEvent { path: "/somewhere".into(), flag, id: 1 }, std::path::Path::new("/")));
        }
    }
}
