//! `sift dups`: files whose contents are identical.
//!
//! Two halves, so each process does only what it must:
//!
//! - **In the app** (`FileScope`, `resolve`, `list`): the live index names the files. The
//!   index thread walks the index tree in memory and leaves excluded subtrees out there,
//!   so nothing about them is resolved, sent, opened or hashed. No disk access.
//! - **In the `sift` process** (`Scan`): `lstat`, then read. It uses the caller's own
//!   permissions, not the app's Full Disk Access, and ends when the command ends.
//!
//! Finding order: same size → same first and last 64 KiB → same whole-file SHA-256.
//! Nothing is written: no file, no cache, no access time; and nothing is downloaded
//! (`quiet_io`).

use crate::config::Config;
use anyhow::{Context, Result};
use rayon::prelude::*;
use search_cache::{SearchCache, SlabIndex};
use search_cancel::CancellationToken;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::{c_int, c_void},
    fs::{File, Metadata, OpenOptions},
    io::{self, ErrorKind, Read},
    os::{
        fd::AsRawFd,
        macos::fs::MetadataExt as _,
        unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Instant,
};

// ── in the app: which files ─────────────────────────────────────────────────

/// What the caller asks for, as it travels over the socket (absolute paths).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct FileScope {
    /// Only inside these folders; empty = the whole index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dirs: Vec<PathBuf>,
    /// Left out, on top of the settings' `dups_exclude`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<PathBuf>,
    /// Extensions without the dot; empty = any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ext: Vec<String>,
}

/// The same scope in the index's own spelling of paths.
#[derive(Debug, Default, Clone)]
pub struct ResolvedScope {
    /// Per folder asked for: the path as given and the spellings the index may know it by.
    pub dirs: Vec<(PathBuf, Vec<PathBuf>)>,
    pub exclude: Vec<PathBuf>,
    pub ext: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub nodes: Vec<SlabIndex>,
    /// Index entries (files and folders) under excluded paths.
    pub excluded: usize,
    /// Index entries under the places that are always skipped (`builtin_skip`).
    pub builtin: usize,
    pub symlinks: usize,
    /// Folders asked for that the index does not hold (ignored, or outside its root).
    pub not_indexed: Vec<PathBuf>,
    /// Folders asked for that lie inside an excluded or always skipped place.
    pub refused: Vec<PathBuf>,
}

/// Every name the index may know `path` by, the folder or file it really is first: with
/// symlinks and letter case resolved, as it appears under an index root that is itself
/// reached through a symlink, and as typed or configured.
fn spellings(path: &Path, root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(real) = path.canonicalize() {
        if let Ok(real_root) = root.canonicalize() {
            if let Ok(rest) = real.strip_prefix(&real_root) {
                // `join("")` would add a trailing slash.
                out.push(if rest.as_os_str().is_empty() { root.to_path_buf() } else { root.join(rest) });
            }
        }
        out.push(real);
    }
    out.push(path.to_path_buf());
    out.dedup();
    out
}

/// Adds the settings' own exclusions. Resolving names touches no contents.
pub fn resolve(scope: &FileScope, config: &Config) -> ResolvedScope {
    ResolvedScope {
        dirs: scope.dirs.iter().map(|d| (d.clone(), spellings(d, &config.root))).collect(),
        exclude: config.dups_exclude.iter().chain(&scope.exclude).flat_map(|p| spellings(p, &config.root)).collect(),
        ext: scope.ext.clone(),
    }
}

fn is_bundle(name: &str) -> bool {
    name.len() > 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".app")
}

/// Places `sift dups` never looks into: `.git`, `node_modules`, inside app bundles,
/// `Library/Caches` and the temporary folders of sandboxed apps.
pub fn builtin_skip(path: &Path, is_dir: bool) -> bool {
    let Some(path) = path.to_str() else { return true };
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    let folders = if is_dir { parts.len() } else { parts.len().saturating_sub(1) };
    parts.iter().enumerate().any(|(i, &part)| {
        part == ".git"
            || i < folders
                && (part == "node_modules"
                    || is_bundle(part)
                    || part == "Caches" && i >= 1 && parts[i - 1] == "Library"
                    || part == "tmp" && i >= 4 && parts[i - 1] == "Data" && parts[i - 3] == "Containers" && parts[i - 4] == "Library")
    })
}

