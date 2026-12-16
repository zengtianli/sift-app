//! `sift space` and the Space window: how much each folder holds, and how much deleting it
//! would give back.
//!
//! One walk (`measure`) serves both: the window runs it in the app through `ffi`, the
//! command in the `sift` process. It never uses the index (most of its entries carry no
//! size, and it skips Library/Caches and other folders that hold a lot), never reads file
//! contents and writes nothing. Per folder, `getattrlistbulk` returns every entry's
//! allocated size and APFS's private size in a few calls:
//!
//! - **allocated** (`占用`): the blocks the item takes. A file with several hard links is
//!   counted once, at the first path met.
//! - **private** (`删了能腾`): the blocks no other file shares. APFS clones (`cp -c`, Finder
//!   duplicates, many build tools) share blocks until one of them changes, so deleting
//!   one clone frees nothing while its twin stays. For a folder it is the sum of its
//!   files' private sizes: two clones of each other inside the same folder are both
//!   shared, so deleting the whole folder can give back more than this (never less).
//!   Volumes that do not report it (exFAT, network) count private = allocated.
//!
//! The walk stays on the volume it starts on (mount points are counted, not entered),
//! never follows symlinks, cannot make the system download a cloud-only file or folder,
//! does not touch access times, and without Full Disk Access leaves the folders macOS
//! asks about alone (instead of making it ask). Items under `KEEP` bytes are summed into
//! their folder's `rest`, so a whole disk stays a few hundred thousand nodes.

use anyhow::Result;
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::{CString, c_int, c_void},
    fs::OpenOptions,
    os::{
        fd::AsRawFd,
        unix::{ffi::OsStrExt, fs::MetadataExt, fs::OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

/// Items smaller than this are summed into their folder's `rest`.
pub const KEEP: u64 = 1 << 20;

/// Where the Data volume is mounted: `/` is the read-only system volume, and what people
/// keep (Users, Applications, Library, opt, private …) lives here behind firmlinks.
const DATA: &str = "/System/Volumes/Data";

#[repr(C)]
struct AttrList {
    bitmapcount: u16,
    reserved: u16,
    commonattr: u32,
    volattr: u32,
    dirattr: u32,
    fileattr: u32,
    forkattr: u32,
}

unsafe extern "C" {
    fn getattrlistbulk(dirfd: c_int, list: *mut AttrList, buf: *mut c_void, size: usize, options: u64) -> c_int;
    fn setiopolicy_np(kind: c_int, scope: c_int, policy: c_int) -> c_int;
    fn pthread_set_qos_class_self_np(class: u32, relative: c_int) -> c_int;
    fn statfs(path: *const std::ffi::c_char, buf: *mut StatFs) -> c_int;
}

// sys/attr.h
const ATTR_BIT_MAP_COUNT: u16 = 5;
const ATTR_CMN_NAME: u32 = 0x0000_0001;
const ATTR_CMN_DEVID: u32 = 0x0000_0002;
const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
const ATTR_CMN_FILEID: u32 = 0x0200_0000;
const ATTR_CMN_ERROR: u32 = 0x2000_0000;
const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x0000_0020;
// sys/vnode.h
const VREG: u32 = 1;
const VDIR: u32 = 2;
// sys/fcntl.h, sys/stat.h, sys/errno.h, sys/resource.h, pthread/qos.h
const O_NOFOLLOW: c_int = 0x0000_0100;
const O_DIRECTORY: c_int = 0x0010_0000;
const SF_DATALESS: u32 = 0x4000_0000;
const EPERM: i32 = 1;
const ENOENT: i32 = 2;
const EACCES: i32 = 13;
const EDEADLK: i32 = 11;
const ENOTDIR: i32 = 20;
const ELOOP: i32 = 62;
const IOPOL_SCOPE_THREAD: c_int = 1;
const IOPOL_TYPE_VFS_ATIME_UPDATES: c_int = 2;
const IOPOL_ATIME_UPDATES_OFF: c_int = 1;
const IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES: c_int = 3;
const IOPOL_MATERIALIZE_DATALESS_FILES_OFF: c_int = 1;
const QOS_CLASS_UTILITY: u32 = 0x11;

/// struct statfs (64-bit inode layout).
#[repr(C)]
struct StatFs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [u8; 16],
    f_mntonname: [u8; 1024],
    f_mntfromname: [u8; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}

/// The volume an item lives on: its size and what is still free (bytes, as Finder shows).
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    pub mount: String,
    pub format: String,
    pub total: u64,
    pub available: u64,
}

fn volume(path: &Path) -> Option<Volume> {
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut fs: StatFs = unsafe { std::mem::zeroed() };
    if unsafe { statfs(c.as_ptr(), &mut fs) } != 0 {
        return None;
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(&bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())]).into_owned();
    let block = fs.f_bsize as u64;
    // An APFS volume shares its container: f_blocks is the container's size.
    Some(Volume { mount: text(&fs.f_mntonname), format: text(&fs.f_fstypename), total: fs.f_blocks * block, available: fs.f_bavail * block })
}

