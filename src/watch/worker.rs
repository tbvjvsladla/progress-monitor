//! Background workers: what one is told, how it is started, and how it ended.

use std::fs;
use std::path::Path;
use std::time::Duration;

use fancy_regex::Regex;
use serde_json::Value;

use crate::campaign::Campaign;
use crate::error::{PmError, Res};
use crate::jsonio::{mark, os_text, parse_or_skip, path_text};
use crate::proc::git;
use crate::py::{as_obj, py_str, repr_str, splitlines, strip, truthy, universal_newlines, Obj};
use crate::status::DO_THE_WORK;
use crate::watch::host::{call, has_program, owned};
use crate::watch::live::{unit_state, UnitState};
use crate::watch::message::opening;
use crate::watch::snapshot::Item;
use crate::watch::state::{watch_settings, Fields};

/// Permissions that need the recorded decision of the person.
const WIDE_PERMISSIONS: [&str; 2] = ["danger-full-access", "bypassPermissions"];
/// How much of the end of a worker's output the next one is shown.
const TAIL_CHARS: usize = 600;
const DETAIL_CHARS: usize = 300;

/// Why an executor could not work, as far as trying again is concerned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FailureKind {
    /// Usage limits, overload, connections: worth another try later.
    Transient,
    /// A person has to log in.
    Auth,
    /// A person has to change the settings.
    Config,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureKind::Transient => "transient",
            FailureKind::Auth => "auth",
            FailureKind::Config => "config",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Failure {
    pub kind: FailureKind,
    pub detail: String,
}

/// What a worker's files and unit show.
#[derive(Clone, Debug)]
pub struct Probe {
    pub running: bool,
    /// Characters of output so far.
    pub log_size: usize,
    pub failure: Option<Failure>,
    pub tail: String,
    /// Its start was recorded but neither its unit nor its output exists.
    pub never_started: bool,
}

/// The failures a harness names by the start of its message.
const CODEX_MESSAGES: [(FailureKind, &str); 2] = [
    (
        FailureKind::Transient,
        r"\A(You['’]ve hit your usage limit|Selected model is at capacity|We['’]re currently experiencing high demand|stream disconnected before completion|exceeded retry limit, last status: (429|5\d\d))",
    ),
    (
        FailureKind::Auth,
        r"\A(unexpected status 40[13]|exceeded retry limit, last status: 40[13])",
    ),
];
const CLAUDE_MESSAGES: [(FailureKind, &str); 2] = [
    (
        FailureKind::Transient,
        r"\A(Claude AI usage limit reached|You['’]ve hit your|API Error: (Connection error|Request timed out))",
    ),
    (FailureKind::Auth, r"\A(Invalid API key|Not logged in)"),
];

fn codex_code(code: &str) -> Option<FailureKind> {
    match code {
        "usage_limit_exceeded"
        | "server_overloaded"
        | "http_connection_failed"
        | "response_stream_connection_failed" => Some(FailureKind::Transient),
        "unauthorized" => Some(FailureKind::Auth),
        _ => None,
    }
}

fn claude_code(code: &str) -> Option<FailureKind> {
    match code {
        "rate_limit" | "server_error" | "overloaded" => Some(FailureKind::Transient),
        "authentication_failed" => Some(FailureKind::Auth),
        _ => None,
    }
}

fn status_kind(status: i64) -> Option<FailureKind> {
    match status {
        401 | 403 => Some(FailureKind::Auth),
        408 | 429 | 500 | 502 | 503 | 504 | 529 => Some(FailureKind::Transient),
        _ => None,
    }
}

fn anchored(message: Option<&str>, patterns: &[(FailureKind, &str)]) -> Option<FailureKind> {
    let message = message?;
    patterns.iter().find_map(|(kind, pattern)| {
        let pattern = Regex::new(pattern).expect("a valid literal pattern");
        pattern.is_match(message).unwrap_or(false).then_some(*kind)
    })
}