impl ResolvedScope {
    /// Equal to or below an excluded path.
    pub fn excludes(&self, path: &Path) -> bool {
        // The Data volume shows every user path a second time.
        let twin = path.strip_prefix(crate::config::SYSTEM_IGNORE_PATH).ok().map(|rest| Path::new("/").join(rest));
        self.exclude.iter().any(|excluded| path.starts_with(excluded) || twin.as_ref().is_some_and(|twin| twin.starts_with(excluded)))
    }

    fn wants(&self, name: &str) -> bool {
        self.ext.is_empty()
            || name.rsplit_once('.').is_some_and(|(_, ext)| self.ext.iter().any(|want| want.eq_ignore_ascii_case(ext)))
    }
}

/// The folder at `path`, as the index has it. A symlink is an entry of its own with nothing
/// below it (the walk does not follow links), so taking it for the folder it leads to would
/// list no files at all; only one above the index root holds anything.
fn folder(cache: &SearchCache, path: &Path) -> Option<SlabIndex> {
    let node = cache.node_index_for_path(path)?;
    let is_folder = cache.node_metadata(node)?.file_type_hint() == fswalk::NodeFileType::Dir
        || cache.all_subnodes(node, CancellationToken::noop()).is_some_and(|below| !below.is_empty());
    is_folder.then_some(node)
}

/// The files of the scope, from the index alone. Excluded subtrees are cut out here by
/// node, before any of their paths is built.
pub fn list(cache: &SearchCache, scope: &ResolvedScope) -> Listing {
    use fswalk::NodeFileType;
    let mut out = Listing::default();
    let mut tops: Vec<(PathBuf, SlabIndex)> = Vec::new();
    if scope.dirs.is_empty() {
        tops.extend(cache.node_index_for_path(Path::new("/")).map(|node| (PathBuf::from("/"), node)));
    }
    for (asked, known_as) in &scope.dirs {
        if known_as.iter().any(|path| scope.excludes(path) || builtin_skip(path, true)) {
            out.refused.push(asked.clone());
        } else {
            match known_as.iter().find_map(|path| folder(cache, path).map(|node| (path.clone(), node))) {
                Some(top) => tops.push(top),
                None => out.not_indexed.push(asked.clone()),
            }
        }
    }
    if !out.refused.is_empty() || !out.not_indexed.is_empty() {
        return out;
    }
    // A folder inside (or equal to) another one asked for is already covered, also when it
    // was named through a link.
    tops.sort();
    tops.dedup_by(|inner, outer| inner.0.starts_with(&outer.0));

    let excluded: HashSet<SlabIndex> = scope.exclude.iter().filter_map(|path| cache.node_index_for_path(path)).collect();
    for (_, top) in tops {
        // Depth first, parents before children: the entries below a folder follow it.
        let Some(mut nodes) = cache.all_subnodes(top, CancellationToken::noop()) else { continue };
        let below = |node| cache.all_subnodes(node, CancellationToken::noop()).map_or(0, |nodes| nodes.len());
        let (mut read, mut kept) = (0, 0);
        while read < nodes.len() {
            let node = nodes[read];
            read += 1;
            if excluded.contains(&node) {
                let inside = below(node);
                out.excluded += 1 + inside;
                read += inside;
                continue;
            }
            let (Some(name), Some(metadata)) = (cache.node_name(node), cache.node_metadata(node)) else { continue };
            let kind = metadata.file_type_hint();
            let suspect = name == ".git"
                || kind == NodeFileType::Dir && (name == "node_modules" || name == "Caches" || name == "tmp" || is_bundle(name));
            if suspect && cache.node_path(node).is_some_and(|path| builtin_skip(&path, kind == NodeFileType::Dir)) {
                let inside = below(node);
                out.builtin += 1 + inside;
                read += inside;
                continue;
            }
            match kind {
                NodeFileType::Dir => {}
                NodeFileType::Symlink => out.symlinks += 1,
                // The walk records no metadata for files, so most are only known not to be folders.
                NodeFileType::File | NodeFileType::Unknown => {
                    if scope.wants(name) {
                        nodes[kept] = node;
                        kept += 1;
                    }
                }
            }
        }
        nodes.truncate(kept);
        if out.nodes.is_empty() {
            out.nodes = nodes;
        } else {
            out.nodes.append(&mut nodes);
        }
    }
    out
}

// ── in the sift process: which of them are identical ────────────────────────

