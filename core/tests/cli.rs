//! The `sift` binary end to end against a real engine and socket (the same
//! `Service` the app hosts), on a private support dir: strict parsing and help
//! without side effects, the search/status JSON contract, `config set` through the
//! shared settings path (no stale status), `rescan --wait`, `quit`, and offline
//! search sorting exactly like the live engine.

use serde_json::Value;
use sift_core::{
    config::Config,
    engine::{Engine, EngineState, QUIT, SortKey},
    ipc,
    offline::Offline,
    service::Service,
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn unique_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    // Canonical path: FSEvents reports /private/var/... for /var/... temp dirs.
    let base = fs::canonicalize(std::env::temp_dir()).unwrap();
    let dir = base.join(format!("sift-cli-{tag}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// One engine at a time: stopping one sets the process-wide QUIT, which cancels the walks
/// of every other.
fn only_engine() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    let guard = ONE.lock().unwrap_or_else(|e| e.into_inner());
    QUIT.store(false, Ordering::Relaxed);
    guard
}

fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Runs the built `sift` with this support dir; returns (exit code, stdout, stderr).
fn sift(support: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_sift"))
        .args(args)
        .env("SIFT_SUPPORT_DIR", support)
        .output()
        .expect("run sift");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn sift_json(support: &Path, args: &[&str], want_rc: i32) -> Value {
    let (rc, out, err) = sift(support, args);
    assert_eq!(rc, want_rc, "sift {args:?}: stdout={out} stderr={err}");
    serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("sift {args:?} printed no JSON ({e}): {out}"))
}

fn paths(v: &Value) -> Vec<String> {
    v["results"].as_array().unwrap().iter().map(|h| h["path"].as_str().unwrap().to_owned()).collect()
}

#[test]
fn help_and_strict_parsing_never_run_commands() {
    let support = unique_dir("help");
    // A config.json the app would reject must not break help or version.
    fs::write(support.join("config.json"), "{not json").unwrap();
    for args in [
        vec!["--help"], vec!["help", "rescan"], vec!["search", "--help"], vec!["rescan", "--help"],
        vec!["rescan", "--wait", "5", "-h"], vec!["flush", "--help"], vec!["status", "--help"],
        vec!["config", "set", "--help"], vec!["start", "--help"], vec!["quit", "--help"],
        vec!["version", "--help"], vec!["--version"], vec!["-V"], vec!["help", "config", "set"],
        vec!["quit", "--force", "--help"], vec!["history", "--help"], vec!["help", "history"],
        vec!["history", "--limit", "3", "-h"],
        vec!["dups", "--help"], vec!["dups", "--dir", "/", "--json", "-h"], vec!["help", "dups"],
        // The 配置与更新 commands: help is printed here, the app executable is not started.
        vec!["update", "--help"], vec!["update", "check", "-h"], vec!["help", "update"], vec!["help", "update", "check"],
        vec!["config", "status", "--help"], vec!["config", "export", "-o", "x.json", "--help"],
        vec!["config", "import", "x.json", "--yes", "--help"], vec!["config", "sync", "on", "--yes", "-h"],
        vec!["help", "config", "sync"], vec!["config", "language", "--help"], vec!["config", "language", "set", "en", "--yes", "-h"],
        vec!["help", "config", "language"], vec!["help", "config", "language", "set"], vec!["update", "install", "--yes", "--help"], vec!["help", "update", "install"],
        // The window's own actions: help is printed here, nothing is sent to an app.
        vec!["trash", "--help"], vec!["trash", "/", "--yes", "-h"], vec!["help", "trash"], vec!["hotkey", "--help"],
        vec!["hotkey", "set", "cardinal", "--help"], vec!["hotkey", "clear", "-h"], vec!["help", "hotkey", "set"],
        vec!["login-item", "--help"], vec!["login-item", "on", "-h"], vec!["help", "login-item"],
        vec!["menu-bar", "--help"], vec!["menu-bar", "off", "-h"], vec!["help", "menu-bar"], vec!["help", "menu-bar", "on"],
        vec!["diagnostics", "--help"], vec!["diagnostics", "-o", "x.json", "-h"], vec!["help", "diagnostics"],
        vec!["feedback", "--help"], vec!["feedback", "--description", "x", "-o", "x.json", "-h"], vec!["help", "feedback"],
        vec!["manifest", "--help"], vec!["manifest", "--json", "-h"], vec!["help", "manifest"], vec!["manifest"], vec!["manifest", "--json"],
    ] {
        let (rc, out, err) = sift(&support, &args);
        assert_eq!(rc, 0, "sift {args:?}: {out} {err}");
        assert!(!out.is_empty(), "sift {args:?} printed nothing");
    }
    // Typos are errors, not query words or silently ignored flags.
    for args in [vec!["search", "--jsn", "readme"], vec!["rescan", "--bogus"], vec!["status", "extra"],
                 vec!["shortcuts","set","export","cmd+e","--scope","nope"],vec!["shortcuts","list","--case"],
                 vec!["saved","list","--dir","Work"],vec!["file","rename","/tmp/own.txt","new.txt"],
                 vec!["export","notes","--format","invalid"],vec!["index","set","--auto-save","maybe"],
                 vec!["search", "--sort", "bogus", "x"], vec!["search", "-n", "abc", "x"], vec!["nope"],
                 vec!["config", "set"], vec!["rescan", "--wait", "0"], vec!["history", "--bogus"],
                 vec!["dups", "extra"], vec!["dups", "--bogus"], vec!["dups", "--dir", "/no/such/folder"], vec!["dups", "--dir", "/etc/hosts"],
                 vec!["dups", "--min-size", "0"], vec!["dups", "--min-size", "1x"], vec!["dups", "--ext", "a/b"], vec!["dups", "--limit", "x"],
                 vec!["dups", "--timeout", "0"], vec!["dups", "--exclude", ""],
                 vec!["history", "extra"], vec!["history", "--limit", "x"], vec!["trash"], vec!["trash", "--yes"],
                 vec!["trash", "--bogus", "x"], vec!["hotkey", "extra"], vec!["hotkey", "set"], vec!["hotkey", "set", "a", "b"],
                 vec!["hotkey", "set", "hyper+k"], vec!["hotkey", "set", "cmd+nokey"], vec!["hotkey", "clear", "x"],
                 vec!["login-item", "maybe"], vec!["login-item", "on", "off"], vec!["login-item", "--bogus"],
                 vec!["menu-bar", "maybe"], vec!["menu-bar", "on", "off"], vec!["menu-bar", "--bogus"],
                 vec!["diagnostics", "extra"], vec!["diagnostics", "--bogus"], vec!["diagnostics", "-o"], vec!["feedback"],
                 vec!["feedback", "--description"], vec!["manifest", "extra"], vec!["manifest", "--bogus"], vec!["help", "help"],
                 vec!["help", "-V"], vec!["config", "--json", "set"]] {
        assert_eq!(sift(&support, &args).0, 2, "sift {args:?}");
    }
    // dups: wrong arguments say so in the shape its other failures have, before anything is read.
    for args in [vec!["extra"], vec!["--bogus"], vec!["--dir"], vec!["--dir", ""], vec!["--dir", "/no/such/folder"], vec!["--dir", "/etc/hosts"],
                 vec!["--exclude", ""], vec!["--min-size", "0"], vec!["--min-size", "1x"], vec!["--min-size", "x"], vec!["--ext", "a/b"],
                 vec!["--limit", "x"], vec!["--timeout", "0"], vec!["--timeout", "x"], vec!["--json=1"], vec!["--", "extra"]] {
        let v = sift_json(&support, &[vec!["dups", "--json"], args.clone()].concat(), 2);
        assert_eq!((v["ok"].clone(), v["command"].clone(), v["code"].clone(), v["exit"].clone()),
                   (false.into(), "dups".into(), "usage".into(), 2.into()), "sift dups {args:?}: {v}");
        let (rc, out, err) = sift(&support, &[vec!["dups"], args.clone()].concat());
        assert_eq!((rc, out.as_str(), err), (2, "", format!("sift: {}\n", v["error"].as_str().unwrap())), "sift dups {args:?}");
    }
    // With --json, failures still print one JSON object.
    let v = sift_json(&support, &["search", "--json", "--jsn", "x"], 2);
    assert_eq!(v["ok"], false);
    // A broken config.json is reported (exit 2), never mistaken for a stopped app,
    // and `start` refuses it instead of letting the app fall back to indexing `/`.
    let (rc, _, err) = sift(&support, &["status"]);
    assert_eq!(rc, 2);
    assert!(err.contains("config.json"), "{err}");
    let (rc, out, err) = sift(&support, &["start", "--dry-run"]);
    assert_eq!(rc, 2, "{out}");
    assert!(err.contains("config.json") && !out.contains("would_run"), "{err}");
    // Nothing was created by any of these.
    let names: Vec<_> = fs::read_dir(&support).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, vec![std::ffi::OsString::from("config.json")]);
    let _ = fs::remove_dir_all(&support);
}

/// The top-level help is what an agent reads first: every command as a command (line
/// start, after `sift`), read and write commands, the --json shapes, the exit-code
/// table and what stays in the window.
#[test]
fn top_level_help_is_the_agent_contract() {
    let support = unique_dir("contract");
    let (rc, help, _) = sift(&support, &["--help"]);
    assert_eq!(rc, 0);
    for command in ["search", "dups", "status", "config", "config set", "history", "history clear", "rescan", "flush", "start", "quit", "version", "help",
                    "trash", "hotkey", "hotkey set", "hotkey clear", "login-item", "manifest"] {
        assert!(help.lines().any(|l| l.trim_start().starts_with(&format!("sift {command} "))), "{command} is not listed as a command");
    }
    for part in ["READ COMMANDS", "WRITE COMMANDS", "--json", "EXIT CODES:", "WINDOW ONLY", "仅在窗口中",
                 "\"ok\":false", "  3  Sift.app is not running", "Show in Finder", "Quick Look", "Recording the global shortcut",
                 "READ COMMANDS (change nothing): search, dups,", "dups        {ok, command, total, shown, groups:[{hash, size, paths:[{path, mtime, inode,",
                 "dups_exclude", "excluded | not_indexed",
                 "Full Disk Access", "loosened?:actual_query", "socket_blocked", "outside that sandbox or guard"] {
        assert!(help.contains(part), "top-level help lacks {part:?}");
    }
    // The 配置与更新… window's commands: each at the start of a line, as the shared layer words them.
    for line in ["  config status  ", "  update check  ", "  config export -o <file>  ", "  config import <file> --yes  ",
                 "  config sync on|off --yes  ", "  config language  ", "  config language set system|zh-Hans|en --yes  ",
                 "  update install --yes  "] {
        assert!(help.lines().any(|l| l.starts_with(line)), "{line:?} is not listed as a command");
    }
    for part in ["config status  {ok, command,", "sync_status:{text, at, from", "update check   {ok, command,", "update install {ok, command,",
                 "confirmation_required", "file_exists", "not_running", "manual_install", "cleanup_failed", "打开「配置与更新…」窗口",
                 "trash       {ok, command, count, trashed:[{path, trash_path}]}", "hotkey      {ok, command, running, hotkey:",
                 "login-item  {ok, command, running, login_item", "menu-bar    {ok, command, running, menu_bar",
                 "diagnostics {ok, command, diagnostics:{…}}", "feedback    {ok, command, feedback:{description, diagnostics:{…}}}", "menu_bar_failed", "trash_failed", "in_use", "invalid_shortcut", "login_item_failed",
                 "app_outdated", "update install in 720 s"] {
        assert!(help.contains(part), "top-level help lacks {part:?}");
    }
    // Every item of the windows has a command or is listed as window-only: nothing is announced as missing.
    for gone in ["NO COMMAND YET", "暂无命令", "shared lifecycle window", "升级到新版 / 下载新版"] {
        assert!(!help.contains(gone), "top-level help still says {gone:?}");
    }
    let (commands, window_only) = help.split_once("WINDOW ONLY").unwrap();
    assert!(commands.contains("升级到新版：与窗口「升级到新版…」同一条路") && !window_only.contains("升级到新版"));
    assert!(commands.contains("Move to Trash (⌘⌫)") && !window_only.contains("Move to Trash"));
    // One help text for all of them, by any of their names.
    let lifecycle = sift(&support, &["help", "update"]).1;
    for args in [vec!["config", "sync", "--help"], vec!["update", "check", "--help"], vec!["help", "config", "export"],
                 vec!["config", "language", "--help"], vec!["help", "config", "language", "set"],
                 vec!["update", "install", "--help"], vec!["help", "update", "install"]] {
        assert_eq!(sift(&support, &args).1, lifecycle, "sift {args:?}");
    }
    assert!(lifecycle.contains("sift config language set system|zh-Hans|en --yes [--dry-run] [--json]") && lifecycle.contains("language_not_saved"));
    assert!(lifecycle.contains("sift config sync on|off --yes [--dry-run] [--json]") && lifecycle.contains("EXIT and code:"));
    assert!(lifecycle.contains("sift update install --yes [--dry-run] [--json]") && lifecycle.contains("sync_status:{text, at, from, live}")
        && !lifecycle.contains("暂无命令"));
    // The window's own actions have one help text per command family.
    let hotkey = sift(&support, &["help", "hotkey"]).1;
    for args in [vec!["hotkey", "--help"], vec!["hotkey", "set", "--help"], vec!["help", "hotkey", "clear"]] {
        assert_eq!(sift(&support, &args).1, hotkey, "sift {args:?}");
    }
    assert!(hotkey.contains("previous shortcut stays active") && sift(&support, &["trash", "--help"]).1.contains("--yes")
        && sift(&support, &["login-item", "--help"]).1.contains("Open Sift at login"));
    // A retained configuration flag must not promise a removed second input or shortcut.
    for args in [vec!["help", "search"], vec!["help", "status"], vec!["help", "config", "export"]] {
        let text = sift(&support, &args).1;
        assert!(text.contains("one query field"), "{args:?} help must describe the single input");
        for old in ["⌘D field", "folder field visibility", "folder field, global"] {
            assert!(!text.contains(old), "{args:?} help still promises {old}");
        }
    }
    // Same text without a command and through `help`; none of them touched the support dir.
    assert_eq!(sift(&support, &[]).1, help);
    assert_eq!(sift(&support, &["help"]).1, help);
    assert_eq!(fs::read_dir(&support).unwrap().count(), 0);
    let _ = fs::remove_dir_all(&support);
}

/// `words` as a command name in a sentence of the help: not inside a longer name.
fn names(text: &str, words: &str) -> bool {
    let part = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
    text.match_indices(words).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(part) && !text[at + words.len()..].chars().next().is_some_and(part)
    })
}