/// The executor-side failure named by the harness's terminal event; None when it names none.
pub fn failure_kind(harness: &str, log: &str) -> Res<Option<Failure>> {
    let mut events = Vec::new();
    for line in splitlines(log) {
        // plain output between the events is left out
        if let Some(Value::Object(event)) = parse_or_skip(line)? {
            events.push(event);
        }
    }
    let last_of = |kinds: &[&str]| {
        events
            .iter()
            .rfind(|event| event.text("type").is_some_and(|kind| kinds.contains(&kind)))
    };
    let (kind, detail) = match harness {
        "codex" => {
            let last = last_of(&["turn.completed", "turn.failed", "error"])
                .filter(|event| event.text("type") != Some("turn.completed"));
            let Some(last) = last else {
                return Ok(None);
            };
            let error = last.part("error").unwrap_or(last);
            let kind = error
                .text("codex_error_info")
                .and_then(codex_code)
                .or_else(|| anchored(error.text("message"), &CODEX_MESSAGES));
            (kind, error.get("message"))
        }
        "claude" => {
            let last = last_of(&["result"])
                .filter(|event| event.get("is_error") == Some(&Value::Bool(true)));
            let Some(last) = last else {
                return Ok(None);
            };
            let code = events
                .iter()
                .rev()
                .filter(|event| event.text("type") == Some("assistant"))
                .find_map(|event| event.text("error"));
            let kind = status_kind(last.count("api_error_status"))
                .or_else(|| code.and_then(claude_code))
                .or_else(|| anchored(last.text("result"), &CLAUDE_MESSAGES));
            (kind, last.get("result"))
        }
        _ => return Ok(None),
    };
    let detail = detail.map_or("None".to_string(), py_str);
    Ok(kind.map(|kind| Failure {
        kind,
        detail: detail.chars().take(DETAIL_CHARS).collect(),
    }))
}

/// The text of a worker's file, or None while it does not exist.
fn read_text(path: &Path) -> Res<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read(path).map_err(|e| PmError::os(&e))?;
    Ok(Some(universal_newlines(&String::from_utf8_lossy(&raw))))
}

pub fn probe_worker(camp: &Campaign, worker: &Obj) -> Res<Probe> {
    let file = |key: &str| camp.dir.join(os_text(worker.text(key).unwrap_or("")));
    let log = read_text(&file("log"))?;
    let exit = read_text(&file("exit"))?;
    let running =
        exit.is_none() && unit_state(worker.text("unit").unwrap_or("")) != UnitState::Ended;
    let never_started = exit.is_none() && worker.flag("intent") && !running && log.is_none();
    let text = log.unwrap_or_default();
    let ended_well = exit.is_some_and(|code| strip(&code) == "0");
    let failure = if running || ended_well {
        None
    } else {
        failure_kind(worker.text("harness").unwrap_or(""), &text)?
    };
    let size = text.chars().count();
    Ok(Probe {
        running,
        log_size: size,
        failure,
        tail: text.chars().skip(size.saturating_sub(TAIL_CHARS)).collect(),
        never_started,
    })
}

/// The `watch.worker` part of the declaration.
fn worker_settings(camp: &Campaign) -> Res<Obj> {
    match watch_settings(camp)?.get("worker") {
        Some(worker) if truthy(worker) => Ok(as_obj(worker)?.clone()),
        _ => Ok(Obj::new()),
    }
}

/// The harness the campaign chose for its workers, if it chose one.
pub fn chosen_harness(camp: &Campaign) -> Res<Option<String>> {
    Ok(chosen(&worker_settings(camp)?, "harness"))
}

fn chosen(settings: &Obj, key: &str) -> Option<String> {
    settings.get(key).filter(|value| truthy(value)).map(py_str)
}

/// The permissions a worker of this harness can be given.
fn permissions_of(harness: &str) -> &'static [&'static str] {
    match harness {
        "codex" => &["read-only", "workspace-write", "danger-full-access"],
        "claude" => &["default", "acceptEdits", "auto", "bypassPermissions"],
        _ => &[],
    }
}

