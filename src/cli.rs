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
use crate::paths::{normalise, resolve, Paths};
use crate::py::Obj;

type Handler = fn(&mut Campaign, &Args) -> c::Out;

#[derive(Clone, Copy)]
enum Kind {
    Value,
    Multi,
    Flag,
}

#[derive(Clone, Copy)]
struct Opt {
    name: &'static str,
    kind: Kind,
    required: bool,
    choices: Option<&'static [&'static str]>,
    float: bool,
    int: bool,
}

const fn value(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: false,
        int: false,
    }
}

const fn multi(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Multi,
        required: false,
        choices: None,
        float: false,
        int: false,
    }
}

const fn required(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: true,
        choices: None,
        float: false,
        int: false,
    }
}

const fn flag(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Flag,
        required: false,
        choices: None,
        float: false,
        int: false,
    }
}

const fn choice(name: &'static str, choices: &'static [&'static str], required: bool) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required,
        choices: Some(choices),
        float: false,
        int: false,
    }
}

const fn float(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: true,
        int: false,
    }
}

const fn int_opt(name: &'static str) -> Opt {
    Opt {
        name,
        kind: Kind::Value,
        required: false,
        choices: None,
        float: false,
        int: true,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Special {
    None,
    StopHook,
    Init,
    Resume,
}

struct Leaf {
    path: &'static [&'static str],
    positionals: &'static [&'static str],
    options: &'static [Opt],
    handler: Option<Handler>,
    special: Special,
}

const fn leaf(
    path: &'static [&'static str],
    positionals: &'static [&'static str],
    options: &'static [Opt],
    handler: Handler,
) -> Leaf {
    Leaf {
        path,
        positionals,
        options,
        handler: Some(handler),
        special: Special::None,
    }
}

const BRIEFING: &[&str] = &["true", "false"];
const HOOK_HARNESS: &[&str] = &["claude", "codex", "agy"];
const INIT_HARNESS: &[&str] = &["claude", "codex", "agy", "both", "all"];

