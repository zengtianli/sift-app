//! Local socket so the `sift` CLI can query the running app's live index.
//!
//! One JSON request line per connection, one JSON response line back. The
//! socket lives in the user's support dir with 0600 permissions.

use crate::{
    config::ConfigEdit,
    dups::{self, FileScope},
    engine::{Engine, Row, SortKey},
    service::Service,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, BufWriter, Write},
    os::unix::{fs::PermissionsExt, net::{UnixListener, UnixStream}},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Request {
    pub op: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default)]
    pub case_insensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(default)]
    pub desc: bool,
    #[serde(default)]
    pub offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// `configure`: the change to apply to the live settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit: Option<ConfigEdit>,
    /// `configure`: report what would change without saving.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    /// `quit`: quit even while a full re-index is running (it is cancelled).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
    /// `app`: what the app itself is asked to do (`Service::app_action`), e.g.
    /// `{"action":"trash","paths":[…],"confirmed":true}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Value>,
    /// `files`: which files `sift dups` wants named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<FileScope>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Hit {
    pub path: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mtime: Option<u32>,
    /// Creation time (the window's "Created" column), unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctime: Option<u32>,
}

impl From<Row> for Hit {
    fn from(row: Row) -> Self {
        Hit {
            path: row.path.to_string_lossy().into_owned(),
            kind: match row.kind {
                0 => "file",
                1 => "dir",
                2 => "symlink",
                _ => "unknown",
            },
            size: (row.state == 0 && row.kind != 1).then_some(row.size),
            mtime: (row.mtime != 0).then_some(row.mtime),
            ctime: (row.ctime != 0).then_some(row.ctime),
        }
    }
}

pub struct Server {
    path: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Server {
    pub fn start(service: Arc<Service>) -> Result<Self> {
        let path = service.config().socket_path();
        if UnixStream::connect(&path).is_ok() {
            bail!("another Sift instance owns {}", path.display());
        }
        let _ = std::fs::remove_file(&path);
        let listener =
            UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        std::thread::Builder::new()
            .name("sift-ipc".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let service = service.clone();
                    let _ = std::thread::Builder::new()
                        .name("sift-ipc-conn".into())
                        .spawn(move || {
                            let _ = serve(stream, &service);
                        });
                }
            })?;
        Ok(Self { path, stop })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the accept loop so it sees the stop flag.
        let _ = UnixStream::connect(&self.path);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn serve(stream: UnixStream, service: &Service) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut stream = BufWriter::new(stream);
    let mut quit_after_reply = false;
    let response = match serde_json::from_str::<Request>(&line) {
        Ok(req) if req.op == "search" => match search(req, &service.engine, &mut stream) {
            Ok(()) => return Ok(()),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        },
        Ok(req) if req.op == "files" => match files(req, service, &mut stream) {
            Ok(()) => return Ok(()),
            Err(e) => json!({"ok": false, "error": format!("{e:#}")}),
        },
        Ok(req) if req.op == "quit" => match service.quit_blocker().filter(|_| !req.force) {
            Some(reason) => json!({"ok": false, "error": reason, "state": "scanning", "pid": std::process::id()}),
            None => {
                quit_after_reply = true;
                json!({"ok": true, "pid": std::process::id()})
            }
        },
        Ok(req) => handle(req, service).unwrap_or_else(|e| json!({"ok": false, "error": format!("{e:#}")})),
        Err(e) => json!({"ok": false, "error": format!("bad request: {e}")}),
    };
    serde_json::to_writer(&mut stream, &response)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    drop(stream);
    if quit_after_reply {
        // Same path as ⌘Q: the app terminates, saves the index, then exits.
        service.request_quit();
    }
    Ok(())
}

