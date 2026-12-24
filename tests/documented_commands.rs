//! A command or flag a reader copies from the skill must exist in the parser. The parser is
//! asked through its own error messages, so nothing here runs a command to its end.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use common::{clean_command, PM};

/// The executable as the documents write it.
const PROGRAM: &str = "release/pm";

/// Every fenced line and inline code span of a document.
fn quoted_text(markdown: &str) -> Vec<String> {
    let (mut fences, mut spans, mut fenced) = (Vec::new(), Vec::new(), false);
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if fenced {
            fences.push(line.split("  #").next().unwrap().to_string());
        } else {
            spans.extend(code_spans(line));
        }
    }
    fences.extend(spans);
    fences
}

fn code_spans(line: &str) -> Vec<String> {
    let mut spans = Vec::new();
    let mut rest = line;
    while let Some((_, after)) = rest.split_once('`') {
        match after.split_once('`') {
            Some(("", _)) => rest = after,
            Some((span, next)) => {
                spans.push(span.to_string());
                rest = next;
            }
            None => break,
        }
    }
    spans
}

/// The words after the program's name: `<...>` becomes `<>`, brackets are dropped.
fn command_words(text: &str) -> Vec<String> {
    let text = text.replace("\\|", "|");
    let text = match text.split_once(PROGRAM) {
        Some((_, after)) => after.trim_start_matches('"'),
        None => &text,
    };
    let mut plain = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('<') {
        let Some((_, next)) = after.split_once('>') else {
            break;
        };
        plain += before;
        plain += "<>";
        rest = next;
    }
    plain += rest;
    let mut words: Vec<String> = plain
        .replace(['[', ']', '(', ')'], " ")
        .split_whitespace()
        .map(String::from)
        .collect();
    if words
        .first()
        .is_some_and(|word| word == "pm" || word == "PM")
    {
        words.remove(0);
    }
    words
}

/// The parser, asked with an empty campaigns folder.
struct Parser {
    campaigns: PathBuf,
}

impl Drop for Parser {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.campaigns);
    }
}

impl Parser {
    fn new() -> Self {
        let name = format!("pm-doc-{}", std::process::id());
        let campaigns = std::env::temp_dir().join(name);
        fs::create_dir(&campaigns).unwrap();
        Parser { campaigns }
    }

    /// The exit code and error text of `pm <path> <last>`. The unknown flag at the end stops the
    /// parser, so a documented `init --apply` is never carried out.
    fn ask(&self, path: &[String], last: &str) -> (Option<i32>, String) {
        let done = clean_command(PM)
            .env("PM_CAMPAIGNS_DIR", &self.campaigns)
            .args(path)
            .args([last, "--no-such-flag"])
            .output()
            .unwrap();
        (
            done.status.code(),
            String::from_utf8_lossy(&done.stderr).into_owned(),
        )
    }

    fn has_command(&self, path: &[String]) -> bool {
        self.ask(path, "--help").0 == Some(0)
    }

    /// Whether another command word must follow this path.
    fn has_subcommands(&self, path: &[String]) -> bool {
        path.is_empty() || self.ask(path, "no-such-word").1.contains("invalid choice")
    }

    fn has_flag(&self, path: &[String], flag: &str) -> bool {
        let takes_value = self.ask(path, flag).1.contains("expected one argument");
        takes_value
            || self
                .ask(path, &format!("{flag}=x"))
                .1
                .contains("ignored explicit argument")
    }

    fn accepts(&self, path: &[String], flag: &str, value: &str) -> bool {
        let (_, error) = self.ask(path, &format!("{flag}={value}"));
        !error.contains("invalid choice")
    }
}

/// Check one documented command; the paths it names are added to `seen`.
fn check(parser: &Parser, words: &[String], place: &str, seen: &mut BTreeSet<Vec<String>>) {
    let mut path: Vec<String> = Vec::new();
    let mut rest = words;
    while !rest.is_empty() && parser.has_subcommands(&path) {
        let word = &rest[0];
        if word.starts_with("--") {
            // a global flag and its value
            if !path.is_empty() {
                break;
            }
            assert!(parser.has_flag(&[], word), "{place}: {word}");
            rest = rest.get(2..).unwrap_or(&[]);
            continue;
        }
        if word == "<>" {
            return;
        }
        let named: Vec<Vec<String>> = word
            .split('|')
            .map(|name| [&path[..], &[name.to_string()]].concat())
            .collect();
        for command in &named {
            assert!(parser.has_command(command), "{place}: {command:?}");
        }
        path.clone_from(&named[0]);
        seen.extend(named.into_iter().skip(1));
        rest = &rest[1..];
    }
    seen.insert(path.clone());
    for (index, word) in rest.iter().enumerate() {
        if !word.starts_with("--") {
            continue;
        }
        let owner = [&path[..], &[]]
            .into_iter()
            .find(|owner| parser.has_flag(owner, word))
            .unwrap_or_else(|| panic!("{place}: {word}"));
        let value = rest.get(index + 1).map_or("", String::as_str);
        if value.is_empty() || value == "<>" || value.starts_with("--") {
            continue;
        }
        for choice in value.split('|') {
            assert!(
                parser.accepts(owner, word, choice),
                "{place}: {word} {choice}"
            );
        }
    }
}

#[test]
fn commands_and_flags_of_the_skill_exist() {
    let parser = Parser::new();
    let mut seen = BTreeSet::new();
    let mut lone_flags = Vec::new();
    for rel in ["SKILL.md", "references/watch.md"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let markdown =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        for text in quoted_text(&markdown) {
            let words = command_words(&text);
            let place = format!("{rel}: {text}");
            let Some(first) = words.first() else {
                continue;
            };
            let named = !first.starts_with('-')
                && first != "<>"
                && parser.has_command(std::slice::from_ref(first));
            if named || text.contains(PROGRAM) {
                check(&parser, &words, &place, &mut seen);
            } else if first.starts_with("--") {
                lone_flags.push((first.clone(), place));
            }
        }
    }
    for (flag, place) in lone_flags {
        let known =
            parser.has_flag(&[], &flag) || seen.iter().any(|path| parser.has_flag(path, &flag));
        assert!(known, "{place}");
    }
    for name in [
        "open",
        "close",
        "watch bind",
        "watch install",
        "watch doctor",
        "watch claim",
        "watch wait",
        "watch uninstall",
        "watch overview",
        "hitl open",
        "policy set",
        "approval add",
        "briefing set",
        "session bind",
        "session unbind",
        "session list",
        "session bind-delegate",
        "session yield",
        "session handover",
        "resource lease",
        "resource heartbeat",
        "resource release",
        "resource yield",
        "resource list",
        "resource status",
        "coord add",
        "coord ack",
        "coord list",
        "pre-tool-hook",
    ] {
        let path: Vec<String> = name.split(' ').map(String::from).collect();
        assert!(seen.contains(&path), "{name} is not documented");
    }
}