/// The commands are declared once (COMMANDS in src/bin/sift.rs): `sift manifest --json` is that
/// table as data, and the help and the dispatch come from the same rows. Every command the
/// manifest lists answers `help`, has its USAGE line if it declares one, and is named in READ
/// COMMANDS or WRITE COMMANDS as its kind says; every window feature is there once.
#[test]
fn manifest_help_and_dispatch_come_from_one_table() {
    let support = unique_dir("manifest");
    let v = sift_json(&support, &["manifest", "--json"], 0);
    assert_eq!((v["ok"].clone(), v["command"].clone(), v["name"].clone(), v["title"].clone(), v["manifest"].clone(), v["settings"].clone()),
               (true.into(), "manifest".into(), "sift".into(), "Sift".into(), 1.into(), serde_json::json!([])), "{v}");
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"), "outside an app bundle the version is the CLI's");
    // Text is the same object, indented.
    let (rc, text, err) = sift(&support, &["manifest"]);
    assert_eq!((rc, err.as_str()), (0, ""));
    assert!(text.starts_with("{\n") && serde_json::from_str::<Value>(&text).unwrap() == v);

    let help = sift(&support, &["--help"]).1;
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    let between = |from: &str, to: &str| flat.split_once(from).unwrap().1.split_once(to).unwrap().0.to_owned();
    let (reads, writes) = (between("READ COMMANDS", "WRITE COMMANDS:"), between("WRITE COMMANDS:", "No command opens a window"));
    let commands = v["commands"].as_array().unwrap();
    let mut seen = std::collections::BTreeSet::new();
    for command in commands {
        let words = command["command"].as_str().unwrap();
        assert!(seen.insert(words), "{words} is declared twice");
        let kind = command["kind"].as_str().unwrap();
        assert!(matches!(kind, "read" | "write") && !command["summary"].as_str().unwrap().is_empty(), "{command}");
        assert!(names(if kind == "read" { &reads } else { &writes }, words), "{words} ({kind}) is not named in the top-level help's list of {kind} commands");
        if let Some(usage) = command["usage"].as_str() {
            assert!(usage.starts_with(&format!("sift {words}")) && help.lines().any(|l| l.starts_with(&format!("  {usage}"))), "{usage:?} is not a USAGE line");
        }
        // `help <words>` and `<words> --help` are one text. `help` itself has none (it prints the top-level help).
        let topic: Vec<&str> = std::iter::once("help").chain(words.split(' ')).collect();
        let (rc, text, _) = sift(&support, &topic);
        if words == "help" {
            assert_eq!(rc, 2);
            continue;
        }
        assert!(rc == 0 && !text.is_empty(), "sift {topic:?}");
        let direct: Vec<&str> = words.split(' ').chain(["--help"]).collect();
        assert_eq!(sift(&support, &direct), (0, text, String::new()), "sift {direct:?}");
        // Other spellings of the first word run the same command.
        for alias in command["aliases"].as_array().into_iter().flatten() {
            assert_eq!(sift(&support, &[alias.as_str().unwrap(), "--bogus-option"]).2, sift(&support, &[words, "--bogus-option"]).2, "{alias}");
        }
    }
    for expected in ["search", "config", "config set", "config language set", "update", "update check", "index", "export", "trash put-back", "manifest", "help"] {
        assert!(seen.contains(expected), "{expected} is not in the manifest");
    }
    // Longer words win, and only as leading words: this is `config` with a stray word, not `config set`.
    assert!(sift(&support, &["config", "--json", "set"]).2.contains("unexpected argument \"set\" for `sift config`"));
    assert!(sift(&support, &["Search", "x"]).2.contains("unknown command \"Search\""));

    // Features: each window feature once, done by a command of the table or left to a person with a reason.
    let features = v["features"].as_array().unwrap();
    let mut feature_names = std::collections::BTreeSet::new();
    let (mut by_command, mut by_person) = (0, 0);
    for feature in features {
        let name = feature["name"].as_str().unwrap();
        assert!(feature_names.insert(name), "the feature {name:?} is listed twice");
        match (feature["command"].as_str(), feature["human"].as_str()) {
            (Some(command), None) => {
                let words = command.strip_prefix("sift ").unwrap_or_else(|| panic!("{command:?} is not a sift command"));
                let row = commands.iter().find(|c| c["command"] == words).unwrap_or_else(|| panic!("{name:?} names {command:?}, which is not declared"));
                assert!(row["features"].as_array().unwrap().iter().any(|f| f == name));
                by_command += 1;
            }
            (None, Some(reason)) => {
                assert!(!reason.is_empty());
                by_person += 1;
            }
            _ => panic!("{feature} needs a command or a reason"),
        }
    }
    assert_eq!(by_command, commands.iter().map(|c| c["features"].as_array().unwrap().len()).sum::<usize>());
    assert!(by_command > 50 && by_person > 20, "{by_command} by command, {by_person} window only");
    assert_eq!(fs::read_dir(&support).unwrap().count(), 0, "manifest and help wrote nothing");
    let _ = fs::remove_dir_all(&support);
}