/// Read from each end before a whole file is read.
pub const EDGE: usize = 64 * 1024;
const CHUNK: usize = 1 << 20;
/// Files probed together; each batch holds whole size groups, so memory stays bounded.
const BATCH: usize = 4096;

unsafe extern "C" {
    fn setiopolicy_np(kind: c_int, scope: c_int, policy: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn pthread_set_qos_class_self_np(class: u32, relative: c_int) -> c_int;
    fn CC_SHA256_Init(ctx: *mut ShaContext) -> c_int;
    fn CC_SHA256_Update(ctx: *mut ShaContext, data: *const c_void, len: u32) -> c_int;
    fn CC_SHA256_Final(digest: *mut u8, ctx: *mut ShaContext) -> c_int;
}

// sys/resource.h
const IOPOL_SCOPE_PROCESS: c_int = 0;
const IOPOL_TYPE_VFS_ATIME_UPDATES: c_int = 2;
const IOPOL_ATIME_UPDATES_OFF: c_int = 1;
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: c_int = 3;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: c_int = 1;
// sys/stat.h, sys/fcntl.h, sys/errno.h, pthread/qos.h
const SF_DATALESS: u32 = 0x4000_0000;
const O_NONBLOCK: c_int = 0x0000_0004;
const O_NOFOLLOW: c_int = 0x0000_0100;
const O_NOFOLLOW_ANY: c_int = 0x2000_0000;
const F_NOCACHE: c_int = 48;
const ENOENT: i32 = 2;
const EDEADLK: i32 = 11;
const ENOTDIR: i32 = 20;
const ELOOP: i32 = 62;
const QOS_CLASS_UTILITY: u32 = 0x11;

/// This process never makes the system download a file that only exists in the cloud
/// (opening one fails instead), and reading never updates access times.
pub fn quiet_io() -> Result<()> {
    for (kind, policy, what) in [
        (IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES, IOPOL_MATERIALIZE_DATALESS_FILES_OFF, "cloud downloads"),
        (IOPOL_TYPE_VFS_ATIME_UPDATES, IOPOL_ATIME_UPDATES_OFF, "access-time updates"),
    ] {
        if unsafe { setiopolicy_np(kind, IOPOL_SCOPE_PROCESS, policy) } != 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("cannot turn off {what}; nothing was read"));
        }
    }
    Ok(())
}

#[repr(C)]
struct ShaContext {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

/// SHA-256 from the system library (hardware accelerated; no new dependency).
struct Sha256(ShaContext);

type Digest = [u8; 32];

impl Sha256 {
    fn new() -> Self {
        let mut ctx = ShaContext { count: [0; 2], hash: [0; 8], wbuf: [0; 16] };
        unsafe { CC_SHA256_Init(&mut ctx) };
        Self(ctx)
    }

    fn update(&mut self, data: &[u8]) {
        for part in data.chunks(1 << 30) {
            unsafe { CC_SHA256_Update(&mut self.0, part.as_ptr().cast(), part.len() as u32) };
        }
    }

