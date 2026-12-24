//! Command line: a small parser with the baseline's grammar (global options before the
//! command, `--opt value` and `--opt=value`, the last repeat wins, `--` ends options,
//! no abbreviations), and the entry point that prints one JSON result.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::commands as c;
use crate::error::PmError;
use crate::jsonio::pretty;
use crate::leaves::{Kind, Leaf, Special, LEAVES, USAGE};
use crate::paths::{normalise, resolve, Paths};
use crate::py::Obj;
use crate::TOOL;

/// Parsed arguments of one leaf command.
#[derive(Default, Debug)]
pub struct Args {
    positionals: Vec<String>,
    options: HashMap<String, String>,
    multi_options: HashMap<String, Vec<String>>,
    flags: HashSet<String>,
    global_instance: Option<String>,
}

impl Args {
    pub fn pos(&self, i: usize) -> &str {
        self.positionals.get(i).map_or("", String::as_str)
    }

    pub fn opt_pos(&self, i: usize) -> Option<&str> {
        self.positionals.get(i).map(String::as_str)
    }

    pub fn opt(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }

    pub fn opts(&self, name: &str) -> &[String] {
        self.multi_options.get(name).map_or(&[], Vec::as_slice)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    pub fn global_instance(&self) -> Option<&str> {
        self.global_instance.as_deref()
    }
}

enum ParseEnd {
    Help,
    Error(String),
}

struct Parsed {
    campaigns: Option<String>,
    instance: Option<String>,
    executor: Option<String>,
    leaf: &'static Leaf,
    args: Args,
}

fn is_negative_number(arg: &str) -> bool {
    let body = &arg[1..];
    if body.is_empty() {
        return false;
    }
    if body.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    match body.split_once('.') {
        Some((a, b)) => {
            a.chars().all(|ch| ch.is_ascii_digit())
                && !b.is_empty()
                && b.chars().all(|ch| ch.is_ascii_digit())
        }
        None => false,
    }
}

/// Whether an argument is read as an option (else it is a value).
fn looks_optional(arg: &str, known: &[&str]) -> bool {
    if !arg.starts_with('-') || arg.len() == 1 {
        return false;
    }
    let name = arg.split_once('=').map_or(arg, |(n, _)| n);
    if known.contains(&arg) || (arg.starts_with("--") && known.contains(&name)) {
        return true;
    }
    if is_negative_number(arg) || arg.contains(' ') {
        return false;
    }
    true
}

fn take_value(
    args: &[String],
    i: &mut usize,
    name: &str,
    inline: Option<&str>,
    known: &[&str],
) -> Result<String, ParseEnd> {
    if let Some(v) = inline {
        return Ok(v.to_string());
    }
    match args.get(*i + 1) {
        Some(next) if !looks_optional(next, known) => {
            *i += 1;
            Ok(next.clone())
        }
        _ => Err(ParseEnd::Error(format!(
            "argument {name}: expected one argument"
        ))),
    }
}

fn parse(argv: &[String]) -> Result<Parsed, ParseEnd> {
    let global = ["--campaigns", "--instance", "--executor", "-h", "--help"];
    let (mut campaigns, mut instance, mut executor) = (None, None, None);
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if !looks_optional(arg, &global) {
            break;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if arg.starts_with("--") => (n, Some(v)),
            _ => (arg.as_str(), None),
        };
        match name {
            "-h" | "--help" => return Err(ParseEnd::Help),
            "--campaigns" => campaigns = Some(take_value(argv, &mut i, name, inline, &global)?),
            "--instance" => instance = Some(take_value(argv, &mut i, name, inline, &global)?),
            "--executor" => executor = Some(take_value(argv, &mut i, name, inline, &global)?),
            _ => return Err(ParseEnd::Error(format!("unrecognized arguments: {arg}"))),
        }
        i += 1;
    }
    let Some(command) = argv.get(i) else {
        return Err(ParseEnd::Error(
            "the following arguments are required: command".into(),
        ));
    };
    let candidates: Vec<&Leaf> = LEAVES.iter().filter(|l| l.path[0] == command).collect();
    if candidates.is_empty() {
        return Err(ParseEnd::Error(format!("invalid choice: {command}")));
    }
    i += 1;
    let leaf: &'static Leaf = if candidates[0].path.len() == 1 {
        candidates[0]
    } else {
        match argv.get(i).map(String::as_str) {
            Some("-h" | "--help") => return Err(ParseEnd::Help),
            Some(action) if !looks_optional(action, &[]) => {
                i += 1;
                LEAVES
                    .iter()
                    .find(|l| l.path.len() == 2 && l.path[0] == command && l.path[1] == action)
                    .ok_or_else(|| ParseEnd::Error(format!("invalid choice: {action}")))?
            }
            Some(other) => return Err(ParseEnd::Error(format!("unrecognized arguments: {other}"))),
            None => {
                return Err(ParseEnd::Error(
                    "the following arguments are required: action".into(),
                ))
            }
        }
    };
    let rest = &argv[i..];
    let mut known: Vec<&str> = leaf.options.iter().map(|o| o.name).collect();
    known.extend(["-h", "--help"]);
    let mut args = Args::default();
    let mut only_positional = false;
    let mut extra = Vec::new();
    let mut j = 0;
    while j < rest.len() {
        let arg = &rest[j];
        if only_positional || !looks_optional(arg, &known) {
            if args.positionals.len() < leaf.positionals.len() {
                args.positionals.push(arg.clone());
            } else if args.positionals.len() == leaf.positionals.len() {
                if let Some((opt_name, choices)) = leaf.optional_positional {
                    if let Some(valid) = choices {
                        if !valid.contains(&arg.as_str()) {
                            return Err(ParseEnd::Error(format!(
                                "argument {opt_name}: invalid choice: {arg}"
                            )));
                        }
                    }
                    args.positionals.push(arg.clone());
                } else {
                    extra.push(arg.clone());
                }
            } else {
                extra.push(arg.clone());
            }
            j += 1;
            continue;
        }
        if arg == "--" {
            only_positional = true;
            j += 1;
            continue;
        }
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if arg.starts_with("--") => (n, Some(v)),
            _ => (arg.as_str(), None),
        };
        if name == "-h" || name == "--help" {
            return Err(ParseEnd::Help);
        }
        let Some(opt) = leaf.options.iter().find(|o| o.name == name) else {
            extra.push(arg.clone());
            j += 1;
            continue;
        };
        match opt.kind {
            Kind::Flag => {
                if inline.is_some() {
                    return Err(ParseEnd::Error(format!(
                        "argument {name}: ignored explicit argument"
                    )));
                }
                args.flags.insert(name.to_string());
            }
            Kind::Value => {
                let value = take_value(rest, &mut j, name, inline, &known)?;
                if let Some(choices) = opt.choices {
                    if !choices.contains(&value.as_str()) {
                        return Err(ParseEnd::Error(format!(
                            "argument {name}: invalid choice: {value}"
                        )));
                    }
                }
                if opt.float && c::parse_float(&value).is_err() {
                    return Err(ParseEnd::Error(format!(
                        "argument {name}: invalid float value: {value}"
                    )));
                }
                if opt.int && c::parse_int(&value).is_err() {
                    return Err(ParseEnd::Error(format!(
                        "argument {name}: invalid int value: {value}"
                    )));
                }
                args.options.insert(name.to_string(), value);
            }
            Kind::Multi => {
                let value = take_value(rest, &mut j, name, inline, &known)?;
                args.multi_options
                    .entry(name.to_string())
                    .or_default()
                    .push(value);
            }
        }
        j += 1;
    }
    if args.positionals.len() < leaf.positionals.len() {
        let missing = leaf.positionals[args.positionals.len()..].join(", ");
        return Err(ParseEnd::Error(format!(
            "the following arguments are required: {missing}"
        )));
    }
    let missing: Vec<&str> = leaf
        .options
        .iter()
        .filter(|o| {
            o.required
                && !args.options.contains_key(o.name)
                && !args.multi_options.contains_key(o.name)
        })
        .map(|o| o.name)
        .collect();
    if !missing.is_empty() {
        return Err(ParseEnd::Error(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        )));
    }
    if !extra.is_empty() {
        return Err(ParseEnd::Error(format!(
            "unrecognized arguments: {}",
            extra.join(" ")
        )));
    }
    match *leaf.path {
        ["hitl", "open"] => exactly_one(&args, &["--cell", "--group", "--final"])?,
        ["watch", "wait"] => exactly_one(&args, &["--pid", "--unit"])?,
        ["watch", "claim"] if c::parse_int(args.pos(0)).is_err() => {
            return Err(ParseEnd::Error(format!(
                "argument tick: invalid int value: {}",
                args.pos(0)
            )))
        }
        _ => {}
    }
    args.global_instance = instance.clone();
    Ok(Parsed {
        campaigns,
        instance,
        executor,
        leaf,
        args,
    })
}