#[test]
fn put_back_requires_confirmation_and_the_running_app() {
    let support = unique_dir("put-back");
    for (args, code, reason) in [
        (vec!["trash", "put-back", "--yes"], 2, "usage"),
        (vec!["trash", "put-back", "/example"], 2, "confirmation_required"),
        (vec!["trash", "put-back", "/example", "--yes"], 3, "not_running"),
    ] {
        let response = sift_json(&support, &args, code);
        assert_eq!(response["command"], "trash put-back");
        assert_eq!(response["error"]["code"], reason);
    }
    let _ = fs::remove_dir_all(&support);
}

/// The component's feature registration (sop.agent_cli.features in project.yaml, the private
/// working tree's file; absent from the public source snapshot) is generated from
/// `sift manifest --json` and must not fall behind it: same entries, same order.
#[test]
fn feature_registration_is_the_manifest() {
    let Ok(project) = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../project.yaml")) else {
        return;
    };
    let scalar = |raw: &str| -> String {
        let raw = raw.trim();
        if raw.starts_with('"') { serde_json::from_str(raw).unwrap_or_else(|e| panic!("{raw}: {e}")) } else { raw.to_owned() }
    };
    let block = project.split_once("# >>> 生成段：").expect("project.yaml has no generated block under sop.agent_cli.features").1;
    let block = block.split_once("# <<< 生成段结束").expect("the generated block has no end marker").0;
    let mut registered: Vec<(String, String, String)> = Vec::new();
    for line in block.lines().skip(1) {
        let line = line.trim_start();
        if let Some(name) = line.strip_prefix("- name:") {
            registered.push((scalar(name), String::new(), String::new()));
        } else if let Some((kind, value)) = line.split_once(':') {
            let last = registered.last_mut().expect("a kind line before any name");
            (last.1, last.2) = (kind.to_owned(), scalar(value));
        }
    }
    let support = unique_dir("registration");
    let v = sift_json(&support, &["manifest", "--json"], 0);
    let declared: Vec<(String, String, String)> = v["features"].as_array().unwrap().iter().map(|feature| {
        let (kind, value) = feature.as_object().unwrap().iter().find(|(key, _)| *key != "name").unwrap();
        (feature["name"].as_str().unwrap().to_owned(), kind.clone(), value.as_str().unwrap().to_owned())
    }).collect();
    assert!(registered == declared,
            "project.yaml's sop.agent_cli.features is behind the command table: run agent_cli_manifest.py --project project.yaml --command <built sift>\n\
             only registered: {:?}\nonly declared: {:?}",
            registered.iter().filter(|r| !declared.contains(r)).collect::<Vec<_>>(), declared.iter().filter(|d| !registered.contains(d)).collect::<Vec<_>>());
    // Nothing is registered by hand next to the generated block.
    let features = project.split_once("\n  agent_cli:").unwrap().1.split_once("\n    features:").unwrap().1;
    let by_hand = features.split_once("# >>> 生成段：").unwrap().0;
    assert!(!by_hand.contains("- name:"), "hand-written entries before the generated block: {by_hand}");
    let _ = fs::remove_dir_all(&support);
}

/// `sift history` reads the window's saved recent searches and never writes: here from
/// a private plist (SIFT_PREFS_DOMAIN), so the user's own preferences are not read.
#[test]
fn history_reads_the_saved_recent_searches_only() {
    let support = unique_dir("history");
    let plist = support.join("prefs.plist");
    let long = "长".repeat(200);
    fs::write(&plist, format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\
         <key>recentSearches</key><array><string>年度报告 ext:docx</string><string>readme !old</string>\
         <string>{long}</string></array><key>caseInsensitive</key><false/><key>hotkey</key><string>49:1179648</string>\
         </dict></plist>\n"
    )).unwrap();
    let before = fs::read(&plist).unwrap();
    let domain = support.join("prefs");
    let run = |args: &[&str], domain: &Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_sift"))
            .args(args)
            .env("SIFT_SUPPORT_DIR", &support)
            .env("SIFT_PREFS_DOMAIN", domain)
            .output()
            .expect("run sift");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let (rc, out) = run(&["history", "--json"], &domain);
    assert_eq!(rc, 0, "{out}");
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((v["ok"].clone(), v["total"].clone()), (true.into(), 3.into()));
    assert_eq!(v["items"], serde_json::json!(["年度报告 ext:docx", "readme !old", long]));
    // --limit shortens the list, not the total; the last of two limits wins.
    let (_, out) = run(&["history", "--json", "--limit", "1", "-n", "2"], &domain);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((v["total"].clone(), v["items"].as_array().unwrap().len()), (3.into(), 2));
    assert_eq!(run(&["history", "-n", "1"], &domain), (0, "年度报告 ext:docx\n".to_owned()));
    // 0 means all, as for `search --limit`.
    let (_, out) = run(&["history", "--json", "--limit", "0"], &domain);
    assert_eq!(serde_json::from_str::<Value>(out.trim()).unwrap()["items"].as_array().unwrap().len(), 3);
    // The same private domain feeds the window preferences in `status`.
    let (rc, out) = run(&["status", "--json"], &domain);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(rc, 3);
    assert_eq!((v["gui"]["case_insensitive"].clone(), v["gui"]["hotkey"]["combo"].clone()), (false.into(), "cmd+shift+space".into()));
    // No saved history is an empty list and still exit 0.
    let (rc, out) = run(&["history", "--json"], &support.join("absent"));
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["total"].clone(), v["items"].clone()), (0, 0.into(), serde_json::json!([])));
    // A wrong option fails with the shared failure object.
    let (rc, out) = run(&["history", "--json", "--clear"], &domain);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["ok"].clone(), v["exit"].clone()), (2, false.into(), 2.into()));
    assert!(v["error"].as_str().unwrap().contains("--clear"));
    // Read-only: the plist is untouched and nothing else appeared next to it.
    assert_eq!(fs::read(&plist).unwrap(), before);
    assert_eq!(fs::read_dir(&support).unwrap().count(), 1);
    let _ = fs::remove_dir_all(&support);
}

/// `sift history clear --yes` is the ⌘Y menu's Clear Recent Searches: it removes that one
/// preference (here in a private plist) and nothing else, and only with --yes.
#[test]
fn history_clear_removes_the_recent_searches_and_nothing_else() {
    let support = unique_dir("history-clear");
    let plist = support.join("prefs.plist");
    fs::write(&plist, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict>\
         <key>recentSearches</key><array><string>年度报告 ext:docx</string><string>readme !old</string></array>\
         <key>caseInsensitive</key><false/><key>hotkey</key><string>49:1179648</string></dict></plist>\n").unwrap();
    let before = fs::read(&plist).unwrap();
    let domain = support.join("prefs");
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_sift"))
            .args(args)
            .env("SIFT_SUPPORT_DIR", &support)
            .env("SIFT_PREFS_DOMAIN", &domain)
            .output()
            .expect("run sift");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let json = |text: &str| serde_json::from_str::<Value>(text.trim()).unwrap_or_else(|e| panic!("no JSON ({e}): {text}"));
    // Without --yes nothing is removed; help and typos never clear either.
    let (rc, out, err) = run(&["history", "clear", "--json"]);
    let v = json(&out);
    assert_eq!((rc, v["ok"].clone(), v["code"].clone(), v["command"].clone(), v["exit"].clone()),
               (2, false.into(), "confirmation_required".into(), "history clear".into(), 2.into()), "{v}");
    assert!(v["error"].as_str().unwrap().contains("--yes") && err.starts_with("sift: "));
    assert_eq!(run(&["history", "clear"]).0, 2);
    assert_eq!(run(&["history", "clear", "--yes", "--help"]).0, 0);
    assert_eq!(run(&["help", "history", "clear"]).0, 0);
    for args in [vec!["history", "clear", "--yes", "extra"], vec!["history", "clear", "--yes", "--bogus"], vec!["history", "--yes"]] {
        assert_eq!(run(&args).0, 2, "sift {args:?}");
    }
    assert_eq!(fs::read(&plist).unwrap(), before);
    assert_eq!(json(&run(&["history", "--json"]).1)["total"], 2);

    // With --yes: one JSON line (with or without --json), the list is gone, the other preferences stay.
    let (rc, out, _) = run(&["history", "clear", "--yes"]);
    assert_eq!((rc, json(&out)), (0, serde_json::json!({"ok": true, "command": "history clear", "cleared": 2})));
    let v = json(&run(&["history", "--json"]).1);
    assert_eq!((v["total"].clone(), v["items"].clone()), (0.into(), serde_json::json!([])));
    let gui = json(&run(&["status", "--json"]).1)["gui"].clone();
    assert_eq!((gui["case_insensitive"].clone(), gui["hotkey"]["combo"].clone()), (false.into(), "cmd+shift+space".into()));
    // Clearing an empty history is success too.
    let (rc, out, _) = run(&["history", "clear", "--yes", "--json"]);
    assert_eq!((rc, json(&out)["cleared"].clone()), (0, 0.into()));
    let _ = fs::remove_dir_all(&support);
}

#[test]
fn socket_denial_is_an_error_and_never_starts_another_app() {
    use std::os::unix::net::UnixListener;
    let support = unique_dir("blocked");
    let socket = sift_core::config::socket_path_in(&support);
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    // A genuine macOS seatbelt denial against a listening private socket, without
    // changing the owner's socket permissions or synthesizing an IPC error.
    for args in [vec!["status", "--json"], vec!["search", "readme", "--json"],
                 vec!["start", "--json"], vec!["start", "--dry-run", "--json"],
                 vec!["menu-bar", "--json"], vec!["menu-bar", "off", "--json"],
                 vec!["diagnostics", "--json"], vec!["feedback", "--description", "x", "--json"]] {
        let out = Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)(deny network-outbound)"])
            .arg(env!("CARGO_BIN_EXE_sift")).args(&args)
            .env("SIFT_SUPPORT_DIR", &support).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {stdout} {stderr}");
        let v: Value = serde_json::from_str(stdout.trim()).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["code"], "socket_blocked");
        assert_eq!(v["exit"], 2);
        assert!(v.get("running").is_none() && v.get("started").is_none() && v.get("would_run").is_none(), "{v}");
        // The commands added later give the reason as an object.
        let error = v["error"].as_str().or_else(|| v["error"]["message"].as_str()).unwrap();
        assert_eq!(v["error"].is_object(), ["menu-bar", "diagnostics", "feedback"].contains(&args[0]), "{v}");
        // The hint is for anyone's Mac: no path from the author's machine.
        assert!(error.contains("outside that sandbox or guard") && !error.contains("~/"), "{error}");
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }
    drop(listener);
    // A stale socket (ECONNREFUSED), like a missing one, still means not running.
    assert_eq!(sift_json(&support, &["status", "--json"], 3)["running"], false);
    fs::remove_dir_all(support).unwrap();
}