    fn finish(mut self) -> Digest {
        let mut out = [0; 32];
        unsafe { CC_SHA256_Final(out.as_mut_ptr(), &mut self.0) };
        out
    }
}

fn hex(digest: &Digest) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Folders where macOS asks the person before another program may read: without Full
/// Disk Access the command leaves them alone instead of causing that question.
pub(crate) fn asks_first(path: &str, home: &str) -> bool {
    const IN_HOME: &[&str] = &[
        "Desktop", "Documents", "Downloads", "Library/Mobile Documents", "Library/CloudStorage",
        "Library/Containers", "Library/Group Containers", "Library/Daemon Containers",
        "Library/Application Support/AddressBook", "Library/Calendars", "Library/Reminders",
        "Music/Music", "Music/Media.localized", "Movies/TV",
    ];
    let within = |path: &str, dir: &str| path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    within(path, "/Volumes")
        || path.strip_prefix(home).and_then(|rest| rest.strip_prefix('/')).is_some_and(|rest| IN_HOME.iter().any(|dir| within(rest, dir)))
        || path.split('/').any(|part| [".photoslibrary", ".musiclibrary", ".tvlibrary"].iter().any(|suffix| part.ends_with(suffix)))
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Skipped {
    /// Index entries under `dups_exclude` and `--exclude` (never resolved or opened).
    pub excluded: u64,
    /// Index entries under .git, node_modules, app bundles, Library/Caches and container tmp.
    pub builtin: u64,
    pub symlinks: u64,
    /// In iCloud or another cloud drive, not downloaded; left that way.
    pub cloud_only: u64,
    pub below_min_size: u64,
    /// Further paths of a file that is already counted (hard links).
    pub hard_links: u64,
    /// In folders macOS asks about, and this process has no Full Disk Access.
    pub needs_full_disk_access: u64,
    /// Changed while it was read.
    pub changed: u64,
    /// In the index, gone from the disk.
    pub vanished: u64,
    /// Sockets, devices and the like.
    pub not_regular: u64,
}

/// Why one file was not compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Miss {
    Symlink,
    CloudOnly,
    BelowMinSize,
    NeedsAccess,
    Changed,
    Vanished,
    NotRegular,
    Unreadable,
    /// The time limit was reached.
    Stopped,
}

impl Miss {
    fn from_error(error: &io::Error) -> Self {
        match error.raw_os_error() {
            Some(ENOENT | ENOTDIR) => Miss::Vanished,
            Some(EDEADLK) => Miss::CloudOnly,
            // A component became a symlink since the index saw it.
            Some(ELOOP) => Miss::Changed,
            _ => Miss::Unreadable,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Copy {
    pub path: String,
    /// Modification time, unix seconds.
    pub mtime: i64,
    pub inode: u64,
    /// Hard links of this inode on the disk (1 = only this path).
    pub links: u64,
    /// The other paths among the listed files that are this same inode: not further copies.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hard_links: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Group {
    /// SHA-256 of the contents.
    pub hash: String,
    pub size: u64,
    /// One entry per inode, at least two.
    pub paths: Vec<Copy>,
}

#[derive(Debug, Default)]
pub struct Report {
    /// Largest files first.
    pub groups: Vec<Group>,
    /// Files whose size another file shares.
    pub candidates: u64,
    /// Files read to the end.
    pub hashed: u64,
}

/// Progress for a long run, readable while it works.
#[derive(Debug, Default)]
pub struct Progress {
    pub listed: AtomicU64,
    pub compared: AtomicU64,
    pub bytes_read: AtomicU64,
}

pub struct Options {
    pub min_size: u64,
    pub deadline: Option<Instant>,
    /// Whether this process may read the folders macOS asks about.
    pub full_disk_access: bool,
}

/// One candidate, 24 bytes: the folder and the name are kept once each.
struct Entry {
    size: u64,
    dir: u32,
    name: u32,
    name_len: u16,
}

pub struct Scan<'a> {
    options: Options,
    progress: &'a Progress,
    pool: rayon::ThreadPool,
    home: String,
    dirs: Vec<Box<str>>,
    dir_ids: HashMap<Box<str>, u32>,
    names: Vec<u8>,
    entries: Vec<Entry>,
    pub skipped: Skipped,
    pub unreadable: u64,
    /// The paths of the index hold no symlink (its root is a real path), so one in any
    /// component means the tree changed and the file is not opened.
    pub real_paths: bool,
    stopped: AtomicBool,
}

/// The inode a path named when it was read, and what was read of it.
#[derive(Clone)]
struct Probe {
    dev: u64,
    inode: u64,
    links: u64,
    size: u64,
    mtime: (i64, i64),
    digest: Digest,
    /// The digest covers the whole file.
    complete: bool,
}

impl Probe {
    fn same_file(&self, meta: &Metadata) -> bool {
        (self.dev, self.inode, self.size, self.mtime) == (meta.dev(), meta.ino(), meta.size(), (meta.mtime(), meta.mtime_nsec()))
    }
}

impl<'a> Scan<'a> {
    pub fn new(options: Options, progress: &'a Progress) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("sift-dups-{i}"))
            // Below whatever the person is doing.
            .start_handler(|_| unsafe {
                pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
            })
            .build()?;
        Ok(Self {
            options,
            progress,
            pool,
            home: crate::config::home().to_string_lossy().into_owned(),
            dirs: Vec::new(),
            dir_ids: HashMap::new(),
            names: Vec::new(),
            entries: Vec::new(),
            skipped: Skipped::default(),
            unreadable: 0,
            real_paths: true,
            stopped: AtomicBool::new(false),
        })
    }

    /// Looks at the files one chunk of the listing names (no contents yet).
    pub fn add(&mut self, paths: &[String]) {
        self.progress.listed.fetch_add(paths.len() as u64, Ordering::Relaxed);
        let looked: Vec<Result<u64, Miss>> = self.pool.install(|| paths.par_iter().map(|path| self.look(path)).collect());
        for (path, found) in paths.iter().zip(looked) {
            match found {
                Ok(size) => self.keep(path, size),
                Err(miss) => self.count(miss),
            }
        }
    }

    fn look(&self, path: &str) -> Result<u64, Miss> {
        if self.expired() {
            return Err(Miss::Stopped);
        }
        if !self.options.full_disk_access && asks_first(path, &self.home) {
            return Err(Miss::NeedsAccess);
        }
        let meta = std::fs::symlink_metadata(path).map_err(|e| Miss::from_error(&e))?;
        if meta.file_type().is_symlink() {
            return Err(Miss::Symlink);
        }
        readable(&meta)?;
        if meta.size() < self.options.min_size {
            return Err(Miss::BelowMinSize);
        }
        Ok(meta.size())
    }

    fn keep(&mut self, path: &str, size: u64) {
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let (Ok(start), Ok(name_len)) = (u32::try_from(self.names.len()), u16::try_from(name.len())) else {
            self.unreadable += 1;
            return;
        };
        let dir = match self.dir_ids.get(dir) {
            Some(&id) => id,
            None => {
                let id = self.dirs.len() as u32;
                self.dirs.push(dir.into());
                self.dir_ids.insert(dir.into(), id);
                id
            }
        };
        self.names.extend_from_slice(name.as_bytes());
        self.entries.push(Entry { size, dir, name: start, name_len });
    }

    fn path(&self, entry: &Entry) -> String {
        let name = &self.names[entry.name as usize..][..entry.name_len as usize];
        format!("{}/{}", self.dirs[entry.dir as usize], std::str::from_utf8(name).unwrap_or_default())
    }

    fn count(&mut self, miss: Miss) {
        let counter = match miss {
            Miss::Symlink => &mut self.skipped.symlinks,
            Miss::CloudOnly => &mut self.skipped.cloud_only,
            Miss::BelowMinSize => &mut self.skipped.below_min_size,
            Miss::NeedsAccess => &mut self.skipped.needs_full_disk_access,
            Miss::Changed => &mut self.skipped.changed,
            Miss::Vanished => &mut self.skipped.vanished,
            Miss::NotRegular => &mut self.skipped.not_regular,
            Miss::Unreadable => &mut self.unreadable,
            Miss::Stopped => return,
        };
        *counter += 1;
    }

    /// Past the time limit: everything still queued is dropped at once.
    pub fn expired(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        let expired = self.options.deadline.is_some_and(|at| Instant::now() >= at);
        if expired {
            self.stopped.store(true, Ordering::Relaxed);
        }
        expired
    }

    /// Compares what `add` collected. `None` when the time limit was reached: a partial
    /// answer would show groups with copies missing.
    pub fn finish(&mut self) -> Option<Report> {
        self.dir_ids = HashMap::new();
        let mut entries = std::mem::take(&mut self.entries);
        entries.sort_unstable_by(|a, b| b.size.cmp(&a.size));
        let mut report = Report::default();
        let mut batch: Vec<&Entry> = Vec::new();
        for run in entries.chunk_by(|a, b| a.size == b.size) {
            if run.len() < 2 {
                continue;
            }
            report.candidates += run.len() as u64;
            batch.extend(run);
            if batch.len() >= BATCH {
                self.compare(&batch, &mut report);
                batch.clear();
            }
            if self.expired() {
                return None;
            }
        }
        self.compare(&batch, &mut report);
        if self.expired() {
            return None;
        }
        report.groups.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.paths[0].path.cmp(&b.paths[0].path)));
        Some(report)
    }