/// Summed items below `KEEP`.
#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct Rest {
    pub count: u64,
    pub allocated: u64,
    pub private: u64,
    pub files: u64,
}

impl Rest {
    fn add(&mut self, node: &Node) {
        self.count += 1;
        self.allocated += node.allocated;
        self.private += node.private;
        self.files += node.files;
    }
}

/// A folder or a file as measured. Folders keep their items of at least `KEEP` bytes,
/// largest first; smaller ones are summed in `rest`.
#[derive(Debug, Default, Clone)]
pub struct Node {
    pub name: Box<str>,
    pub folder: bool,
    pub allocated: u64,
    pub private: u64,
    /// Files below (a file counts itself).
    pub files: u64,
    /// Folders below, not counting itself.
    pub folders: u64,
    /// Modification time, unix seconds.
    pub mtime: i64,
    pub items: Vec<Node>,
    pub rest: Rest,
    /// The folder could not be read: nothing below it is in the totals.
    pub unreadable: bool,
}

/// What the walk did not look into, or counted once.
#[derive(Debug, Default, Serialize)]
pub struct Skipped {
    /// Mount points of other volumes met inside (counted, not entered).
    pub other_volumes: AtomicU64,
    /// Folders macOS asks about, left alone because this process has no Full Disk Access.
    pub needs_full_disk_access: AtomicU64,
    /// Folders that could not be read (permissions; often system folders without root).
    pub unreadable: AtomicU64,
    /// Folders and files only in the cloud (never downloaded by this walk).
    pub cloud_only: AtomicU64,
    /// Further paths of a file already counted (hard links).
    pub hard_links: AtomicU64,
    /// Gone between being listed and being read.
    pub vanished: AtomicU64,
}

/// Readable while the walk runs; `cancel` stops it.
#[derive(Debug, Default)]
pub struct Progress {
    pub folders: AtomicU64,
    pub files: AtomicU64,
    pub allocated: AtomicU64,
    pub cancel: AtomicBool,
}

pub struct Options {
    pub deadline: Option<Instant>,
    /// Whether this process may read the folders macOS asks about.
    pub full_disk_access: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    NotFound(PathBuf),
    NotFolder(PathBuf),
    Timeout,
    Cancelled,
    Failed(String),
}

impl Failure {
    pub fn code(&self) -> &'static str {
        match self {
            Failure::NotFound(_) => "not_found",
            Failure::NotFolder(_) => "not_folder",
            Failure::Timeout => "timeout",
            Failure::Cancelled => "cancelled",
            Failure::Failed(_) => "failed",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Failure::NotFound(p) => format!("{} does not exist", p.display()),
            Failure::NotFolder(p) => format!("{} is not a folder", p.display()),
            Failure::Timeout => "not done within the time limit".into(),
            Failure::Cancelled => "cancelled".into(),
            Failure::Failed(why) => why.clone(),
        }
    }
}

/// One measured folder tree.
pub struct Tree {
    /// The folder that was walked (real path).
    pub real: PathBuf,
    /// How it is shown: `/` for the Data volume, paths behind firmlinks without the prefix.
    pub shown: String,
    pub root: Node,
    pub skipped: Skipped,
    pub volume: Option<Volume>,
    pub full_disk_access: bool,
    pub elapsed_ms: u64,
}