#[test]
fn not_running_reports_disk_state_and_exit_3() {
    let support = unique_dir("down");
    let v = sift_json(&support, &["status", "--json"], 3);
    assert_eq!((v["ok"].clone(), v["running"].clone(), v["exit"].clone()), (true.into(), false.into(), 3.into()));
    assert!(v["snapshot"].is_null() && v["rebuild_required"] == false && v["gui"].is_object());
    fs::write(support.join("rebuild-required"), "test marker\nflags=UserDropped\n").unwrap();
    let v = sift_json(&support, &["status", "--json"], 3);
    assert_eq!(v["rebuild_required"], true);
    let v = sift_json(&support, &["search", "--json", "x"], 3);
    assert_eq!((v["ok"].clone(), v["running"].clone()), (false.into(), false.into()));
    assert_eq!(sift(&support, &["rescan"]).0, 3);
    assert_eq!(sift(&support, &["config", "set", "--ignore-add", "/tmp/x"]).0, 3);
    // Idempotent: nothing to quit is success.
    assert_eq!(sift_json(&support, &["quit", "--json"], 0)["running"], false);
    // --dry-run works from config.json without the app and writes nothing.
    let v = sift_json(&support, &["config", "set", "--ignore-add", "~/Downloads", "--dry-run"], 0);
    assert_eq!((v["changed"].clone(), v["saved"].clone()), (true.into(), false.into()));
    assert!(!support.join("config.json").exists());
    let _ = fs::remove_dir_all(&support);
}

#[test]
fn live_cli_through_the_shared_service() {
    let _only = only_engine();
    let root = unique_dir("root");
    let support = unique_dir("support");
    fs::create_dir_all(root.join("docs")).unwrap();
    fs::create_dir_all(root.join("skipme")).unwrap();
    // Mixed case on purpose: byte order and the engine's order differ. Queries use `*.md`
    // so ancestors of the temp root (random /var/folders names) never match.
    for name in ["README.md", "readme-notes.txt", "Zeta.md", "alpha.md", "Alpha-2.md", "beta.MD"] {
        fs::write(root.join("docs").join(name), name).unwrap();
    }
    fs::write(root.join("skipme/hidden-target.md"), "x").unwrap();
    let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: support.clone() }
        .normalized();
    config.save().unwrap();

    let engine = Engine::start(config.clone());
    wait_until("index ready", Duration::from_secs(30), || engine.status.state() == EngineState::Ready);
    let quit = Arc::new(AtomicBool::new(false));
    let flag = quit.clone();
    let service = Service::new(engine.clone(), Box::new(move || flag.store(true, Ordering::SeqCst)));
    let server = ipc::Server::start(service.clone()).unwrap();

    // Search JSON carries the case mode, index health and the Created column.
    let v = sift_json(&support, &["search", "--json", "--limit", "0", "-i", "readme"], 0);
    assert_eq!((v["live"].clone(), v["case_insensitive"].clone(), v["state"].clone()), (true.into(), true.into(), "ready".into()));
    assert_eq!((v["rebuild_required"].clone(), v["repairing"].clone(), v["total"].clone()), (false.into(), false.into(), 2.into()));
    assert!(v["results"][0]["ctime"].as_u64().is_some_and(|c| c > 0), "{v}");
    // The CLI default stays case-sensitive (and says so).
    let v = sift_json(&support, &["search", "--json", "--limit", "0", "--match-case", "readme"], 0);
    assert_eq!(v["case_insensitive"], false);
    assert_eq!(paths(&v), vec![root.join("docs/readme-notes.txt").to_string_lossy()]);

    // Live name sort = the engine's order (ASCII-case-insensitive, then bytes).
    let live_sorted = paths(&sift_json(&support, &["search", "--json", "-n", "0", "-i", "--sort", "name", "*.md"], 0));
    let expected: Vec<String> = ["Alpha-2.md", "alpha.md", "beta.MD", "hidden-target.md", "README.md", "Zeta.md"]
        .iter()
        .map(|n| if *n == "hidden-target.md" { root.join("skipme").join(n) } else { root.join("docs").join(n) })
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    assert_eq!(live_sorted, expected);

    // A folder next to a file name finds nothing as written (one name would need both),
    // so the looser reading answers: the folder may be anywhere above the file.
    let notes = vec![root.join("docs/readme-notes.txt").to_string_lossy().into_owned()];
    for query in [&["docs/", "notes"][..], &["/docs/", "notes"], &["docs", "notes"], &["docs/notes"], &["docs/", "ext:txt"]] {
        let args = [&["search", "--json", "-n", "0", "-i"][..], query].concat();
        assert_eq!(paths(&sift_json(&support, &args, 0)), notes, "{query:?}");
    }
    // Nothing under that folder: still no result, and no error.
    assert_eq!(sift_json(&support, &["search", "--json", "-i", "skipme/", "notes"], 1)["total"], 0);
    // A query that finds something as written is never widened: `docs/ ` alone is the folder.
    assert_eq!(paths(&sift_json(&support, &["search", "--json", "-i", "docs/"], 0)), vec![root.join("docs").to_string_lossy()]);

    // Both transports report the exact expansion, without labelling strict or failed searches.
    sift_json(&support, &["flush"], 0);
    for offline in [false, true] {
        let base = if offline { vec!["search", "--json", "-i", "--offline"] } else { vec!["search", "--json", "-i"] };
        for (query, expected) in [
            ("docs/ notes", "*docs*/** notes"),
            ("docs notes", "(docs|*docs*/**) (notes|*notes*/**)"),
            ("docs/notes", "*docs*/**/*notes*"),
        ] {
            let args = [base.as_slice(), &[query]].concat();
            let value = sift_json(&support, &args, 0);
            assert_eq!(value["loosened"], expected, "{args:?}: {value}");
            assert_eq!(paths(&value), notes);
        }
        for (query, exit) in [("docs/", 0), ("skipme/ notes", 1), ("\"docs notes\"", 1)] {
            let value = sift_json(&support, &[base.as_slice(), &[query]].concat(), exit);
            assert!(value.get("loosened").is_none(), "{query}: {value}");
        }
    }

    // Status: live settings, walk counter, permission and login-item fields.
    let status = sift_json(&support, &["status", "--json"], 0);
    for key in ["include_paths", "walks", "last_walk", "last_audit", "full_disk_access", "login_item", "app", "gui", "support_dir"] {
        assert!(status.get(key).is_some(), "status lacks {key}: {status}");
    }
    assert_eq!(status["running"], true);
    let walks = status["walks"].as_u64().unwrap();
    assert!(walks >= 1, "the first walk is counted");

    // `rescan --help` prints help and starts nothing.
    assert_eq!(sift(&support, &["rescan", "--help"]).0, 0);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(sift_json(&support, &["status", "--json"], 0)["walks"], walks);

    // config set: dry run changes nothing on disk or in the app.
    let skip = root.join("skipme");
    let skip_arg = skip.to_str().unwrap();
    let saved = fs::read(support.join("config.json")).unwrap();
    let v = sift_json(&support, &["config", "set", "--ignore-add", skip_arg, "--dry-run"], 0);
    assert_eq!((v["changed"].clone(), v["saved"].clone(), v["dry_run"].clone()), (true.into(), false.into(), true.into()));
    assert_eq!(saved, fs::read(support.join("config.json")).unwrap());
    // Real change: same path as Settings › Save & Re-index; status is current at once.
    let v = sift_json(&support, &["config", "set", "--ignore-add", skip_arg, "--wait", "30"], 0);
    assert_eq!((v["changed"].clone(), v["reindexing"].clone(), v["saved"].clone()), (true.into(), true.into(), true.into()));
    assert_eq!(v["state"], "ready");
    let status = sift_json(&support, &["status", "--json"], 0);
    assert!(status["ignore_paths"].as_array().unwrap().iter().any(|p| p == skip_arg), "{status}");
    assert!(status["walks"].as_u64().unwrap() > walks);
    assert!(Config::load(&support).unwrap().ignore_paths.contains(&skip));
    assert_eq!(sift(&support, &["search", "hidden-target"]).0, 1);
    // The same change again is a no-op (no re-index).
    let v = sift_json(&support, &["config", "set", "--ignore-add", skip_arg], 0);
    assert_eq!((v["changed"].clone(), v["reindexing"].clone()), (false.into(), false.into()));

    // rescan --wait returns after the new walk is ready.
    let before = sift_json(&support, &["status", "--json"], 0)["walks"].as_u64().unwrap();
    let v = sift_json(&support, &["rescan", "--wait", "30"], 0);
    assert_eq!(v["walks_before"], before);
    assert!(v["walks"].as_u64().unwrap() > before && v["state"] == "ready", "{v}");

    // quit replies first, then asks the host to terminate (the app maps this to ⌘Q).
    let v = sift_json(&support, &["quit", "--json"], 0);
    assert_eq!(v["pid"], std::process::id());
    wait_until("quit hook", Duration::from_secs(5), || quit.load(Ordering::SeqCst));
    // Waiting on a process that does not exit times out with exit 4.
    assert_eq!(sift_json(&support, &["quit", "--wait", "0.3", "--json"], 4)["ok"], false);

    // Offline search sorts exactly like the live engine.
    let live_path_sorted = paths(&sift_json(&support, &["search", "--json", "-n", "0", "-i", "--sort", "path", "*.md"], 0));
    let live_name_sorted = paths(&sift_json(&support, &["search", "--json", "-n", "0", "-i", "--sort", "name", "*.md"], 0));
    drop(server);
    engine.shutdown();
    let v = sift_json(&support, &["search", "--offline", "--json", "-n", "0", "-i", "--sort", "name", "*.md"], 0);
    assert_eq!(v["live"], false);
    assert!(v["snapshot"]["bytes"].as_u64().is_some_and(|b| b > 0));
    assert_eq!(paths(&v), live_name_sorted);
    let v = sift_json(&support, &["search", "--offline", "--json", "-n", "0", "-i", "--sort", "path", "*.md"], 0);
    assert_eq!(paths(&v), live_path_sorted);
    // And the library call the offline CLI uses agrees with the engine's comparator.
    let mut offline = Offline::open(&config_after(&support)).unwrap();
    let hits = offline.search(None, Some("*.md".into()), true).unwrap();
    let sorted = offline.sort(hits, SortKey::Name, false);
    let names: Vec<String> = offline.rows(&sorted).into_iter().map(|r| r.path.to_string_lossy().into_owned()).collect();
    assert_eq!(names, live_name_sorted);

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&support);
}