    /// Whole size groups at once: ends first, then the full contents of what still matches.
    fn compare(&mut self, batch: &[&Entry], report: &mut Report) {
        let probed: Vec<(String, Result<Probe, Miss>)> = self.pool.install(|| {
            batch
                .par_iter()
                .map(|entry| {
                    let path = self.path(entry);
                    let probe = self.probe(&path, entry.size);
                    self.progress.compared.fetch_add(1, Ordering::Relaxed);
                    (path, probe)
                })
                .collect()
        });
        // One copy per inode, with every path it was found under.
        type Inode = (u64, u64);
        let mut inodes: HashMap<Inode, (Probe, Vec<String>)> = HashMap::new();
        for (path, probe) in probed {
            match probe {
                Ok(probe) => inodes.entry((probe.dev, probe.inode)).or_insert_with(|| (probe, Vec::new())).1.push(path),
                Err(miss) => self.count(miss),
            }
        }
        for (_, paths) in inodes.values_mut() {
            // The index can name one path twice while it moves under the listing.
            paths.sort_unstable();
            paths.dedup();
            self.skipped.hard_links += paths.len() as u64 - 1;
        }
        let mut alike: HashMap<(u64, Digest, bool), Vec<Inode>> = HashMap::new();
        for (inode, (probe, _)) in &inodes {
            alike.entry((probe.size, probe.digest, probe.complete)).or_default().push(*inode);
        }
        let (mut done, mut whole): (Vec<(u64, Digest, Vec<Inode>)>, Vec<Inode>) = (Vec::new(), Vec::new());
        for ((size, digest, complete), members) in alike {
            if members.len() < 2 {
                continue;
            }
            if complete {
                report.hashed += members.len() as u64;
                done.push((size, digest, members));
            } else {
                whole.extend(members);
            }
        }
        // Largest first, so one long read does not start when the others are finished.
        whole.sort_unstable_by_key(|inode| std::cmp::Reverse(inodes[inode].0.size));
        let hashed: Vec<(Inode, Result<Digest, Miss>)> = self.pool.install(|| {
            whole
                .par_iter()
                .with_max_len(1)
                .map(|inode| {
                    let (probe, paths) = &inodes[inode];
                    (*inode, self.hash(&paths[0], probe))
                })
                .collect()
        });
        let mut identical: HashMap<(u64, Digest), Vec<Inode>> = HashMap::new();
        for (inode, digest) in hashed {
            match digest {
                Ok(digest) => {
                    report.hashed += 1;
                    identical.entry((inodes[&inode].0.size, digest)).or_default().push(inode);
                }
                Err(miss) => self.count(miss),
            }
        }
        done.extend(identical.into_iter().filter(|(_, members)| members.len() >= 2).map(|((size, digest), members)| (size, digest, members)));
        for (size, digest, members) in done {
            let mut paths: Vec<Copy> = members
                .iter()
                .map(|inode| {
                    let (probe, paths) = &inodes[inode];
                    Copy {
                        path: paths[0].clone(),
                        mtime: probe.mtime.0,
                        inode: probe.inode,
                        links: probe.links,
                        hard_links: paths[1..].to_vec(),
                    }
                })
                .collect();
            paths.sort_by(|a, b| a.path.cmp(&b.path));
            report.groups.push(Group { hash: hex(&digest), size, paths });
        }
    }