/// The baseline's required group of options that exclude each other.
fn exactly_one(args: &Args, names: &[&str]) -> Result<(), ParseEnd> {
    let given: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| args.options.contains_key(*name) || args.flag(name))
        .collect();
    match given[..] {
        [_] => Ok(()),
        [first, second, ..] => Err(ParseEnd::Error(format!(
            "argument {second}: not allowed with argument {first}"
        ))),
        [] => Err(ParseEnd::Error(format!(
            "one of the arguments {} is required",
            names.join(" ")
        ))),
    }
}

/// Print one result as indented JSON. A text that cannot be encoded (a lone
/// surrogate) ends like the baseline's uncaught `UnicodeEncodeError`: nothing on
/// stdout, a traceback on stderr, exit 1. Returns the exit code to use.
fn print_json(result: &Obj, code: i32) -> i32 {
    let text = match crate::jsonio::encode(&pretty(&Value::Object(result.clone()))) {
        Ok(text) => text,
        Err(err) => return uncaught(&err),
    };
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
    code
}

/// An exception the baseline did not catch: its traceback's last line on stderr, exit 1.
fn uncaught(err: &PmError) -> i32 {
    let text = match err {
        PmError::Usage(text) | PmError::Internal(text) => text.clone(),
        PmError::Refused(payload) => crate::jsonio::compact(&Value::Object(payload.clone())),
    };
    let _ = writeln!(
        std::io::stderr(),
        "Traceback (most recent call last):\n{text}"
    );
    1
}