fn config_after(support: &Path) -> Config {
    Config::load(support).unwrap()
}

fn group_paths(v: &Value) -> Vec<Vec<String>> {
    v["groups"].as_array().unwrap().iter()
        .map(|g| g["paths"].as_array().unwrap().iter().map(|p| p["path"].as_str().unwrap().to_owned()).collect())
        .collect()
}

/// Every entry under `dir` with what a write (or a read that records itself) would change.
/// Contents are not read here: that alone would move the access time.
fn fingerprint(dir: &Path) -> Vec<(PathBuf, [i64; 8])> {
    use std::os::unix::fs::MetadataExt;
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let m = fs::symlink_metadata(&path).unwrap();
        if m.is_dir() {
            out.extend(fingerprint(&path));
        } else if m.is_file() {
            out.push((path, [m.ino() as i64, m.size() as i64, m.mode() as i64, m.atime(), m.atime_nsec(), m.mtime(), m.mtime_nsec(), m.ctime_nsec()]));
        }
    }
    out.sort();
    out
}

/// `sift dups` on the live index: identical contents only, the filters, the places it
/// never opens (a file there has no read permission, so opening it would show up as
/// `unreadable`), the settings' dups_exclude without a re-index, and no writes.
#[test]
fn dups_lists_identical_files_and_leaves_excluded_places_alone() {
    use std::os::unix::fs::PermissionsExt;
    let _only = only_engine();
    // Accent and case on purpose: exclusions are matched in the disk's own spelling.
    let root = unique_dir("dups-root");
    let support = unique_dir("dups-support");
    let put = |name: &str, data: &[u8]| {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path.to_string_lossy().into_owned()
    };
    let trap = |name: &str, data: &[u8]| {
        put(name, data);
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o000)).unwrap();
    };
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let mut near = big.clone();
    near[150_000] ^= 1;
    let (b1, b2) = (put("docs/a.bin", &big), put("work/deep/a copy.BIN", &big));
    put("docs/near.bin", &near);
    let (t1, t2, t3) = (put("docs/note.txt", b"hello dup"), put("work/note.md", b"hello dup"), put("work/noteC.txt", b"hello dup"));
    put("docs/other.txt", b"HELLO DUP");
    put("docs/empty1.txt", b"");
    put("docs/empty2.txt", b"");
    put("docs/alone.txt", b"nobody has this size");
    let hard = root.join("work/note-hard.md");
    fs::hard_link(root.join("work/note.md"), &hard).unwrap();
    std::os::unix::fs::symlink(root.join("docs/note.txt"), root.join("docs/zlink.txt")).unwrap();
    std::os::unix::fs::symlink(root.join("docs"), root.join("docs-link")).unwrap();
    // Never opened, wherever they are.
    for name in [".git/note.txt", "work/node_modules/p/note.txt", "X.app/Contents/note.txt", "home/Library/Caches/note.txt",
                 "home/Library/Containers/c/Data/tmp/note.txt", "Séc ret/inner/note.txt", "Séc ret/note.txt", "leave/note.txt"] {
        trap(name, b"hello dup");
    }
    let unreadable = put("home/Library/Containers/c/Data/Documents/x.txt", b"hello dup");
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();

    let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![], support_dir: support.clone() }
        .normalized();
    config.save().unwrap();
    assert!(!fs::read_to_string(support.join("config.json")).unwrap().contains("dups_exclude"));
    let engine = Engine::start(config.clone());
    wait_until("index ready", Duration::from_secs(30), || engine.status.state() == EngineState::Ready);
    let service = Service::new(engine.clone(), Box::new(|| {}));
    let server = ipc::Server::start(service.clone()).unwrap();
    let walks = sift_json(&support, &["status", "--json"], 0)["walks"].clone();

    // The exclusion goes through the app, at once and without a re-index; another letter
    // case names the same folder.
    let private = root.join("Séc ret");
    let typed = root.join("séC RET");
    let v = sift_json(&support, &["config", "set", "--dups-exclude-add", typed.to_str().unwrap()], 0);
    assert_eq!((v["changed"].clone(), v["reindexing"].clone(), v["saved"].clone()), (true.into(), false.into(), true.into()), "{v}");
    let v = sift_json(&support, &["config", "set", "--dups-exclude-add", typed.to_str().unwrap()], 0);
    assert_eq!(v["changed"], false);
    assert_eq!(sift_json(&support, &["config", "--json"], 0)["dups_exclude"], serde_json::json!([typed]));
    assert_eq!(sift_json(&support, &["status", "--json"], 0)["walks"], walks);
    assert!(sift_json(&support, &["status", "--json"], 0).get("dups_exclude").is_none(), "diagnostics are made from status");
    // Names stay searchable.
    assert_eq!(sift(&support, &["search", "--dir", private.to_str().unwrap(), "note.txt"]).0, 0);

    let leave = root.join("leave");
    let args = ["dups", "--json", "--timeout", "60", "--exclude", leave.to_str().unwrap()];
    let before = (fingerprint(&root), fs::read_dir(&support).unwrap().count());
    let v = sift_json(&support, &args, 0);
    // Nothing was written: sizes, every time stamp (also access times) and modes stay.
    let after = fingerprint(&root);
    for (was, is) in before.0.iter().zip(&after) {
        assert_eq!(was, is);
    }
    assert_eq!((before.0.len(), before.1), (after.len(), fs::read_dir(&support).unwrap().count()));
    let mut notes = vec![t1.clone(), hard.to_string_lossy().into_owned(), t3.clone()];
    notes.sort();
    assert_eq!(group_paths(&v), vec![vec![b1.clone(), b2.clone()], notes.clone()], "{v}");
    assert_eq!((v["ok"].clone(), v["command"].clone(), v["total"].clone(), v["shown"].clone()), (true.into(), "dups".into(), 2.into(), 2.into()));
    assert_eq!((v["live"].clone(), v["state"].clone(), v["rebuild_required"].clone()), (true.into(), "ready".into(), false.into()));
    // The one unreadable file is the one no rule covers: none of the traps was opened.
    assert_eq!(v["unreadable"], 1, "{v}");
    assert_eq!(v["groups"][0]["size"], 300_000);
    assert_eq!((v["groups"][0]["hash"].clone(), v["groups"][1]["hash"].clone()), (shasum(&b1).into(), shasum(&t1).into()));
    // Two names of one inode are one copy that says so.
    let linked = v["groups"][1]["paths"].as_array().unwrap().iter().find(|p| p["links"] == 2).unwrap();
    assert_eq!(linked["hard_links"], serde_json::json!([t2]));
    assert!(linked["inode"].as_u64().is_some_and(|i| i > 0) && linked["mtime"].as_i64().is_some_and(|t| t > 0), "{linked}");
    let skipped = &v["skipped"];
    assert_eq!((skipped["symlinks"].clone(), skipped["hard_links"].clone(), skipped["below_min_size"].clone(), skipped["vanished"].clone()),
               (2.into(), 1.into(), 2.into(), 0.into()), "{v}");
    // Folder and contents: Séc ret (3 entries below + itself counted once) and leave.
    assert_eq!(skipped["excluded"], 4 + 2, "{v}");
    assert!(skipped["builtin"].as_u64().is_some_and(|n| n >= 9), "{v}");
    assert!(!v.to_string().contains("c ret"), "nothing below an excluded folder is named: {v}");
    assert_eq!(v["hashed"], 3 + 3, "{v}");
    // Without --exclude the trap in `leave` is tried, so the check above means something.
    assert_eq!(sift_json(&support, &["dups", "--json"], 0)["unreadable"], 2);

    // Filters. --dir through a symlink is the folder behind it: the link is asked for without
    // that folder, so its files can come from nowhere else. Nested ones count once.
    let dir = |name: &str| root.join(name).to_string_lossy().into_owned();
    let real = sift_json(&support, &["dups", "--json", "--dir", &dir("docs")], 0);
    // (How many entries are listed also depends on whether the index already knows zlink.txt for a link.)
    let files = |v: &Value| v["listed"].as_u64().is_some_and(|n| n >= 7) && v["candidates"] == 4 && v["skipped"]["symlinks"] == 1;
    assert!(files(&real), "{real}");
    let v = sift_json(&support, &["dups", "--json", "--dir", &dir("docs-link")], 0);
    assert!(files(&v), "{v}");
    let v = sift_json(&support, &["dups", "--json", "--dir", &dir("docs-link"), "--dir", &dir("work/deep")], 0);
    assert_eq!(group_paths(&v), vec![vec![b1.clone(), b2.clone()]], "{v}");
    let v = sift_json(&support, &["dups", "--json", "--dir", &dir("work"), "--dir", &dir("work/deep")], 0);
    assert_eq!((v["total"].clone(), v["listed"].clone()), (1.into(), 4.into()), "{v}");
    let v = sift_json(&support, &["dups", "--json", "--ext", ".bin"], 0);
    assert_eq!(group_paths(&v), vec![vec![b1.clone(), b2.clone()]], "{v}");
    let v = sift_json(&support, &["dups", "--json", "--ext", "md,txt", "--min-size", "9"], 0);
    assert_eq!(v["total"], 1, "{v}");
    let v = sift_json(&support, &["dups", "--json", "--min-size", "0.2mb", "--limit", "0"], 0);
    assert_eq!((group_paths(&v), v["min_size"].clone()), (vec![vec![b1.clone(), b2.clone()]], 209_715.into()), "{v}");
    let v = sift_json(&support, &["dups", "--json", "--limit", "1"], 0);
    assert_eq!((v["total"].clone(), v["shown"].clone(), group_paths(&v).len()), (2.into(), 1.into(), 1));
    // Nothing identical is a result, not a failure.
    let v = sift_json(&support, &["dups", "--json", "--min-size", "1gb"], 0);
    assert_eq!((v["ok"].clone(), v["total"].clone(), v["groups"].clone()), (true.into(), 0.into(), serde_json::json!([])));
    let (rc, out, err) = sift(&support, &["dups", "--ext", "bin"]);
    assert!(rc == 0 && out.contains(&b1) && out.contains("sha256:") && !err.contains("could not be read"), "{out} {err}");

    // A folder it must not look into is refused, also below it and through a symlink.
    std::os::unix::fs::symlink(&private, root.join("way-in")).unwrap();
    for inside in ["Séc ret", "Séc ret/inner", "way-in/inner", ".git", "work/node_modules/p", "X.app", "home/Library/Caches"] {
        let v = sift_json(&support, &["dups", "--json", "--dir", &dir(inside)], 2);
        assert_eq!((v["ok"].clone(), v["code"].clone(), v["exit"].clone()), (false.into(), "excluded".into(), 2.into()), "{inside}: {v}");
    }
    let v = sift_json(&support, &["dups", "--json", "--dir", &dir("work"), "--exclude", &root.to_string_lossy()], 2);
    assert_eq!(v["code"], "excluded");
    let v = sift_json(&support, &["dups", "--json", "--dir", support.to_str().unwrap()], 2);
    assert_eq!(v["code"], "not_indexed", "{v}");
    let v = sift_json(&support, &["dups", "--json", "--exclude", &dir("no such"), "--ext", "bin"], 0);
    assert_eq!(v["exclude_not_found"], serde_json::json!([root.join("no such")]));
    assert_eq!(sift_json(&support, &["dups", "--json", "--timeout", "0.000001"], 4)["code"], "timeout");

    // Files that appear later are found through the live index; the removed exclusion too.
    let late = put("docs/late.txt", b"hello dup");
    wait_until("late file indexed", Duration::from_secs(20), || sift(&support, &["search", "late.txt"]).0 == 0);
    assert!(group_paths(&sift_json(&support, &["dups", "--json"], 0))[1].contains(&late));
    let v = sift_json(&support, &["config", "set", "--dups-exclude-remove", typed.to_str().unwrap()], 0);
    assert_eq!((v["changed"].clone(), v["reindexing"].clone()), (true.into(), false.into()));
    assert_eq!(sift_json(&support, &["dups", "--json"], 0)["unreadable"], 4);
    assert_eq!(sift_json(&support, &["status", "--json"], 0)["walks"], walks);

    // A whole-index setting still re-indexes, and keeps the exclusions.
    sift_json(&support, &["config", "set", "--dups-exclude-add", typed.to_str().unwrap()], 0);
    let v = sift_json(&support, &["config", "set", "--ignore-add", &dir("leave"), "--wait", "30"], 0);
    assert_eq!(v["reindexing"], true);
    assert_eq!(Config::load(&support).unwrap().dups_exclude, vec![typed]);
    assert_eq!(sift_json(&support, &["dups", "--json"], 0)["unreadable"], 1);

    drop(server);
    engine.shutdown();
    let v = sift_json(&support, &["dups", "--json"], 3);
    assert_eq!((v["code"].clone(), v["running"].clone()), ("not_running".into(), false.into()));
    let _ = Command::new("/bin/chmod").args(["-R", "u+rwX"]).arg(&root).status();
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&support);
}