/// The folder a path given by a person stands for: symlinks resolved, `/` = the Data volume.
pub fn resolve(path: &Path) -> Result<PathBuf, Failure> {
    let real = match path.canonicalize() {
        Ok(real) => real,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Failure::NotFound(path.to_path_buf())),
        Err(e) => return Err(Failure::Failed(format!("{}: {e}", path.display()))),
    };
    if !real.is_dir() {
        return Err(Failure::NotFolder(path.to_path_buf()));
    }
    if real == Path::new("/") && Path::new(DATA).is_dir() {
        return Ok(PathBuf::from(DATA));
    }
    Ok(real)
}

/// Top-level names on the Data volume that `/` also shows (`/usr/share/firmlinks`).
fn firmlinks() -> Vec<String> {
    let text = std::fs::read_to_string("/usr/share/firmlinks").unwrap_or_default();
    let mut names: Vec<String> = text.lines().filter_map(|line| line.split('\t').nth(1)).map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()).collect();
    // Longest first, so usr/local wins over a shorter match.
    names.sort_by_key(|n| std::cmp::Reverse(n.len()));
    names
}

/// How a real path is shown: the Data volume as `/`, firmlinked folders without the prefix.
pub fn shown(real: &Path, links: &[String]) -> String {
    let text = real.to_string_lossy();
    let Some(rest) = text.strip_prefix(DATA) else { return text.into_owned() };
    if rest.is_empty() {
        return "/".into();
    }
    let inner = rest.trim_start_matches('/');
    let linked = links.iter().any(|link| inner == link.as_str() || inner.strip_prefix(link.as_str()).is_some_and(|r| r.starts_with('/')));
    if linked { format!("/{inner}") } else { text.into_owned() }
}

struct Walk<'a> {
    options: &'a Options,
    progress: &'a Progress,
    skipped: &'a Skipped,
    dev: i32,
    home: String,
    /// (device, file id) of files with more than one link, counted once.
    linked: Mutex<HashSet<(i32, u64)>>,
    /// Set when a worker could not turn off cloud downloads and access-time updates.
    unsafe_io: AtomicBool,
    stopped: AtomicBool,
}

/// One entry of a folder as `getattrlistbulk` packs it.
struct Entry {
    name: Box<str>,
    kind: u32,
    dev: i32,
    mtime: i64,
    flags: u32,
    file_id: u64,
    links: u32,
    allocated: u64,
    private: Option<u64>,
    error: u32,
}

fn read_u32(buf: &[u8], at: &mut usize) -> Option<u32> {
    let v = u32::from_ne_bytes(buf.get(*at..*at + 4)?.try_into().ok()?);
    *at += 4;
    Some(v)
}

fn read_u64(buf: &[u8], at: &mut usize) -> Option<u64> {
    let v = u64::from_ne_bytes(buf.get(*at..*at + 8)?.try_into().ok()?);
    *at += 8;
    Some(v)
}

/// Unpacks one record. Attributes come in a fixed order (man getattrlist): the returned set,
/// then `ATTR_CMN_ERROR` right after it, the other common ones in bit order, then file
/// attributes, then the common extended ones; only those set in the returned set are there.
fn parse(record: &[u8]) -> Option<Entry> {
    let mut at = 4; // length
    let common = read_u32(record, &mut at)?;
    let _vol = read_u32(record, &mut at)?;
    let _dir = read_u32(record, &mut at)?;
    let file = read_u32(record, &mut at)?;
    let ext = read_u32(record, &mut at)?;
    let mut entry = Entry { name: "".into(), kind: 0, dev: 0, mtime: 0, flags: 0, file_id: 0, links: 1, allocated: 0, private: None, error: 0 };
    if common & ATTR_CMN_ERROR != 0 {
        entry.error = read_u32(record, &mut at)?;
    }
    if common & ATTR_CMN_NAME != 0 {
        let base = at;
        let offset = read_u32(record, &mut at)? as i32;
        let len = read_u32(record, &mut at)? as usize;
        let start = usize::try_from(base as i64 + offset as i64).ok()?;
        let bytes = record.get(start..start + len)?;
        let bytes = &bytes[..bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len())];
        entry.name = String::from_utf8_lossy(bytes).into();
    }
    if common & ATTR_CMN_DEVID != 0 {
        entry.dev = read_u32(record, &mut at)? as i32;
    }
    if common & ATTR_CMN_OBJTYPE != 0 {
        entry.kind = read_u32(record, &mut at)?;
    }
    if common & ATTR_CMN_MODTIME != 0 {
        entry.mtime = read_u64(record, &mut at)? as i64;
        let _nsec = read_u64(record, &mut at)?;
    }
    if common & ATTR_CMN_FLAGS != 0 {
        entry.flags = read_u32(record, &mut at)?;
    }
    if common & ATTR_CMN_FILEID != 0 {
        entry.file_id = read_u64(record, &mut at)?;
    }
    if file & ATTR_FILE_LINKCOUNT != 0 {
        entry.links = read_u32(record, &mut at)?;
    }
    if file & ATTR_FILE_ALLOCSIZE != 0 {
        entry.allocated = read_u64(record, &mut at)?;
    }
    if ext & ATTR_CMNEXT_PRIVATESIZE != 0 {
        entry.private = Some(read_u64(record, &mut at)?);
    }
    Some(entry)
}