/// What a worker of this harness may do, or `None` to leave it to the settings of the harness.
/// A wide value here needs the recorded `policy set` of the person.
pub fn worker_permission(camp: &mut Campaign, harness: &str) -> Res<Option<String>> {
    let allowed = permissions_of(harness);
    let recorded = camp
        .events_named("policy-set")?
        .iter()
        .rfind(|event| event.flag("worker_permission"))
        .map(|event| py_str(&event["worker_permission"]))
        .filter(|value| allowed.contains(&value.as_str()));
    if recorded.is_some() {
        return Ok(recorded);
    }
    let Some(chosen) = chosen(&worker_settings(camp)?, "permission") else {
        return Ok(None);
    };
    if !allowed.contains(&chosen.as_str()) {
        return Err(PmError::usage(format!(
            "watch.worker.permission {} is not one of {}",
            repr_str(&chosen),
            allowed.join(", ")
        )));
    }
    if WIDE_PERMISSIONS.contains(&chosen.as_str()) {
        return Err(PmError::usage(format!(
            "watch.worker.permission {} needs `policy set --worker-permission` with --ref",
            repr_str(&chosen)
        )));
    }
    Ok(Some(chosen))
}

/// What a sandboxed worker must be able to write besides its working folder, git metadata included.
fn writable_folders(camp: &Campaign) -> Res<Vec<String>> {
    let mut folders = Vec::new();
    for own in [&camp.base, &camp.root] {
        let own = crate::paths::resolve(own).map_err(PmError::Internal)?;
        folders.push(path_text(&own));
    }
    for option in ["--git-dir", "--git-common-dir"] {
        let (code, path) = git(&camp.root, &["rev-parse", "--path-format=absolute", option])?;
        if code == 0 && !path.is_empty() {
            folders.push(path);
        }
    }
    let mut unique: Vec<String> = Vec::new();
    for folder in folders {
        if !unique.contains(&folder) {
            unique.push(folder);
        }
    }
    Ok(unique)
}

fn worker_command(camp: &mut Campaign, harness: &str, prompt: &str) -> Res<Vec<String>> {
    let settings = worker_settings(camp)?;
    let (model, effort) = (chosen(&settings, "model"), chosen(&settings, "effort"));
    let permission = worker_permission(camp, harness)?;
    if harness == "codex" {
        let mut command = owned(&["codex", "exec", "--json"]);
        if let Some(model) = model {
            command.extend(["-m".into(), model]);
        }
        if let Some(effort) = effort {
            command.extend(["-c".into(), format!("model_reasoning_effort={effort}")]);
        }
        // A project without settings gets the same folders as `workspace-write`.
        let adds_folders = matches!(permission.as_deref(), None | Some("workspace-write"));
        if let Some(permission) = permission {
            command.extend(["--sandbox".into(), permission]);
        }
        if adds_folders {
            for folder in writable_folders(camp)? {
                command.extend(["--add-dir".into(), folder]);
            }
        }
        command.push(prompt.to_string());
        return Ok(command);
    }
    let mut command = owned(&[harness, "-p", prompt]);
    if let Some(model) = model {
        command.extend(["--model".into(), model]);
    }
    if harness == "claude" {
        command.extend(owned(&["--output-format", "stream-json", "--verbose"]));
        if let Some(effort) = effort {
            command.extend(["--effort".into(), effort]);
        }
        if let Some(permission) = permission {
            command.extend(["--permission-mode".into(), permission]);
        }
    }
    Ok(command)
}