/// `--dir` and `--exclude` through symlinks, each link named without the folder behind it.
/// The links are there before the index is, so they are entries of their own in it.
#[test]
fn dups_takes_a_link_as_the_folder_it_leads_to() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let _only = only_engine();
    let (root, outside, support) = (unique_dir("dups-links"), unique_dir("dups-outside"), unique_dir("dups-links-support"));
    let dir = |name: &str| root.join(name).to_string_lossy().into_owned();
    for (name, data) in [("real/a.txt", "same one"), ("real/sub/b.txt", "same one"), ("real/sub/c.txt", "same one"), ("other/d.txt", "same one"),
                         ("other/e.txt", "same one"), ("private/inner/x.txt", "same one"), ("private/y.txt", "same one")] {
        fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
        fs::write(root.join(name), data).unwrap();
    }
    // Opening one of these would show up as `unreadable`.
    for name in ["private/inner/x.txt", "private/y.txt"] {
        fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o000)).unwrap();
    }
    fs::write(outside.join("a.txt"), "same one").unwrap();
    fs::write(outside.join("b.txt"), "same one").unwrap();
    symlink(root.join("real"), root.join("link")).unwrap();
    symlink("real", root.join("relative")).unwrap();
    symlink("link", root.join("chain")).unwrap();
    symlink("real/a.txt", root.join("to-file")).unwrap();
    symlink(&root, root.join("real/up")).unwrap();
    symlink(root.join("private"), root.join("way-in")).unwrap();
    symlink("way-in", root.join("way-round")).unwrap();
    symlink(&outside, root.join("out")).unwrap();
    symlink("loop", root.join("loop")).unwrap();
    symlink("nowhere", root.join("dangling")).unwrap();

    let config = Config { root: root.clone(), ignore_paths: vec![], include_paths: vec![], dups_exclude: vec![root.join("private")], support_dir: support.clone() }
        .normalized();
    config.save().unwrap();
    let engine = Engine::start(config.clone());
    wait_until("index ready", Duration::from_secs(30), || engine.status.state() == EngineState::Ready);
    let service = Service::new(engine.clone(), Box::new(|| {}));
    let server = ipc::Server::start(service.clone()).unwrap();
    // What the links are in the index: entries that find nothing below them.
    for link in ["link", "way-in", "out"] {
        assert_eq!(sift(&support, &["search", "--dir", root.to_str().unwrap(), link]).0, 0, "{link} is in the index");
    }
    let dups = |args: &[&str], rc: i32| sift_json(&support, &[&["dups", "--json", "--timeout", "60"], args].concat(), rc);

    // The folder behind the link, under its real path.
    let want = vec![vec![dir("real/a.txt"), dir("real/sub/b.txt"), dir("real/sub/c.txt")]];
    for asked in ["real", "link", "link/", "relative", "chain"] {
        let v = dups(&["--dir", &dir(asked)], 0);
        assert_eq!((group_paths(&v), v["total"].clone(), v["candidates"].clone(), v["skipped"]["symlinks"].clone()),
                   (want.clone(), 1.into(), 3.into(), 1.into()), "{asked}: {v}");
    }
    assert_eq!(group_paths(&dups(&["--dir", &dir("chain/sub")], 0)), vec![vec![dir("real/sub/b.txt"), dir("real/sub/c.txt")]]);
    let v = dups(&["--dir", &dir("link"), "--dir", &dir("real"), "--dir", &dir("chain/sub")], 0);
    assert_eq!((group_paths(&v), v["candidates"].clone()), (want.clone(), 3.into()), "each file once: {v}");

    // A link to what it must not look into is refused; one to a folder above is the whole
    // folder without it. Nothing excluded was opened.
    for asked in ["way-in", "way-round", "way-in/inner", "link/up/private", "link/up/way-in"] {
        let v = dups(&["--dir", &dir(asked)], 2);
        assert_eq!((v["ok"].clone(), v["code"].clone(), v["command"].clone(), v["dirs"].clone()),
                   (false.into(), "excluded".into(), "dups".into(), serde_json::json!([dir(asked)])), "{v}");
    }
    let v = dups(&["--dir", &dir("real/up")], 0);
    assert_eq!((v["groups"][0]["paths"].as_array().unwrap().len(), v["unreadable"].clone(), v["skipped"]["excluded"].clone()), (5, 0.into(), 4.into()), "{v}");

    // What the index does not hold, or leads nowhere, is an error and not an empty answer.
    for (asked, code) in [("out", "not_indexed"), ("loop", "not_indexed"), ("dangling", "usage"), ("to-file", "usage")] {
        let v = dups(&["--dir", &dir(asked)], 2);
        assert_eq!((v["ok"].clone(), v["code"].clone(), v["command"].clone()), (false.into(), code.into(), "dups".into()), "{asked}: {v}");
    }

    // --exclude through a link leaves out the folder behind it.
    for asked in ["real", "link", "relative", "chain"] {
        let v = dups(&["--exclude", &dir(asked)], 0);
        assert_eq!(group_paths(&v), vec![vec![dir("other/d.txt"), dir("other/e.txt")]], "{asked}: {v}");
        let v = dups(&["--dir", &dir("real/sub"), "--exclude", &dir(asked)], 2);
        assert_eq!(v["code"], "excluded", "{asked}: {v}");
    }
    let v = dups(&["--dir", &dir("link"), "--exclude", &dir("chain/sub")], 0);
    assert_eq!((v["total"].clone(), v["candidates"].clone(), v["skipped"]["excluded"].clone()), (0.into(), 0.into(), 3.into()), "{v}");
    let v = dups(&["--dir", &dir("link"), "--exclude", &dir("dangling")], 0);
    assert_eq!((v["total"].clone(), v["exclude_not_found"].clone()), (1.into(), serde_json::json!([dir("dangling")])), "{v}");

    // So does a link in the settings' list.
    sift_json(&support, &["config", "set", "--dups-exclude-remove", &dir("private")], 0);
    assert_eq!(dups(&[], 0)["unreadable"], 2, "the traps are reached without an exclusion");
    assert_eq!(dups(&["--exclude", &dir("way-round")], 0)["unreadable"], 0);
    sift_json(&support, &["config", "set", "--dups-exclude-add", &dir("way-round")], 0);
    assert_eq!(dups(&[], 0)["unreadable"], 0);
    assert_eq!(dups(&["--dir", &dir("private/inner")], 2)["code"], "excluded");

    drop(server);
    engine.shutdown();
    let _ = Command::new("/bin/chmod").args(["-R", "u+rwX"]).arg(&root).status();
    for dir in [&root, &outside, &support] {
        let _ = fs::remove_dir_all(dir);
    }
}

