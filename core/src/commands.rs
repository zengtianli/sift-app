//! The `sift` command line, declared once.
//!
//! Every command is one [`Command`] row: its words, whether it reads or writes, a one-line
//! summary, the window features it stands for, its help text and the function that runs it.
//! The CLI derives everything else from the rows: which function a command line goes to
//! ([`find`]), `sift help <command>` ([`help`]), the USAGE block of `sift --help` ([`usage`])
//! and `sift manifest --json` ([`manifest`]). The manifest has the shape the shared
//! declare-once layers of the Swift and Python products print (name, title, version,
//! commands, settings, features), so the same generator writes the component's feature
//! registration from it and a hand-kept copy of that list is not needed.
//!
//! Adding a command: write its function, add one row. Nothing here knows about Sift.

use serde_json::{Value, json};

/// Whether any form of the command changes something (settings, the index, a file).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Read,
    Write,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Kind::Read => "read",
            Kind::Write => "write",
        }
    }
}

/// Runs a command. Gets the whole command line after the program name, command words
/// included, and returns the exit code.
pub type Run = fn(&[String]) -> anyhow::Result<u8>;

pub struct Command {
    /// The words after the program name: `config set`.
    pub words: &'static str,
    /// Other spellings of a one-word command: `s` for `search`, `-V` for `version`.
    pub aliases: &'static [&'static str],
    pub kind: Kind,
    /// One line: the description in the USAGE block and the manifest.
    pub summary: &'static str,
    /// What follows the words in the USAGE block (`[--json]`, empty for nothing). `None`
    /// keeps the command out of that block: the top-level help documents it elsewhere.
    pub usage: Option<&'static str>,
    /// The window features this command does, as the registration names them.
    pub features: &'static [&'static str],
    /// The text of `help <words>` and `<words> --help`.
    pub help: Option<&'static str>,
    /// Further names `help` answers with the same text (`login-item on`).
    pub topics: &'static [&'static str],
    pub run: Run,
}

impl Command {
    pub const fn new(kind: Kind, words: &'static str, summary: &'static str, run: Run) -> Self {
        Command { words, aliases: &[], kind, summary, usage: None, features: &[], help: None, topics: &[], run }
    }

    pub const fn read(words: &'static str, summary: &'static str, run: Run) -> Self {
        Self::new(Kind::Read, words, summary, run)
    }

    pub const fn write(words: &'static str, summary: &'static str, run: Run) -> Self {
        Self::new(Kind::Write, words, summary, run)
    }

    pub const fn aliases(mut self, aliases: &'static [&'static str]) -> Self {
        self.aliases = aliases;
        self
    }

    pub const fn usage(mut self, arguments: &'static str) -> Self {
        self.usage = Some(arguments);
        self
    }

    pub const fn features(mut self, features: &'static [&'static str]) -> Self {
        self.features = features;
        self
    }

    pub const fn help(mut self, text: &'static str) -> Self {
        self.help = Some(text);
        self
    }

    pub const fn topics(mut self, topics: &'static [&'static str]) -> Self {
        self.topics = topics;
        self
    }

    /// How many of its words `args` starts with: all of them, or it is not this command.
    fn matched(&self, args: &[String]) -> Option<usize> {
        let mut count = 0;
        for word in self.words.split(' ') {
            let arg = args.get(count)?;
            if arg != word && !(count == 0 && self.aliases.contains(&arg.as_str())) {
                return None;
            }
            count += 1;
        }
        Some(count)
    }
}

/// Why a window feature has no command: it takes a person (`human`), exists only on the
/// device (`device`) or is not built yet (`missing`). The registration's other three kinds.
pub struct Reserved {
    pub feature: &'static str,
    pub kind: &'static str,
    pub reason: &'static str,
}

impl Reserved {
    pub const fn human(feature: &'static str, reason: &'static str) -> Self {
        Reserved { feature, kind: "human", reason }
    }
}

/// The command a command line goes to: the row with the most words that `args` starts
/// with, so `config set …` is `config set` and `config --json` is `config`.
pub fn find<'a>(table: &'a [Command], args: &[String]) -> Option<&'a Command> {
    table.iter().filter_map(|command| command.matched(args).map(|words| (words, command))).max_by_key(|(words, _)| *words).map(|(_, command)| command)
}

/// The help text for `help <topic>`: a command's words or one of its further topics.
pub fn help(table: &[Command], topic: &str) -> Option<&'static str> {
    table.iter().find(|command| command.words == topic || command.topics.contains(&topic)).and_then(|command| command.help)
}

/// The column the descriptions of the USAGE block start in.
const USAGE_COLUMN: usize = 37;

/// The USAGE block: one line per command that has a usage, in table order.
pub fn usage(table: &[Command], program: &str) -> String {
    let mut out = String::new();
    for command in table {
        let Some(arguments) = command.usage else { continue };
        let line = format!("  {program} {}{}{arguments}", command.words, if arguments.is_empty() { "" } else { " " });
        let width = line.chars().count();
        if width + 2 <= USAGE_COLUMN {
            out.push_str(&format!("{line}{}{}\n", " ".repeat(USAGE_COLUMN - width), command.summary));
        } else {
            out.push_str(&format!("{line}\n{}{}\n", " ".repeat(USAGE_COLUMN), command.summary));
        }
    }
    out
}