    fn open(&self, path: &str) -> Result<(File, Metadata), Miss> {
        if self.expired() {
            return Err(Miss::Stopped);
        }
        let nofollow = if self.real_paths { O_NOFOLLOW_ANY } else { O_NOFOLLOW };
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(nofollow | O_NONBLOCK)
            .open(path)
            .map_err(|e| Miss::from_error(&e))?;
        let meta = file.metadata().map_err(|e| Miss::from_error(&e))?;
        readable(&meta)?;
        Ok((file, meta))
    }

    /// The digest of both ends, or of everything when the ends are everything.
    fn probe(&self, path: &str, size: u64) -> Result<Probe, Miss> {
        let (file, meta) = self.open(path)?;
        if meta.size() != size {
            return Err(Miss::Changed);
        }
        let mut buffer = vec![0u8; (size.min(2 * EDGE as u64)) as usize];
        let complete = size <= 2 * EDGE as u64;
        let mut sha = Sha256::new();
        let read = |buffer: &mut [u8], at: u64| match file.read_exact_at(buffer, at) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Err(Miss::Changed),
            Err(e) => Err(Miss::from_error(&e)),
        };
        if complete {
            read(&mut buffer, 0)?;
        } else {
            let (head, tail) = buffer.split_at_mut(EDGE);
            read(head, 0)?;
            read(tail, size - EDGE as u64)?;
        }
        sha.update(&buffer);
        self.progress.bytes_read.fetch_add(buffer.len() as u64, Ordering::Relaxed);
        let probe = Probe {
            dev: meta.dev(),
            inode: meta.ino(),
            links: meta.nlink(),
            size,
            mtime: (meta.mtime(), meta.mtime_nsec()),
            digest: sha.finish(),
            complete,
        };
        unchanged(&file, &probe)?;
        Ok(probe)
    }