fn handle(req: Request, service: &Service) -> Result<Value> {
    let engine = &service.engine;
    match req.op.as_str() {
        "status" => Ok(service.status_json()),
        "control" => service.control(&req.action.unwrap_or_else(|| json!({"action":"status"}))),
        "rescan" => {
            if engine.status.paused.load(Ordering::Relaxed) { bail!("索引已暂停，请先运行 sift index resume"); }
            // Callers wait for `walks` to pass this value (a manual walk resets `rescans`).
            let walks = engine.status.walks.load(Ordering::Relaxed);
            engine.rescan();
            Ok(json!({"ok": true, "walks_before": walks}))
        }
        "flush" => Ok(json!({"ok": true, "written": engine.flush()?})),
        "configure" => {
            let edit = req.edit.context("configure needs an edit")?;
            let walks = engine.status.walks.load(Ordering::Relaxed);
            let change = service.apply_edit(&edit, req.dry_run)?;
            let mut out = serde_json::to_value(&change)?;
            out["ok"] = json!(true);
            out["walks_before"] = json!(walks);
            Ok(out)
        }
        "app" => service.app_action(&req.action.context("app needs an action")?),
        other => bail!("unknown op {other:?}"),
    }
}

/// Rows are resolved in chunks so a huge result set (`--limit 0` on a broad
/// query) never holds the engine thread for long: app searches and file
/// events interleave between chunks. The response line is written as it is
/// built, and a client that went away stops the work at the next chunk.
const ROW_CHUNK: usize = 4096;

fn search(req: Request, engine: &Engine, out: &mut impl Write) -> Result<()> {
    let sort = match req.sort.as_deref() {
        None => None,
        Some(s) => Some(SortKey::parse(s).with_context(|| format!("unknown sort key {s:?}"))?),
    };
    if let Some(limit) = req.limit.filter(|limit| *limit <= ROW_CHUNK) {
        let page = engine.search_page(req.dir, req.query, req.case_insensitive, sort, req.desc, req.offset, limit)?;
        let s = &engine.status;
        let hits: Vec<_> = page.rows.into_iter().map(|node| Hit::from(Row::from(node))).collect();
        let mut value = json!({"ok": true, "live": true, "total": page.total, "offset": page.offset,
            "search_ms": page.took.as_secs_f64() * 1000.0, "case_insensitive": req.case_insensitive,
            "state": s.state().as_str(), "rebuild_required": s.rebuild_required.load(Ordering::Relaxed),
            "repairing": s.repairing.load(Ordering::Relaxed), "results": hits});
        if let Some(loosened) = page.loosened { value["loosened"] = json!(loosened); }
        serde_json::to_writer(&mut *out, &value)?;
        out.write_all(b"\n")?;
        out.flush()?;
        return Ok(());
    }
    // The rows are read in a second step, and a batch of file events applied between
    // the two makes the result indices stale. Under a steady stream of events that
    // happened to about one search in a thousand, and a caller that did not look at
    // `ok` saw an empty list. So the first chunk is read before anything is written,
    // and the whole search is done again when the index moved in between.
    const ATTEMPTS: usize = 3;
    let mut attempt = 0;
    let (outcome, took, revision, indices, start, end, mut head) = loop {
        attempt += 1;
        let Some((mut outcome, took, revision)) =
            engine.search_versioned(req.dir.clone(), req.query.clone(), req.case_insensitive, false)? else {
            bail!("search was superseded by a newer one");
        };
        let mut indices = outcome.nodes.take().unwrap_or_default();
        if let Some(key) = sort {
            indices = match engine.sort_at(indices, key, req.desc, false, Some(revision))
                .context("index changed during sorting; retry the search") {
                Ok(sorted) => sorted,
                Err(_) if attempt < ATTEMPTS => continue,
                Err(e) => return Err(e),
            };
        } else if req.desc {
            indices.reverse();
        }
        let total = indices.len();
        let start = req.offset.min(total);
        let end = req.limit.map_or(total, |l| start.saturating_add(l).min(total));
        let wanted = (end - start).min(ROW_CHUNK);
        let head = engine.nodes_at(indices[start..start + wanted].to_vec(), Some(revision));
        if head.len() != wanted && attempt < ATTEMPTS { continue; }
        break (outcome, took, revision, indices, start, end, Some((wanted, head)));
    };
    let case_insensitive = req.case_insensitive;
    let total = indices.len();
    // Engine-side search time, as the app's status bar shows it (no queueing or I/O).
    let search_ms = took.as_secs_f64() * 1000.0;
    // The index health travels with the results, so an agent sees when they may be
    // incomplete (the window shows the same warning next to its list).
    let s = &engine.status;
    write!(
        out,
        r#"{{"live":true,"total":{total},"offset":{start},"search_ms":{search_ms:.3},"case_insensitive":{case_insensitive},"state":"{}","rebuild_required":{},"repairing":{}"#,
        s.state().as_str(),
        s.rebuild_required.load(Ordering::Relaxed),
        s.repairing.load(Ordering::Relaxed),
    )?;
    if let Some(loosened) = outcome.loosened {
        out.write_all(b",\"loosened\":")?;
        serde_json::to_writer(&mut *out, &loosened)?;
    }
    out.write_all(b",\"results\":[")?;
    let mut first = true;
    let mut changed = false;
    for chunk in indices[start..end].chunks(ROW_CHUNK) {
        let rows = match head.take() {
            Some((wanted, rows)) => { debug_assert_eq!(wanted, chunk.len()); rows }
            None => engine.nodes_at(chunk.to_vec(), Some(revision)),
        };
        if rows.len() != chunk.len() { changed = true; break; }
        for node in rows {
            if !first {
                out.write_all(b",")?;
            }
            first = false;
            serde_json::to_writer(&mut *out, &Hit::from(Row::from(node)))?;
        }
        out.flush()?;
    }
    if changed { out.write_all(b"],\"ok\":false,\"error\":\"index changed while reading results; retry the search\",\"retryable\":true}\n")?; }
    else { out.write_all(b"],\"ok\":true}\n")?; }
    out.flush()?;
    Ok(())
}