/// What `manifest --json` prints: every command with its kind, summary and features, and
/// `features` already in the registration's shape, commands first, then the reserved ones.
pub fn manifest(table: &[Command], reserved: &[Reserved], program: &str, title: &str, version: &str) -> Value {
    let commands: Vec<Value> = table
        .iter()
        .map(|command| {
            let mut row = json!({
                "command": command.words, "kind": command.kind.as_str(), "summary": command.summary, "features": command.features,
            });
            if let Some(arguments) = command.usage {
                row["usage"] = json!(format!("{program} {} {arguments}", command.words).trim_end());
            }
            if !command.aliases.is_empty() {
                row["aliases"] = json!(command.aliases);
            }
            row
        })
        .collect();
    let mut features: Vec<Value> = Vec::new();
    for command in table {
        for feature in command.features {
            features.push(json!({"name": feature, "command": format!("{program} {}", command.words)}));
        }
    }
    for item in reserved {
        let mut row = json!({"name": item.feature});
        row[item.kind] = json!(item.reason);
        features.push(row);
    }
    json!({"name": program, "title": title, "version": version, "manifest": 1, "commands": commands, "settings": [], "features": features})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nothing(_: &[String]) -> anyhow::Result<u8> {
        Ok(0)
    }

    const TABLE: &[Command] = &[
        Command::read("search", "Search names (alias: s)", nothing).aliases(&["s"]).usage("<query...> [options]").features(&["搜索框", "排序"]).help("SEARCH").topics(&["find"]),
        Command::read("config", "Settings", nothing).usage("[--json]").features(&["Index root"]).help("CONFIG"),
        Command::write("config set", "Change settings", nothing).usage("<changes>").help("CONFIG"),
        Command::read("config language", "Language", nothing).features(&["界面语言"]).help("LIFECYCLE"),
        Command::write("config language set", "Change language", nothing).help("LIFECYCLE"),
        Command::write("feedback", "Report an Issue…: not sent", nothing).usage("--description <text> [-o <file>]"),
        Command::write("quit", "Quit the way ⌘Q does", nothing).usage("[--wait SECS] [--force]"),
        Command::write("flush", "Save now", nothing).usage(""),
        Command::read("help", "Options of one command", nothing).aliases(&["-h", "--help"]).usage("<command>"),
    ];

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn found(line: &str) -> Option<&'static str> {
        find(TABLE, &words(line)).map(|command| command.words)
    }

    #[test]
    fn the_longest_matching_words_win() {
        assert_eq!(found("config"), Some("config"));
        assert_eq!(found("config --json"), Some("config"));
        assert_eq!(found("config set --root /"), Some("config set"));
        assert_eq!(found("config language"), Some("config language"));
        assert_eq!(found("config language set en --yes"), Some("config language set"));
        // An option between the words is not the longer command: it goes to the shorter one, which rejects it.
        assert_eq!(found("config --json set"), Some("config"));
        assert_eq!(found("config languages"), Some("config"));
        assert_eq!(found("s readme"), Some("search"));
        assert_eq!(found("-h anything"), Some("help"));
        assert_eq!(found("--help"), Some("help"));
        // Aliases stand for the first word only, exact spelling only; nothing else is a command.
        assert_eq!(found("config s"), Some("config"));
        assert_eq!(found("Search x"), None);
        assert_eq!(found("set"), None);
        assert_eq!(found("language set"), None);
        assert_eq!(found(""), None);
    }

    #[test]
    fn help_goes_by_words_and_further_topics() {
        assert_eq!(help(TABLE, "search"), Some("SEARCH"));
        assert_eq!(help(TABLE, "find"), Some("SEARCH"));
        assert_eq!(help(TABLE, "config language set"), Some("LIFECYCLE"));
        // An alias is a way to call a command, not a help topic; a row without text has none.
        assert_eq!(help(TABLE, "s"), None);
        assert_eq!(help(TABLE, "help"), None);
        assert_eq!(help(TABLE, "nope"), None);
    }

    #[test]
    fn usage_lines_are_aligned_and_long_ones_wrap() {
        assert_eq!(
            usage(TABLE, "sift"),
            "  sift search <query...> [options]   Search names (alias: s)\n\
             \x20 sift config [--json]               Settings\n\
             \x20 sift config set <changes>          Change settings\n\
             \x20 sift feedback --description <text> [-o <file>]\n\
             \x20                                    Report an Issue…: not sent\n\
             \x20 sift quit [--wait SECS] [--force]  Quit the way ⌘Q does\n\
             \x20 sift flush                         Save now\n\
             \x20 sift help <command>                Options of one command\n"
        );
    }

    #[test]
    fn the_manifest_lists_commands_and_features_in_the_registration_shape() {
        let reserved = [Reserved::human("拖到其他 App", "拖放要真人做"), Reserved { feature: "深色图标", kind: "missing", reason: "还没做" }];
        let v = manifest(TABLE, &reserved, "sift", "Sift", "1.2 (3)");
        assert_eq!((v["name"].as_str(), v["title"].as_str(), v["version"].as_str(), v["manifest"].as_i64()), (Some("sift"), Some("Sift"), Some("1.2 (3)"), Some(1)));
        assert_eq!(v["settings"], json!([]));
        assert_eq!(v["commands"].as_array().unwrap().len(), TABLE.len());
        assert_eq!(v["commands"][0], json!({"command": "search", "kind": "read", "summary": "Search names (alias: s)", "usage": "sift search <query...> [options]",
                                              "aliases": ["s"], "features": ["搜索框", "排序"]}));
        assert_eq!(v["commands"][4], json!({"command": "config language set", "kind": "write", "summary": "Change language", "features": []}));
        assert_eq!(v["commands"][7]["usage"], "sift flush");
        assert_eq!(v["features"], json!([
            {"name": "搜索框", "command": "sift search"}, {"name": "排序", "command": "sift search"}, {"name": "Index root", "command": "sift config"},
            {"name": "界面语言", "command": "sift config language"}, {"name": "拖到其他 App", "human": "拖放要真人做"}, {"name": "深色图标", "missing": "还没做"},
        ]));
    }
}