fn shasum(path: &str) -> String {
    let out = Command::new("/usr/bin/shasum").args(["-a", "256", path]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)[..64].to_owned()
}

/// The whole answer can be there, and the other end closed, before the next line is read.
#[test]
fn an_answer_of_several_lines_that_is_already_complete_is_read_to_the_end() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let support = unique_dir("lines");
    let socket = sift_core::config::socket_path_in(&support);
    let listener = UnixListener::bind(&socket).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let _ = BufReader::new(&stream).read_line(&mut String::new());
            stream.write_all(b"{\"paths\":[\"/a\"]}\n{\"paths\":[\"/b\"]}\n{\"ok\":true}\n").unwrap();
        }
    });
    for limit in [None, Some(Duration::from_secs(5))] {
        let mut seen = Vec::new();
        let end = ipc::request_lines(&socket, &ipc::Request { op: "files".into(), ..Default::default() }, limit, |line| {
            std::thread::sleep(Duration::from_millis(50));
            seen.push(line["paths"][0].as_str().unwrap().to_owned());
            Ok(())
        });
        assert_eq!((end.unwrap().unwrap()["ok"].clone(), seen), (true.into(), vec!["/a".to_owned(), "/b".to_owned()]));
    }
    let _ = fs::remove_dir_all(&support);
}

/// A Sift from before `dups` answers `unknown op "files"`.
#[test]
fn dups_says_when_the_running_app_is_older() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    let support = unique_dir("dups-old");
    let listener = UnixListener::bind(sift_core::config::socket_path_in(&support)).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let _ = writeln!(stream, "{}", serde_json::json!({"ok": false, "error": "unknown op \"files\""}));
        }
    });
    let v = sift_json(&support, &["dups", "--json"], 1);
    assert_eq!((v["code"].clone(), v["command"].clone()), ("app_outdated".into(), "dups".into()), "{v}");
    let _ = fs::remove_dir_all(&support);
}

/// A running Sift from before `quit` existed answers `unknown op "quit"`; the CLI
/// then sends SIGTERM (the old app's ⌘Q path) to the pid from its status, with the
/// same refusal while a full re-index runs.
#[test]
fn quit_falls_back_to_sigterm_for_an_older_app() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let support = unique_dir("oldapp");
    let socket = sift_core::config::socket_path_in(&support);
    let listener = UnixListener::bind(&socket).unwrap();
    // Stands in for the old app's process; reaped here so `--wait` sees it exit.
    let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let pid = child.id();
    let exited = Arc::new(AtomicBool::new(false));
    let exited_flag = exited.clone();
    std::thread::spawn(move || {
        let _ = child.wait();
        exited_flag.store(true, Ordering::SeqCst);
    });
    let state = Arc::new(Mutex::new("scanning"));
    let server_state = state.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut line = String::new();
            let _ = BufReader::new(&stream).read_line(&mut line);
            let req: Value = serde_json::from_str(&line).unwrap_or_default();
            // Build 7 knew only status, search, rescan and flush.
            let reply = match req["op"].as_str() {
                Some("status") => serde_json::json!({"ok": true, "live": true, "pid": pid, "files": 42,
                                                     "state": *server_state.lock().unwrap()}),
                Some(op) => serde_json::json!({"ok": false, "error": format!("unknown op {op:?}")}),
                None => serde_json::json!({"ok": false, "error": "bad request"}),
            };
            let _ = writeln!(stream, "{reply}");
        }
    });

    // Mid re-index: refused without --force, and nothing is signalled.
    let v = sift_json(&support, &["quit", "--json"], 2);
    assert!(v["error"].as_str().unwrap().contains("--force"), "{v}");
    std::thread::sleep(Duration::from_millis(200));
    assert!(!exited.load(Ordering::SeqCst));
    // Ready: SIGTERM, and --wait returns once the process is gone.
    *state.lock().unwrap() = "ready";
    let v = sift_json(&support, &["quit", "--wait", "10", "--json"], 0);
    assert_eq!((v["via"].clone(), v["pid"].clone(), v["exited"].clone()), ("SIGTERM".into(), pid.into(), true.into()), "{v}");
    assert!(exited.load(Ordering::SeqCst) || { std::thread::sleep(Duration::from_millis(200)); exited.load(Ordering::SeqCst) });
    let _ = fs::remove_file(&socket);
    let _ = fs::remove_dir_all(&support);
}

/// A stand-in for Sift.app's executable: notes the words and the working directory it
/// was started with, then answers as the first word after the verb says.
fn stub_app(dir: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let app = dir.join("Stub.app");
    let exe = app.join("Contents/MacOS/Sift");
    fs::create_dir_all(exe.parent().unwrap()).unwrap();
    let log = dir.join("stub.log");
    fs::write(&exe, format!(
        "#!/bin/sh\n{{ printf '%s\\n' \"$@\"; echo \"cwd=$(pwd -P)\"; }} > '{log}'\n\
         case \"$2\" in\n\
           incomplete) echo '{{\"ok\":false,\"command\":\"update incomplete\",\"code\":\"check_incomplete\",\"error\":\"none yet\",\"exit\":1}}'; echo 'sift: none yet' >&2; exit 1;;\n\
           wrong) echo 'sift: usage' >&2; exit 2;;\n\
           hang) exec sleep 30;;\n\
           killed) kill -9 $$;;\n\
           big) i=0; while [ $i -lt 4000 ]; do echo 'a long line of output, more than a pipe buffer holds in the end'; i=$((i+1)); done;;\n\
         esac\n\
         echo '{{\"ok\":true,\"command\":\"'\"$1 $2\"'\"}}'\n",
        log = log.display()
    )).unwrap();
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
    (app, log)
}