/// `sift dups`: the files of a scope, `{"paths":[…]}` per line, then one object with `ok`.
/// What the settings' `dups_exclude` or the request excludes is left out on the index
/// thread and checked again on every path, because an index slot can be reused between
/// two chunks.
fn files(req: Request, service: &Service, out: &mut impl Write) -> Result<()> {
    let config = service.config();
    let scope = dups::resolve(&req.files.unwrap_or_default(), &config);
    let listing = service.engine.list_files(scope.clone())?;
    let mut reply = if !listing.refused.is_empty() {
        json!({"ok": false, "code": "excluded", "dirs": listing.refused,
               "error": "inside a place sift dups leaves alone (dups_exclude, --exclude, .git, node_modules, an app bundle, caches)"})
    } else if !listing.not_indexed.is_empty() {
        json!({"ok": false, "code": "not_indexed", "dirs": listing.not_indexed,
               "error": "not in the index (outside the index root, or a skipped folder; a link counts as the folder it leads to; see `sift config`)"})
    } else {
        let mut excluded = listing.excluded;
        let mut builtin = listing.builtin;
        for chunk in listing.nodes.chunks(ROW_CHUNK) {
            let mut paths = service.engine.paths(chunk.to_vec())?;
            paths.retain(|path| {
                if scope.excludes(path) {
                    excluded += 1;
                    return false;
                }
                if dups::builtin_skip(path, false) {
                    builtin += 1;
                    return false;
                }
                true
            });
            serde_json::to_writer(&mut *out, &json!({"paths": paths}))?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
        let s = &service.engine.status;
        json!({"ok": true, "root": config.root, "excluded": excluded, "builtin": builtin, "symlinks": listing.symlinks,
               "state": s.state().as_str(), "rebuild_required": s.rebuild_required.load(Ordering::Relaxed),
               "repairing": s.repairing.load(Ordering::Relaxed)})
    };
    reply["live"] = json!(true);
    serde_json::to_writer(&mut *out, &reply)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

/// Sends one request to a running app. `Ok(None)` means no app is listening.
pub fn request(socket: &Path, req: &Request) -> Result<Option<Value>> {
    request_within(socket, req, None)
}

/// The reply did not arrive within the caller's limit (the index may be loading
/// or a full walk may be holding the engine).
#[derive(Debug)]
pub struct TimedOut(pub Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no reply from Sift within {:?} (index loading or rebuilding? see `sift status`)", self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Access was denied, so the client cannot infer whether an app is listening.
#[derive(Debug)]
pub struct SocketBlocked {
    path: PathBuf,
    source: std::io::Error,
}

impl std::fmt::Display for SocketBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "access to Sift socket {} was blocked: {}; retry the same sift command from a process allowed to reach the socket (outside that sandbox or guard)", self.path.display(), self.source)
    }
}