/// Everything a worker is told. `attempt` is the phase and the attempt of it to close, if any.
pub fn worker_prompt(
    camp: &Campaign,
    item: &Item,
    previous: Option<&str>,
    attempt: Option<(&str, String)>,
) -> String {
    let declared = |key: &str| camp.decl.get(key).map_or("None".to_string(), py_str);
    let mut lines = vec![
        "너는 멈춘 캠페인의 할 일 하나를 이어받은 재개 작업자다. 이 글이 네가 받는 지시의 전부다."
            .to_string(),
        opening(&declared("id"), &declared("plan_ref")),
        String::new(),
        format!("- 캠페인 폴더: {}", path_text(&camp.base)),
        format!("- 실행기: {}", camp.pm_prefix()),
        format!("- 할 일: {}", item.text),
        format!("- 명령: {}", item.command),
    ];
    if let Some(cell) = &item.cell {
        let document = camp.dir.join("cells").join(os_text(cell)).join("cell.md");
        lines.push(format!("- 먼저 읽을 것: {}", path_text(&document)));
    }
    if let Some((phase, attempt)) = attempt {
        lines.push(format!(
            "- {phase} 단계는 `phase close ... --attempt {attempt}`로 닫는다"
        ));
    }
    let to_the_end = format!("- 단계 항목은 {DO_THE_WORK} `phase close`부터 부르지 않는다.");
    lines.extend(owned(&[
        "",
        "규칙",
        "- 이 할 일 하나만 한다. 단계, gate, 마지막 검증, 실패 원인 가르기 가운데 어느 것이든 끝까지 한다.",
        &to_the_end,
        "- gate의 재사용·덮임·재실행 거절과 cell 종류의 규칙을 그대로 따른다. 강제 재실행을 하지 않는다.",
        "- 통과한 단계를 다시 하지 않는다. 푸시하지 않는다.",
        "- 검토 항목은 대화 이력이 없는 새 맥락 검토로 수행한다.",
        "- 사용자 결정이 필요하면 실제 물음을 `hitl open`으로 직접 남긴다. BLOCKED라고 적는 것은 아무것도 바꾸지 않는다.",
        "- 긴 대기는 sleep으로 하지 않고 `watch wait`로 등록한다.",
    ]));
    if let Some(previous) = previous.filter(|text| !text.is_empty()) {
        lines.extend(owned(&[
            "",
            "직전 시도는 새 산출물 없이 끝났다. 같은 방법을 되풀이하지 않는다. 직전 출력의 끝:",
            previous,
        ]));
    }
    lines.join("\n") + "\n"
}

/// One word quoted for a POSIX shell.
pub fn shell_quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

/// `words` as one shell command.
pub fn shell_joined(words: &[String]) -> String {
    let quoted: Vec<String> = words.iter().map(|word| shell_quoted(word)).collect();
    quoted.join(" ")
}

/// The variables a program outside this session needs to find the harnesses: `(name, value)`.
pub fn passed_environment() -> impl Iterator<Item = (&'static str, String)> {
    ["PATH", "HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR"]
        .into_iter()
        .filter_map(|name| {
            let value = std::env::var_os(name).filter(|value| !value.is_empty())?;
            Some((name, mark(&value.to_string_lossy())))
        })
}

/// Launch the worker as its own user unit; an error text when it could not start.
pub fn start_worker(
    camp: &mut Campaign,
    worker: &Obj,
    prompt: &str,
    timeout: Duration,
) -> Res<Option<String>> {
    if !has_program("systemd-run") {
        return Ok(Some("systemd-run is missing".to_string()));
    }
    let field = |key: &str| worker.text(key).unwrap_or("").to_string();
    let harness = field("harness");
    let command = worker_command(camp, &harness, prompt)?;
    let script = format!(
        "{} </dev/null >\"$0\" 2>&1; echo $? >\"$1\"",
        shell_joined(&command)
    );
    let repo = path_text(&camp.paths.repo);
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut args = owned(&["systemd-run", "--user", "--collect"]);
    args.extend([
        format!("--unit={}", field("unit")),
        format!("--working-directory={repo}"),
        "--setenv=PM_WORKER=1".to_string(),
        format!("--setenv=PM_INSTANCE={inst_name}"),
        format!("--setenv=PM_CAMPAIGNS_DIR={}", path_text(&camp.base)),
        format!("--setenv=PM_PROJECT_ROOT={repo}"),
        format!("--setenv=PM_EXECUTOR=pm-watch/{harness}"),
    ]);
    args.extend(passed_environment().map(|(name, value)| format!("--setenv={name}={value}")));
    args.extend(owned(&["/bin/sh", "-c", &script]));
    args.extend(["log", "exit"].map(|key| path_text(&camp.dir.join(field(key)))));
    fs::create_dir_all(camp.dir.join("logs")).map_err(|e| PmError::os(&e))?;
    let done = call(&args, None, timeout)?;
    let error = format!("systemd-run exit {}: {}", done.code, strip(&done.stderr));
    Ok((done.code != 0).then_some(error))
}