fn failure(text: String) -> Obj {
    crate::py::obj([("ok", Value::Bool(false)), ("error", Value::from(text))])
}

const READ_ONLY_COMMANDS: [&str; 3] = ["status", "metrics", "history"];

/// Whether the arguments name a hook, which must end with 0 whatever happens.
pub fn names_hook(argv: &[String]) -> bool {
    argv.iter()
        .any(|a| a == "stop-hook" || a == "post-tool-hook" || a == "pre-tool-hook")
}

/// Run the executor with these arguments (without the program name). Returns the exit code.
pub fn main(argv: &[String]) -> i32 {
    let hook_named = names_hook(argv);
    let parsed = match parse(argv) {
        Ok(p) => p,
        Err(ParseEnd::Help) => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(USAGE.as_bytes());
            return 0;
        }
        Err(ParseEnd::Error(text)) => {
            let _ = writeln!(std::io::stderr(), "pm: error: {text}\n(see pm --help)");
            if hook_named
                && argv.iter().any(|a| a == "pre-tool-hook")
                && argv.iter().any(|a| a == "agy")
            {
                crate::multi::emit_agy_allow();
            }
            return if hook_named { 0 } else { 2 };
        }
    };
    let harness = parsed.args.opt("--harness");
    let hook_ends = |why: &str| {
        let command = parsed.leaf.path[0];
        let _ = writeln!(std::io::stderr(), "[{TOOL}] {command}: {why}");
        if parsed.leaf.special == Special::StopHook {
            crate::hook::emit_hook_noop(harness.unwrap_or("claude"));
        } else if parsed.leaf.special == Special::PreToolHook && harness == Some("agy") {
            crate::multi::emit_agy_allow();
        }
        0
    };
    let is_hook = matches!(
        parsed.leaf.special,
        Special::StopHook | Special::PostToolHook | Special::PreToolHook
    );
    let executor = parsed
        .executor
        .clone()
        .filter(|e| !e.is_empty())
        .or_else(|| {
            std::env::var("PM_EXECUTOR")
                .ok()
                .filter(|e| !e.is_empty())
                .map(|e| crate::jsonio::mark(&e))
        })
        .unwrap_or_else(|| "unknown".to_string());
    let paths = match Paths::discover() {
        Ok(p) => p,
        Err(text) => {
            if is_hook {
                return hook_ends(&text);
            }
            return print_json(&failure(format!("RuntimeError: {text}")), 2);
        }
    };
    let base_path: PathBuf = match &parsed.campaigns {
        Some(text) => normalise(&crate::jsonio::os_text(text)),
        None => match std::env::var("PM_CAMPAIGNS_DIR")
            .ok()
            .filter(|e| !e.is_empty())
        {
            Some(env) => normalise(&env),
            None => paths.repo.join("campaigns"),
        },
    };
    let base = match resolve(&base_path) {
        Ok(b) => b,
        Err(text) => {
            if is_hook {
                return hook_ends(&format!("campaigns directory: {text}"));
            }
            return print_json(&failure(format!("campaigns directory: {text}")), 2);
        }
    };
    let outcome = match parsed.leaf.special {
        Special::StopHook => {
            crate::hook::stop_hook(&base, harness.unwrap_or("claude"), &executor, &paths);
            return 0;
        }
        Special::PostToolHook => {
            crate::hook::post_tool_hook(&base, harness.unwrap_or("claude"), &executor, &paths);
            return 0;
        }
        Special::PreToolHook => {
            crate::multi::pre_tool_hook(&base, harness.unwrap_or("claude"), &executor, &paths);
            return 0;
        }
        Special::Init => {
            // the baseline caught only its Usage here; an OS error ended uncaught
            let (result, code) = match crate::init::cmd_init(
                &base,
                &paths,
                harness.unwrap_or("both"),
                parsed.args.flag("--apply"),
            ) {
                Ok(r) => (r, 0),
                Err(PmError::Usage(text)) => (failure(text), 2),
                Err(e) => return uncaught(&e),
            };
            let shown: Obj = result.into_iter().filter(|(_, v)| !v.is_null()).collect();
            return print_json(&shown, code);
        }
        // resume and the timer's commands run while ACTIVE may be empty, so they open their
        // campaign themselves
        Special::Resume => c::cmd_resume(&base, &executor, &paths, &parsed.args),
        Special::Scheduled => {
            let alert = parsed.leaf.path[1] == "alert";
            crate::watch::commands::scheduled(&base, &executor, &paths, &parsed.args, alert)
        }
        Special::WatchOverview => crate::watch::commands::cmd_overview(&base, &executor, &paths),
        Special::Multi => {
            let handler = parsed
                .leaf
                .multi_handler
                .expect("every multi leaf has a multi_handler");
            handler(&base, &executor, &paths, &parsed.args)
        }
        Special::None => {
            if parsed.leaf.path == ["status"] && parsed.args.flag("--all") {
                crate::status::cmd_status_all(&base, &executor, &paths)
            } else {
                let handler = parsed.leaf.handler.expect("every plain leaf has a handler");
                let is_read_only = READ_ONLY_COMMANDS.contains(&parsed.leaf.path[0])
                    || parsed.leaf.path == ["watch", "doctor"];
                Campaign::open_instance(&base, &executor, &paths, parsed.instance.as_deref())
                    .and_then(|mut camp| {
                        if !is_read_only {
                            let inst_name =
                                camp.dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                            crate::multi::check_session_fence(&base, inst_name, None, None)?;
                        }
                        handler(&mut camp, &parsed.args)
                    })
            }
        }
    };
    let (result, code) = match outcome {
        Ok(r) => (r, 0),
        Err(e) => error_payload(e),
    };
    let shown: Obj = result
        .into_iter()
        .filter(|(k, v)| !v.is_null() || k == "hitl" || k == "note")
        .collect();
    print_json(&shown, code)
}

fn error_payload(err: PmError) -> (Obj, i32) {
    match err {
        PmError::Refused(payload) => (payload, 1),
        PmError::Usage(text) => (failure(text), 2),
        PmError::Internal(text) => (failure(text), 2),
    }
}