impl std::error::Error for SocketBlocked {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { Some(&self.source) }
}

/// Connects and sends one request; the replies are left to read. `None`: no app listens.
/// The read limit is set before anything is sent: macOS refuses (EINVAL) to change it once
/// the answer is complete and the other end closed.
fn send(socket: &Path, req: &Request, timeout: Option<Duration>) -> Result<Option<UnixStream>> {
    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(1 | 13)) =>
            return Err(SocketBlocked { path: socket.to_owned(), source: e }.into()),
        Err(e) => return Err(e).with_context(|| format!("connect to {}", socket.display())),
    };
    stream.set_read_timeout(timeout)?;
    serde_json::to_writer(&mut stream, req)?;
    stream.write_all(b"\n")?;
    done_writing(&stream)?;
    Ok(Some(stream))
}

/// Closes the sending half. The app may already have answered and closed its end (a
/// search takes milliseconds; a busy machine can hold this process longer than that
/// between the write and here), and macOS then refuses with ENOTCONN although the whole
/// answer is waiting to be read. That is not a failure of the request.
fn done_writing(stream: &UnixStream) -> std::io::Result<()> {
    match stream.shutdown(std::net::Shutdown::Write) {
        Err(e) if e.kind() == std::io::ErrorKind::NotConnected => Ok(()),
        other => other,
    }
}

/// A reply of several lines: each is handed over as it arrives, until one carries `ok`,
/// which is returned. `limit` bounds the whole exchange (then the error is `TimedOut`).
pub fn request_lines(
    socket: &Path,
    req: &Request,
    limit: Option<Duration>,
    mut each: impl FnMut(Value) -> Result<()>,
) -> Result<Option<Value>> {
    let started = std::time::Instant::now();
    let Some(stream) = send(socket, req, limit)? else { return Ok(None) };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        if let Some(limit) = limit {
            let left = limit.checked_sub(started.elapsed()).filter(|left| !left.is_zero()).ok_or(TimedOut(limit))?;
            // Refused only once the whole answer is here (see `send`); reading it cannot block.
            let _ = reader.get_ref().set_read_timeout(Some(left));
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => bail!("Sift stopped answering before it was done"),
            Ok(_) => {}
            Err(e) => match limit.filter(|_| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)) {
                Some(limit) => return Err(TimedOut(limit).into()),
                None => return Err(e.into()),
            },
        }
        let value: Value = serde_json::from_str(&line).context("bad response from Sift")?;
        if value.get("ok").is_some() {
            return Ok(Some(value));
        }
        each(value)?;
    }
}

/// Like `request`, but gives up after `timeout` (then the error is `TimedOut`).
pub fn request_within(socket: &Path, req: &Request, timeout: Option<Duration>) -> Result<Option<Value>> {
    let Some(stream) = send(socket, req, timeout)? else { return Ok(None) };
    let mut line = String::new();
    if let Err(e) = BufReader::new(stream).read_line(&mut line) {
        if let Some(limit) = timeout.filter(|_| matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)) {
            return Err(TimedOut(limit).into());
        }
        return Err(e.into());
    }
    Ok(Some(serde_json::from_str(&line).context("bad response from Sift")?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// The app answered and hung up before the client got to close its sending half:
    /// the answer must still be read, not replaced by "Socket is not connected".
    #[test]
    fn an_answer_that_arrived_before_the_client_finished_sending_is_still_read() {
        let dir = std::env::temp_dir().join(format!("sift-ipc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("early.sock");
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut stream = stream;
            stream.write_all(b"{\"ok\":true}\n").unwrap();
        });
        let mut stream = UnixStream::connect(&path).unwrap();
        stream.write_all(b"{}\n").unwrap();
        server.join().unwrap();
        // The raw call is what macOS refuses here; the request path must not.
        assert_eq!(stream.shutdown(std::net::Shutdown::Write).unwrap_err().kind(), std::io::ErrorKind::NotConnected);
        done_writing(&stream).unwrap();
        let mut answer = String::new();
        BufReader::new(&stream).read_line(&mut answer).unwrap();
        assert_eq!(answer.trim(), "{\"ok\":true}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
