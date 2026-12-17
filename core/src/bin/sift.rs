//! `sift` — command-line access to the same index the Sift app keeps live.
//!
//! The window is for the human, this CLI is for scripts and agents: every
//! command talks to the running app over its local socket, so it goes through
//! the same engine, settings path and locks as the window. `search --offline`
//! reads the saved snapshot when the app is not running. Parsing is strict (an
//! unknown option is an error, `--help` never runs a command) and `config.json`
//! is only read by the commands that need it.
//!
//! The functions of the 配置与更新… window (`config status|export|import|sync|language`,
//! `update check|install`) belong to the app bundle: its preference domain, its version,
//! its release channel. They are answered by the shared command layer inside the app
//! executable (Sources/ProductLifecycle.swift); this CLI hands the words over and
//! brings stdout, stderr and the exit code back unchanged (`lifecycle`).
//!
//! `trash`, `hotkey …`, `login-item …` and `menu-bar …` are things only the app process can do
//! (its permissions, its Carbon registration, its login item, its menu bar icon). They go over the socket as an
//! `app` request and are done by the functions the window's menu and Settings buttons
//! call (Sources/AppActions.swift). `diagnostics` and `feedback` fetch over the same request
//! the documents Settings saves; the file you name is written here.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sift_core::{
    commands::{self, Command, Reserved},
    config::{Config, ConfigEdit, socket_path_in},
    dups::{self, FileScope},
    engine::{SortKey, rebuild_marker},
    ipc::{self, Hit, Request, SocketBlocked, TimedOut},
    offline::Offline,
    service::{bundle_info, has_full_disk_access},
};
use std::{
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const NO_RESULTS: u8 = 1;
const ERROR: u8 = 2;
const NOT_RUNNING: u8 = 3;
const TIMEOUT: u8 = 4;
const BUNDLE_ID: &str = "cyou.tianli.sift";

/// The shared command layer's own help lines for `sift` (AppLifecycleCLI.helpRead and
/// helpWrite in Sources/Shared/AppLifecycleCLI.swift), verbatim. The app's lifecycle
/// self-test looks each of them up in `sift --help`.
macro_rules! lifecycle_reads {
    () => {
        "  config status              「使用 iCloud 记住配置」开关、开关下面那句同步状态、当前可迁移的配置项、App 是否在运行（只读）
  config language            「界面语言」：当前选择、可选值、运行中的 App 要不要重新打开才生效（只读）
  update check               检查更新：当前版本、此渠道最新版本、有没有新版、怎么升级（只读：不改配置、不安装、不记录检查结果；私有渠道读 iCloud Drive 里的发行记录，公开渠道联网读发行记录）"
    };
}
macro_rules! lifecycle_writes {
    () => {
        "  config export -o <file>        导出配置：与窗口「导出配置…」同一份文件；不改设置，只写你指定的那个文件（--force 覆盖；-o - 输出到标准输出，不写文件）
  config import <file> --yes     导入配置：先备份原配置再覆盖，与窗口「导入配置…」相同
  config sync on|off --yes       拨动「使用 iCloud 记住配置」（--dry-run 只看会不会变；用 sift config status 回读）
  config language set system|zh-Hans|en --yes  改「界面语言」（跟随系统/简体中文/English）：与窗口同一处；App 重新打开后生效，命令不重开它（--dry-run 只看会不会变；用 sift config language 回读）
  update install --yes           升级到新版：与窗口「升级到新版…」同一条路——验证发行包与签名、替换当前 App，运行中的先退出、换好再重开；配置保留，替换失败回滚（--dry-run 只看会做什么；用 sift update check 回读）
  update options [--yes]     查看或保存自动检查/下载/安装、间隔、渠道、跳过与延后选项（--dry-run 只预演）"
    };
}

/// `sift --help` is this heading, the USAGE block written from COMMANDS (`commands::usage`),
/// then HELP_BODY and PRODUCT_HELP.
const HELP_HEAD: &str = "\
sift — instant file-name search (CLI for Sift.app, same live index as its window)

USAGE:
";

const HELP_BODY: &str = concat!("\nThe 配置与更新… window as commands, each as `sift <line>` (text, or one JSON object with
--json; the same settings and release channel as the window; `sift help update`):
 read (update check records local check history):
", lifecycle_reads!(), "
 write:
", lifecycle_writes!(), "

READ COMMANDS (change nothing): search, dups, space, status, config, history, hotkey, login-item,
  menu-bar, diagnostics and feedback (both without -o), version, manifest, help, config status,
  config language, index status, shortcuts list, saved list, file info.
  update check only records local check history. `sift status --json` is the read-back after
  any index or settings write and after login-item on|off; `sift hotkey --json` after
  hotkey set|clear; `sift menu-bar --json` after menu-bar on|off; `sift config status --json`
  after config import / config sync; `sift config language --json` after config language set;
  `sift update check --json` after update install.
WRITE COMMANDS: config set (settings; a real change re-indexes from scratch), rescan
  (rebuilds the index), flush (saves the index), start, quit, history clear, trash (moves
  the files you name to the Trash), trash put-back (restores them), hotkey set, hotkey clear, login-item on|off, menu-bar
  on|off, config export (changes no setting, writes only the file you name), config import,
  config sync, config language set (shows when Sift reopens: `sift quit --wait 60`, `sift
  start`), update install (replaces Sift.app with the channel's newer release), update options,
  index pause|resume|cancel|set, shortcuts set|clear, saved add|remove, file rename,
  export (writes only the named destination or stdout), diagnostics -o and feedback -o
  (write only the file you name; nothing is sent anywhere).
No command opens a window, takes focus, asks for a permission or sends keys.

JSON: read commands print text, or one JSON object with --json. The index write commands
(config set, rescan, flush, start, quit), history clear, trash, trash put-back, hotkey set|clear,
login-item on|off, menu-bar on|off, diagnostics -o and feedback -o always print one JSON line
(--json is accepted).
  search      {ok, live, total, offset, search_ms, case_insensitive, rebuild_required,
               state, repairing, results:[{path, kind, size, mtime, ctime}], loosened?:actual_query}
              loosened is present only when a zero-result strict query found rows after expansion
  dups        {ok, command, total, shown, groups:[{hash, size, paths:[{path, mtime, inode,
               links, hard_links?:[path…]}]}], listed, candidates, hashed, bytes_read,
               unreadable, skipped:{excluded, builtin, symlinks, cloud_only, below_min_size,
               hard_links, needs_full_disk_access, changed, vanished, not_regular},
               full_disk_access, min_size, elapsed_ms, live, state, rebuild_required, repairing};
               it lists what is identical and never says what to remove (`sift trash` does)
  space       {ok, command, root, path, kind, allocated, private, files, folders, mtime,
               items:[{name, path, kind, allocated, private, files, …, items?, rest?}], rest,
               skipped:{other_volumes, needs_full_disk_access, unreadable, cloud_only,
               hard_links, vanished}, volume, full_disk_access, elapsed_ms}; private = what
               deleting frees (APFS clones share blocks); `sift help space`
  status      {ok, running, live, state, files, events, walks, rebuild_required, repairing,
               repair_failed, history_losses, history_replays, pending_event_batches,
               last_audit:{at, before, after} (the daily check walk: entries before and
               after; null until one has run),
               unread:{dirs, kept, at, error} (folders a walk could not read where the
               index kept the entries it had; null until it happens),
               root, ignore_paths, include_paths, full_disk_access, login_item, app, pid,
               gui:{case_insensitive, show_folder_scope, hotkey, menu_bar}}; while Sift is not
               running: {ok:true, running:false, exit:3, snapshot, root, …, gui}
  config      {ok, root, ignore_paths, include_paths, dups_exclude, support_dir, source}
  history     {ok, total, items:[query…]}        history clear  {ok, command, cleared}
  trash       {ok, command, count, trashed:[{path, trash_path}]}; when some could not be
               moved: the failure object plus trashed:[…], failed:[{path, error}]
  trash put-back {ok, command, count, restored:[{path, trash_path}]}; on partial failure,
               also failed:[{trash_path, path?, error}], code put_back_failed and exit 1
  hotkey      {ok, command, running, hotkey:{stored, combo, display} | null, registered,
               in_use}; hotkey set and hotkey clear add changed. While Sift is not
               running, hotkey prints {ok:true, running:false, exit:3, hotkey (as stored),
               registered:null, in_use:null}
  login-item  {ok, command, running, login_item (enabled | not_registered |
               requires_approval | not_found), enabled}; on|off add action and changed.
               While Sift is not running: {ok:true, running:false, exit:3, login_item:null}
  menu-bar    {ok, command, running, menu_bar (true | false: the Settings switch), icon_shown};
               on|off add action and changed. While Sift is not running: {ok:true,
               running:false, exit:3, menu_bar (as stored), icon_shown:null}
  diagnostics {ok, command, diagnostics:{…}}; with -o {ok, command, path, bytes}. The fields
               are those of status without root, ignore_paths, include_paths, support_dir,
               plus diagnostic_scope (what is left out, in words)
  feedback    {ok, command, feedback:{description, diagnostics:{…}}}; with -o
               {ok, command, path, bytes}
  version     {ok, cli, app:{version, build, identifier, path}}
  manifest    {ok, command, name, title, version, manifest, commands:[{command, kind (read |
               write), summary, features:[name…], usage?, aliases?}], settings:[],
               features:[{name, command} | {name, human: why it takes a person}]}
  config set  {ok, changed, reindexing, saved, dry_run, config, walks_before}
  rescan      {ok, walks_before}        flush  {ok, written}
  start       {ok, started | already_running, pid, state}        quit  {ok, pid}
  config status  {ok, command, has_settings, sync_enabled, sync_status:{text, at, from
                  (app | record | derived), live}, keys:[…], app_running, problem}
  config export  {ok, command, path, bytes, keys:[…]}
  config import  {ok, command, imported, path, sync_enabled, app_running,
                  sync:{completed, status} (only while iCloud sync is on)}
  config sync    {ok, command, action, changed, sync_enabled, status, app_running,
                  check_with}; with --dry-run {…, dry_run, would_change, sync_enabled}
  config language {ok, command, language (system | zh-Hans | en), choices:[{id, title}],
                  opens_in (zh-Hans | en: shown after the next launch), app_running,
                  app_shows (what a running Sift shows now, else null), needs_reopen
                  (true | false | null when a running Sift did not say)}; set adds action,
                  changed, previous, check_with; with --dry-run action, dry_run, to,
                  would_change
  update check   {ok, command, current:{version, build}, source:{kind, channel},
                  latest:{version, build, …}, update_available, state (update_available |
                  up_to_date | ahead_of_channel), message, upgrade:{in_app, button, how,
                  download_url, command}}
  update install {ok, command, installed, state (installed | up_to_date |
                  ahead_of_channel), message, current, latest, source, app_running}; once
                  installed also previous, backup (null), old_app_cleanup, relaunched;
                  with --dry-run {…, dry_run, would_install:{from, to}, installation,
                  will_quit_app, will_relaunch}
  failure     {\"ok\":false,\"error\":\"reason\",\"exit\":N} on stdout with --json (the reason is
               also on stderr); the process exits with N. The 配置与更新 commands, dups,
               trash, hotkey and login-item add command and code: usage | confirmation_required
               (import, sync, language set, update install, trash without --yes) | file_exists
               (export target exists, no --force) | not_found | import_rejected | export_failed |
               language_not_saved | sync_incomplete | check_incomplete | no_settings | manual_install |
               needs_product_installer | upgrade_failed | app_busy | replace_failed |
               cleanup_failed | trash_failed | put_back_failed | in_use (hotkey set: previous binding retained
               when the replacement is refused) | invalid_shortcut | login_item_failed |
               menu_bar_failed |
               unavailable (a --headless Sift) | app_outdated (the running Sift is older
               than this sift) | excluded | not_indexed (dups: a --dir it may not look into,
               or that is not in the index) | failed | not_running | app_missing | app_failed | timeout
               config language, menu-bar, diagnostics and feedback give error as an object
               instead of text, next to the same command, code and exit:
               {\"ok\":false,\"error\":{\"code\",\"message\"},…}
Whether Sift runs: key on the exit code (3) or `running`, not on `ok` (`status`
still reports the saved index with ok:true, running:false, exit:3).
Socket permission/sandbox denial instead returns {ok:false, code:socket_blocked,
exit:2, error:reason}, with no running field; start does not relaunch. Retry the
same command from a process allowed to reach the socket (outside that sandbox or guard).

EXIT CODES:
  0  ok / results found (update install with nothing newer: 0, installed false; dups
     without any identical files: 0, total 0)
  1  no results (search); for the 配置与更新 commands, trash, hotkey set, login-item,
     menu-bar, diagnostics and feedback: the operation did not complete (code says why: not_found, import_rejected,
     sync_incomplete, upgrade_failed, trash_failed, in_use, …); dups: app_outdated
  2  error: unknown command or option, bad value, invalid settings, refused action,
     a missing --yes or --force
  3  Sift.app is not running
  4  timed out (--wait, --timeout; a 配置与更新 command that did not end in 60 s,
     update install in 720 s)

WINDOW ONLY / 仅在窗口中 (a person at the window; no command on purpose):
  Open (⌘O, ↩, double-click), Open With…, Show in Finder (⌘R, ⌘↩), Quick Look (Space),
    Share… (⌃⇧⌘S, the system share picker): they put a file on screen for the person;
    `sift search` gives the paths
  Copy (⌘C, file objects on the clipboard) and dragging results into other apps
  Selecting rows (↑ ↓, click, multiple selection); commands take paths from `sift search`
  Find / Focus Search Field (⌘F, ⌘L, Tab) and the Edit menu's text editing in the fields
  Search Window (⌘0), Esc, Close Window, Minimize, Zoom, Hide Sift / Hide Others / Show All,
    Open Sift in the menu bar icon's menu, and showing or hiding the window with the global
    shortcut
  The Help page (User Guide and Shortcuts): text to read in the window; `sift help search`
    has the query syntax
  Show Support Folder: it opens Finder; `sift status` support_dir is the path
  Resizing the window, column widths and order
  Settings… (⌘,) and 配置与更新… as windows (打开「配置与更新…」窗口); their values are
    `sift config`, `sift status`, `sift config status`
  Recording the global shortcut: a real key press (`sift hotkey set` takes a named
    combination instead; the stored one is `sift hotkey` and status gui.hotkey)
  Grant Full Disk Access… / Full Disk Access…: only a person can grant it in System
    Settings; `sift status` reports full_disk_access

SIFT_SUPPORT_DIR points the app and the CLI at another index/settings folder
(tests, side-by-side runs); the default is ~/Library/Application Support/cyou.tianli.sift.
SIFT_PREFS_DOMAIN points the CLI's read of the window's preferences (status gui,
history) at another defaults domain or plist path (tests).");

const PRODUCT_HELP: &str = "\
Sift 运行、快捷键和常用搜索（窗口与 CLI 共用业务）
  sift index [status|pause|resume|cancel] [--json]
  sift index set [--auto-repair on|off] [--auto-save on|off]
  sift shortcuts list [--json]
  sift shortcuts set <action> <combo> [--scope app|global]
  sift shortcuts clear <action|all|defaults>
  sift saved list [--json]
  sift saved add <name> <query> [--dir <folder>] [--case]
  sift saved remove <name>
  sift file info <path> [--json]
  sift file rename <path> <new-name> --yes
  sift export <query> [-o <file>] [--format json|csv|paths] [--force]
动作输出一行 JSON。index/shortcuts/saved/file 需要 App 在运行（退出 3）。
export 只读同一搜索引擎；默认 50 条，--limit 0 全部，可 --offline、--dir、--sort、--desc。
export -o 不覆盖已有文件，除非 --force；路径必须由用户显式指定。\n";

const TRASH_HELP: &str = "\
sift trash <path...> --yes [--timeout SECS]
sift trash put-back <trash_path...> --yes [--timeout SECS]

Moves the named files or folders to the Trash, like File › Move to Trash (⌘⌫) on the
selected results: the running Sift does it with the same call (NSWorkspace recycle), so
Finder's Put Back restores them and Sift's own permissions apply (Full Disk Access).
The window asks in a dialog; the command asks for --yes. Paths come from `sift search`
(or anywhere); a relative path is resolved where the command was typed, and a symlink
is moved itself, not what it points to. An open search in the window is run again.

  --yes             Required. Without it nothing is moved (exit 2, confirmation_required)
  --timeout <SECS>  Give up waiting for Sift after SECS (default 120; exit 4)
  --json            Accepted; the output is always one JSON line

Refused before anything is moved (nothing is sent to Sift): a path that does not exist
(exit 1, not_found, with missing:[…]), the filesystem root and your home folder (exit 2).
Prints {\"ok\":true,\"command\":\"trash\",\"count\":N,\"trashed\":[{\"path\",\"trash_path\"}]}. When
the system could not move some of them, exit 1 with code trash_failed, the ones that did
move in trashed and the rest in failed:[{path, error}]. Read back with `sift search`
(the index follows within moments) or by looking at the path.

Put-back takes the trash_path values from Sift's move. The running Sift checks its local
record and the file's identity, then restores each to its original name without replacing
anything already there. Missing records, missing files and occupied names are reported
per item. Successful rows are in restored; remaining rows are in failed (exit 1).

EXIT: 0 all moved, 1 not_found / trash_failed, 2 error or missing --yes, 3 app not
running (`sift start`), 4 timeout";

const HOTKEY_HELP: &str = "\
sift hotkey [--json]
sift hotkey set <combo|cardinal>
sift hotkey clear

The system-wide shortcut that shows or hides Sift from any app (Settings › Show/hide
Sift from any app). Off by default. The running Sift holds the registration, so all
three need it (exit 3 otherwise; `sift hotkey` then still prints the stored one).

`sift hotkey` prints what Settings shows: the stored combination, whether Sift has it
registered, and in_use, the window's orange note. If the replacement is occupied,
the previous stored combination and registration are retained.

`sift hotkey set <combo>` does what recording a combination in Settings does: registers
it before saving. <combo> is modifiers and a key joined by +, as `sift hotkey`
and status gui.hotkey print it: cmd+shift+space, option+ctrl+k, cmd+keycode96 (a key
without a name here, by its virtual key code). Modifiers: cmd, option, ctrl, shift, typed
in any order (they are printed in that one); at least one, and not shift alone. `cardinal`
is the Settings button Use ⇧⌘Space (as in Cardinal). The stored form
<keyCode>:<modifierFlags> is accepted too.
When the system refuses the replacement, the previous shortcut stays active and stored;
the command fails: exit 1, code in_use, with the same fields.

`sift hotkey clear` is the Clear button: the combination is unregistered and forgotten.

An open Settings window follows both. set and clear always print one JSON line:
{ok, command, running, hotkey:{stored, combo, display} | null, registered, in_use, changed}.
The shortcut travels with `sift config export` / import and the iCloud copy.

EXIT: 0 ok, 1 in_use (set), 2 error (invalid_shortcut; unavailable on a --headless Sift),
3 app not running, 4 timeout";

const LOGIN_ITEM_HELP: &str = "\
sift login-item [--json]
sift login-item on|off

Settings › Open Sift at login. The running Sift registers itself with macOS
(SMAppService), exactly as the checkbox does, so it needs the running app (exit 3
otherwise). Without on|off it prints the current state, which `sift status` also
reports as login_item: enabled | not_registered | requires_approval (macOS wants the
owner to allow it in System Settings › General › Login Items) | not_found.

on|off always print one JSON line: {ok, command, running, action, login_item, enabled,
changed}. Asking for the state it already has changes nothing (changed false) and
registers nothing. macOS may show its own \"login item added\" notice when it is turned on.
An open Settings window follows. This setting stays on this Mac (not exported or synced).

EXIT: 0 ok, 1 login_item_failed (macOS refused; the reason is in error), 2 error
(unavailable on a --headless Sift), 3 app not running, 4 timeout";

const MENU_BAR_HELP: &str = "\
sift menu-bar [--json]
sift menu-bar on|off

Settings › Show in Menu Bar. The running Sift stores the choice and puts its menu bar icon
up or takes it down, exactly as the switch does, so on|off need the running app (exit 3
otherwise; `sift start`). Without on|off it prints menu_bar, what the switch shows, and
icon_shown, whether this Sift has the icon in the menu bar right now; while Sift is not
running it prints the stored choice (exit 3). `sift status` reports it too (gui.menu_bar).

on|off always print one JSON line: {ok, command, running, action, menu_bar, icon_shown,
changed}. Asking for what it already is changes nothing (changed false). An open Settings
window follows. Without the icon Sift keeps running: its window comes back with the global
shortcut or by opening Sift.app again. This setting stays on this Mac (not exported or synced).

EXIT: 0 ok, 1 menu_bar_failed (the choice could not be stored) / app_outdated, 2 usage /
unavailable (a --headless Sift) / socket_blocked, 3 app not running, 4 timeout. A failure is
{\"ok\":false,\"command\",\"code\",\"error\":{\"code\",\"message\"},\"exit\"} with --json.";

const DIAGNOSTICS_HELP: &str = "\
sift diagnostics [-o <file> [--force]] [--json]
sift feedback --description <text> [-o <file> [--force]] [--json]

`sift diagnostics` is Settings › Export Diagnostics…: what `sift status` reports without the
search scope (root, ignore_paths, include_paths), the support folder and the search history,
plus diagnostic_scope, which says in words what is left out. `sift feedback` is Help › Report
an Issue…: {description, diagnostics}, your note and those same diagnostics. The running Sift
makes both documents with the function its own save panels use, so they need the running app
(exit 3 otherwise; `sift start`). Nothing is sent anywhere; sharing the file is up to you.

Without -o the document is printed and nothing is written; with --json it comes as
{ok, command, diagnostics} or {ok, command, feedback}.

  -o <FILE>              Write it there, whole or not at all (a relative path counts from where
                         the command was typed). Prints one JSON line {ok, command, path, bytes}
      --force            Replace the file if it exists (otherwise exit 2, file_exists)
      --description <T>  feedback: what you did, what you expected and what happened (required)

EXIT: 0 ok, 1 export_failed (the file could not be written) / app_outdated / failed, 2 usage /
file_exists / socket_blocked, 3 app not running, 4 timeout. A failure is {\"ok\":false,
\"command\",\"code\",\"error\":{\"code\",\"message\"},\"exit\"} with --json; the reason is also on stderr.";

const SEARCH_HELP: &str = "\
sift search <query...> [options]        (alias: sift s)

Searches the running app's live index through the same engine as the window.
Without the app, --offline reads the saved snapshot instead; that loads the whole
index for every call (about 10–40 s and 0.5–0.7 GB for ~9M entries) and misses
changes made since the last save.

OPTIONS:
      --dir <query>     Only inside folders matching this query; the window uses one query field
  -i, --ignore-case     Case-insensitive (the window's default)
      --match-case      Case-sensitive (the CLI's default; the JSON echoes the mode)
  -n, --limit <N>       Max results (default 50, 0 = all)
      --offset <N>      Skip the first N results
      --sort <key>      name | path | size | mtime | ctime (window: ⌘1–⌘5). The window starts
                        size and dates descending; here add --desc
      --desc            Reverse order
      --json            One object: ok, live, total, offset, search_ms, case_insensitive,
                        rebuild_required, (live) state, repairing, (offline) snapshot,
                        results[{path, kind, size, mtime, ctime}], loosened?:actual_query
                        loosened reports the actual expanded query only when it found results
      --offline         Read the saved index (no running app needed)
      --timeout <SECS>  Give up after SECS (exit 4) instead of waiting while the index
                        loads or a full rebuild holds it
  --                    Everything after is query text (for a query starting with -)

Query syntax (Cardinal): words AND together, `a|b` OR, `!x` NOT, `ext:pdf`, `*.rs`,
`\"exact phrase\"`, `parent:/path`, `size:>1mb`, `dm:today`, `regex:…`. A pasted real
path with spaces or brackets is searched as one phrase.

Loose folder words: a query that finds nothing as written is tried again with folder
names allowed anywhere above the file. `docs/ report`, `docs report` and `docs/report`
then all find names containing `report` at any depth under a folder whose name contains
`docs`. A query that finds something as written is never widened; filters, `!x`,
wildcards, quotes and groups stay literal, and so do words under 3 letters (2 for CJK).

EXIT: 0 results, 1 no results, 2 error, 3 app not running (use --offline), 4 timeout";

const DUPS_HELP: &str = "\
sift dups [options]

Files whose contents are identical, largest first. The running app's live index names the
files; this command looks at their sizes and reads the ones that share a size: first the
first and last 64 KiB, then, where those match too, the whole file (SHA-256). It writes
nothing: no file, no cache, no access time, and reports facts only. It does not say which
copy to remove; `sift trash <path...> --yes` moves the ones you name to the Trash.

OPTIONS:
      --dir <folder>      Only inside this folder (repeatable; default: the whole index).
                          A symlink counts as the folder it leads to
      --exclude <path>    Leave this folder or file out (repeatable), on top of dups_exclude;
                          a symlink counts as what it leads to
      --ext <ext[,ext]>   Only these extensions, e.g. --ext pdf,docx (repeatable, any case)
      --min-size <size>   Smallest file, e.g. 500000, 64k, 1mb (units as in `size:`; default
                          1 byte, so empty files are never listed)
  -n, --limit <N>         Max groups printed (default 50, 0 = all); total counts all of them
      --json              One object: ok, command, total, shown,
                          groups[{hash, size, paths[{path, mtime, inode, links, hard_links?}]}],
                          and the counts below
      --timeout <SECS>    Give up after SECS (exit 4, no partial groups)

Over a whole disk this reads a lot (minutes); --dir and --min-size make it quick. A run of
more than five seconds reports its progress on stderr. Ctrl-C ends it; nothing is left.

SYMLINKS: a --dir that is a symlink (or leads through one) is the real folder behind it, and
that folder's files are listed under their real paths. The rules below then apply to the
real folder: refused when it lies in dups_exclude, --exclude or an always skipped place (code
excluded), an error when it is not in the index (code not_indexed), and a link that leads
nowhere is a usage error. --exclude and dups_exclude leave out the real folder or file too.
Symlinks met below a folder are never followed (skipped.symlinks).

NEVER OPENED:
  - dups_exclude, a list in the settings (`sift config`, `sift config set --dups-exclude-add`):
    cut out while the index is read, so nothing below it is named, opened or hashed. --dir
    inside it is refused (code excluded). The list stays on this Mac; names stay searchable.
  - .git, node_modules, the inside of app bundles, Library/Caches and
    Library/Containers/*/Data/tmp (skipped.builtin)
  - symlinks and folders; files that are only in the cloud (skipped.cloud_only: this command
    cannot start a download); what the index does not hold
  - without Full Disk Access for the program it runs in (full_disk_access false): the folders
    macOS asks about (Desktop, Documents, Downloads, iCloud Drive, other apps' data, other
    volumes, photo libraries), counted in skipped.needs_full_disk_access. It never causes
    that question; files it may not read are counted in unreadable.

Hard links to one inode are one copy: links says how many names the inode has on the disk,
hard_links lists the other ones found here. A file that changes while it is read is left
out (skipped.changed). Files on one Mac that share disk blocks (clones) are still listed.

When the index is incomplete (rebuild_required) or changes while it is listed, files can be
missing from the answer; run it again.

EXIT: 0 done (also with total 0), 1 app_outdated, 2 error (usage: a wrong argument, or a --dir
that does not exist or is no folder; excluded; not_indexed), 3 app not running (`sift start`),
4 timeout. These words are the code in the --json failure object, next to command.";

const SPACE_HELP: &str = "\
sift space [PATH] [options]

How much each folder takes on the disk and how much deleting it would give back, largest
first. PATH defaults to / (the Data volume: Users, Applications, Library, opt, private …;
the read-only system volume is not walked). It reads folder entries only, never file
contents, and does not use the index: folders the index skips (Library/Caches …) are
measured too, and Sift.app need not run. It writes nothing and reports facts only.

COLUMNS:
  SIZE   allocated blocks. A file with several hard links is counted once.
  FREES  APFS private size: the blocks no other file shares. A clone (cp -c, a Finder
         duplicate, many build tools) shares its blocks with its twin, so deleting one of
         the two frees nothing while the other stays. For a folder it is the sum of its
         files; two clones of each other inside the same folder are both counted as
         shared, so deleting the whole folder can free more than FREES, never less.
         Volumes that do not report it (exFAT, network) show FREES = SIZE.
  FILES  files below (hard links once).

OPTIONS:
      --depth <N>         Levels listed below PATH (default 1; the totals always cover
                          everything below)
  -n, --top <N>           Largest items per level (default 20, 0 = all); the others, and
                          every item under 1 MiB, are summed in one (N smaller items) row
      --json              One object (see below)
      --timeout <SECS>    Give up after SECS (exit 4, no partial answer)

It stays on PATH's volume (mount points inside are counted in skipped.other_volumes, not
entered), never follows symlinks, cannot make the system download a cloud-only file, does
not change access times, and runs below the person's work (QoS utility, at most 8 threads).
Without Full Disk Access for the program it runs in, the folders macOS asks about
(Desktop, Documents, Downloads, other apps' data …) are left alone and counted in
skipped.needs_full_disk_access; their sizes are then missing. Folders it may not read
(system folders without root) are counted in skipped.unreadable. A whole disk takes
seconds to a few minutes; a run of more than five seconds reports progress on stderr.

The Space window (Window › Space…) shows the same walk, one folder at a time.

JSON: {ok, command, root, name, path, real_path?, kind, allocated, private, files, folders,
mtime, items:[{name, path, real_path?, kind (folder | file), allocated, private, files,
folders?, mtime, unreadable?, items?, rest?}], rest:{count, allocated, private, files},
skipped:{other_volumes, needs_full_disk_access, unreadable, cloud_only, hard_links,
vanished}, volume:{mount, format, total, available}, full_disk_access, keep, depth, top,
elapsed_ms}. Sizes are bytes; path is how / shows it, real_path the folder on the Data
volume when that differs.

EXIT: 0 done, 2 error (usage; not_found, not_folder), 4 timeout. These words are the code
in the --json failure object ({ok:false, command, code, error:{code, message}, exit}).";

const STATUS_HELP: &str = "\
sift status [--json]

Running app: index state (starting | loading | scanning | updating | ready |
rebuild_required | stopped), entries, file events, completed full walks
(walks, last_walk), rebuild/repair flags, snapshot writes, the live settings,
Full Disk Access as Sift itself sees it, the login item, the app version/build,
and the window's preferences (gui: match case default, legacy scope flag, global hotkey,
Show in Menu Bar).
The legacy show_folder_scope flag is retained for configuration compatibility;
the window always has one query field.

App not running: the saved snapshot (path, bytes, mtime), the rebuild marker,
the settings in config.json and the window's preferences, with ok:true (the report
worked), running:false and exit:3 (also the exit code). Key on `running`.

EXIT: 0 running, 2 error (e.g. invalid config.json while the app is down), 3 not running";

const CONFIG_HELP: &str = "\
sift config [--json]
sift config set <changes> [--dry-run] [--wait SECS]
sift config status | export -o <file> | import <file> --yes | sync on|off --yes
sift config language [set system|zh-Hans|en --yes]
                                   (the 配置与更新… window: `sift help update`)

`sift config` prints what Settings shows: the index root, skipped folders
(ignore_paths) and folders still indexed inside skipped ones (include_paths); and
dups_exclude, what `sift dups` leaves alone (not in the window).

`sift config set` changes them through the running app, exactly like Settings ›
Save & Re-index. A real change re-indexes from scratch: every search, in the window
and here, waits until that walk finishes (minutes for a whole disk, with temporary
CPU and memory use). An edit that changes nothing only rewrites config.json
(changed: false, no re-index). Prints {ok, changed, reindexing, saved, dry_run,
config, walks_before}.

CHANGES (repeatable except --root; ~ allowed, relative paths are rejected):
  --root <PATH>            Index root (an existing folder)
  --ignore-add <PATH>      Skip a folder
  --ignore-remove <PATH>   Stop skipping a folder
  --include-add <PATH>     Still index a folder inside a skipped one
  --include-remove <PATH>  Remove such a folder
  --dups-exclude-add <PATH>     Never list, open or hash this in `sift dups` (no re-index)
  --dups-exclude-remove <PATH>  Let `sift dups` look into it again (no re-index)
  --defaults               Start from the default settings (keeps dups_exclude)
OPTIONS:
  --dry-run                Show the normalized result without saving (works without the app)
  --wait <SECS>            After a change, wait until the new index is ready (exit 4 on timeout)
  --json                   Accepted; the output is always one JSON line

Needs the running app (exit 3 otherwise): writing config.json behind its back would
leave the saved index unreadable for --offline until a rebuild.";

const RESCAN_HELP: &str = "\
sift rescan [--wait SECS]

Rebuilds the whole index from disk, like Search › Re-index Everything (⇧⌘R). Every
search waits until the walk finishes (minutes for ~9M entries, temporary CPU and
memory). Without --wait it returns at once with {\"ok\":true,\"walks_before\":N}; the
rebuild is done when `sift status --json` shows walks > N and state ready.

  --wait <SECS>   Wait for the rebuilt index to be ready (exit 4 on timeout)
  --json          Accepted; the output is always one JSON line

EXIT: 0 ok, 2 error, 3 app not running, 4 timeout";

const FLUSH_HELP: &str = "\
sift flush [--timeout SECS]

Saves unsaved index changes now (the app otherwise saves after a minute idle, at
most hourly, and on quit). Prints {\"ok\":true,\"written\":true|false}. Refused (exit 2)
while the index needs rebuilding, so the last good snapshot is kept.

  --timeout <SECS>  Give up after SECS (exit 4) if a rebuild holds the index
  --json            Accepted; the output is always one JSON line";

const START_HELP: &str = "\
sift start [--wait SECS] [--headless] [--app PATH] [--log PATH] [--dry-run]

Starts Sift in the background so live commands work:
  open -g -j <Sift.app> --args --background   (no window, never takes focus)
Does nothing when Sift already answers. Refuses when a Sift process runs without
answering, because relaunching it would bring its window forward, and when
config.json is invalid (the app would fall back to indexing the whole disk with
default settings; `sift status` shows the error). With SIFT_SUPPORT_DIR set,
starts a separate instance for that folder.

  --wait <SECS>   Wait until the index answers searches (state ready or
                  rebuild_required); exit 4 on timeout
  --headless      Run the app executable itself with --headless: no Dock icon, window,
                  global hotkey or preference writes (tests, private support dirs)
  --app <PATH>    Sift.app to start (default: the bundle this CLI ships in)
  --log <PATH>    With --headless: append the app's log here (default: discarded)
  --dry-run       Print what would run; start nothing
  --json          Accepted; the output is always one JSON line";

const QUIT_HELP: &str = "\
sift quit [--wait SECS] [--force]

Quits the running app the way ⌘Q does: it saves unsaved index changes and exits.
Live search stops until Sift runs again (`sift start`). Prints {\"ok\":true,\"pid\":N};
when nothing is running, {\"ok\":true,\"running\":false}.

While a full re-index runs (state scanning: `sift rescan`, a `config set` change, the
first index) quitting cancels it: nothing new is saved, the last snapshot is kept and
the next start begins with the index marked for rebuilding. So quit refuses (exit 2)
in that state unless --force is given (⌘Q in the window does not ask; it cancels
the walk the same way).

A running Sift older than this CLI (build 7 or earlier, no quit command) is sent
SIGTERM instead, which it also handles like ⌘Q; the output then has \"via\":\"SIGTERM\".

  --wait <SECS>   Wait until the process has exited (the final save can take up to 30 s);
                  exit 4 on timeout
  --force         Quit even while a full re-index runs (it is cancelled, see above)
  --json          Accepted; the output is always one JSON line";

const HISTORY_HELP: &str = "\
sift history [--json] [--limit N]
sift history clear --yes

The window's recent searches (Search › Recent Searches, ⌘Y, and ↑/↓ in the search
field), newest first. The window records a query when ↩ commits it or a result is
opened or revealed, keeps the newest 50 and shows 20 in its menu. Searches from this
CLI are never recorded. Reads the saved preference; works whether or not Sift runs.

  -n, --limit <N>   At most N entries (default and 0: all)
      --json        {ok, total, items:[query…]} (total counts all saved entries)

`sift history clear --yes` removes them all, like Clear Recent Searches at the end of
the ⌘Y menu (there is no undo; without --yes nothing is removed, exit 2). The saved
preference is cleared and a running Sift is told to drop the copy its window holds, so
its next search does not store the old list again. Works whether or not Sift runs.
Prints {\"ok\":true,\"command\":\"history clear\",\"cleared\":N} (N entries were saved);
read back with `sift history --json`.

EXIT: 0 ok (an empty history too), 2 error (clear without --yes: code
confirmation_required)";

const VERSION_HELP: &str = "\
sift version [--json]        (also: sift --version, sift -V)

Prints the CLI version and the version/build of the Sift.app it ships in.";

const MANIFEST_HELP: &str = "\
sift manifest [--json]

Prints this command line as data: every command with its words, whether it reads or
writes, its one-line summary and the window features it stands for, then the window
features that have no command and why. It is written from the table the commands are
dispatched from (COMMANDS in the source), so it cannot fall behind them. Reads only the
app bundle's version; works whether or not Sift runs.

  {ok, command, name, title, version, manifest (the format, 1), commands:[{command, kind
   (read | write: some form of it changes something), summary, features:[name…], usage?,
   aliases?}], settings:[], features:[{name, command} | {name, human: why it takes a
   person at the window}]}

`features` has one entry per thing the windows can do: the command that does it, or the
reason there is none. Indented JSON, or one line with --json.";

const LIFECYCLE_HELP: &str = concat!("\
sift config status [--json]
sift config export -o <file.json> [--force] [--json]
sift config import <file.json> --yes [--json]
sift config sync on|off --yes [--dry-run] [--json]
sift config language [--json]
sift config language set system|zh-Hans|en --yes [--dry-run] [--json]
sift update check [--json]
sift update install --yes [--dry-run] [--json]
sift update options [--auto-check on|off] [--auto-download on|off] [--auto-install on|off]
  [--interval 1..720] [--channel <name>] [--skip <version/build|clear>] [--remind 0..720] [--yes|--dry-run] [--json]

The functions of the 配置与更新… window (Sift menu), on the same settings, the same
release channel and the same installer as the window. Sift.app's own executable does
the work (it opens no window and no index); a running Sift follows the change.
 read (update check records local check history):
", lifecycle_reads!(), "
 write:
", lifecycle_writes!(), "

What travels with an export, an import and the iCloud copy: the global shortcut, the
Match Case default, legacy scope flag (the window always has one query field),
action shortcuts, sort order, named searches,
update options, the index root, skipped/still-included folders and automatic repair/save.
Recent searches,
the window layout, Open Sift at login and Full Disk Access stay on this Mac.

`config import … --yes` and `config sync on --yes` can rewrite config.json (an import
does; the first iCloud sync takes over what another Mac saved). Like `config set` they
need the running app (exit 3 otherwise; `sift start`): it re-indexes with the new
settings, and a config.json changed behind its back would leave the saved index
unreadable for --offline until a rebuild. `config sync off`, `config status`,
`config export`, `config language …` and `update check` work whether or not Sift runs.

`config language` is the App language row at the top of Settings: the choice kept for Sift
alone (macOS applies it at the next launch), what Sift opens in with it, and whether a
running Sift has to reopen first. `config language set … --yes` saves it through the row's
own function and nothing else is written; an open Settings window follows. It never reopens
Sift; the row's Reopen Now is `sift quit --wait 60` and `sift start`.

`update check` reads Sift's release record over HTTPS: latest.json on the public GitHub
Releases of zengtianli/sift-app (Info.plist AppUpdateFeedURL; `source` names it). A build
without that key reads its private channel in iCloud Drive instead. Nothing is downloaded or
installed; `upgrade.command` and `upgrade.how` say how to upgrade.

`update install --yes` is the window's 升级到新版…: the same lookup, then the release
package and its signature are verified, a running Sift is asked to quit (it saves its
index), Sift.app is replaced, the old one goes to the Trash, and Sift is opened again if
it was running. Settings and the index are kept; a failed replacement is rolled back.
With nothing newer in the channel it does nothing (exit 0, installed false). --dry-run
only says what it would do. It can take minutes (exit 4 after 720 s). Where the window's
button is 下载新版… (this install location or channel cannot be replaced by a command)
it fails with manual_install and gives the package address.

`config status` also carries sync_status, the sentence under the window's switch: from
app (the running Sift shows it right now, live true), record (Sift is not running: what
the last sync left, at says when) or derived (no usable record: the window's initial
sentence for the switch).

Output: Chinese text like the window, or with --json one JSON object on one line:
  config status  {ok, command, has_settings, sync_enabled, sync_status:{text, at, from, live},
                 keys:[…], app_running, problem}
  config export  {ok, command, path, bytes, keys:[…]}
  config import  {ok, command, imported, path, sync_enabled, app_running, sync:{completed, status}}
  config sync    {ok, command, action, changed, sync_enabled, status, app_running, check_with}
                 --dry-run: {…, dry_run, would_change, sync_enabled}, nothing is changed
  config language {ok, command, language, choices:[{id, title}], opens_in, app_running,
                 app_shows, needs_reopen}; set: action, changed, previous, check_with;
                 set --dry-run: action, dry_run, to, would_change, nothing is changed
  update check   {ok, command, current, source, latest, update_available, state, message, upgrade}
  update install {ok, command, installed, state, message, current, latest, source, app_running};
                 installed: previous, backup (null), old_app_cleanup, relaunched;
                 --dry-run: dry_run, would_install:{from, to}, installation, will_quit_app, will_relaunch
  failure        {\"ok\":false,\"command\":…,\"code\":…,\"error\":\"reason\",\"exit\":N}; the reason
                 is also on stderr. config language: error is {\"code\",\"message\"}, the
                 other fields are the same

EXIT and code:
  0  ok
  1  the operation did not complete: not_found (no such file) · import_rejected (the
     import was refused, the settings are kept) · export_failed · language_not_saved (the
     choice did not reach the disk and is as before) · sync_incomplete (the
     switch is on, the first sync did not finish) · check_incomplete (no release record
     was read) · no_settings · manual_install (this channel or install location cannot be
     replaced by a command; the package address is given) · needs_product_installer ·
     upgrade_failed (download or verification failed, the current app is untouched) ·
     app_busy (the running Sift did not quit, nothing was replaced) · replace_failed (not
     replaced; the old app is kept or was put back) · cleanup_failed (the new version is
     verified, the old bundle could not be cleared away and is kept) · failed ·
     app_missing / app_failed (Sift.app's executable could not be run or was killed)
  2  usage (wrong arguments) · confirmation_required (import, sync, language set, update
     install without --yes) · file_exists (the export target exists; add --force)
  3  not_running (config import, config sync on: start Sift first)
  4  timeout (no answer within 60 s, update install 720 s; read `sift config status` or
     `sift update check` before trying again)");

/// A failure with its own exit code (anything else exits 2).
#[derive(Debug)]
struct Exit {
    code: u8,
    message: String,
}

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Exit {}

fn fail(code: u8, message: impl Into<String>) -> anyhow::Error {
    Exit { code, message: message.into() }.into()
}

fn not_running(hint: &str) -> anyhow::Error {
    fail(NOT_RUNNING, format!("Sift.app is not running{hint}"))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let as_json = args.iter().take_while(|a| *a != "--").any(|a| a == "--json")
        || args.first().is_some_and(|s| ["index","shortcuts","saved","file","export"].contains(&s.as_str()));
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            let code = match (e.downcast_ref::<Exit>(), e.downcast_ref::<TimedOut>()) {
                (Some(exit), _) => exit.code,
                (None, Some(_)) => TIMEOUT,
                _ => ERROR,
            };
            if as_json {
                let mut out = json!({"ok": false, "error": format!("{e:#}"), "exit": code});
                if e.downcast_ref::<SocketBlocked>().is_some() {
                    out["code"] = json!("socket_blocked");
                }
                if code == NOT_RUNNING {
                    out["running"] = json!(false);
                }
                println!("{out}");
            }
            eprintln!("sift: {e:#}");
            ExitCode::from(code)
        }
    }
}

// ── the commands, declared once ─────────────────────────────────────────────

/// Every command of `sift`. Which function a command line goes to, `sift help <command>`,
/// the USAGE block of `sift --help` and `sift manifest --json` are all read from these rows
/// (sift_core::commands), and the component's feature registration is generated from the
/// manifest. A new command is its function and one row here; `features` names what it does
/// in the windows, in the words the registration uses.
///
/// The functions get the command line after the row's words, as before the table existed
/// (`history clear` and the 配置与更新 commands take all of it). The rows from `search` to
/// `help` are in the order of the USAGE block; the rest are documented further down the
/// top-level help (the 配置与更新 lines come from the shared layer, PRODUCT_HELP has the last
/// group). READ COMMANDS and WRITE COMMANDS there are prose, because several commands read
/// in one form and write in another; tests/cli.rs checks every row is named in the right one.
const COMMANDS: &[Command] = &[
    Command::read("search", "Search file and folder names (alias: s)", |a| search(&a[1..]))
        .aliases(&["s"])
        .usage("<query...> [options]")
        .help(SEARCH_HELP)
        .topics(&["s"])
        .features(&[
            "搜索文件名或路径（单一搜索框，键入即搜）",
            "文件夹条件（统一查询语法、兼容旧常用搜索）",
            "零结果时放宽文件夹查询（JSON loosened 返回实际查询，状态栏同步提示）",
            "Match Case（搜索菜单、Aa 按钮）",
            "Sort by Name / Folder / Size / Date Modified / Date Created（⌘1–⌘5、点列头）",
            "结果列表（Name、Folder、Size、Modified、Created 列）",
            "状态栏的结果数与耗时",
            "Copy Path（⇧⌘C）",
            "Copy Name（⌃⇧⌘N）",
            "类型、修改时间、大小筛选",
        ]),
    // Only a command, the window has no such item: the live index gives the candidates, the
    // command compares size, head and tail, then SHA-256 of the whole file; it writes nothing.
    Command::read("dups", "Files with identical contents (reads them; writes nothing)", |a| dups(&a[1..]))
        .usage("[--dir <folder>]...")
        .help(DUPS_HELP)
        .features(&["找内容完全相同的文件（只有命令）"]),
    // The Space window runs the same walk (sift_core::space) through the C ABI.
    Command::read("space", "How much each folder takes and frees if deleted (reads folders only)", |a| space(&a[1..]))
        .usage("[PATH] [--depth N] [--top N]")
        .help(SPACE_HELP)
        .features(&["空间…（各文件夹占用多少、删了能腾多少，克隆与硬链接分开算）"]),
    Command::read("status", "Index state, settings, permissions, app version", |a| status(&a[1..]))
        .usage("[--json]")
        .help(STATUS_HELP)
        .features(&[
            "状态栏的索引状态与文件数",
            // EPERM/EACCES on the socket: exit 2, code socket_blocked; not taken for "not running".
            "本地 socket 被出口闸或权限拒绝（socket_blocked；outside-guard 接续）",
            "完全磁盘访问是否已授权（未授权时状态栏出现按钮）",
            "全局快捷键当前值",
            "Open Sift at login（当前是否勾选）",
            "菜单栏图标菜单的状态行",
        ]),
    Command::read("config", "Settings: index root, skipped and included folders", |a| config(&a[1..]))
        .usage("[--json]")
        .help(CONFIG_HELP)
        .features(&["Index root", "Skip these folders", "But still include (inside skipped folders)"]),
    Command::write("config set", "Change settings like Settings › Save & Re-index", |a| config_set(&a[2..]))
        .usage("<changes>")
        .help(CONFIG_HELP)
        .features(&["查重排除列表 dups_exclude（只有命令；本机设置，不随导出与 iCloud 迁移）", "Save & Re-index"]),
    Command::read("history", "The window's recent searches (⌘Y), newest first", |a| history(&a[1..]))
        .usage("[--json]")
        .help(HISTORY_HELP)
        .features(&["Recent Searches（⌘Y、历史按钮、搜索框里 ↑ ↓）"]),
    Command::write("history clear", "Clear them (the ⌘Y menu's Clear Recent Searches)", history_clear)
        .usage("--yes")
        .help(HISTORY_HELP)
        .features(&["Clear Recent Searches"]),
    // trash, hotkey, login-item, menu-bar, diagnostics and feedback go over the socket to the
    // running app, which does them with the functions its menus and Settings buttons call.
    Command::write("trash", "Move to Trash (⌘⌫) for the files or folders you name", |a| trash(&a[1..]))
        .usage("<path...> --yes")
        .help(TRASH_HELP)
        .features(&["Move to Trash（⌘⌫）"]),
    Command::write("trash put-back", "Restore items Sift moved to the Trash to their original locations", |a| trash_put_back(&a[2..]))
        .usage("<trash_path...> --yes")
        .help(TRASH_HELP)
        .features(&["Put Back（撤销移到废纸篓，⌘Z）"]),
    Command::read("hotkey", "The global shortcut: stored, registered, in use or not", |a| hotkey(&a[1..]))
        .usage("[--json]")
        .help(HOTKEY_HELP)
        .features(&["全局快捷键被占用提示（In use by another app）"]),
    Command::write("hotkey set", "Set it (cardinal = ⇧⌘Space, the Settings preset button)", |a| hotkey_set(&a[2..]))
        .usage("<combo|cardinal>")
        .help(HOTKEY_HELP)
        .features(&["Use ⇧⌘Space (as in Cardinal)"]),
    Command::write("hotkey clear", "Remove it (the Settings Clear button)", |a| hotkey_clear(&a[2..]))
        .usage("")
        .help(HOTKEY_HELP)
        .features(&["Clear（清除全局快捷键）"]),
    Command::write("login-item", "Open Sift at login: show it, turn it on or off", |a| login_item(&a[1..]))
        .usage("[on|off]")
        .help(LOGIN_ITEM_HELP)
        .topics(&["login-item on", "login-item off"])
        .features(&["Open Sift at login（勾选与取消）"]),
    Command::write("menu-bar", "Show in Menu Bar: show it, put the icon up or take it down", |a| menu_bar(&a[1..]))
        .usage("[on|off]")
        .help(MENU_BAR_HELP)
        .topics(&["menu-bar on", "menu-bar off"])
        .features(&["Show in Menu Bar（当前是否显示）", "Show in Menu Bar（打开与关闭，菜单栏图标随之出现或去掉）"]),
    Command::read("diagnostics", "Export Diagnostics…: index state without scope or history", |a| diagnostics("diagnostics", &a[1..]))
        .usage("[-o <file>]")
        .help(DIAGNOSTICS_HELP)
        .features(&["Export Diagnostics…（General 与 Help 页，导出脱敏诊断 JSON）"]),
    Command::read("feedback", "Report an Issue…: your note and the diagnostics; not sent", |a| diagnostics("feedback", &a[1..]))
        .usage("--description <text> [-o <file>]")
        .help(DIAGNOSTICS_HELP)
        .features(&["Report an Issue…（问题描述连同脱敏诊断存成文件，不发送）"]),
    Command::write("rescan", "Rebuild the index from disk (like ⇧⌘R)", |a| rescan(&a[1..]))
        .usage("[--wait SECS]")
        .help(RESCAN_HELP)
        .features(&["Re-index Everything（⇧⌘R）"]),
    Command::write("flush", "Save unsaved index changes now", |a| flush(&a[1..])).usage("").help(FLUSH_HELP),
    Command::write("start", "Start Sift in the background (no window, no focus)", |a| start(&a[1..]))
        .usage("[--wait SECS]")
        .help(START_HELP)
        .features(&["界面语言改后「立即重新打开」（sift quit --wait 60 退出后由它重开）"]),
    Command::write("quit", "Quit Sift the way ⌘Q does (saves the index)", |a| quit(&a[1..]))
        .usage("[--wait SECS] [--force]")
        .help(QUIT_HELP)
        .features(&["Quit Sift（⌘Q）", "菜单栏图标菜单的 Quit Sift"]),
    Command::read("version", "CLI and Sift.app version/build (also --version, -V)", |a| version(&a[1..]))
        .aliases(&["-V", "--version"])
        .usage("[--json]")
        .help(VERSION_HELP)
        .features(&["About Sift（版本与构建号）"]),
    Command::read("manifest", "Commands, read or write, and window features as JSON", |a| manifest(&a[1..]))
        .usage("[--json]")
        .help(MANIFEST_HELP),
    // No help text of its own: `sift help help` is an unknown topic, as it always was.
    Command::read("help", "Options of one command (or: sift <command> --help)", help)
        .aliases(&["-h", "--help"])
        .usage("<command>")
        .features(&["帮助页的查询语法（Search Syntax）"]),
    // The 配置与更新… window (the shared lifecycle window): the shared command layer inside
    // the app executable does these, `lifecycle` hands the whole command line over. The
    // language row at the top of Settings belongs to the same layer.
    Command::read("config status", "The iCloud sync switch, the sentence under it, the settings that travel", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["iCloud 同步状态那句话（开关下方）"]),
    Command::read("config language", "App language: the choice, the choices, whether Sift has to reopen", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["界面语言（当前选择、可选值、要不要重新打开）"]),
    Command::write("config language set", "Choose the app language (system, zh-Hans, en)", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["选择界面语言（跟随系统 / 简体中文 / English）"]),
    Command::write("config export", "Export the settings to the file you name", lifecycle).help(LIFECYCLE_HELP).features(&["导出配置…"]),
    Command::write("config import", "Import settings from a file (the old ones are backed up)", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["导入配置…"]),
    Command::write("config sync", "Turn remembering the settings in iCloud on or off", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["使用 iCloud 记住配置"]),
    // Anything else after `update` also goes to the shared layer, which says what is wrong with it.
    Command::write("update", "The update commands of the 配置与更新… window: check, install, options", lifecycle).help(LIFECYCLE_HELP),
    Command::read("update check", "Look for a newer release: versions, release notes, how to upgrade", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["检查更新（菜单的「检查更新…」与窗口按钮）", "更新内容…（发行说明与发布时间，latest.notes、latest.published_at）"]),
    Command::write("update install", "Upgrade to the newer release, like the window's button", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["升级到新版…"]),
    Command::write("update options", "Automatic check, download and install, interval, channel, skip, remind", lifecycle)
        .help(LIFECYCLE_HELP)
        .features(&["自动检查、下载、安装、间隔、渠道、跳过和延后"]),
    // Run-time control, shortcuts, saved searches, one file, exporting results (PRODUCT_HELP).
    Command::write("index", "Indexing: status, pause, resume, cancel, automatic repair and save", |a| index_control(&a[1..]))
        .help(PRODUCT_HELP)
        .features(&["暂停、恢复、取消遍历与自动修复/保存开关", "菜单栏图标菜单的 Pause Indexing / Resume Indexing"]),
    Command::write("shortcuts", "Action shortcuts: list, set, clear, restore the defaults", |a| product_action("shortcuts", &a[1..]))
        .help(PRODUCT_HELP)
        .features(&["各操作快捷键、作用范围、清除与恢复默认"]),
    Command::write("saved", "Saved searches: list, add, remove", |a| product_action("saved", &a[1..]))
        .help(PRODUCT_HELP)
        .features(&["常用搜索与搜索历史管理"]),
    Command::write("file", "One file: info, rename (with --yes)", |a| product_action("file", &a[1..]))
        .help(PRODUCT_HELP)
        .features(&["文件信息与确认重命名"]),
    Command::write("export", "Write a query's results as JSON, CSV or a list of paths", |a| export_results(&a[1..]))
        .help(PRODUCT_HELP)
        .features(&["导出当前结果为 JSON、CSV 或路径清单"]),
];

/// What the windows can do that has no command on purpose, and why: each one is in the
/// WINDOW ONLY section of `sift --help`. Nothing is missing (no command still to be written).
const WINDOW_ONLY: &[Reserved] = &[
    // The search window.
    Reserved::human("Grant Full Disk Access…（状态栏按钮，打开系统设置）", "系统设置里的授权只能真人做；是否已授权看 sift status 的 full_disk_access"),
    Reserved::human("选中结果行（↑ ↓、点击、多选）", "只在窗口里有意义；命令直接用 sift search 给出的路径"),
    Reserved::human("Open（⌘O、↩、双击，用默认应用打开）", "把文件交给默认应用显示给本人，只在屏幕上有意义；路径由 sift search 给出"),
    Reserved::human("Show in Finder（⌘R、⌘↩）", "在访达中显示，只在窗口里有意义；路径由 sift search 给出"),
    Reserved::human("Quick Look（空格）", "预览面板只在窗口里有意义"),
    Reserved::human("Copy（⌘C，把文件对象放进剪贴板）", "剪贴板里的文件对象只在本人随后粘贴时有意义，命令不动本人的剪贴板"),
    Reserved::human("把结果拖到其他 App", "拖放要真人做"),
    Reserved::human("Find / Focus Search Field（⌘F、⌘L、Tab）", "窗口内的输入焦点，只在窗口里有意义"),
    Reserved::human("Edit 菜单的 Undo、Redo、Cut、Paste、Select All（搜索框里编辑文字）", "窗口里的文字编辑；命令直接带查询词"),
    Reserved::human("Search Window（⌘0）、Esc 隐藏、Close Window、Minimize、全局快捷键呼出与隐藏", "显示与收起窗口，只在窗口里有意义；sift start 后台启动不出窗口"),
    Reserved::human("Hide Sift / Hide Others / Show All", "系统的隐藏与显示，只在窗口里有意义"),
    Reserved::human("调整窗口大小、列宽与列顺序", "窗口布局，只在窗口里有意义"),
    Reserved::human("用其他应用打开", "选择应用后打开文件仅在屏幕上有意义；命令返回可交给系统应用的路径"),
    Reserved::human("Share…（⌃⇧⌘S，系统共享面板：隔空投送、邮件、微信…）", "在面板里选共享方式、收件人要真人做；路径由 sift search 给出"),
    Reserved::human("Zoom（窗口缩放）", "窗口布局，只在窗口里有意义"),
    // The Settings window and its Help page.
    Reserved::human("Settings…（⌘,，打开设置窗）", "打开窗口本身只在窗口里有意义；里面的值用 sift config、sift status 读，sift config set 改"),
    Reserved::human("Show/hide Sift from any app（点按钮后录制全局快捷键）", "要真人按键"),
    Reserved::human("Full Disk Access…（设置窗按钮，打开系统设置）", "系统设置里的授权只能真人做；是否已授权看 sift status 的 full_disk_access"),
    Reserved::human("打开帮助页（User Guide and Shortcuts）与页上其余说明文字", "打开帮助页、读说明，只在窗口里有意义；各命令的说明在 sift help"),
    Reserved::human("Show Support Folder（在访达中显示支持目录）", "在访达中显示，只在窗口里有意义；路径是 sift status 的 support_dir"),
    // The 配置与更新… window and the menu bar icon's menu.
    Reserved::human("配置与更新…（打开窗口，标题行显示版本）", "打开窗口本身只在窗口里有意义；版本见 sift version"),
    Reserved::human("菜单栏图标菜单的 Open Sift", "把窗口显示给本人，只在窗口里有意义；sift start 后台启动不出窗口"),
    Reserved::human("菜单栏图标菜单的 Settings…", "打开窗口本身只在窗口里有意义；里面的值用 sift config、sift status 读"),
];

fn run(args: &[String]) -> Result<u8> {
    if args.is_empty() {
        return show_help(None);
    }
    match commands::find(COMMANDS, args) {
        Some(command) => (command.run)(args),
        None => bail!("unknown command {:?} (see `sift --help`)", args[0]),
    }
}

/// `sift help config set` works unquoted, like `sift config set --help`; `-h` and `--help`
/// print the top-level help whatever follows them.
fn help(args: &[String]) -> Result<u8> {
    match args {
        [first, topic @ ..] if first == "help" && !topic.is_empty() => show_help(Some(&topic.join(" "))),
        _ => show_help(None),
    }
}

fn show_help(topic: Option<&str>) -> Result<u8> {
    let Some(topic) = topic else {
        println!("{HELP_HEAD}{}{HELP_BODY}\n{PRODUCT_HELP}", commands::usage(COMMANDS, "sift"));
        return Ok(0);
    };
    match commands::help(COMMANDS, topic) {
        Some(text) => println!("{text}"),
        None => bail!("no help for {topic:?} (see `sift --help`)"),
    }
    Ok(0)
}

/// `sift manifest`: the table above as data (see MANIFEST_HELP).
fn manifest(args: &[String]) -> Result<u8> {
    let Some(p) = parse("manifest", args, &["--json"], &[], false)? else {
        return show_help(Some("manifest"));
    };
    let app = std::env::current_exe().ok().and_then(|exe| bundle_info(&exe));
    let version = match app.as_ref().map(|app| (app.version.as_deref(), app.build.as_deref())) {
        Some((Some(version), Some(build))) => format!("{version} ({build})"),
        _ => env!("CARGO_PKG_VERSION").to_owned(),
    };
    let mut out = commands::manifest(COMMANDS, WINDOW_ONLY, "sift", "Sift", &version);
    out["ok"] = json!(true);
    out["command"] = json!("manifest");
    if p.has("--json") {
        print_line(&out)?;
    } else {
        println!("{}", serde_json::to_string_pretty(&out)?);
    }
    Ok(0)
}

// ── argument parsing ────────────────────────────────────────────────────────

#[derive(Default)]
struct Parsed {
    /// Options in command-line order, so the last of two conflicting ones wins.
    opts: Vec<(String, Option<String>)>,
    words: Vec<String>,
}

impl Parsed {
    fn has(&self, name: &str) -> bool {
        self.opts.iter().any(|(n, _)| n == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.opts.iter().rev().find(|(n, _)| n == name).and_then(|(_, v)| v.as_deref())
    }

    fn values(&self, name: &str) -> Vec<PathBuf> {
        self.opts.iter().filter(|(n, _)| n == name).filter_map(|(_, v)| v.as_ref().map(PathBuf::from)).collect()
    }

    fn secs(&self, name: &str) -> Result<Option<Duration>> {
        self.value(name).map(|v| parse_secs(name, v)).transpose()
    }
}

fn parse_secs(name: &str, value: &str) -> Result<Duration> {
    let secs: f64 = value.parse().with_context(|| format!("{name} expects seconds, got {value:?}"))?;
    if !(secs.is_finite() && secs > 0.0) {
        bail!("{name} expects a positive number of seconds");
    }
    Ok(Duration::from_secs_f64(secs))
}

/// Strict parsing: `-h`/`--help` anywhere before `--` asks for help (`None`), an
/// unknown option is an error, `--name=value` works for options with a value, and
/// words are only accepted where the command takes them.
fn parse(cmd: &str, args: &[String], flags: &[&str], valued: &[&str], takes_words: bool) -> Result<Option<Parsed>> {
    let mut parsed = Parsed::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "--" {
            let rest: Vec<String> = it.by_ref().cloned().collect();
            if !takes_words && !rest.is_empty() {
                bail!("`sift {cmd}` takes no arguments (see `sift {cmd} --help`)");
            }
            parsed.words.extend(rest);
            break;
        }
        if arg == "-h" || arg == "--help" {
            return Ok(None);
        }
        if arg.len() > 1 && arg.starts_with('-') {
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if name.starts_with("--") => (name, Some(value.to_owned())),
                _ => (arg.as_str(), None),
            };
            if flags.contains(&name) {
                if inline.is_some() {
                    bail!("{name} takes no value");
                }
                parsed.opts.push((name.to_owned(), None));
            } else if valued.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => it.next().cloned().with_context(|| format!("{name} needs a value"))?,
                };
                parsed.opts.push((name.to_owned(), Some(value)));
            } else {
                let hint = if takes_words { "; put a query that starts with - after --" } else { "" };
                bail!("unknown option {arg:?} for `sift {cmd}` (see `sift {cmd} --help`{hint})");
            }
        } else if takes_words {
            parsed.words.push(arg.clone());
        } else {
            bail!("unexpected argument {arg:?} for `sift {cmd}` (see `sift {cmd} --help`)");
        }
    }
    Ok(Some(parsed))
}

// ── shared helpers ──────────────────────────────────────────────────────────

fn support_dir() -> PathBuf {
    Config::default_support_dir()
}

fn custom_support_dir() -> bool {
    std::env::var_os("SIFT_SUPPORT_DIR").is_some_and(|d| !d.is_empty())
}

/// One request to the running app; `None` when no app is listening.
fn live(op: &str, timeout: Option<Duration>) -> Result<Option<Value>> {
    live_request(&Request { op: op.into(), ..Default::default() }, timeout)
}

fn live_request(req: &Request, timeout: Option<Duration>) -> Result<Option<Value>> {
    ipc::request_within(&socket_path_in(&support_dir()), req, timeout)
}

fn ensure_ok(v: &Value) -> Result<()> {
    if v["ok"] != json!(true) {
        bail!("{}", v["error"].as_str().unwrap_or("Sift reported a failure"));
    }
    Ok(())
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn mtime_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

/// The saved index on disk (what `--offline` and the next launch read).
fn snapshot_info(config: &Config) -> Value {
    let path = config.db_path();
    match std::fs::metadata(&path) {
        Ok(meta) => json!({"path": path, "bytes": meta.len(), "mtime": mtime_secs(&meta)}),
        Err(_) => Value::Null,
    }
}

fn marker_state(config: &Config) -> (bool, String) {
    let marker = rebuild_marker(config);
    match std::fs::read_to_string(&marker) {
        Ok(text) => (true, text.trim().to_owned()),
        Err(_) => (marker.exists(), String::new()),
    }
}

fn ago(secs: u64) -> String {
    let d = unix_now().saturating_sub(secs);
    match d {
        0..60 => format!("{d} s ago"),
        60..3600 => format!("{} min ago", d / 60),
        3600..172_800 => format!("{:.1} h ago", d as f64 / 3600.0),
        _ => format!("{} days ago", d / 86_400),
    }
}

fn print_line(v: &Value) -> Result<()> {
    println!("{}", serde_json::to_string(v)?);
    Ok(())
}

/// Polls status until `done` holds; exit 4 on timeout. `absent_ok` keeps polling while
/// no app answers (it is still launching); otherwise a vanished app is exit 3 at once.
fn wait_status(limit: Duration, what: &str, absent_ok: bool, done: impl Fn(&Value) -> bool) -> Result<Value> {
    let started = Instant::now();
    loop {
        match live("status", Some(Duration::from_secs(10))) {
            Ok(Some(status)) if done(&status) => return Ok(status),
            Ok(Some(status)) if started.elapsed() >= limit => {
                return Err(fail(TIMEOUT, format!(
                    "{what} not reached within {:.1} s (state {})",
                    limit.as_secs_f64(),
                    status["state"].as_str().unwrap_or("?")
                )));
            }
            Ok(None) if !absent_ok => return Err(not_running(&format!(" (it stopped before {what})"))),
            Ok(None) if started.elapsed() >= limit => {
                return Err(fail(TIMEOUT, format!("{what} not reached within {:.1} s (Sift is not answering)", limit.as_secs_f64())));
            }
            Ok(_) => {}
            Err(e) if e.downcast_ref::<TimedOut>().is_some() && started.elapsed() < limit => {}
            Err(e) => return Err(e),
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Waits for the full walk a rescan or settings change started (`walks` passes
/// `before`) and for the new index to be ready.
fn wait_rebuilt(before: &Value, limit: Duration) -> Result<Value> {
    let Some(before) = before.as_u64() else {
        bail!("the running Sift is older than this CLI (no walk counter); quit and reopen it to use --wait");
    };
    let started = Instant::now();
    let mut status = wait_status(limit, "rebuilt index ready", false, |s| {
        s["walks"].as_u64().is_some_and(|w| w > before) && s["state"] == "ready"
    })?;
    status["waited_s"] = json!((started.elapsed().as_secs_f64() * 10.0).round() / 10.0);
    Ok(status)
}

// ── search ──────────────────────────────────────────────────────────────────

fn search(args: &[String]) -> Result<u8> {
    let Some(p) = parse(
        "search",
        args,
        &["-i", "--ignore-case", "--match-case", "--desc", "--json", "--offline"],
        &["--dir", "-n", "--limit", "--offset", "--sort", "--timeout"],
        true,
    )?
    else {
        return show_help(Some("search"));
    };
    let mut req = Request { op: "search".into(), limit: Some(50), ..Default::default() };
    for (name, value) in &p.opts {
        let value = value.as_deref().unwrap_or_default();
        match name.as_str() {
            "--dir" => req.dir = Some(value.to_owned()),
            "-i" | "--ignore-case" => req.case_insensitive = true,
            "--match-case" => req.case_insensitive = false,
            "-n" | "--limit" => {
                let n: usize = value.parse().with_context(|| format!("{name} expects a number, got {value:?}"))?;
                req.limit = (n > 0).then_some(n);
            }
            "--offset" => req.offset = value.parse().with_context(|| format!("--offset expects a number, got {value:?}"))?,
            "--sort" => {
                SortKey::parse(value).with_context(|| format!("unknown sort key {value:?} (name, path, size, mtime, ctime)"))?;
                req.sort = Some(value.to_owned());
            }
            "--desc" => req.desc = true,
            _ => {}
        }
    }
    if !p.words.is_empty() {
        req.query = Some(p.words.join(" "));
    }
    if req.query.as_deref().is_none_or(|q| q.trim().is_empty()) && req.dir.as_deref().is_none_or(|d| d.trim().is_empty()) {
        bail!("search needs a query (see `sift search --help`)");
    }
    let as_json = p.has("--json");

    let response = if p.has("--offline") {
        offline_search(&req)?
    } else {
        match live_request(&req, p.secs("--timeout")?)? {
            Some(v) => v,
            None => return Err(not_running("; use --offline to read the saved index")),
        }
    };
    ensure_ok(&response)?;
    let total = response["total"].as_u64().unwrap_or(0);
    if as_json {
        print_line(&response)?;
    } else {
        for hit in response["results"].as_array().into_iter().flatten() {
            println!("{}", hit["path"].as_str().unwrap_or_default());
        }
        let shown = response["results"].as_array().map_or(0, Vec::len) as u64;
        if shown < total {
            eprintln!("… {shown} of {total} results (use --limit 0 for all)");
        }
        if response["rebuild_required"] == json!(true) {
            eprintln!("sift: note: the index is incomplete (lost file events; rebuild pending), so results may miss files");
        }
        if let Some(mtime) = response["snapshot"]["mtime"].as_u64() {
            eprintln!("sift: offline: saved index from {}", ago(mtime));
        }
    }
    Ok(if total == 0 { NO_RESULTS } else { 0 })
}

fn index_control(args: &[String]) -> Result<u8> {
    let Some(p) = parse("index", args, &["--json"], &["--auto-repair", "--auto-save"], true)? else { return show_help(Some("index")); };
    if p.words.len() > 1 { bail!("index expects one action"); }
    let action = p.words.first().map(String::as_str).unwrap_or("status");
    if !["status", "pause", "resume", "cancel", "set"].contains(&action) { bail!("unknown index action {action:?}"); }
    if action != "set" && !p.opts.iter().all(|(k,_)| k == "--json") { bail!("runtime options require index set"); }
    let mut body = json!({"action": action});
    for (flag, key) in [("--auto-repair", "auto_repair"), ("--auto-save", "auto_snapshot")] {
        if let Some(v) = p.value(flag) { body[key] = json!(match v { "on" => true, "off" => false, _ => bail!("{flag} expects on or off") }); }
    }
    let req = Request { op: "control".into(), action: Some(body), ..Default::default() };
    let v = live_request(&req, None)?.ok_or_else(|| not_running(""))?;
    ensure_ok(&v)?; print_line(&v)?; Ok(0)
}

fn product_action(verb: &str, args: &[String]) -> Result<u8> {
    let Some(p) = parse(verb, args, &["--json", "--yes", "--case"], &["--scope", "--dir"], true)? else { println!("{PRODUCT_HELP}"); return Ok(0); };
    let words: Vec<_> = p.words.iter().map(String::as_str).collect();
    let mut action = match (verb, words.as_slice()) {
        ("shortcuts", [] | ["list"]) => json!({"action":"shortcuts"}),
        ("shortcuts", ["set", id, _]) => json!({"action":"shortcut_set","id":id,"scope":p.value("--scope").unwrap_or("app")}),
        ("shortcuts", ["clear", id]) => json!({"action":"shortcut_clear","id":id}),
        ("saved", [] | ["list"]) => json!({"action":"saved"}),
        ("saved", ["add", name, query]) => json!({"action":"saved_add","name":name,"query":query,"dir":p.value("--dir").unwrap_or(""),"case_insensitive":!p.has("--case")}),
        ("saved", ["remove", name]) => json!({"action":"saved_remove","name":name}),
        ("file", ["info", path]) => json!({"action":"file_info","path":path}),
        ("file", ["rename", path, name]) if p.has("--yes") => json!({"action":"file_rename","path":path,"name":name,"confirmed":true}),
        _ => bail!("invalid {verb} arguments; see sift {verb} --help"),
    };
    if p.value("--scope").is_some() && action["action"] != "shortcut_set" { bail!("--scope is only for shortcuts set"); }
    if (p.value("--dir").is_some() || p.has("--case")) && action["action"] != "saved_add" { bail!("--dir/--case are only for saved add"); }
    if p.has("--yes") && action["action"] != "file_rename" { bail!("--yes is only for file rename"); }
    if action["action"] == "file_info" || action["action"] == "file_rename" {
        action["path"] = serde_json::to_value(typed_path(action["path"].as_str().unwrap_or(""))?)?;
    }
    if action["action"] == "shortcut_set" {
        let scope = action["scope"].as_str().unwrap_or("");
        if !["app","global"].contains(&scope) { bail!("scope expects app or global"); }
        let combo = prefs::parse_combo(words[2]).map_err(|e| fail(ERROR, e))?;
        action["stored"] = json!(combo);
    }
    match ask_app(verb, action, Duration::from_secs(20), true)? {
        AppReply::Done(v) => { print_line(&v)?; Ok(0) },
        AppReply::NotRunning => app_not_running(verb, p.has("--json")),
        AppReply::Failed(code) => Ok(code),
    }
}

/// Writes a file the caller named, whole or not at all: built next to it, then renamed over it
/// (`force`) or linked in, which fails when something is already there.
fn write_named_file(destination: &std::path::Path, bytes: &[u8], force: bool) -> std::io::Result<()> {
    use std::io::Write;
    let parent = destination.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let temporary = parent.join(format!(".sift-export-{}-{nanos}", std::process::id()));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if force { std::fs::rename(&temporary, destination) } else { std::fs::hard_link(&temporary, destination) }
    })();
    let _ = std::fs::remove_file(&temporary);
    result
}

fn export_results(args: &[String]) -> Result<u8> {
    let Some(p) = parse("export", args, &["--json", "--force", "--offline", "--desc", "-i"], &["-o", "--format", "--limit", "--dir", "--sort"], true)? else { return show_help(Some("export")); };
    let format = p.value("--format").unwrap_or("json");
    if !["json", "csv", "paths"].contains(&format) { bail!("format expects json, csv or paths"); }
    if p.words.is_empty() { bail!("export needs a query"); }
    let limit = p.value("--limit").unwrap_or("50").parse::<usize>().context("--limit expects a number")?;
    if let Some(sort) = p.value("--sort") { SortKey::parse(sort).context("invalid sort")?; }
    let req = Request { op: "search".into(), query: Some(p.words.join(" ")), dir: p.value("--dir").map(str::to_owned),
        limit: (limit != 0).then_some(limit), sort: p.value("--sort").map(str::to_owned), desc: p.has("--desc"), case_insensitive: p.has("-i"), ..Default::default() };
    let v = if p.has("--offline") { offline_search(&req)? } else { live_request(&req, None)?.ok_or_else(|| not_running(""))? };
    ensure_ok(&v)?;
    let rows = v["results"].as_array().context("missing results")?;
    let text = match format {
        "paths" => rows.iter().map(|r| format!("{}\n", r["path"].as_str().unwrap_or(""))).collect::<String>(),
        "csv" => {
            let mut out = String::from("path,kind,size,modified,created\r\n");
            for r in rows {
                let values = ["path","kind","size","mtime","ctime"].map(|k| {
                    let v = if let Some(s) = r[k].as_str() { s.to_owned() } else if r[k].is_null() { String::new() } else { r[k].to_string() };
                    format!("\"{}\"", v.replace('"', "\"\""))
                });
                out.push_str(&values.join(","));out.push_str("\r\n");
            }
            out
        },
        _ => serde_json::to_string_pretty(&v)? + "\n",
    };
    if let Some(path) = p.value("-o") {
        let written = write_named_file(std::path::Path::new(path), text.as_bytes(), p.has("--force"));
        if p.has("--force") { written?; }
        else { written.context("export destination exists or cannot be created; use --force only to replace it")?; }
        print_line(&json!({"ok":true,"path":path,"format":format,"exported":rows.len(),"total":v["total"]}))?;
    } else { print!("{text}"); }
    Ok(0)
}

// ── dups ────────────────────────────────────────────────────────────────────

/// A size in bytes, with the units of the query's `size:` filter (1k = 1024).
fn parse_size(text: &str) -> Result<u64> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let power = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 0,
        "k" | "kb" | "kib" => 1,
        "m" | "mb" | "mib" => 2,
        "g" | "gb" | "gib" => 3,
        "t" | "tb" | "tib" => 4,
        _ => bail!("unknown size unit in {text:?} (b, k, m, g, t)"),
    };
    let number: f64 = number.parse().with_context(|| format!("--min-size expects a size such as 500000, 64k or 1mb, got {text:?}"))?;
    let bytes = number * 1024f64.powi(power);
    if !(bytes.is_finite() && bytes >= 1.0 && bytes < (1u64 << 60) as f64) {
        bail!("--min-size must be at least 1 byte (empty files are never listed)");
    }
    Ok(bytes as u64)
}

/// A folder or file named on the command line, absolute; `~/` also when the shell left it.
fn named_path(word: &str) -> Result<PathBuf> {
    if word.is_empty() {
        bail!("got an empty path");
    }
    match (word.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Ok(PathBuf::from(home).join(rest)),
        _ => typed_path(word),
    }
}

/// What `sift dups` was asked for.
struct DupsArgs {
    scope: FileScope,
    min_size: u64,
    max_groups: usize,
    limit: Option<Duration>,
    exclude_not_found: Vec<PathBuf>,
}

/// `None`: help was asked for. Every error here is one of usage.
fn dups_args(args: &[String]) -> Result<Option<DupsArgs>> {
    let Some(p) = parse("dups", args, &["--json"], &["--dir", "--exclude", "--ext", "--min-size", "-n", "--limit", "--timeout"], false)? else {
        return Ok(None);
    };
    let limit = p.secs("--timeout")?;
    let mut scope = FileScope::default();
    let (mut min_size, mut max_groups) = (1u64, 50usize);
    let mut exclude_not_found: Vec<PathBuf> = Vec::new();
    for (name, value) in &p.opts {
        let value = value.as_deref().unwrap_or_default();
        match name.as_str() {
            "--dir" => {
                let dir = named_path(value)?;
                match std::fs::metadata(&dir) {
                    Ok(meta) if !meta.is_dir() => bail!("--dir {} is not a folder", dir.display()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!("--dir {} does not exist", dir.display()),
                    _ => scope.dirs.push(dir),
                }
            }
            "--exclude" => {
                let path = named_path(value)?;
                // A link that leads nowhere leaves nothing out either.
                if matches!(std::fs::metadata(&path), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
                    eprintln!("sift: note: --exclude {} does not exist", path.display());
                    exclude_not_found.push(path.clone());
                }
                scope.exclude.push(path);
            }
            "--ext" => {
                for ext in value.split(',') {
                    let ext = ext.trim().trim_start_matches('.');
                    if ext.is_empty() || ext.contains(['/', '.', '*']) {
                        bail!("--ext expects extensions such as pdf,docx, got {value:?}");
                    }
                    scope.ext.push(ext.to_owned());
                }
            }
            "--min-size" => min_size = parse_size(value)?,
            "-n" | "--limit" => {
                max_groups = value.parse().with_context(|| format!("{name} expects a number, got {value:?}"))?;
                if max_groups == 0 {
                    max_groups = usize::MAX;
                }
            }
            _ => {}
        }
    }
    Ok(Some(DupsArgs { scope, min_size, max_groups, limit, exclude_not_found }))
}

fn dups(args: &[String]) -> Result<u8> {
    let started = Instant::now();
    let as_json = args.iter().take_while(|a| *a != "--").any(|a| a == "--json");
    let DupsArgs { scope, min_size, max_groups, limit, exclude_not_found } = match dups_args(args) {
        Ok(Some(asked)) => asked,
        Ok(None) => return show_help(Some("dups")),
        Err(e) => return action_failure("dups", as_json, ERROR, "usage", &format!("{e:#}"), json!({})),
    };
    dups::quiet_io()?;
    let full_disk_access = has_full_disk_access();
    let progress = std::sync::Arc::new(dups::Progress::default());
    let options = dups::Options {
        min_size,
        deadline: limit.map(|limit| started + limit),
        full_disk_access,
    };
    let mut scan = dups::Scan::new(options, &progress)?;
    report_progress(std::sync::Arc::downgrade(&progress));

    let timed_out = |progress: &dups::Progress| {
        use std::sync::atomic::Ordering::Relaxed;
        let (listed, bytes) = (progress.listed.load(Relaxed), progress.bytes_read.load(Relaxed));
        let message = format!(
            "not done within {:.1} s ({listed} files listed, {bytes} bytes read); allow more time or narrow it with --dir or --min-size",
            limit.unwrap_or_default().as_secs_f64()
        );
        action_failure("dups", as_json, TIMEOUT, "timeout", &message, json!({"listed": listed, "bytes_read": bytes}))
    };
    let req = Request { op: "files".into(), files: Some(scope), ..Default::default() };
    let reply = ipc::request_lines(&socket_path_in(&support_dir()), &req, limit, |line| {
        let paths: Vec<String> = serde_json::from_value(line["paths"].clone()).context("bad response from Sift")?;
        scan.add(&paths);
        Ok(())
    });
    let end = match reply {
        Ok(Some(end)) => end,
        Ok(None) => {
            return action_failure("dups", as_json, NOT_RUNNING, "not_running",
                "Sift.app is not running; start it first (`sift start`): the live index names the files", json!({}));
        }
        Err(e) if e.downcast_ref::<TimedOut>().is_some() => return timed_out(&progress),
        Err(e) => return Err(e),
    };
    if end["ok"] != json!(true) {
        let message = end["error"].as_str().unwrap_or("Sift reported a failure").to_owned();
        if message.starts_with("unknown op") {
            return action_failure("dups", as_json, 1, "app_outdated",
                "the running Sift is older than this sift command (it cannot list files for dups): \
                 quit and reopen it (`sift quit --wait 60`, `sift start`)", json!({}));
        }
        let dirs: Vec<&str> = end["dirs"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let message = if dirs.is_empty() { message } else { format!("{}: {message}", dirs.join(", ")) };
        return action_failure("dups", as_json, ERROR, end["code"].as_str().unwrap_or("failed"), &message, json!({"dirs": end["dirs"]}));
    }
    // An index root that is reached through a symlink puts that link into every path.
    scan.real_paths = end["root"].as_str().map(std::path::Path::new).is_some_and(|root| root.canonicalize().is_ok_and(|real| real == root));
    let Some(report) = scan.finish() else { return timed_out(&progress) };
    let mut skipped = scan.skipped.clone();
    skipped.excluded = end["excluded"].as_u64().unwrap_or(0);
    skipped.builtin = end["builtin"].as_u64().unwrap_or(0);
    skipped.symlinks += end["symlinks"].as_u64().unwrap_or(0);
    let shown = &report.groups[..report.groups.len().min(max_groups)];
    if as_json {
        use std::sync::atomic::Ordering::Relaxed;
        let mut out = json!({
            "ok": true,
            "command": "dups",
            "live": true,
            "total": report.groups.len(),
            "shown": shown.len(),
            "groups": shown,
            "listed": progress.listed.load(Relaxed),
            "candidates": report.candidates,
            "hashed": report.hashed,
            "bytes_read": progress.bytes_read.load(Relaxed),
            "unreadable": scan.unreadable,
            "skipped": skipped,
            "full_disk_access": full_disk_access,
            "min_size": min_size,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "state": end["state"],
            "rebuild_required": end["rebuild_required"],
            "repairing": end["repairing"],
        });
        if !exclude_not_found.is_empty() {
            out["exclude_not_found"] = json!(exclude_not_found);
        }
        print_line(&out)?;
        return Ok(0);
    }
    for group in shown {
        println!("{} bytes × {}  sha256:{}", group.size, group.paths.len(), group.hash);
        for copy in &group.paths {
            match copy.links {
                0 | 1 => println!("  {}", copy.path),
                links => println!("  {}  (inode {}, {links} hard links)", copy.path, copy.inode),
            }
            for link in &copy.hard_links {
                println!("    = {link}");
            }
        }
    }
    if shown.len() < report.groups.len() {
        eprintln!("… {} of {} groups (use --limit 0 for all)", shown.len(), report.groups.len());
    }
    if shown.is_empty() {
        eprintln!("sift: no identical files among the {} listed", progress.listed.load(std::sync::atomic::Ordering::Relaxed));
    }
    for (count, what) in [
        (scan.unreadable, "could not be read"),
        (skipped.cloud_only, "are only in the cloud"),
        (skipped.changed, "changed while they were read"),
        (skipped.needs_full_disk_access, "are in folders macOS asks about (give the terminal Full Disk Access to include them)"),
    ] {
        if count > 0 {
            eprintln!("sift: note: {count} files {what}");
        }
    }
    if end["rebuild_required"] == json!(true) {
        eprintln!("sift: note: the index is incomplete (lost file events; rebuild pending), so files may be missing");
    }
    Ok(0)
}

/// One line on stderr every five seconds, until the command has its answer.
fn report_progress(progress: std::sync::Weak<dups::Progress>) {
    use std::sync::atomic::Ordering::Relaxed;
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(5));
            let Some(progress) = progress.upgrade() else { return };
            eprintln!(
                "sift: dups: {} files listed, {} compared, {:.1} GB read",
                progress.listed.load(Relaxed), progress.compared.load(Relaxed), progress.bytes_read.load(Relaxed) as f64 / 1e9
            );
        }
    });
}

// ── space ───────────────────────────────────────────────────────────────────

/// Bytes the way Finder shows them (1 KB = 1000 bytes).
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn space_rows(item: &Value, indent: usize) {
    for child in item["items"].as_array().into_iter().flatten() {
        let folder = child["kind"] == "folder";
        let mut name = child["name"].as_str().unwrap_or_default().to_owned();
        if folder {
            name.push('/');
        }
        if child["unreadable"] == json!(true) {
            name.push_str("  (could not be read)");
        }
        println!(
            "{:>10}  {:>10}  {:>11}  {}{}",
            human_bytes(child["allocated"].as_u64().unwrap_or(0)),
            human_bytes(child["private"].as_u64().unwrap_or(0)),
            grouped(child["files"].as_u64().unwrap_or(0)),
            "  ".repeat(indent),
            name
        );
        if folder {
            space_rows(child, indent + 1);
        }
    }
    let rest = &item["rest"];
    if rest["count"].as_u64().unwrap_or(0) > 0 {
        println!(
            "{:>10}  {:>10}  {:>11}  {}({} smaller items)",
            human_bytes(rest["allocated"].as_u64().unwrap_or(0)),
            human_bytes(rest["private"].as_u64().unwrap_or(0)),
            grouped(rest["files"].as_u64().unwrap_or(0)),
            "  ".repeat(indent),
            grouped(rest["count"].as_u64().unwrap_or(0))
        );
    }
}

fn space(args: &[String]) -> Result<u8> {
    use sift_core::space;
    use std::sync::atomic::Ordering::Relaxed;
    let started = Instant::now();
    let as_json = args.iter().take_while(|a| *a != "--").any(|a| a == "--json");
    let usage = |message: String| action_failure("space", as_json, ERROR, "usage", &message, json!({}));
    let p = match parse("space", args, &["--json"], &["--depth", "--top", "-n", "--timeout"], true) {
        Ok(Some(p)) => p,
        Ok(None) => return show_help(Some("space")),
        Err(e) => return usage(format!("{e:#}")),
    };
    if p.words.len() > 1 {
        return usage(format!("`sift space` takes one folder, got {}", p.words.len()));
    }
    let number = |names: &[&str], default: usize| -> Result<usize> {
        match p.opts.iter().rev().find(|(n, _)| names.contains(&n.as_str())) {
            None => Ok(default),
            Some((name, v)) => {
                let v = v.as_deref().unwrap_or_default();
                v.parse::<usize>().with_context(|| format!("{name} expects a number, got {v:?}"))
            }
        }
    };
    let (depth, top, limit) = match (number(&["--depth"], 1), number(&["--top", "-n"], 20), p.secs("--timeout")) {
        (Ok(depth), Ok(top), Ok(limit)) => (depth, top, limit),
        (Err(e), ..) | (_, Err(e), _) | (.., Err(e)) => return usage(format!("{e:#}")),
    };
    if depth > 64 {
        return usage("--depth goes up to 64".into());
    }
    let path = match p.words.first() {
        Some(word) => match named_path(word) {
            Ok(path) => path,
            Err(e) => return usage(format!("{e:#}")),
        },
        None => PathBuf::from("/"),
    };
    let full_disk_access = has_full_disk_access();
    let options = space::Options { deadline: limit.map(|limit| started + limit), full_disk_access };
    let progress = std::sync::Arc::new(space::Progress::default());
    {
        let progress = std::sync::Arc::downgrade(&progress);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(5));
                let Some(progress) = progress.upgrade() else { return };
                eprintln!(
                    "sift: space: {} folders, {} files, {} so far",
                    grouped(progress.folders.load(Relaxed)), grouped(progress.files.load(Relaxed)), human_bytes(progress.allocated.load(Relaxed))
                );
            }
        });
    }
    let tree = match space::measure(&path, &options, &progress) {
        Ok(tree) => tree,
        Err(failure) => {
            let exit = match failure {
                space::Failure::Timeout => TIMEOUT,
                space::Failure::Failed(_) => 1,
                _ => ERROR,
            };
            let message = if failure == space::Failure::Timeout {
                format!(
                    "not done within {:.1} s ({} folders read); allow more time or name a smaller folder",
                    limit.unwrap_or_default().as_secs_f64(),
                    progress.folders.load(Relaxed)
                )
            } else {
                failure.message()
            };
            return action_failure("space", as_json, exit, failure.code(), &message, json!({}));
        }
    };
    drop(progress);
    let Some(out) = tree.level(&tree.real, depth, top) else { bail!("the measured folder is missing from its own tree") };
    if as_json {
        print_line(&out)?;
        return Ok(0);
    }
    println!(
        "{}: {} on disk, {} freed if deleted, {} files in {} folders ({:.1} s)",
        out["path"].as_str().unwrap_or_default(),
        human_bytes(out["allocated"].as_u64().unwrap_or(0)),
        human_bytes(out["private"].as_u64().unwrap_or(0)),
        grouped(out["files"].as_u64().unwrap_or(0)),
        grouped(out["folders"].as_u64().unwrap_or(0)),
        tree.elapsed_ms as f64 / 1000.0
    );
    if let Some(volume) = &tree.volume {
        println!("volume {}: {} in all, {} available ({})", volume.mount, human_bytes(volume.total), human_bytes(volume.available), volume.format);
    }
    println!();
    println!("{:>10}  {:>10}  {:>11}  NAME", "SIZE", "FREES", "FILES");
    space_rows(&out, 0);
    let skipped = &out["skipped"];
    for (key, what) in [
        ("needs_full_disk_access", "folders macOS asks about were left out (give the terminal Full Disk Access to include them)"),
        ("unreadable", "folders could not be read; their sizes are not included"),
        ("other_volumes", "other volumes inside were not entered"),
        ("cloud_only", "items are only in the cloud (not downloaded)"),
    ] {
        let count = skipped[key].as_u64().unwrap_or(0);
        if count > 0 {
            eprintln!("sift: note: {} {what}", grouped(count));
        }
    }
    Ok(0)
}

fn offline_search(req: &Request) -> Result<Value> {
    let config = Config::load(&support_dir())?;
    let mut index = Offline::open(&config)?;
    // Search and sort time only, like the live figure (loading the snapshot is not counted).
    let searched = Instant::now();
    let outcome = index.search_with_metadata(req.dir.clone(), req.query.clone(), req.case_insensitive)?;
    let mut indices = outcome.nodes.unwrap_or_default();
    if let Some(key) = req.sort.as_deref().and_then(SortKey::parse) {
        indices = index.sort(indices, key, req.desc);
    } else if req.desc {
        indices.reverse();
    }
    let search_ms = searched.elapsed().as_secs_f64() * 1000.0;
    let total = indices.len();
    let start = req.offset.min(total);
    let end = req.limit.map_or(total, |l| start.saturating_add(l).min(total));
    let hits: Vec<Hit> = index.rows(&indices[start..end]).into_iter().map(Hit::from).collect();
    let (rebuild_required, _) = marker_state(&config);
    let mut response = json!({
        "ok": true,
        "live": false,
        "total": total,
        "offset": start,
        "search_ms": (search_ms * 1000.0).round() / 1000.0,
        "case_insensitive": req.case_insensitive,
        "rebuild_required": rebuild_required,
        "snapshot": snapshot_info(&config),
        "results": hits,
    });
    if let Some(loosened) = outcome.loosened { response["loosened"] = json!(loosened); }
    Ok(response)
}

// ── status / config / version ───────────────────────────────────────────────

fn status(args: &[String]) -> Result<u8> {
    let Some(p) = parse("status", args, &["--json"], &[], false)? else {
        return show_help(Some("status"));
    };
    let as_json = p.has("--json");
    if let Some(mut v) = live("status", Some(Duration::from_secs(10)))? {
        ensure_ok(&v)?;
        v["running"] = json!(true);
        v["gui"] = prefs::gui();
        if as_json {
            print_line(&v)?;
        } else {
            let yes = |b: &Value| if b == &json!(true) { "yes" } else { "no" };
            println!("state: {}", v["state"].as_str().unwrap_or("?"));
            println!("files: {}", v["files"]);
            println!("fs events: {}", v["events"]);
            println!("unsaved changes: {}", v["unsaved_changes"]);
            println!("snapshot writes: {}", v["snapshot_writes"]);
            println!("full walks: {}", v["walks"]);
            if let Some(at) = v["last_audit"]["at"].as_u64() {
                println!("last daily audit: {} -> {} entries (unix {at})", v["last_audit"]["before"], v["last_audit"]["after"]);
            }
            let reason = v["rebuild_reason"].as_str().unwrap_or_default();
            println!("rebuild required: {}{}", yes(&v["rebuild_required"]), if reason.is_empty() { String::new() } else { format!(" ({})", reason.lines().last().unwrap_or(reason)) });
            println!("background repair running: {}", yes(&v["repairing"]));
            println!("event batches not yet applied: {}", v["pending_event_batches"]);
            println!("history losses: {} (recovered by replay: {})", v["history_losses"], v["history_replays"]);
            if let Some(dirs) = v["unread"]["dirs"].as_u64() {
                println!("unreadable folders kept from the index: {dirs} ({} entries; {})", v["unread"]["kept"], v["unread"]["error"].as_str().unwrap_or("?"));
            }
            println!("root: {}", v["root"].as_str().unwrap_or("?"));
            println!("skipped folders: {}, included folders: {}", v["ignore_paths"].as_array().map_or(0, Vec::len), v["include_paths"].as_array().map_or(0, Vec::len));
            println!("full disk access: {}", yes(&v["full_disk_access"]));
            println!("login item: {}", v["login_item"].as_str().unwrap_or("unknown"));
            println!(
                "app: {} ({}), pid {}",
                v["app"]["version"].as_str().unwrap_or("?"),
                v["app"]["build"].as_str().unwrap_or("?"),
                v["pid"]
            );
        }
        return Ok(0);
    }
    // Not running: report what is on disk. An invalid config.json is an error (exit 2),
    // not "not running", so a broken setting is never mistaken for a stopped app.
    let config = Config::load(&support_dir())?;
    let (rebuild_required, reason) = marker_state(&config);
    let v = json!({
        "ok": true,
        "live": false,
        "running": false,
        // Same code as the process exit, like the {ok:false,…,exit} failure objects.
        "exit": NOT_RUNNING,
        "support_dir": config.support_dir,
        "root": config.root,
        "ignore_paths": config.ignore_paths,
        "include_paths": config.include_paths,
        "snapshot": snapshot_info(&config),
        "rebuild_required": rebuild_required,
        "rebuild_reason": reason,
        "gui": prefs::gui(),
    });
    if as_json {
        print_line(&v)?;
    } else {
        println!("Sift.app is not running");
        match v["snapshot"]["mtime"].as_u64() {
            Some(mtime) => println!("saved index: {} bytes, {}", v["snapshot"]["bytes"], ago(mtime)),
            None => println!("saved index: none"),
        }
        println!("rebuild required: {}", if rebuild_required { "yes" } else { "no" });
        println!("root: {}", config.root.display());
    }
    Ok(NOT_RUNNING)
}

fn config(args: &[String]) -> Result<u8> {
    let Some(p) = parse("config", args, &["--json"], &[], false)? else {
        return show_help(Some("config"));
    };
    let dir = support_dir();
    let config = Config::load(&dir)?;
    let v = json!({
        "ok": true,
        "root": config.root,
        "ignore_paths": config.ignore_paths,
        "include_paths": config.include_paths,
        "dups_exclude": config.dups_exclude,
        "support_dir": config.support_dir,
        "source": if dir.join("config.json").exists() { "config.json" } else { "defaults" },
    });
    if p.has("--json") {
        print_line(&v)?;
    } else {
        println!("{}", serde_json::to_string_pretty(&v)?);
    }
    Ok(0)
}

fn config_set(args: &[String]) -> Result<u8> {
    let Some(p) = parse(
        "config set",
        args,
        &["--defaults", "--dry-run", "--json"],
        &["--root", "--ignore-add", "--ignore-remove", "--include-add", "--include-remove",
          "--dups-exclude-add", "--dups-exclude-remove", "--wait"],
        false,
    )?
    else {
        return show_help(Some("config"));
    };
    let edit = ConfigEdit {
        defaults: p.has("--defaults"),
        root: p.value("--root").map(PathBuf::from),
        ignore_add: p.values("--ignore-add"),
        ignore_remove: p.values("--ignore-remove"),
        include_add: p.values("--include-add"),
        include_remove: p.values("--include-remove"),
        dups_exclude_add: p.values("--dups-exclude-add"),
        dups_exclude_remove: p.values("--dups-exclude-remove"),
    };
    if edit.is_empty() {
        bail!("config set needs a change (see `sift config set --help`)");
    }
    let dry_run = p.has("--dry-run");
    let wait = p.secs("--wait")?;
    let req = Request { op: "configure".into(), edit: Some(edit.clone()), dry_run, ..Default::default() };
    let Some(mut v) = live_request(&req, Some(Duration::from_secs(30)))? else {
        if !dry_run {
            return Err(not_running(
                "; start it first (`sift start`): settings change through the app so the index is rebuilt with them",
            ));
        }
        let current = Config::load(&support_dir())?;
        let next = edit.apply(&current)?;
        print_line(&json!({
            "ok": true, "live": false, "dry_run": true, "changed": next != current,
            "reindexing": false, "saved": false, "config": next,
        }))?;
        return Ok(0);
    };
    ensure_ok(&v)?;
    if v["reindexing"] == json!(true) {
        eprintln!("sift: settings saved; re-indexing from scratch (searches wait until the walk finishes)");
        if let Some(limit) = wait {
            let status = wait_rebuilt(&v["walks_before"], limit)?;
            v["state"] = status["state"].clone();
            v["files"] = status["files"].clone();
            v["waited_s"] = status["waited_s"].clone();
        }
    }
    print_line(&v)?;
    Ok(0)
}

/// The window's recent searches as it saved them (read-only; the CLI never records any).
fn history(args: &[String]) -> Result<u8> {
    let Some(p) = parse("history", args, &["--json"], &["-n", "--limit"], false)? else {
        return show_help(Some("history"));
    };
    let limit = ["-n", "--limit"]
        .iter()
        .filter_map(|name| p.opts.iter().rposition(|(n, _)| n == name).map(|at| (at, *name)))
        .max()
        .map(|(at, name)| {
            let value = p.opts[at].1.as_deref().unwrap_or_default();
            value.parse::<usize>().with_context(|| format!("{name} expects a number, got {value:?}"))
        })
        .transpose()?;
    let all = prefs::recent_searches();
    // 0 means all, as for `search --limit`.
    let items = &all[..limit.filter(|&l| l > 0).map_or(all.len(), |l| l.min(all.len()))];
    if p.has("--json") {
        print_line(&json!({"ok": true, "total": all.len(), "items": items}))?;
    } else {
        for query in items {
            println!("{query}");
        }
    }
    Ok(0)
}

/// `sift history clear --yes`: the ⌘Y menu's Clear Recent Searches. `words` starts at
/// `history`, for the failure object.
fn history_clear(words: &[String]) -> Result<u8> {
    let Some(p) = parse("history clear", &words[2..], &["--yes", "--json"], &[], false)? else {
        return show_help(Some("history"));
    };
    if !p.has("--yes") {
        return lifecycle_failure(
            words,
            ERROR,
            "confirmation_required",
            "this removes every saved recent search of the window and cannot be undone: add --yes to confirm",
        );
    }
    let cleared = prefs::recent_searches().len();
    if !prefs::clear_recent_searches() {
        return lifecycle_failure(words, 1, "failed", "the preference could not be saved; the recent searches are unchanged");
    }
    print_line(&json!({"ok": true, "command": "history clear", "cleared": cleared}))?;
    Ok(0)
}

fn version(args: &[String]) -> Result<u8> {
    let Some(p) = parse("version", args, &["--json"], &[], false)? else {
        return show_help(Some("version"));
    };
    let app = std::env::current_exe().ok().and_then(|exe| bundle_info(&exe));
    if p.has("--json") {
        print_line(&json!({"ok": true, "cli": env!("CARGO_PKG_VERSION"), "app": app}))?;
    } else {
        match app {
            Some(app) => println!(
                "sift {} (Sift.app {}, build {})",
                env!("CARGO_PKG_VERSION"),
                app.version.as_deref().unwrap_or("?"),
                app.build.as_deref().unwrap_or("?")
            ),
            None => println!("sift {}", env!("CARGO_PKG_VERSION")),
        }
    }
    Ok(0)
}

// ── actions: rescan / flush / start / quit ─────────────────────────────────

fn rescan(args: &[String]) -> Result<u8> {
    let Some(p) = parse("rescan", args, &["--json"], &["--wait"], false)? else {
        return show_help(Some("rescan"));
    };
    let wait = p.secs("--wait")?;
    let Some(mut v) = live("rescan", Some(Duration::from_secs(30)))? else {
        return Err(not_running(""));
    };
    ensure_ok(&v)?;
    eprintln!("sift: re-indexing from scratch (searches wait until the walk finishes)");
    if let Some(limit) = wait {
        let status = wait_rebuilt(&v["walks_before"], limit)?;
        for key in ["walks", "state", "files", "rebuild_required", "waited_s"] {
            v[key] = status[key].clone();
        }
    }
    print_line(&v)?;
    Ok(0)
}

fn flush(args: &[String]) -> Result<u8> {
    let Some(p) = parse("flush", args, &["--json"], &["--timeout"], false)? else {
        return show_help(Some("flush"));
    };
    let Some(v) = live("flush", p.secs("--timeout")?)? else {
        return Err(not_running(""));
    };
    ensure_ok(&v)?;
    print_line(&v)?;
    Ok(0)
}

fn quit(args: &[String]) -> Result<u8> {
    let Some(p) = parse("quit", args, &["--force", "--json"], &["--wait"], false)? else {
        return show_help(Some("quit"));
    };
    let wait = p.secs("--wait")?;
    let force = p.has("--force");
    let req = Request { op: "quit".into(), force, ..Default::default() };
    let Some(mut v) = live_request(&req, Some(Duration::from_secs(10)))? else {
        print_line(&json!({"ok": true, "running": false}))?;
        return Ok(0);
    };
    if v["ok"] != json!(true) && v["error"].as_str().is_some_and(|e| e.starts_with("unknown op")) {
        // A Sift from before `quit` existed (build 7 or earlier): it maps SIGTERM to ⌘Q.
        match quit_older_app(force)? {
            Some(old) => v = old,
            None => {
                print_line(&json!({"ok": true, "running": false}))?;
                return Ok(0);
            }
        }
    }
    ensure_ok(&v)?;
    if let (Some(limit), Some(pid)) = (wait, v["pid"].as_i64()) {
        let started = Instant::now();
        while process_alive(pid as i32) {
            if started.elapsed() >= limit {
                return Err(fail(TIMEOUT, format!("Sift (pid {pid}) still running after {:.1} s", limit.as_secs_f64())));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        v["exited"] = json!(true);
        v["waited_s"] = json!((started.elapsed().as_secs_f64() * 10.0).round() / 10.0);
    }
    print_line(&v)?;
    Ok(0)
}

/// SIGTERM to the pid a pre-`quit` Sift reports in its status, with the same
/// refusal as the new app while a full re-index runs. `None` if it stopped meanwhile.
fn quit_older_app(force: bool) -> Result<Option<Value>> {
    let Some(status) = live("status", Some(Duration::from_secs(10)))? else {
        return Ok(None);
    };
    let pid = status["pid"].as_i64().filter(|&p| p > 1).context("the running Sift did not report its pid")?;
    if status["state"] == "scanning" && !force {
        bail!(
            "a full re-index is running ({} entries so far); quitting now cancels it, keeps the last \
             saved snapshot and marks the index for rebuilding at the next start. Wait for it \
             (`sift status`, state ready) or pass --force",
            status["files"]
        );
    }
    if unsafe { kill(pid as i32, SIGTERM) } != 0 {
        bail!("cannot signal Sift (pid {pid}): {}", std::io::Error::last_os_error());
    }
    Ok(Some(json!({"ok": true, "pid": pid, "via": "SIGTERM"})))
}

const SIGTERM: i32 = 15;
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn process_alive(pid: i32) -> bool {
    // Signal 0 only checks existence; EPERM would still mean "exists".
    let delivered = unsafe { kill(pid, 0) } == 0;
    delivered || std::io::Error::last_os_error().raw_os_error() == Some(1)
}

fn start(args: &[String]) -> Result<u8> {
    let Some(p) = parse("start", args, &["--headless", "--dry-run", "--json"], &["--wait", "--app", "--log"], false)? else {
        return show_help(Some("start"));
    };
    let wait = p.secs("--wait")?;
    let headless = p.has("--headless");
    if let Some(status) = live("status", Some(Duration::from_secs(10)))? {
        print_line(&json!({
            "ok": true, "already_running": true, "pid": status["pid"], "state": status["state"],
        }))?;
        return Ok(0);
    }
    // With an invalid config.json the app falls back to the defaults (index root /)
    // and starts a whole-disk walk; `sift status` reports the same error (exit 2).
    Config::load(&support_dir()).context("not starting Sift: fix or remove config.json first")?;
    if !custom_support_dir() && sift_process_running() {
        bail!(
            "a Sift process is running but not answering on its socket; not relaunching it \
             (LaunchServices would bring its window forward). Check `pgrep -lx Sift`."
        );
    }
    let bundle = match p.value("--app") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| bundle_info(&exe))
            .map(|info| info.path)
            .context("this sift is not inside Sift.app; pass --app /path/to/Sift.app")?,
    };
    let info = bundle_info(&bundle.join("Contents/MacOS/Sift"))
        .with_context(|| format!("{} is not a Sift.app bundle", bundle.display()))?;
    if info.identifier.as_deref() != Some(BUNDLE_ID) {
        bail!("{} is not Sift.app (bundle id {:?})", bundle.display(), info.identifier);
    }
    let command: Vec<String> = if headless {
        vec![bundle.join("Contents/MacOS/Sift").to_string_lossy().into_owned(), "--headless".into()]
    } else {
        let mut cmd: Vec<String> = ["/usr/bin/open", "-g", "-j"].map(String::from).into();
        if custom_support_dir() {
            // A private support dir is a separate instance; -n keeps LaunchServices from
            // reopening (and showing) an already running one.
            cmd.extend(["-n".into(), "--env".into(), format!("SIFT_SUPPORT_DIR={}", support_dir().display())]);
        }
        cmd.extend([bundle.to_string_lossy().into_owned(), "--args".into(), "--background".into()]);
        cmd
    };
    if p.has("--dry-run") {
        print_line(&json!({"ok": true, "dry_run": true, "would_run": command}))?;
        return Ok(0);
    }
    let mut out = json!({"ok": true, "started": true, "command": command});
    if headless {
        use std::{os::unix::process::CommandExt, process::Stdio};
        let (stdout, stderr) = match p.value("--log") {
            Some(path) => {
                let file = std::fs::OpenOptions::new().create(true).append(true).open(path)
                    .with_context(|| format!("open {path}"))?;
                (Stdio::from(file.try_clone()?), Stdio::from(file))
            }
            None => (Stdio::null(), Stdio::null()),
        };
        // Its own process group: it outlives this command and the terminal.
        let child = std::process::Command::new(&command[0])
            .args(&command[1..])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .process_group(0)
            .spawn()
            .with_context(|| format!("start {}", command[0]))?;
        out["pid"] = json!(child.id());
    } else {
        let status = std::process::Command::new(&command[0])
            .args(&command[1..])
            .status()
            .context("run /usr/bin/open")?;
        if !status.success() {
            bail!("`open` failed ({status})");
        }
    }
    if let Some(limit) = wait {
        let status = wait_status(limit, "searchable index", true, |s| {
            matches!(s["state"].as_str(), Some("ready" | "rebuild_required"))
        })?;
        out["pid"] = status["pid"].clone();
        out["state"] = status["state"].clone();
        out["files"] = status["files"].clone();
    }
    print_line(&out)?;
    Ok(0)
}

/// Any process named exactly `Sift` (the resident app, a snapshot run, a test instance).
fn sift_process_running() -> bool {
    std::process::Command::new("/usr/bin/pgrep")
        .args(["-xq", "Sift"])
        .status()
        .is_ok_and(|s| s.success())
}

// ── the 配置与更新… window: config status|export|import|sync, update check ────

/// The shared layer waits at most 30 s for one sync pass or one release lookup; an
/// import while sync is on does a write and a pass. SIFT_APP_TIMEOUT shortens it (tests).
const LIFECYCLE_SECONDS: f64 = 60.0;
/// `update install`: the shared layer allows 330 s for download and verification, 45 s
/// for the running Sift to quit (Lifecycle.product) and 330 s for the replacement.
const INSTALL_SECONDS: f64 = 720.0;

/// The words of a command without its options (`-o` takes a value).
fn positionals(words: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut it = words.iter();
    while let Some(word) = it.next() {
        if word == "-o" || word == "--output" {
            it.next();
        } else if !word.starts_with('-') {
            out.push(word.as_str());
        }
    }
    out
}

/// The app executable that carries the shared command layer: the one of the bundle
/// this CLI ships in. Only a CLI outside any bundle (a source build, the tests) reads
/// SIFT_APP, the path of a built Sift.app.
fn lifecycle_app() -> Option<PathBuf> {
    let bundle = std::env::current_exe()
        .ok()
        .and_then(|exe| bundle_info(&exe))
        .map(|info| info.path)
        .or_else(|| std::env::var_os("SIFT_APP").filter(|p| !p.is_empty()).map(PathBuf::from))?;
    let exe = bundle.join("Contents/MacOS/Sift");
    exe.is_file().then_some(exe)
}

/// The commands added on 2026-11-24 give `error` as {code, message}, the form the convention
/// for agent commands asks of new ones; the older commands keep `error` as text. `command`,
/// `code` and `exit` are there in both.
const OBJECT_ERRORS: &[&str] = &["config language", "menu-bar", "diagnostics", "feedback", "space", "trash put-back"];

fn error_value(command: &str, code: &str, message: &str) -> Value {
    if OBJECT_ERRORS.contains(&command) {
        json!({"code": code, "message": message})
    } else {
        json!(message)
    }
}

/// The forwarding itself failed (or was refused here): `sift`'s failure object with the
/// same `command` and `code` fields the app adds to these commands' failures.
fn lifecycle_failure(words: &[String], exit: u8, code: &str, message: &str) -> Result<u8> {
    if words.iter().any(|w| w == "--json") {
        let command = positionals(words).into_iter().take(2).collect::<Vec<_>>().join(" ");
        let error = error_value(&command, code, message);
        let mut out = json!({"ok": false, "command": command, "code": code, "error": error, "exit": exit});
        if exit == NOT_RUNNING {
            out["running"] = json!(false);
        }
        println!("{out}");
    }
    eprintln!("sift: {message}");
    Ok(exit)
}

/// `sift config status|export|import|sync|language …` and `sift update check|install`. `words` starts at the
/// verb and goes to the app executable unchanged; its stdout, stderr and exit code come
/// back unchanged. Nothing is parsed or re-implemented here, and a running Sift is not
/// touched by the forwarding: it follows the change on its own.
fn lifecycle(words: &[String]) -> Result<u8> {
    if words.iter().take_while(|w| *w != "--").any(|w| w == "-h" || w == "--help") {
        return show_help(Some("update"));
    }
    let has = |flag: &str| words.iter().any(|w| w == flag);
    let named = positionals(words);
    // The two that can rewrite config.json (an import does; the first iCloud sync takes
    // over what another Mac saved): like `config set`, only through the running app,
    // which re-indexes with the new settings. Without --yes or with --dry-run the app
    // executable answers without writing, so those go through.
    let rewrites = named.first() == Some(&"config")
        && has("--yes")
        && !has("--dry-run")
        && (named.get(1) == Some(&"import") || (named.get(1) == Some(&"sync") && named.get(2) == Some(&"on")));
    let answering = !rewrites
        || match live("status", Some(Duration::from_secs(10))) {
            Ok(reply) => reply.is_some(),
            // It took the connection and is busy (index loading, a full walk): it is running.
            Err(e) if e.downcast_ref::<TimedOut>().is_some() => true,
            Err(e) => return Err(e),
        };
    if !answering {
        return lifecycle_failure(
            words,
            NOT_RUNNING,
            "not_running",
            "Sift.app is not running; start it first (`sift start`): this can rewrite config.json, and only the \
             running app re-indexes with new settings (a config.json changed behind its back leaves the saved \
             index unreadable for --offline until a rebuild)",
        );
    }
    let Some(app) = lifecycle_app() else {
        return lifecycle_failure(
            words,
            1,
            "app_missing",
            "Sift.app's executable was not found: these commands are answered by the app this sift ships in \
             (run the sift inside an installed Sift.app)",
        );
    };
    let limit = std::env::var("SIFT_APP_TIMEOUT")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s > 0.0)
        .unwrap_or(if named.first() == Some(&"update") && named.get(1) == Some(&"install") { INSTALL_SECONDS } else { LIFECYCLE_SECONDS });
    let readback = match (named.first(), named.get(1)) {
        (Some(&"update"), _) => "sift update check",
        (_, Some(&"language")) => "sift config language",
        _ => "sift config status",
    };
    use std::{io::Read, process::Stdio};
    let mut child = match std::process::Command::new(&app)
        .args(words)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return lifecycle_failure(words, 1, "app_missing", &format!("cannot run {}: {e}", app.display())),
    };
    // Both pipes are drained while waiting, so a long answer never blocks the app.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut bytes);
            }
            bytes
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let started = Instant::now();
    let status = loop {
        match child.try_wait().context("wait for Sift.app's executable")? {
            Some(status) => break Some(status),
            None if started.elapsed().as_secs_f64() >= limit => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    // Timed out: whatever it had written so far is dropped, and the pipes are not waited for.
    let Some(status) = status else {
        return lifecycle_failure(
            words,
            TIMEOUT,
            "timeout",
            &format!("no answer within {limit:.0} s, stopped; read `{readback}` before trying again"),
        );
    };
    let (stdout, stderr) = (stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default());
    let Some(code) = status.code() else {
        return lifecycle_failure(
            words,
            1,
            "app_failed",
            &format!("Sift.app's executable was killed before it answered; read `{readback}` before trying again"),
        );
    };
    use std::io::Write;
    std::io::stdout().write_all(&stdout)?;
    std::io::stdout().flush()?;
    std::io::stderr().write_all(&stderr)?;
    Ok(code.clamp(0, 255) as u8)
}

// ── the app's own actions: trash, hotkey, login-item, menu-bar, diagnostics ─

/// A failure of one of these commands in `sift`'s shape, with the `command` and `code`
/// the 配置与更新 commands also carry and whatever state the app reported (`extra`).
fn action_failure(command: &str, as_json: bool, exit: u8, code: &str, message: &str, extra: Value) -> Result<u8> {
    if as_json {
        let mut out = if extra.is_object() { extra } else { json!({}) };
        out["ok"] = json!(false);
        out["command"] = json!(command);
        out["code"] = json!(code);
        out["error"] = error_value(command, code, message);
        out["exit"] = json!(exit);
        if exit == NOT_RUNNING {
            out["running"] = json!(false);
        }
        println!("{out}");
    }
    eprintln!("sift: {message}");
    Ok(exit)
}

/// What the app answered, or why there is no answer to work with.
enum AppReply {
    Done(Value),
    NotRunning,
    /// Already reported; exit with this code.
    Failed(u8),
}

/// One request to the running app's own code (Sources/AppActions.swift): the functions
/// the window's menu and Settings buttons call, in the app process.
fn ask_app(command: &str, action: Value, timeout: Duration, as_json: bool) -> Result<AppReply> {
    let req = Request { op: "app".into(), action: Some(action), ..Default::default() };
    let reply = match live_request(&req, Some(timeout)) {
        Ok(Some(reply)) => reply,
        Ok(None) => return Ok(AppReply::NotRunning),
        Err(e) if e.downcast_ref::<TimedOut>().is_some() => {
            return action_failure(command, as_json, TIMEOUT, "timeout", &format!("{e:#}"), json!({})).map(AppReply::Failed);
        }
        Err(e) => return Err(e),
    };
    if reply["ok"] == json!(true) {
        return Ok(AppReply::Done(reply));
    }
    let message = reply["error"].as_str().unwrap_or("Sift reported a failure").to_owned();
    // "unknown op": no app actions at all (build 12 or earlier); "unknown action": not this one.
    if message.starts_with("unknown op") || message.starts_with("unknown action") {
        return action_failure(
            command,
            as_json,
            1,
            "app_outdated",
            &format!(
                "the running Sift is older than this sift command (it does not know {command}): \
                 quit and reopen it (`sift quit --wait 60`, `sift start`)"
            ),
            json!({}),
        )
        .map(AppReply::Failed);
    }
    let code = reply["code"].as_str().unwrap_or("failed").to_owned();
    let exit = match code.as_str() {
        "invalid_shortcut" | "unavailable" | "confirmation_required" | "usage" => ERROR,
        _ => 1,
    };
    action_failure(command, as_json, exit, &code, &message, reply).map(AppReply::Failed)
}

fn app_not_running(command: &str, as_json: bool) -> Result<u8> {
    action_failure(
        command,
        as_json,
        NOT_RUNNING,
        "not_running",
        "Sift.app is not running; start it first (`sift start`): the app itself does this, as its window does",
        json!({}),
    )
}

/// An absolute path where the command was typed, `.` and `..` folded by name only: a
/// symlink is never resolved, so the link itself is what gets moved.
fn typed_path(word: &str) -> Result<PathBuf> {
    use std::path::Component;
    let path = std::path::absolute(word).with_context(|| format!("cannot use the path {word:?}"))?;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    Ok(out)
}

/// `sift trash <path...> --yes`: the window's Move to Trash (⌘⌫) on named paths.
fn trash(args: &[String]) -> Result<u8> {
    let Some(p) = parse("trash", args, &["--yes", "--json"], &["--timeout"], true)? else {
        return show_help(Some("trash"));
    };
    let as_json = p.has("--json");
    let timeout = p.secs("--timeout")?.unwrap_or(Duration::from_secs(120));
    if p.words.is_empty() {
        bail!("trash needs at least one path (see `sift trash --help`)");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut paths: Vec<PathBuf> = Vec::new();
    for word in &p.words {
        if word.is_empty() {
            bail!("trash got an empty path");
        }
        let path = typed_path(word)?;
        if path.parent().is_none() || Some(&path) == home.as_ref() {
            bail!("refusing to move {} to the Trash", path.display());
        }
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    // Only "it is not there" is decided here: a folder this process may not look into
    // (privacy protection) is left to Sift, which has its own access.
    let missing: Vec<&PathBuf> = paths
        .iter()
        .filter(|path| matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound))
        .collect();
    if !missing.is_empty() {
        let message = format!(
            "nothing was moved: {} not exist: {}",
            if missing.len() == 1 { "this path does" } else { "these paths do" },
            missing.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ")
        );
        return action_failure("trash", as_json, 1, "not_found", &message, json!({"missing": missing, "trashed": []}));
    }
    if !p.has("--yes") {
        let message = format!(
            "this moves {} to the Trash (Finder's Put Back restores {}): add --yes to confirm",
            if paths.len() == 1 { "1 item".to_owned() } else { format!("{} items", paths.len()) },
            if paths.len() == 1 { "it" } else { "them" }
        );
        return action_failure("trash", as_json, ERROR, "confirmation_required", &message, json!({"paths": paths}));
    }
    let reply = match ask_app("trash", json!({"action": "trash", "paths": paths, "confirmed": true}), timeout, as_json)? {
        AppReply::Done(reply) => reply,
        AppReply::NotRunning => return app_not_running("trash", as_json),
        AppReply::Failed(code) => return Ok(code),
    };
    let trashed = reply["trashed"].clone();
    let mut out = json!({"ok": true, "command": "trash", "count": trashed.as_array().map_or(0, Vec::len), "trashed": trashed});
    if let Some(warning) = reply.get("warning") { out["warning"] = warning.clone(); }
    print_line(&out)?;
    Ok(0)
}

fn trash_put_back(args: &[String]) -> Result<u8> {
    const CMD: &str = "trash put-back";
    let parsed = match parse(CMD, args, &["--yes", "--json"], &["--timeout"], true) {
        Ok(Some(p)) => p,
        Ok(None) => return show_help(Some(CMD)),
        Err(e) => return shaped(CMD, true, true, e),
    };
    if parsed.words.is_empty() || parsed.words.iter().any(String::is_empty) {
        return action_failure(CMD, true, ERROR, "usage", "provide the trash_path of each item to restore", json!({}));
    }
    let timeout = match parsed.secs("--timeout") {
        Ok(value) => value.unwrap_or(Duration::from_secs(120)),
        Err(e) => return shaped(CMD, true, true, e),
    };
    let mut paths = Vec::new();
    for word in &parsed.words {
        let path = match typed_path(word) {
            Ok(path) => path,
            Err(e) => return shaped(CMD, true, true, e),
        };
        if !paths.contains(&path) { paths.push(path); }
    }
    if !parsed.has("--yes") {
        return action_failure(CMD, true, ERROR, "confirmation_required", "add --yes to restore these items", json!({"paths": paths}));
    }
    let request = json!({"action":"trash_put_back", "paths":paths, "confirmed":true});
    match ask_app(CMD, request, timeout, true) {
        Ok(AppReply::Done(mut reply)) => {
            reply["command"] = json!(CMD);
            print_line(&reply)?;
            Ok(0)
        }
        Ok(AppReply::NotRunning) => app_not_running(CMD, true),
        Ok(AppReply::Failed(exit)) => Ok(exit),
        Err(e) => shaped(CMD, true, false, e),
    }
}

/// The app's hotkey answer as the commands print it: the stored combination also in the
/// spelling `status` uses (gui.hotkey) and as Settings shows it.
fn hotkey_fields(command: &str, reply: &Value) -> Value {
    let hotkey = match reply["stored"].as_str() {
        Some(stored) => {
            let mut hotkey = prefs::hotkey(stored);
            hotkey["display"] = reply["display"].clone();
            hotkey
        }
        None => Value::Null,
    };
    let mut out = json!({
        "ok": true, "command": command, "running": true, "hotkey": hotkey,
        "registered": reply["registered"], "in_use": reply["in_use"],
    });
    if !reply["changed"].is_null() {
        out["changed"] = reply["changed"].clone();
    }
    out
}

/// `sift hotkey`: what Settings shows of the global shortcut.
fn hotkey(args: &[String]) -> Result<u8> {
    let Some(p) = parse("hotkey", args, &["--json"], &[], false)? else {
        return show_help(Some("hotkey"));
    };
    let as_json = p.has("--json");
    let v = match ask_app("hotkey", json!({"action": "hotkey"}), Duration::from_secs(20), as_json)? {
        AppReply::Done(reply) => hotkey_fields("hotkey", &reply),
        AppReply::Failed(code) => return Ok(code),
        // Like `status`: the report worked, the registration is only known to a running Sift.
        AppReply::NotRunning => json!({
            "ok": true, "command": "hotkey", "running": false, "exit": NOT_RUNNING,
            "hotkey": prefs::gui()["hotkey"], "registered": Value::Null, "in_use": Value::Null,
        }),
    };
    let running = v["running"] == json!(true);
    if as_json {
        print_line(&v)?;
    } else {
        match v["hotkey"]["combo"].as_str() {
            Some(combo) => println!("shortcut: {}{combo}", v["hotkey"]["display"].as_str().map(|d| format!("{d}  ")).unwrap_or_default()),
            None => println!("shortcut: not set"),
        }
        if running {
            let yes = |b: &Value| if b == &json!(true) { "yes" } else { "no" };
            println!("registered: {}", yes(&v["registered"]));
            println!("in use by another app: {}", yes(&v["in_use"]));
        } else {
            println!("Sift.app is not running (whether it is registered is only known while it runs)");
        }
    }
    Ok(if running { 0 } else { NOT_RUNNING })
}

/// `sift hotkey set <combo|cardinal>`: recording a combination in Settings, or its preset button.
fn hotkey_set(args: &[String]) -> Result<u8> {
    let Some(p) = parse("hotkey set", args, &["--json"], &[], true)? else {
        return show_help(Some("hotkey"));
    };
    let as_json = p.has("--json");
    let [word] = p.words.as_slice() else {
        bail!("hotkey set takes one combination, e.g. cmd+shift+space, or cardinal (see `sift hotkey --help`)");
    };
    let action = if word.eq_ignore_ascii_case("cardinal") {
        // The preset is the Settings button's own constant, in the app.
        json!({"action": "hotkey_set", "preset": "cardinal"})
    } else {
        json!({"action": "hotkey_set", "stored": prefs::parse_combo(word).map_err(|e| fail(ERROR, e))?})
    };
    let reply = match ask_app("hotkey set", action, Duration::from_secs(20), as_json)? {
        AppReply::Done(reply) => reply,
        AppReply::NotRunning => return app_not_running("hotkey set", as_json),
        AppReply::Failed(code) => return Ok(code),
    };
    let mut v = hotkey_fields("hotkey set", &reply);
    if v["in_use"] == json!(true) {
        // As in the window: the combination stays stored and its orange note is shown.
        v.as_object_mut().map(|o| o.remove("ok"));
        return action_failure(
            "hotkey set",
            as_json,
            1,
            "in_use",
            "the system refused the new combination; the previous shortcut was kept; set another one or sift hotkey clear",
            v,
        );
    }
    print_line(&v)?;
    Ok(0)
}

/// `sift hotkey clear`: the Settings Clear button.
fn hotkey_clear(args: &[String]) -> Result<u8> {
    let Some(p) = parse("hotkey clear", args, &["--json"], &[], false)? else {
        return show_help(Some("hotkey"));
    };
    let as_json = p.has("--json");
    match ask_app("hotkey clear", json!({"action": "hotkey_clear"}), Duration::from_secs(20), as_json)? {
        AppReply::Done(reply) => {
            print_line(&hotkey_fields("hotkey clear", &reply))?;
            Ok(0)
        }
        AppReply::NotRunning => app_not_running("hotkey clear", as_json),
        AppReply::Failed(code) => Ok(code),
    }
}

/// `sift login-item [on|off]`: Settings › Open Sift at login.
fn login_item(args: &[String]) -> Result<u8> {
    let Some(p) = parse("login-item", args, &["--json"], &[], true)? else {
        return show_help(Some("login-item"));
    };
    let as_json = p.has("--json");
    let wanted = match p.words.as_slice() {
        [] => None,
        [word] if word == "on" => Some(true),
        [word] if word == "off" => Some(false),
        _ => bail!("login-item takes on or off, or nothing to show the state (see `sift login-item --help`)"),
    };
    let Some(on) = wanted else {
        let v = match ask_app("login-item", json!({"action": "login_item"}), Duration::from_secs(20), as_json)? {
            AppReply::Done(reply) => json!({
                "ok": true, "command": "login-item", "running": true,
                "login_item": reply["login_item"], "enabled": reply["enabled"],
            }),
            AppReply::Failed(code) => return Ok(code),
            // Like `status`: only a running Sift can ask macOS about its own login item.
            AppReply::NotRunning => json!({
                "ok": true, "command": "login-item", "running": false, "exit": NOT_RUNNING, "login_item": Value::Null,
            }),
        };
        let running = v["running"] == json!(true);
        if as_json {
            print_line(&v)?;
        } else if running {
            println!("login item: {}", v["login_item"].as_str().unwrap_or("unknown"));
        } else {
            println!("Sift.app is not running (only a running Sift can read its login item)");
        }
        return Ok(if running { 0 } else { NOT_RUNNING });
    };
    match ask_app("login-item", json!({"action": "login_item_set", "on": on}), Duration::from_secs(30), as_json)? {
        AppReply::Done(reply) => {
            print_line(&json!({
                "ok": true, "command": "login-item", "running": true, "action": if on { "on" } else { "off" },
                "login_item": reply["login_item"], "enabled": reply["enabled"], "changed": reply["changed"],
            }))?;
            Ok(0)
        }
        AppReply::NotRunning => app_not_running("login-item", as_json),
        AppReply::Failed(code) => Ok(code),
    }
}

/// For a command of `OBJECT_ERRORS`: an error that has no shape yet, in its failure shape.
/// `usage`: the words could not be read (exit 2); otherwise the operation failed (exit 1).
fn shaped(command: &str, as_json: bool, usage: bool, e: anyhow::Error) -> Result<u8> {
    let (exit, code) = if e.downcast_ref::<SocketBlocked>().is_some() {
        (ERROR, "socket_blocked")
    } else if e.downcast_ref::<TimedOut>().is_some() {
        (TIMEOUT, "timeout")
    } else if usage {
        (ERROR, "usage")
    } else {
        (1, "failed")
    };
    action_failure(command, as_json, exit, code, &format!("{e:#}"), json!({}))
}

/// Whether --json was typed, also when the words cannot be parsed.
fn wants_json(args: &[String]) -> bool {
    args.iter().take_while(|a| *a != "--").any(|a| a == "--json")
}

/// `sift menu-bar [on|off]`: Settings › Show in Menu Bar.
fn menu_bar(args: &[String]) -> Result<u8> {
    let as_json = wants_json(args);
    let words = match parse("menu-bar", args, &["--json"], &[], true) {
        Ok(Some(p)) => p.words,
        Ok(None) => return show_help(Some("menu-bar")),
        Err(e) => return shaped("menu-bar", as_json, true, e),
    };
    let wanted = match words.as_slice() {
        [] => None,
        [word] if word == "on" => Some(true),
        [word] if word == "off" => Some(false),
        _ => {
            let e = anyhow::anyhow!("menu-bar takes on or off, or nothing to show the state (see `sift menu-bar --help`)");
            return shaped("menu-bar", as_json, true, e);
        }
    };
    menu_bar_ask(wanted, as_json).or_else(|e| shaped("menu-bar", as_json, false, e))
}

fn menu_bar_ask(wanted: Option<bool>, as_json: bool) -> Result<u8> {
    if let Some(on) = wanted {
        return match ask_app("menu-bar", json!({"action": "menu_bar_set", "on": on}), Duration::from_secs(20), as_json)? {
            AppReply::Done(reply) => {
                print_line(&json!({
                    "ok": true, "command": "menu-bar", "running": true, "action": if on { "on" } else { "off" },
                    "menu_bar": reply["menu_bar"], "icon_shown": reply["icon_shown"], "changed": reply["changed"],
                }))?;
                Ok(0)
            }
            AppReply::NotRunning => app_not_running("menu-bar", as_json),
            AppReply::Failed(code) => Ok(code),
        };
    }
    let v = match ask_app("menu-bar", json!({"action": "menu_bar"}), Duration::from_secs(20), as_json)? {
        AppReply::Done(reply) => json!({
            "ok": true, "command": "menu-bar", "running": true,
            "menu_bar": reply["menu_bar"], "icon_shown": reply["icon_shown"],
        }),
        AppReply::Failed(code) => return Ok(code),
        // Like `status`: the stored choice is known, the icon only to a running Sift.
        AppReply::NotRunning => json!({
            "ok": true, "command": "menu-bar", "running": false, "exit": NOT_RUNNING,
            "menu_bar": prefs::gui()["menu_bar"], "icon_shown": Value::Null,
        }),
    };
    let running = v["running"] == json!(true);
    if as_json {
        print_line(&v)?;
    } else {
        println!("show in menu bar: {}", if v["menu_bar"] == json!(true) { "on" } else { "off" });
        if running {
            println!("icon in the menu bar now: {}", if v["icon_shown"] == json!(true) { "yes" } else { "no" });
        } else {
            println!("Sift.app is not running (this is the stored choice)");
        }
    }
    Ok(if running { 0 } else { NOT_RUNNING })
}

/// `sift diagnostics` and `sift feedback`: the documents behind Export Diagnostics… and Report an Issue….
fn diagnostics(command: &str, args: &[String]) -> Result<u8> {
    let as_json = wants_json(args);
    let valued: &[&str] = if command == "feedback" { &["-o", "--description"] } else { &["-o"] };
    let p = match parse(command, args, &["--json", "--force"], valued, false) {
        Ok(Some(p)) => p,
        Ok(None) => return show_help(Some(command)),
        Err(e) => return shaped(command, as_json, true, e),
    };
    let usage = |message: &str| shaped(command, as_json, true, anyhow::anyhow!("{message} (see `sift {command} --help`)"));
    let mut action = json!({"action": command});
    if command == "feedback" {
        let Some(note) = p.value("--description") else {
            return usage("feedback needs --description <text>");
        };
        action["description"] = json!(note);
    }
    let destination = match p.value("-o") {
        None if p.has("--force") => return usage("--force goes with -o"),
        None => None,
        Some("-" | "") => return usage("-o names a file; leave it out to print the document"),
        Some(word) => match typed_path(word) {
            Ok(path) => Some(path),
            Err(e) => return shaped(command, as_json, true, e),
        },
    };
    diagnostics_ask(command, action, destination, p.has("--force"), as_json).or_else(|e| shaped(command, as_json, false, e))
}

fn diagnostics_ask(command: &str, action: Value, destination: Option<PathBuf>, force: bool, as_json: bool) -> Result<u8> {
    let exists = |path: &std::path::Path| {
        action_failure(command, as_json, ERROR, "file_exists", &format!("{} exists; add --force to replace it", path.display()), json!({}))
    };
    if let Some(path) = destination.as_deref().filter(|path| !force && std::fs::symlink_metadata(path).is_ok()) {
        return exists(path);
    }
    let reply = match ask_app(command, action, Duration::from_secs(20), as_json)? {
        AppReply::Done(reply) => reply,
        AppReply::NotRunning => return app_not_running(command, as_json),
        AppReply::Failed(code) => return Ok(code),
    };
    let document = reply["document"].as_str().context("Sift's answer holds no document")?;
    let Some(path) = destination else {
        if as_json {
            let mut out = json!({"ok": true, "command": command});
            out[command] = serde_json::from_str(document).context("Sift's document is not JSON")?;
            print_line(&out)?;
        } else {
            println!("{document}");
        }
        return Ok(0);
    };
    match write_named_file(&path, document.as_bytes(), force) {
        Ok(()) => {
            print_line(&json!({"ok": true, "command": command, "path": path, "bytes": document.len()}))?;
            Ok(0)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => exists(&path),
        Err(e) => action_failure(command, as_json, 1, "export_failed", &format!("cannot write {}: {e}", path.display()), json!({})),
    }
}

// ── the window's preferences ────────────────────────────────────────────────

/// The app is not sandboxed, so its UserDefaults domain is readable here through
/// CFPreferences (cfprefsd), without asking the app. Only the keys the window shows,
/// read-only except for `history clear`, which removes the saved recent searches.
mod prefs {
    use serde_json::{Value, json};
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithBytes(alloc: CFTypeRef, bytes: *const u8, len: isize, encoding: u32, external: u8) -> CFTypeRef;
        fn CFPreferencesCopyAppValue(key: CFTypeRef, app: CFTypeRef) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFNumberGetTypeID() -> usize;
        fn CFNumberGetValue(n: CFTypeRef, kind: isize, out: *mut c_void) -> u8;
        fn CFStringGetTypeID() -> usize;
        fn CFStringGetCString(s: CFTypeRef, buf: *mut u8, size: isize, encoding: u32) -> u8;
        fn CFStringGetLength(s: CFTypeRef) -> isize;
        fn CFStringGetMaximumSizeForEncoding(len: isize, encoding: u32) -> isize;
        fn CFArrayGetTypeID() -> usize;
        fn CFArrayGetCount(a: CFTypeRef) -> isize;
        fn CFArrayGetValueAtIndex(a: CFTypeRef, index: isize) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFPreferencesSetAppValue(key: CFTypeRef, value: CFTypeRef, app: CFTypeRef);
        fn CFPreferencesAppSynchronize(app: CFTypeRef) -> u8;
        fn CFNotificationCenterGetDistributedCenter() -> CFTypeRef;
        fn CFNotificationCenterPostNotification(center: CFTypeRef, name: CFTypeRef, object: CFTypeRef, info: CFTypeRef, now: u8);
    }
    const UTF8: u32 = 0x0800_0100;
    const SINT64: isize = 4;

    fn cfstr(s: &str) -> CFTypeRef {
        unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0) }
    }

    enum Pref {
        Bool(bool),
        Text(String),
        List(Vec<String>),
    }

    /// The app's defaults domain, or SIFT_PREFS_DOMAIN (another domain or an absolute
    /// plist path without `.plist`) so tests never read the user's preferences.
    fn domain() -> String {
        std::env::var("SIFT_PREFS_DOMAIN").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| super::BUNDLE_ID.to_owned())
    }

    /// A CFString of any length as UTF-8.
    unsafe fn text(s: CFTypeRef) -> Option<String> {
        unsafe {
            let size = CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), UTF8) + 1;
            let mut buf = vec![0u8; size.max(1) as usize];
            (CFStringGetCString(s, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0).then(|| {
                let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                String::from_utf8_lossy(&buf[..end]).into_owned()
            })
        }
    }

    fn read(key: &str) -> Option<Pref> {
        unsafe {
            let (k, app) = (cfstr(key), cfstr(&domain()));
            let value = CFPreferencesCopyAppValue(k, app);
            CFRelease(k);
            CFRelease(app);
            if value.is_null() {
                return None;
            }
            let id = CFGetTypeID(value);
            let out = if id == CFBooleanGetTypeID() {
                Some(Pref::Bool(CFBooleanGetValue(value) != 0))
            } else if id == CFNumberGetTypeID() {
                let mut n: i64 = 0;
                (CFNumberGetValue(value, SINT64, (&mut n as *mut i64).cast()) != 0).then_some(Pref::Bool(n != 0))
            } else if id == CFStringGetTypeID() {
                text(value).map(Pref::Text)
            } else if id == CFArrayGetTypeID() {
                let mut items = Vec::new();
                for i in 0..CFArrayGetCount(value) {
                    let item = CFArrayGetValueAtIndex(value, i);
                    if !item.is_null() && CFGetTypeID(item) == CFStringGetTypeID() {
                        items.extend(text(item));
                    }
                }
                Some(Pref::List(items))
            } else {
                None
            };
            CFRelease(value);
            out
        }
    }

    fn flag(key: &str, default: bool) -> bool {
        match read(key) {
            Some(Pref::Bool(b)) => b,
            _ => default,
        }
    }

    /// `"<keyCode>:<NSEvent.ModifierFlags rawValue>"` as the Settings recorder stores it.
    pub fn hotkey(stored: &str) -> Value {
        let mut parts = stored.split(':');
        let (Some(Ok(code)), Some(Ok(mods))) = (parts.next().map(str::parse::<u32>), parts.next().map(str::parse::<u64>)) else {
            return json!({"stored": stored});
        };
        let mut combo: Vec<String> = [(1 << 20, "cmd"), (1 << 19, "option"), (1 << 18, "ctrl"), (1 << 17, "shift")]
            .iter()
            .filter(|(bit, _)| mods & bit != 0)
            .map(|(_, name)| name.to_string())
            .collect();
        combo.push(key_name(code));
        json!({"stored": stored, "combo": combo.join("+")})
    }

    /// `cmd+shift+space` (the spelling `hotkey` above prints) or the stored form itself,
    /// as the stored form. Whether the combination is one Sift accepts (a modifier other
    /// than shift alone) is the app's rule, checked there.
    pub fn parse_combo(text: &str) -> Result<String, String> {
        let text = text.trim();
        if let Some((code, mods)) = text.split_once(':') {
            return match (code.parse::<u32>(), mods.parse::<u64>()) {
                (Ok(code), Ok(mods)) => Ok(format!("{code}:{mods}")),
                _ => Err(format!("{text:?} is not a stored shortcut (<keyCode>:<modifierFlags>)")),
            };
        }
        let mut parts: Vec<&str> = text.split('+').map(str::trim).collect();
        let key = parts.pop().filter(|k| !k.is_empty()).ok_or_else(|| format!("{text:?} names no key (e.g. cmd+shift+space)"))?;
        let mut mods: u64 = 0;
        for part in parts {
            mods |= match part.to_ascii_lowercase().as_str() {
                "cmd" | "command" => 1 << 20,
                "option" | "opt" | "alt" => 1 << 19,
                "ctrl" | "control" => 1 << 18,
                "shift" => 1 << 17,
                _ => return Err(format!("unknown modifier {part:?} in {text:?} (cmd, option, ctrl, shift)")),
            };
        }
        let lower = key.to_ascii_lowercase();
        let code = match lower.strip_prefix("keycode") {
            Some(number) => number.parse::<u32>().map_err(|_| format!("{key:?} is not a key code (keycode<N>)"))?,
            None => KEYS
                .iter()
                .find(|(_, name)| *name == lower)
                .map(|(code, _)| *code)
                .ok_or_else(|| format!("unknown key {key:?} in {text:?} (a letter, a digit, space, return, tab, … or keycode<N>)"))?,
        };
        Ok(format!("{code}:{mods}"))
    }

    /// ANSI key codes (Carbon kVK_*) for the keys a shortcut normally uses.
    const KEYS: &[(u32, &str)] = &[
        (0, "a"), (1, "s"), (2, "d"), (3, "f"), (4, "h"), (5, "g"), (6, "z"), (7, "x"), (8, "c"), (9, "v"),
        (11, "b"), (12, "q"), (13, "w"), (14, "e"), (15, "r"), (16, "y"), (17, "t"), (18, "1"), (19, "2"),
        (20, "3"), (21, "4"), (22, "6"), (23, "5"), (24, "="), (25, "9"), (26, "7"), (27, "-"), (28, "8"),
        (29, "0"), (30, "]"), (31, "o"), (32, "u"), (33, "["), (34, "i"), (35, "p"), (36, "return"), (37, "l"),
        (38, "j"), (39, "'"), (40, "k"), (41, ";"), (42, "\\"), (43, ","), (44, "/"), (45, "n"), (46, "m"),
        (47, "."), (48, "tab"), (49, "space"), (50, "`"), (51, "delete"), (53, "escape"),
        (76,"enter"),(117,"forward-delete"),(123,"left"),(124,"right"),(125,"down"),(126,"up"),
        (115,"home"),(119,"end"),(116,"page-up"),(121,"page-down"),
        (122,"f1"),(120,"f2"),(99,"f3"),(118,"f4"),(96,"f5"),(97,"f6"),(98,"f7"),(100,"f8"),(101,"f9"),(109,"f10"),
        (103,"f11"),(111,"f12"),(105,"f13"),(107,"f14"),(113,"f15"),(106,"f16"),(64,"f17"),(79,"f18"),(80,"f19"),(90,"f20"),
    ];

    fn key_name(code: u32) -> String {
        KEYS.iter().find(|(c, _)| *c == code).map_or_else(|| format!("keycode{code}"), |(_, n)| n.to_string())
    }

    /// `recentSearches` as the window saved it: newest first, de-duplicated, at most 50.
    pub fn recent_searches() -> Vec<String> {
        match read("recentSearches") {
            Some(Pref::List(items)) => items,
            _ => Vec::new(),
        }
    }

    /// Removes `recentSearches` from the same domain and tells a running window of that
    /// domain to drop the copy it holds (AppDelegate observes this name with its own
    /// bundle identifier), or its next recorded search would store the old list again.
    /// The only preference this CLI writes. False when the removal could not be saved.
    pub fn clear_recent_searches() -> bool {
        let domain = domain();
        unsafe {
            let (key, app) = (cfstr("recentSearches"), cfstr(&domain));
            CFPreferencesSetAppValue(key, std::ptr::null(), app);
            let saved = CFPreferencesAppSynchronize(app) != 0;
            let name = cfstr(&format!("cyou.tianli.sift.recent-searches-cleared.{domain}"));
            if saved {
                CFNotificationCenterPostNotification(CFNotificationCenterGetDistributedCenter(), name, std::ptr::null(), std::ptr::null(), 1);
            }
            CFRelease(name);
            CFRelease(key);
            CFRelease(app);
            saved
        }
    }

    /// The window's own preferences; searches from the CLI never record history.
    pub fn gui() -> Value {
        json!({
            // Unset means the window's default: case-insensitive.
            "case_insensitive": flag("caseInsensitive", true),
            "show_folder_scope": flag("showFolderScope", false),
            "hotkey": match read("hotkey") { Some(Pref::Text(s)) => hotkey(&s), _ => Value::Null },
            // Unset means on, as the app registers it.
            "menu_bar": flag("menuBar", true),
        })
    }
}