    /// SHA-256 of the whole file, provided it still is the one that was probed.
    fn hash(&self, path: &str, probe: &Probe) -> Result<Digest, Miss> {
        let (mut file, meta) = self.open(path)?;
        if !probe.same_file(&meta) {
            return Err(Miss::Changed);
        }
        // A scan of large files must not push what the person works with out of memory.
        unsafe { fcntl(file.as_raw_fd(), F_NOCACHE, 1 as c_int) };
        let mut sha = Sha256::new();
        let mut buffer = vec![0u8; CHUNK];
        let mut total = 0u64;
        loop {
            if self.expired() {
                return Err(Miss::Stopped);
            }
            match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    sha.update(&buffer[..n]);
                    total += n as u64;
                    self.progress.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(Miss::from_error(&e)),
            }
        }
        if total != probe.size {
            return Err(Miss::Changed);
        }
        unchanged(&file, probe)?;
        Ok(sha.finish())
    }
}

/// A regular file whose contents are on this disk.
fn readable(meta: &Metadata) -> Result<(), Miss> {
    if !meta.is_file() {
        return Err(Miss::NotRegular);
    }
    if meta.st_flags() & SF_DATALESS != 0 {
        return Err(Miss::CloudOnly);
    }
    Ok(())
}

fn unchanged(file: &File, probe: &Probe) -> Result<(), Miss> {
    match file.metadata() {
        Ok(meta) if probe.same_file(&meta) => Ok(()),
        Ok(_) => Err(Miss::Changed),
        Err(e) => Err(Miss::from_error(&e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!("sift-dups-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn options() -> Options {
        Options { min_size: 1, deadline: None, full_disk_access: true }
    }

    fn scan(options: Options, paths: &[PathBuf]) -> (Option<Report>, Skipped, u64, u64) {
        let progress = Progress::default();
        let mut scan = Scan::new(options, &progress).unwrap();
        scan.add(&paths.iter().map(|p| p.to_str().unwrap().to_owned()).collect::<Vec<_>>());
        let report = scan.finish();
        (report, scan.skipped.clone(), scan.unreadable, progress.bytes_read.load(Ordering::Relaxed))
    }

    #[test]
    fn sha256_is_the_standard_one() {
        let mut sha = Sha256::new();
        sha.update(b"a");
        sha.update(b"bc");
        assert_eq!(hex(&sha.finish()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hex(&Sha256::new().finish()), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn always_skipped_places() {
        for (path, is_dir) in [
            ("/u/p/.git/config", false), ("/u/p/.git", true), ("/u/p/.git", false), ("/u/node_modules/a/b.js", false),
            ("/Applications/X.app/Contents/x", false), ("/Applications/X.APP", true), ("/Users/me/Library/Caches/a", false),
            ("/Library/Caches", true), ("/Users/me/Library/Containers/com.x/Data/tmp/a", false),
        ] {
            assert!(builtin_skip(Path::new(path), is_dir), "{path}");
        }
        for (path, is_dir) in [
            ("/u/p/.gitignore", false), ("/u/node_modules", false), ("/u/x.app", false), ("/u/Caches/a", false), ("/u/.app", true),
            ("/Users/me/Library/Containers/com.x/Data/Documents/a", false), ("/Users/me/Library/Containers/Data/tmp/a", false), ("/u/tmp/a", false),
        ] {
            assert!(!builtin_skip(Path::new(path), is_dir), "{path}");
        }
    }

    #[test]
    fn folders_macos_asks_about_are_left_alone_without_access() {
        let home = "/Users/me";
        for path in ["/Users/me/Desktop/a", "/Users/me/Documents/b/c", "/Users/me/Library/Containers/x/Data/a", "/Volumes/USB/a",
                     "/Users/me/Pictures/P.photoslibrary/originals/a", "/Users/me/Library/Mobile Documents/x"] {
            assert!(asks_first(path, home), "{path}");
        }
        for path in ["/Users/me/Desktop2/a", "/Users/me/Projects/Documents/a", "/Users/me/Pictures/a.jpg", "/Users/you/a", "/tmp/a"] {
            assert!(!asks_first(path, home), "{path}");
        }
        // Nothing there is even looked at.
        let dir = temp("access");
        let library = dir.join("P.photoslibrary");
        std::fs::create_dir_all(&library).unwrap();
        let files = [library.join("a"), library.join("b")];
        for file in &files { std::fs::write(file, b"same").unwrap(); }
        let (report, skipped, _, read) = scan(Options { full_disk_access: false, ..options() }, &files);
        assert_eq!((report.unwrap().groups.len(), skipped.needs_full_disk_access, read), (0, 2, 0));
        let (report, ..) = scan(options(), &files);
        assert_eq!(report.unwrap().groups.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Same size and same ends but a different middle: only the whole file tells.
    #[test]
    fn only_whole_contents_decide() {
        let dir = temp("whole");
        let big = 3 * EDGE + 11;
        let mut middle = vec![7u8; big];
        let write = |name: &str, data: &[u8]| { let path = dir.join(name); std::fs::write(&path, data).unwrap(); path };
        let a = write("a", &middle);
        let b = write("b", &middle);
        middle[EDGE + 5] = 8;
        let c = write("c", &middle);
        let mut end = vec![7u8; big];
        end[big - 1] = 9;
        let d = write("d", &end);
        let alone = write("alone", b"unique size");
        let (report, skipped, unreadable, read) = scan(options(), &[a.clone(), b.clone(), c, d, alone]);
        let report = report.unwrap();
        assert_eq!((report.groups.len(), report.candidates, report.hashed, unreadable), (1, 4, 3, 0));
        assert_eq!(report.groups[0].paths.iter().map(|c| c.path.clone()).collect::<Vec<_>>(), [a.to_str().unwrap(), b.to_str().unwrap()]);
        assert_eq!(report.groups[0].size, big as u64);
        // Four probes of both ends, then three whole files; the unique size was never opened.
        assert_eq!(read, (4 * 2 * EDGE + 3 * big) as u64);
        assert_eq!(skipped.hard_links, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn links_gone_unreadable_and_changed_files_are_counted() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("misc");
        let write = |name: &str, data: &[u8]| { let path = dir.join(name); std::fs::write(&path, data).unwrap(); path };
        let a = write("a", b"hello");
        let hard = dir.join("a-hard");
        std::fs::hard_link(&a, &hard).unwrap();
        let link = dir.join("a-link");
        std::os::unix::fs::symlink(&a, &link).unwrap();
        let denied = write("denied", b"hello");
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o000)).unwrap();
        let empty = write("empty", b"");
        let gone = dir.join("gone");
        // A hard link alone is no duplicate.
        let (report, skipped, unreadable, _) = scan(options(), &[a.clone(), hard.clone(), link.clone(), denied.clone(), empty.clone(), gone.clone(), dir.clone()]);
        assert_eq!((report.unwrap().groups.len(), unreadable), (0, 1));
        assert_eq!((skipped.hard_links, skipped.symlinks, skipped.below_min_size, skipped.vanished, skipped.not_regular), (1, 1, 1, 1, 1));
        // With a real copy it is one copy that says so; naming one path twice adds nothing.
        let b = write("b", b"hello");
        let (report, skipped, ..) = scan(options(), &[a.clone(), hard.clone(), b.clone(), b.clone()]);
        let groups = report.unwrap().groups;
        assert_eq!((groups.len(), skipped.hard_links), (1, 1));
        assert_eq!(groups[0].paths.len(), 2);
        assert_eq!((groups[0].paths[0].links, groups[0].paths[0].hard_links.clone()), (2, vec![hard.to_str().unwrap().to_owned()]));
        assert_eq!((groups[0].paths[1].links, groups[0].paths[1].hard_links.len()), (1, 0));
        // A folder that has become a symlink is not followed.
        let inside = dir.join("real");
        std::fs::create_dir_all(&inside).unwrap();
        std::fs::write(inside.join("x"), b"hello").unwrap();
        std::os::unix::fs::symlink(&inside, dir.join("alias")).unwrap();
        let (report, skipped, ..) = scan(options(), &[a.clone(), dir.join("alias/x")]);
        assert_eq!((report.unwrap().groups.len(), skipped.changed), (0, 1));
        // Reading changed no access time, and the time limit drops everything.
        quiet_io().unwrap();
        let before = std::fs::metadata(&b).unwrap();
        let _ = scan(options(), &[a.clone(), b.clone()]);
        let after = std::fs::metadata(&b).unwrap();
        assert_eq!((before.atime(), before.atime_nsec(), before.mtime()), (after.atime(), after.atime_nsec(), after.mtime()));
        assert!(scan(Options { deadline: Some(Instant::now()), ..options() }, &[a, b]).0.is_none());
        std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