/// `config status|export|import|sync|language` and `update …` go to the app executable word for
/// word and come back byte for byte; only what the forwarding itself decides is said here.
#[test]
fn lifecycle_commands_are_forwarded_to_the_app_executable() {
    let support = unique_dir("lifecycle");
    let work = unique_dir("lifecycle-work");
    let (app, log) = stub_app(&work);
    let run = |args: &[&str], app: Option<&Path>, cwd: &Path| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sift"));
        command.args(args).env("SIFT_SUPPORT_DIR", &support).env("SIFT_APP_TIMEOUT", "1.5").current_dir(cwd);
        match app {
            Some(app) => command.env("SIFT_APP", app),
            None => command.env_remove("SIFT_APP"),
        };
        let out = command.output().expect("run sift");
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let direct = |args: &[&str]| {
        let out = Command::new(app.join("Contents/MacOS/Sift")).args(args).current_dir(&work).output().unwrap();
        (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let logged = || fs::read_to_string(&log).unwrap_or_default();

    // Words, output and exit code pass through unchanged; the app runs where the command was typed.
    for args in [
        vec!["config", "status", "--json"], vec!["config", "status"], vec!["config", "export", "-o", "out.json", "--force", "--json"],
        vec!["config", "sync", "off", "--yes", "--json"], vec!["config", "sync", "on", "--dry-run", "--json"],
        vec!["config", "sync", "on", "--json"], vec!["config", "import", "in.json", "--json"],
        // The App language row: the app executable decides everything, with --yes too (it writes no index setting).
        vec!["config", "language", "--json"], vec!["config", "language"], vec!["config", "language", "set", "en", "--yes", "--json"],
        vec!["config", "language", "set", "nope", "--json"],
        vec!["update", "check", "--json"], vec!["update", "incomplete", "--json"], vec!["update", "wrong"], vec!["update"],
        // 升级到新版 needs no running Sift to be handed over (the app executable decides everything).
        vec!["update", "install", "--dry-run", "--json"], vec!["update", "install", "--yes", "--json"], vec!["update", "install"],
    ] {
        let _ = fs::remove_file(&log);
        let ours = run(&args, Some(&app), &work);
        assert_eq!(logged(), format!("{}\ncwd={}\n", args.join("\n"), work.display()), "sift {args:?}: {ours:?}");
        assert_eq!(ours, direct(&args), "sift {args:?}");
    }
    assert_eq!(run(&["update", "incomplete", "--json"], Some(&app), &work).0, 1);
    assert_eq!(run(&["update", "wrong"], Some(&app), &work).0, 2);
    let big = run(&["update", "big"], Some(&app), &work);
    assert_eq!((big.0, big.1.lines().count()), (0, 4001));

    // `config import … --yes` and `config sync on --yes` can rewrite config.json: only with the running app.
    for args in [vec!["config", "import", "in.json", "--yes", "--json"], vec!["config", "sync", "on", "--yes", "--json"],
                 vec!["config", "sync", "--yes", "on", "--json"]] {
        let _ = fs::remove_file(&log);
        let (rc, out, err) = run(&args, Some(&app), &work);
        let v: Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("sift {args:?}: {e}: {out}"));
        assert_eq!((rc, v["ok"].clone(), v["code"].clone(), v["exit"].clone(), v["running"].clone()),
                   (3, false.into(), "not_running".into(), 3.into(), false.into()), "{v}");
        assert_eq!(v["command"], format!("config {}", if args.contains(&"import") { "import" } else { "sync" }));
        assert!(v["error"].as_str().unwrap().contains("sift start") && err.starts_with("sift: "), "{v} {err}");
        assert!(!log.exists(), "sift {args:?} reached the app executable");
    }
    // With an app answering on the socket they are forwarded like the rest.
    {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let socket = sift_core::config::socket_path_in(&support);
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                let _ = writeln!(stream, "{}", serde_json::json!({"ok": true, "live": true, "pid": 1, "state": "ready"}));
            }
        });
        for args in [vec!["config", "import", "in.json", "--yes", "--json"], vec!["config", "sync", "on", "--yes", "--json"]] {
            let _ = fs::remove_file(&log);
            let (rc, out, _) = run(&args, Some(&app), &work);
            assert_eq!((rc, serde_json::from_str::<Value>(out.trim()).unwrap()["ok"].clone()), (0, true.into()), "sift {args:?}");
            assert_eq!(logged(), format!("{}\ncwd={}\n", args.join("\n"), work.display()));
        }
        let _ = fs::remove_file(&socket);
    }
    // An app that takes the connection but is too busy to answer (index loading, a full walk) is running too.
    {
        use std::os::unix::net::UnixListener;
        let socket = sift_core::config::socket_path_in(&support);
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                held.extend(stream);   // accepted, never answered
            }
        });
        let _ = fs::remove_file(&log);
        let args = ["config", "sync", "on", "--yes", "--json"];
        let (rc, out, _) = run(&args, Some(&app), &work);
        assert_eq!((rc, serde_json::from_str::<Value>(out.trim()).unwrap()["ok"].clone()), (0, true.into()), "{out}");
        assert_eq!(logged(), format!("{}\ncwd={}\n", args.join("\n"), work.display()));
        let _ = fs::remove_file(&socket);
    }

    // What only the forwarding can report, in sift's failure shape with command and code.
    let _ = fs::remove_file(&log);
    let (rc, out, err) = run(&["config", "status", "--json"], None, &work);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["ok"].clone(), v["code"].clone(), v["command"].clone(), v["exit"].clone()),
               (1, false.into(), "app_missing".into(), "config status".into(), 1.into()), "{v}");
    assert!(v["error"].is_string() && err.starts_with("sift: "));
    // config language came later: the reason is an object, next to the same command, code and exit.
    let (rc, out, err) = run(&["config", "language", "set", "en", "--yes", "--json"], None, &work);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["ok"].clone(), v["code"].clone(), v["command"].clone(), v["exit"].clone(), v["error"]["code"].clone()),
               (1, false.into(), "app_missing".into(), "config language".into(), 1.into(), "app_missing".into()), "{v}");
    assert!(v["error"]["message"].as_str().unwrap().contains("Sift.app") && err.starts_with("sift: "), "{v} {err}");
    let (rc, out, err) = run(&["update", "check"], None, &work);
    assert_eq!((rc, out.as_str()), (1, ""));
    assert!(err.contains("Sift.app"), "{err}");
    let (rc, out, _) = run(&["update", "hang", "--json"], Some(&app), &work);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["code"].clone(), v["exit"].clone()), (4, "timeout".into(), 4.into()), "{v}");
    let (rc, out, _) = run(&["update", "killed", "--json"], Some(&app), &work);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!((rc, v["code"].clone()), (1, "app_failed".into()), "{v}");

    // `sift config` itself and `config set` are the CLI's own as before; a word that is no subcommand is still an error here.
    let _ = fs::remove_file(&log);
    let v: Value = serde_json::from_str(run(&["config", "--json"], Some(&app), &work).1.trim()).unwrap();
    assert_eq!((v["ok"].clone(), v["source"].clone()), (true.into(), "defaults".into()));
    assert_eq!(run(&["config", "bogus", "--json"], Some(&app), &work).0, 2);
    assert_eq!(run(&["config", "set", "--ignore-add", "~/Downloads", "--dry-run"], Some(&app), &work).0, 0);
    assert_eq!(run(&["config", "--json", "status"], Some(&app), &work).0, 2);
    assert_eq!(run(&["history", "clear"], Some(&app), &work).0, 2);
    assert!(!log.exists());
    // Nothing here wrote into the support dir.
    assert_eq!(fs::read_dir(&support).unwrap().count(), 0);
    let _ = fs::remove_dir_all(&support);
    let _ = fs::remove_dir_all(&work);
}

/// `sift space` on a private folder: a plain file, a clone of it (`cp -c`), a hard link and a
/// small file. Sizes are allocated blocks; a hard link is one file; a clone frees nothing.
#[test]
fn space_counts_hard_links_once_and_clones_as_shared() {
    let support = unique_dir("space-support");
    let dir = unique_dir("space");
    let big = dir.join("big");
    fs::create_dir_all(&big).unwrap();
    // 3 MiB of varied bytes: above the 1 MiB keep size, not compressible by APFS.
    let data: Vec<u8> = (0..3 * 1024 * 1024u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    fs::write(big.join("plain.bin"), &data).unwrap();
    fs::write(dir.join("copy.bin"), &data).unwrap();
    let cloned = Command::new("/bin/cp").arg("-c").arg(big.join("plain.bin")).arg(big.join("clone.bin")).status().unwrap();
    assert!(cloned.success(), "cp -c failed (is the temp dir on APFS?)");
    fs::hard_link(dir.join("copy.bin"), big.join("link.bin")).unwrap();
    fs::write(dir.join("small.txt"), b"hello").unwrap();
    let alloc = |path: &Path| std::os::unix::fs::MetadataExt::blocks(&fs::metadata(path).unwrap()) * 512;
    let block = alloc(&big.join("plain.bin"));
    assert!(block >= 3 * 1024 * 1024);

    let v = sift_json(&support, &["space", dir.to_str().unwrap(), "--depth", "2", "--json"], 0);
    assert_eq!(v["ok"], true);
    assert_eq!(v["command"], "space");
    assert_eq!(v["path"], dir.to_str().unwrap());
    // plain + clone + copy (the link is the same file) + small.
    assert_eq!(v["files"], 4, "{v}");
    assert_eq!(v["folders"], 1, "{v}");
    assert_eq!(v["skipped"]["hard_links"], 1, "{v}");
    let small = alloc(&dir.join("small.txt"));
    assert_eq!(v["allocated"].as_u64().unwrap(), 3 * block + small, "{v}");
    // The clone pair shares its blocks: only the copy (and the small file) are private.
    assert_eq!(v["private"].as_u64().unwrap(), block + small, "{v}");
    let items = v["items"].as_array().unwrap();
    let named = |name: &str| items.iter().find(|i| i["name"] == name).unwrap_or_else(|| panic!("no {name} in {v}"));
    let folder = named("big");
    assert_eq!(folder["kind"], "folder");
    assert_eq!(folder["private"], 0, "clones of each other inside one folder are both shared: {v}");
    let inside: Vec<&str> = folder["items"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert!(inside.contains(&"plain.bin") && inside.contains(&"clone.bin"), "{v}");
    // Whichever path of the hard-linked file came first carries it, the other is not listed.
    let copy_listed = items.iter().any(|i| i["name"] == "copy.bin") as usize + inside.contains(&"link.bin") as usize;
    assert_eq!(copy_listed, 1, "the hard-linked file appears once: {v}");
    // small.txt is under the 1 MiB keep size: summed in rest.
    assert_eq!(v["rest"]["count"], 1, "{v}");
    assert_eq!(v["rest"]["files"], 1, "{v}");

    // Text output and the usage errors.
    let (rc, out, _) = sift(&support, &["space", dir.to_str().unwrap()]);
    assert_eq!(rc, 0);
    assert!(out.contains("SIZE") && out.contains("FREES") && out.contains("big/"), "{out}");
    let missing = sift_json(&support, &["space", dir.join("nope").to_str().unwrap(), "--json"], 2);
    assert_eq!(missing["code"], "not_found");
    assert_eq!(missing["error"]["code"], "not_found");
    let file = sift_json(&support, &["space", dir.join("small.txt").to_str().unwrap(), "--json"], 2);
    assert_eq!(file["code"], "not_folder");
    let (rc, _, err) = sift(&support, &["space", "--depth", "x"]);
    assert_eq!(rc, 2, "{err}");
    let (rc, out, _) = sift(&support, &["space", "--help"]);
    assert!(rc == 0 && out.contains("FREES"), "{out}");
    // Read only: nothing new in the folder, the support dir untouched.
    assert!(!support.join("config.json").exists());
    fs::remove_dir_all(&dir).ok();
    fs::remove_dir_all(&support).ok();
}