/// Every entry of one open folder.
fn entries(fd: c_int) -> std::io::Result<Vec<Entry>> {
    let mut list = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS | ATTR_CMN_NAME | ATTR_CMN_DEVID | ATTR_CMN_OBJTYPE | ATTR_CMN_MODTIME
            | ATTR_CMN_FLAGS | ATTR_CMN_FILEID | ATTR_CMN_ERROR,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE,
        forkattr: ATTR_CMNEXT_PRIVATESIZE,
    };
    let mut buf = vec![0u8; 256 * 1024];
    let mut out = Vec::new();
    loop {
        let n = unsafe { getattrlistbulk(fd, &mut list, buf.as_mut_ptr().cast(), buf.len(), FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n == 0 {
            return Ok(out);
        }
        let mut at = 0usize;
        for _ in 0..n {
            let Some(len) = buf.get(at..at + 4).and_then(|b| b.try_into().ok()).map(u32::from_ne_bytes) else { break };
            let len = len as usize;
            if len < 4 || at + len > buf.len() {
                break;
            }
            if let Some(entry) = parse(&buf[at..at + len]) {
                out.push(entry);
            }
            at += len;
        }
    }
}

/// Folders where macOS asks the person before another program may read (same list as `sift dups`).
fn asks_first(path: &str, home: &str) -> bool {
    crate::dups::asks_first(path, home)
}

impl Walk<'_> {
    fn stop(&self) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return true;
        }
        let stop = self.progress.cancel.load(Ordering::Relaxed) || self.options.deadline.is_some_and(|at| Instant::now() >= at);
        if stop {
            self.stopped.store(true, Ordering::Relaxed);
        }
        stop
    }

    fn folder(&self, path: &Path, name: Box<str>, mtime: i64) -> Node {
        let mut node = Node { name, folder: true, mtime, ..Default::default() };
        if self.stop() {
            return node;
        }
        let text = path.to_string_lossy();
        if !self.options.full_disk_access && asks_first(&text, &self.home) {
            self.skipped.needs_full_disk_access.fetch_add(1, Ordering::Relaxed);
            node.unreadable = true;
            return node;
        }
        let read = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
            .open(path)
            .and_then(|dir| entries(dir.as_raw_fd()));
        let list = match read {
            Ok(list) => list,
            Err(e) => {
                let counter = match e.raw_os_error() {
                    Some(ENOENT | ENOTDIR | ELOOP) => &self.skipped.vanished,
                    Some(EDEADLK) => &self.skipped.cloud_only,
                    _ => &self.skipped.unreadable,
                };
                counter.fetch_add(1, Ordering::Relaxed);
                node.unreadable = !matches!(e.raw_os_error(), Some(ENOENT | ENOTDIR | ELOOP));
                return node;
            }
        };
        self.progress.folders.fetch_add(1, Ordering::Relaxed);
        let mut subfolders: Vec<(Box<str>, i64)> = Vec::new();
        let mut files = (0u64, 0u64);
        for entry in list {
            if entry.error != 0 {
                let counter = match entry.error as i32 {
                    ENOENT => &self.skipped.vanished,
                    EPERM | EACCES => &self.skipped.unreadable,
                    _ => &self.skipped.unreadable,
                };
                counter.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if entry.dev != self.dev {
                self.skipped.other_volumes.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if entry.kind == VDIR {
                subfolders.push((entry.name, entry.mtime));
                continue;
            }
            if entry.flags & SF_DATALESS != 0 {
                self.skipped.cloud_only.fetch_add(1, Ordering::Relaxed);
            }
            if entry.kind == VREG && entry.links > 1 && !self.linked.lock().unwrap().insert((entry.dev, entry.file_id)) {
                self.skipped.hard_links.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let file = Node {
                name: entry.name,
                allocated: entry.allocated,
                private: entry.private.unwrap_or(entry.allocated).min(entry.allocated),
                files: 1,
                mtime: entry.mtime,
                ..Default::default()
            };
            files.0 += 1;
            files.1 += file.allocated;
            node.allocated += file.allocated;
            node.private += file.private;
            node.files += 1;
            if file.allocated >= KEEP { node.items.push(file) } else { node.rest.add(&file) }
        }
        self.progress.files.fetch_add(files.0, Ordering::Relaxed);
        self.progress.allocated.fetch_add(files.1, Ordering::Relaxed);
        let children: Vec<Node> =
            subfolders.into_par_iter().map(|(name, mtime)| { let p = path.join(&*name); self.folder(&p, name, mtime) }).collect();
        for child in children {
            node.allocated += child.allocated;
            node.private += child.private;
            node.files += child.files;
            node.folders += 1 + child.folders;
            if child.allocated >= KEEP || child.unreadable {
                node.items.push(child);
            } else {
                node.rest.add(&child);
            }
        }
        node.items.sort_by(|a, b| b.allocated.cmp(&a.allocated).then_with(|| a.name.cmp(&b.name)));
        node
    }
}

/// Measures the folder `path` stands for (see `resolve`).
pub fn measure(path: &Path, options: &Options, progress: &Progress) -> Result<Tree, Failure> {
    let started = Instant::now();
    let real = resolve(path)?;
    let meta = std::fs::metadata(&real).map_err(|e| Failure::Failed(format!("{}: {e}", real.display())))?;
    let skipped = Skipped::default();
    let walk = Walk {
        options,
        progress,
        skipped: &skipped,
        dev: meta.dev() as i32,
        home: crate::config::home().to_string_lossy().into_owned(),
        linked: Mutex::new(HashSet::new()),
        unsafe_io: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
    };
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(8 << 20)
        .thread_name(|i| format!("sift-space-{i}"))
        .build()
        .map_err(|e| Failure::Failed(format!("cannot start the walk: {e}")))?;
    // Below whatever the person is doing; and on these threads only, so the app's own I/O
    // policy stays as it was: no cloud downloads, no access-time updates.
    pool.broadcast(|_| unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
        for (kind, policy) in [
            (IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES, IOPOL_MATERIALIZE_DATALESS_FILES_OFF),
            (IOPOL_TYPE_VFS_ATIME_UPDATES, IOPOL_ATIME_UPDATES_OFF),
        ] {
            if setiopolicy_np(kind, IOPOL_SCOPE_THREAD, policy) != 0 {
                walk.unsafe_io.store(true, Ordering::Relaxed);
            }
        }
    });
    if walk.unsafe_io.load(Ordering::Relaxed) {
        return Err(Failure::Failed("cannot turn off cloud downloads and access-time updates; nothing was read".into()));
    }
    let name: Box<str> = real.file_name().map(|n| n.to_string_lossy().into()).unwrap_or_else(|| "/".into());
    let root = pool.install(|| walk.folder(&real, name, meta.mtime()));
    if walk.stopped.load(Ordering::Relaxed) {
        return Err(if progress.cancel.load(Ordering::Relaxed) { Failure::Cancelled } else { Failure::Timeout });
    }
    drop(walk);
    let links = firmlinks();
    Ok(Tree {
        shown: shown(&real, &links),
        volume: volume(&real),
        real,
        root,
        skipped,
        full_disk_access: options.full_disk_access,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

impl Tree {
    /// The measured node at `path` (real or shown spelling), if it was kept.
    pub fn node(&self, path: &Path) -> Option<(&Node, PathBuf)> {
        let links = firmlinks();
        let rest = path
            .strip_prefix(&self.real)
            .ok()
            .map(Path::to_path_buf)
            .or_else(|| {
                // The shown spelling of a path behind a firmlink.
                let shown_root = Path::new(&self.shown);
                let rest = path.strip_prefix(shown_root).ok()?;
                (shown(&self.real.join(rest), &links) == path.to_string_lossy()).then(|| rest.to_path_buf())
            })?;
        let mut node = &self.root;
        for part in rest.components() {
            let name = part.as_os_str().to_string_lossy();
            node = node.items.iter().find(|item| item.folder && *item.name == *name)?;
        }
        // `join("")` would add a trailing slash.
        Some((node, if rest.as_os_str().is_empty() { self.real.clone() } else { self.real.join(rest) }))
    }

    /// `path`'s items `depth` levels down, the `top` largest of each (0 = all): what
    /// `sift space --json` prints and what the window shows for one folder.
    pub fn level(&self, path: &Path, depth: usize, top: usize) -> Option<Value> {
        let links = firmlinks();
        let (node, real) = self.node(path)?;
        let mut out = item_json(node, &real, depth, top, &links);
        out["ok"] = json!(true);
        out["command"] = json!("space");
        out["root"] = json!(self.shown);
        out["skipped"] = json!({
            "other_volumes": self.skipped.other_volumes.load(Ordering::Relaxed),
            "needs_full_disk_access": self.skipped.needs_full_disk_access.load(Ordering::Relaxed),
            "unreadable": self.skipped.unreadable.load(Ordering::Relaxed),
            "cloud_only": self.skipped.cloud_only.load(Ordering::Relaxed),
            "hard_links": self.skipped.hard_links.load(Ordering::Relaxed),
            "vanished": self.skipped.vanished.load(Ordering::Relaxed),
        });
        out["volume"] = json!(self.volume);
        out["full_disk_access"] = json!(self.full_disk_access);
        out["keep"] = json!(KEEP);
        out["depth"] = json!(depth);
        out["top"] = json!(top);
        out["elapsed_ms"] = json!(self.elapsed_ms);
        Some(out)
    }
}

fn item_json(node: &Node, real: &Path, depth: usize, top: usize, links: &[String]) -> Value {
    let path = shown(real, links);
    let mut out = json!({
        "name": node.name,
        "path": path,
        "kind": if node.folder { "folder" } else { "file" },
        "allocated": node.allocated,
        "private": node.private,
        "files": node.files,
        "mtime": node.mtime,
    });
    if path != real.to_string_lossy() {
        out["real_path"] = json!(real);
    }
    if node.folder {
        out["folders"] = json!(node.folders);
        if node.unreadable {
            out["unreadable"] = json!(true);
        }
        if depth > 0 {
            let shown_items = if top == 0 { node.items.len() } else { node.items.len().min(top) };
            let mut rest = node.rest;
            for hidden in &node.items[shown_items..] {
                rest.add(hidden);
            }
            out["items"] = Value::Array(node.items[..shown_items].iter().map(|item| item_json(item, &real.join(&*item.name), depth - 1, top, links)).collect());
            out["rest"] = json!(rest);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_paths_drop_the_data_prefix_only_behind_firmlinks() {
        let links = vec!["Users".to_owned(), "usr/local".to_owned()];
        assert_eq!(shown(Path::new(DATA), &links), "/");
        assert_eq!(shown(Path::new("/System/Volumes/Data/Users/x"), &links), "/Users/x");
        assert_eq!(shown(Path::new("/System/Volumes/Data/usr/local/bin"), &links), "/usr/local/bin");
        assert_eq!(shown(Path::new("/System/Volumes/Data/Usersx"), &links), "/System/Volumes/Data/Usersx");
        assert_eq!(shown(Path::new("/System/Volumes/Data/System/Library"), &links), "/System/Volumes/Data/System/Library");
        assert_eq!(shown(Path::new("/Users/x"), &links), "/Users/x");
    }
}