static LEAVES: &[Leaf] = &[
    leaf(
        &["open"],
        &[],
        &[
            choice("--briefing-on-phase", BRIEFING, false),
            float("--briefing-every-hours"),
        ],
        c::cmd_open,
    ),
    leaf(&["pause"], &[], &[required("--reason")], c::cmd_pause),
    Leaf {
        path: &["resume"],
        positionals: &["instance"],
        options: &[required("--reason")],
        handler: None,
        special: Special::Resume,
    },
    leaf(&["status"], &[], &[], crate::status_cmd),
    leaf(&["metrics"], &[], &[], crate::metrics_cmd),
    leaf(&["brief"], &[], &[value("--done")], c::cmd_brief),
    leaf(&["event"], &["json"], &[], c::cmd_event),
    leaf(
        &["phase", "start"],
        &["cell", "phase"],
        &[],
        c::cmd_phase_start,
    ),
    leaf(
        &["phase", "close"],
        &["cell", "phase"],
        &[],
        c::cmd_phase_close,
    ),
    leaf(
        &["phase", "retry"],
        &["cell", "phase"],
        &[],
        c::cmd_phase_retry,
    ),
    leaf(
        &["gate", "run"],
        &["group"],
        &[value("--force"), value("--reason")],
        c::cmd_gate_run,
    ),
    leaf(
        &["gate", "reopen"],
        &["group"],
        &[required("--reason")],
        c::cmd_gate_reopen,
    ),
    leaf(
        &["final", "run"],
        &[],
        &[value("--force"), value("--reason")],
        c::cmd_final_run,
    ),
    leaf(
        &["check", "invalidate"],
        &["check"],
        &[required("--reason")],
        c::cmd_check_invalidate,
    ),
    leaf(
        &["check", "run"],
        &["check"],
        &[required("--explore"), required("--target")],
        c::cmd_check_run,
    ),
    leaf(
        &["explore", "open"],
        &[],
        &[required("--cell"), required("--reason")],
        c::cmd_explore_open,
    ),
    leaf(
        &["explore", "close"],
        &["id"],
        &[required("--selected"), required("--ref"), value("--note")],
        c::cmd_explore_close,
    ),
    leaf(&["cell", "add"], &["spec"], &[], c::cmd_cell_add),
    leaf(
        &["cell", "cancel"],
        &["cell"],
        &[required("--reason")],
        c::cmd_cell_cancel,
    ),
    leaf(
        &["cell", "move"],
        &["cell", "group"],
        &[required("--reason"), value("--checks")],
        c::cmd_cell_move,
    ),
    leaf(
        &["cell", "reopen"],
        &["cell"],
        &[required("--reason")],
        c::cmd_cell_reopen,
    ),
    leaf(
        &["cell", "stop"],
        &["cell"],
        &[required("--reason")],
        c::cmd_cell_stop,
    ),
    leaf(
        &["cell", "resume"],
        &["cell"],
        &[value("--ref")],
        c::cmd_cell_resume,
    ),
    leaf(
        &["cell", "close"],
        &["cell"],
        &[value("--accept-ref")],
        c::cmd_cell_close,
    ),
    leaf(
        &["review", "record"],
        &["cell", "review"],
        &[],
        c::cmd_review_record,
    ),
    leaf(
        &["hitl", "open"],
        &[],
        &[
            required("--kind"),
            required("--question"),
            value("--cell"),
            value("--group"),
            flag("--final"),
        ],
        c::cmd_hitl_open,
    ),
    leaf(
        &["hitl", "answer"],
        &["id"],
        &[value("--ref"), flag("--allow")],
        c::cmd_hitl_answer,
    ),
    leaf(&["monitor", "reset"], &[], &[], c::cmd_monitor_reset),
    leaf(
        &["type", "set"],
        &["cell", "type"],
        &[required("--reason")],
        crate::verify::cmd_type_set,
    ),
    leaf(
        &["type", "backfill"],
        &[],
        &[flag("--apply")],
        crate::verify::cmd_type_backfill,
    ),
    leaf(
        &["verify", "plan"],
        &["cell"],
        &[
            flag("--full"),
            value("--reason"),
            value("--overlay-ref"),
            value("--source-commit"),
            value("--harness-commit"),
        ],
        crate::verify::cmd_verify_plan,
    ),
    leaf(
        &["verify", "close"],
        &["cell"],
        &[
            value("--out"),
            required("--ref"),
            int_opt("--plan"),
            value("--manifest"),
            value("--manifest-root"),
            value("--stats"),
            flag("--allow-extra"),
        ],
        crate::verify::cmd_verify_close,
    ),
    leaf(
        &["index", "rebuild"],
        &[],
        &[],
        crate::verify::cmd_index_rebuild,
    ),
    leaf(
        &["history"],
        &[],
        &[required("--item"), multi("--axis"), value("--cell")],
        crate::verify::cmd_history,
    ),
    leaf(
        &["receipts", "import"],
        &["cell"],
        &[
            required("--out"),
            required("--ref"),
            value("--source-commit"),
            value("--harness-commit"),
            value("--manifest"),
            value("--manifest-root"),
        ],
        crate::verify::cmd_receipts_import,
    ),
    Leaf {
        path: &["stop-hook"],
        positionals: &[],
        options: &[choice("--harness", HOOK_HARNESS, true)],
        handler: None,
        special: Special::StopHook,
    },
    Leaf {
        path: &["init"],
        positionals: &[],
        options: &[choice("--harness", INIT_HARNESS, false), flag("--apply")],
        handler: None,
        special: Special::Init,
    },
];

const USAGE: &str = "\
progress-monitor executor for a two-layer campaign.

Usage: pm [--campaigns <dir>] [--executor <who>] <command> ...
       pm init [--harness claude|codex|agy|both|all] [--apply]   lay campaigns/ and the Stop hook

Commands:
  open [--briefing-on-phase true|false] [--briefing-every-hours H]
  pause --reason <why> | resume <name> --reason <why>
  status | metrics | brief [--done <path>] | event <json>
  phase start|close|retry <cell> <phase>
  gate run <group> [--force <check> --reason <why>] | gate reopen <group> --reason <why>
  final run [--force <check> --reason <why>]
  check invalidate <check> --reason <why> | check run <check> --explore <id> --target <dir>
  explore open --cell <cell> --reason <why> | explore close <id> --selected <x> --ref <r> [--note <n>]
  cell add <spec.json> | cell cancel|reopen|stop <cell> --reason <why>
  cell move <cell> <group> --reason <why> [--checks a,b] | cell resume <cell> --ref <r>
  cell close <cell> [--accept-ref <r>]
  review record <cell> <review.json>
  hitl open --kind <k> --question <q> (--cell <c> | --group <g> | --final)
  hitl answer <id> --ref <r> [--allow]
  monitor reset
  type set <cell> <type> --reason <why> | type backfill [--apply]
  verify plan <cell> [--full --reason <why>] [--overlay-ref <p>] [--source-commit <r>] [--harness-commit <r>]
  verify close <cell> [--out <dir>] --ref <r> [--plan <n>] [--manifest <m> [--manifest-root <d>]] [--stats <j>] [--allow-extra]
  index rebuild | history --item <id> [--axis k=v]... [--cell <c>]
  receipts import <cell> --out <dir> --ref <r> [--source-commit <r>] [--harness-commit <r>] [--manifest <m> [--manifest-root <d>]]
  stop-hook --harness claude|codex|agy
  init [--harness claude|codex|agy|both|all] [--apply]

Exit codes: 0 ok, 1 a check failed or the request was refused, 2 usage or
unreadable input. `stop-hook` always exits 0.
";

/// Parsed arguments of one leaf command.
#[derive(Default, Debug)]
pub struct Args {
    positionals: Vec<String>,
    options: HashMap<String, String>,
    multi_options: HashMap<String, Vec<String>>,
    flags: HashSet<String>,
}

impl Args {
    pub fn pos(&self, i: usize) -> &str {
        self.positionals.get(i).map_or("", String::as_str)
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
}

enum ParseEnd {
    Help,
    Error(String),
}

struct Parsed {
    campaigns: Option<String>,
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
    let global = ["--campaigns", "--executor", "-h", "--help"];
    let (mut campaigns, mut executor) = (None, None);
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
            if leaf.positionals.len() > args.positionals.len() {
                args.positionals.push(arg.clone());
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
                if opt.int && value.trim().parse::<i64>().is_err() {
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
        .filter(|o| o.required && !args.options.contains_key(o.name))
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
    if leaf.path == ["hitl", "open"] {
        let given: Vec<&str> = ["--cell", "--group"]
            .into_iter()
            .filter(|n| args.options.contains_key(*n))
            .chain(args.flags.contains("--final").then_some("--final"))
            .collect();
        match given.len() {
            0 => {
                return Err(ParseEnd::Error(
                    "one of the arguments --cell --group --final is required".into(),
                ))
            }
            1 => {}
            _ => {
                return Err(ParseEnd::Error(format!(
                    "argument {}: not allowed with argument {}",
                    given[1], given[0]
                )))
            }
        }
    }
    Ok(Parsed {
        campaigns,
        executor,
        leaf,
        args,
    })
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

/// Run the executor with these arguments (without the program name). Returns the exit code.
pub fn main(argv: &[String]) -> i32 {
    let hook_named = argv.iter().any(|a| a == "stop-hook");
    let parsed = match parse(argv) {
        Ok(p) => p,
        Err(ParseEnd::Help) => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(USAGE.as_bytes());
            return 0;
        }
        Err(ParseEnd::Error(text)) => {
            let _ = writeln!(std::io::stderr(), "pm: error: {text}\n(see pm --help)");
            return if hook_named { 0 } else { 2 };
        }
    };
    let is_hook = parsed.leaf.special == Special::StopHook;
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
                crate::hook::emit_hook_noop(parsed.args.opt("--harness").unwrap_or("claude"));
                return 0;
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
                crate::hook::emit_hook_noop(parsed.args.opt("--harness").unwrap_or("claude"));
                return 0;
            }
            return print_json(&failure(format!("campaigns directory: {text}")), 2);
        }
    };
    match parsed.leaf.special {
        Special::StopHook => {
            crate::hook::stop_hook(
                &base,
                parsed.args.opt("--harness").unwrap_or("claude"),
                &executor,
                &paths,
            );
            return 0;
        }
        Special::Init => {
            let harness = parsed.args.opt("--harness").unwrap_or("both");
            // the baseline caught only its Usage here; an OS error ended uncaught
            let (result, code) =
                match crate::init::cmd_init(&base, &paths, harness, parsed.args.flag("--apply")) {
                    Ok(r) => (r, 0),
                    Err(PmError::Usage(text)) => (failure(text), 2),
                    Err(e) => return uncaught(&e),
                };
            let shown: Obj = result.into_iter().filter(|(_, v)| !v.is_null()).collect();
            return print_json(&shown, code);
        }
        Special::None | Special::Resume => {}
    }
    let outcome = if parsed.leaf.special == Special::Resume {
        // resume runs before ACTIVE names its campaign, so it opens that campaign itself
        c::cmd_resume(&base, &executor, &paths, &parsed.args)
    } else {
        let handler = parsed.leaf.handler.expect("every plain leaf has a handler");
        Campaign::open(&base, &executor, &paths)
            .and_then(|mut camp| handler(&mut camp, &parsed.args))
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
