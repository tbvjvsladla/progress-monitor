//! Multi-campaign orchestration for progress-monitor.
//!
//! Manages multi-line `ACTIVE`, target repository exclusivity, 1:1 session bindings
//! and explicit cross-harness handover with fencing, shared resource leases with
//! safe TTL reclamation, append-only coordination decisions, and PreToolUse
//! optional-skill / MCP runtime isolation.

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use fancy_regex::Regex;
use serde_json::{json, Value};

use crate::campaign::{paused_instances, pm_prefix, read_events, Campaign};
use crate::checks::running_elsewhere;
use crate::cli::Args;
use crate::commands::{parse_float, parse_int, remove_if_present, Out};
use crate::error::{PmError, Res};
use crate::jsonio::{compact, encode, os_text, parse_or_skip, path_text, read_json, write_json};
use crate::lock;
use crate::paths::{resolve, Paths};
use crate::pause::{campaign_state, json_list};
use crate::proc::{git, ProcTree};
use crate::py::{eq_str, is_plain_name, obj, py_str, repr_str, splitlines, strip, truthy, Obj};
use crate::time::{now, parse_time, stamp, stamp_now, Moment};
use crate::watch::apply::queue_message;
use crate::watch::hooks::window_opened;
use crate::watch::host::{Host, System};
use crate::watch::live::{live_waits, unit_state, UnitState};
use crate::watch::session::find_transcript;
use crate::watch::state::{drop_outbox, load_state, save_state, watched, Fields, OUTBOX_FILE};
use crate::watch::subagents::session_meta;
use crate::watch::worker::probe_worker;
use crate::{FINAL, TOOL};

pub const HARNESSES: [&str; 3] = ["claude", "codex", "agy"];
pub const SESSIONS_FILE: &str = "_sessions.json";
pub const RESOURCES_DIR: &str = "_resources";
pub const COORD_DIR: &str = "_coord";
pub const COORD_FILE: &str = "decisions.jsonl";
pub const COORD_KINDS: [&str; 5] = [
    "conflict",
    "yield",
    "preempt",
    "handover-request",
    "decision",
];
pub const DEFAULT_LEASE_TTL_S: f64 = 1800.0;
pub const SKILL_KNOB_FILE: &str = "skill-activation.yaml";

fn skill_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^  ([A-Za-z0-9][A-Za-z0-9._-]*)\s*:").expect("valid skill line pattern")
    })
}

fn mcp_server_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^    server\s*:\s*([A-Za-z0-9][A-Za-z0-9._-]*)\s*(?:#.*)?$")
            .expect("valid mcp server pattern")
    })
}

fn skill_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?:^|[\s"'`(=:,/;])skills/([A-Za-z0-9][A-Za-z0-9._-]*)(?:/|$|[\s"'`)},;:])"#)
            .expect("valid skill path pattern")
    })
}

fn monotonic_ns() -> u128 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes only into the provided `timespec` struct.
    unsafe {
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
    }
    ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
}

fn merged_instance(args: &Args) -> Option<&str> {
    args.opt("--instance")
        .filter(|s| !s.is_empty())
        .or_else(|| args.global_instance().filter(|s| !s.is_empty()))
}

fn realpath(path: &Path) -> PathBuf {
    resolve(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Return deduplicated active instance names from multi-line `ACTIVE`.
pub fn active_instances(base: &Path) -> Res<Vec<String>> {
    let active_path = base.join("ACTIVE");
    if !active_path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read(&active_path).map_err(|e| PmError::os(&e))?;
    let text = String::from_utf8(raw).map_err(|e| {
        PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            crate::py::decode_error(&e)
        ))
    })?;
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for line in splitlines(&text) {
        let name = strip(line);
        if name.is_empty() {
            continue;
        }
        if !is_plain_name(name) {
            return Err(PmError::usage(format!(
                "{}: not an instance name",
                active_path.display()
            )));
        }
        if seen.insert(name.to_string()) {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// Atomically write multi-line `ACTIVE`, or remove it when empty.
pub fn write_active(base: &Path, names: &[String]) -> Res<()> {
    let mut deduped = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        let cleaned = strip(name);
        if cleaned.is_empty() {
            continue;
        }
        if !is_plain_name(cleaned) {
            return Err(PmError::usage(format!(
                "not an instance name: {}",
                repr_str(cleaned)
            )));
        }
        if seen.insert(cleaned.to_string()) {
            deduped.push(cleaned.to_string());
        }
    }
    let active_path = base.join("ACTIVE");
    if deduped.is_empty() {
        return remove_if_present(&active_path);
    }
    fs::create_dir_all(base).map_err(|e| PmError::os(&e))?;
    let temp = base.join(format!(
        ".ACTIVE.{}.{}.tmp",
        std::process::id(),
        monotonic_ns()
    ));
    let body = format!("{}\n", deduped.join("\n"));
    fs::write(&temp, body).map_err(|e| PmError::os(&e))?;
    fs::rename(&temp, &active_path).map_err(|e| PmError::os(&e))
}

/// Idempotently add an instance name to `ACTIVE` under `root_lock`.
pub fn add_active(base: &Path, name: &str) -> Res<Vec<String>> {
    if !is_plain_name(name) {
        return Err(PmError::usage(format!(
            "not an instance name: {}",
            repr_str(name)
        )));
    }
    let _guard = lock::take_root(base, None)?;
    let mut current = active_instances(base)?;
    if !current.iter().any(|entry| entry == name) {
        current.push(name.to_string());
    }
    write_active(base, &current)?;
    Ok(current)
}

/// Remove a single instance name from `ACTIVE` under `root_lock`.
pub fn remove_active(base: &Path, name: &str) -> Res<Vec<String>> {
    let _guard = lock::take_root(base, None)?;
    let current: Vec<String> = active_instances(base)?
        .into_iter()
        .filter(|entry| entry != name)
        .collect();
    write_active(base, &current)?;
    Ok(current)
}

/// Resolve the target instance: explicit flag > `PM_INSTANCE` > single-line `ACTIVE`.
pub fn resolve_instance(base: &Path, paths: &Paths, instance: Option<&str>) -> Res<String> {
    let env_inst = std::env::var("PM_INSTANCE").ok().filter(|v| !v.is_empty());
    let chosen = instance
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or(env_inst);
    if let Some(raw) = chosen {
        let trimmed = strip(&raw).to_string();
        if !is_plain_name(&trimmed) {
            return Err(PmError::usage(format!(
                "not an instance name: {}",
                repr_str(&trimmed)
            )));
        }
        return Ok(trimmed);
    }
    let names = active_instances(base)?;
    if names.len() == 1 {
        return Ok(names.into_iter().next().unwrap_or_default());
    }
    let active_path = base.join("ACTIVE");
    if names.is_empty() {
        let paused = paused_instances(base)?;
        let hint = if paused.is_empty() {
            String::new()
        } else {
            format!(
                "; paused: {} (resume one: {} resume <name> --reason <why>)",
                paused.join(", "),
                pm_prefix(paths, base, None)
            )
        };
        return Err(PmError::usage(format!(
            "{}: no active campaign{hint}",
            active_path.display()
        )));
    }
    Err(PmError::usage(format!(
        "{}: multiple active campaigns ({}); pass --instance <name> or set PM_INSTANCE",
        active_path.display(),
        names.join(", ")
    )))
}

fn is_external_or_untracked(workspace: &Path, resolved: &Path) -> Res<bool> {
    if resolved == workspace {
        return Ok(false);
    }
    let Ok(rel) = resolved.strip_prefix(workspace) else {
        return Ok(true);
    };
    if resolved.join(".git").exists() {
        return Ok(true);
    }
    if !workspace.join(".git").exists() {
        return Ok(true);
    }
    let rel_posix = path_text(rel);
    let (rc, tracked) = git(workspace, &["ls-files", "--", &rel_posix])?;
    Ok(!(rc == 0 && !tracked.is_empty()))
}

fn canonicalize_target_path(base: &Path, raw: &str, allow_nested_non_git: bool) -> Res<String> {
    let base_parent = base.parent().unwrap_or(Path::new("/"));
    let workspace = realpath(base_parent);
    let candidate = PathBuf::from(os_text(raw));
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        base_parent.join(candidate)
    };
    let resolved = realpath(&joined);
    let probe = if resolved.is_dir() {
        Some(resolved.as_path())
    } else {
        resolved.parent().filter(|p| p.is_dir())
    };
    if let Some(probe_dir) = probe {
        let (rc, out) = git(probe_dir, &["rev-parse", "--show-toplevel"])?;
        if rc == 0 && !out.is_empty() {
            let top = realpath(&PathBuf::from(os_text(&out)));
            if allow_nested_non_git
                && top == workspace
                && resolved != workspace
                && is_external_or_untracked(&workspace, &resolved)?
            {
                return Ok(path_text(&resolved));
            }
            return Ok(path_text(&top));
        }
    }
    Ok(path_text(&resolved))
}

fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

/// Compute canonical repository target keys for a campaign declaration.
pub fn canonical_targets(base: &Path, decl: &Obj) -> Res<Vec<String>> {
    let target = decl.get("target").and_then(Value::as_object);
    if let Some(projects) = target
        .and_then(|t| t.get("projects"))
        .and_then(Value::as_array)
    {
        let raw_list: Vec<String> = projects
            .iter()
            .filter_map(Value::as_str)
            .map(|s| strip(s).to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !raw_list.is_empty() {
            let mut keys = Vec::with_capacity(raw_list.len());
            for item in &raw_list {
                keys.push(canonicalize_target_path(base, item, true)?);
            }
            return Ok(dedup_preserve(keys));
        }
    }
    let root_raw = target
        .and_then(|t| t.get("root"))
        .filter(|v| !v.is_null())
        .map(py_str)
        .map(|s| strip(&s).to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| ".".to_string());
    let base_parent = base.parent().unwrap_or(Path::new("/"));
    let workspace = realpath(base_parent);
    let root_candidate = PathBuf::from(os_text(&root_raw));
    let root_resolved = realpath(&if root_candidate.is_absolute() {
        root_candidate
    } else {
        base_parent.join(root_candidate)
    });
    let owns = decl
        .get("owns")
        .and_then(Value::as_array)
        .or_else(|| target.and_then(|t| t.get("owns")).and_then(Value::as_array));
    if root_resolved == workspace {
        if let Some(owns_arr) = owns {
            let raw_owns: Vec<String> = owns_arr
                .iter()
                .filter_map(Value::as_str)
                .map(|s| strip(s).to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !raw_owns.is_empty() {
                let mut all_separate = true;
                for item in &raw_owns {
                    let cand = PathBuf::from(os_text(item));
                    let res_item = realpath(&if cand.is_absolute() {
                        cand
                    } else {
                        base_parent.join(cand)
                    });
                    if !is_external_or_untracked(&workspace, &res_item)? {
                        all_separate = false;
                        break;
                    }
                }
                if all_separate {
                    let mut keys = Vec::with_capacity(raw_owns.len());
                    for item in &raw_owns {
                        keys.push(canonicalize_target_path(base, item, true)?);
                    }
                    return Ok(dedup_preserve(keys));
                }
            }
        }
    }
    Ok(vec![canonicalize_target_path(base, &root_raw, false)?])
}

/// Refuse when another active campaign already targets an overlapping repository.
pub fn check_target_exclusivity(base: &Path, paths: &Paths, instance: &str, decl: &Obj) -> Res<()> {
    let mine: HashSet<String> = canonical_targets(base, decl)?.into_iter().collect();
    for other in active_instances(base)? {
        if other == instance {
            continue;
        }
        let other_decl_path = base.join(&other).join("campaign.json");
        if !other_decl_path.is_file() {
            continue;
        }
        let Value::Object(other_decl) = read_json(&other_decl_path, None)? else {
            continue;
        };
        let theirs: HashSet<String> = canonical_targets(base, &other_decl)?.into_iter().collect();
        let mut overlap: Vec<String> = mine.intersection(&theirs).cloned().collect();
        overlap.sort();
        if !overlap.is_empty() {
            return Err(PmError::refused(
                "target-already-active",
                vec![
                    ("target", Value::from(overlap[0].as_str())),
                    (
                        "targets",
                        Value::Array(overlap.iter().map(|s| Value::from(s.as_str())).collect()),
                    ),
                    ("active_campaign", Value::from(other.as_str())),
                    ("campaign", Value::from(other.as_str())),
                    (
                        "hint",
                        Value::from(format!(
                            "pause or close {other} first: {} --instance {other} pause --reason <why>",
                            pm_prefix(paths, base, None)
                        )),
                    ),
                ],
            ));
        }
    }
    Ok(())
}

fn empty_sessions() -> Obj {
    obj([
        ("schema_version", Value::from(1)),
        ("bindings", Value::Object(Obj::new())),
        ("delegates", Value::Object(Obj::new())),
        ("fenced", Value::Array(Vec::new())),
    ])
}

/// Read `campaigns/_sessions.json`, returning an empty schema_version 1 ledger if absent.
pub fn read_sessions(base: &Path) -> Res<Obj> {
    let path = base.join(SESSIONS_FILE);
    if !path.is_file() {
        return Ok(empty_sessions());
    }
    let raw = read_json(&path, None)?;
    let Value::Object(mut data) = raw else {
        return Err(PmError::usage(format!(
            "{}: schema_version must be 1",
            path.display()
        )));
    };
    if data.get("schema_version").and_then(Value::as_i64) != Some(1) {
        return Err(PmError::usage(format!(
            "{}: schema_version must be 1",
            path.display()
        )));
    }
    let bindings = match data.remove("bindings") {
        Some(Value::Object(map)) => map,
        _ => {
            return Err(PmError::usage(format!(
                "{}: malformed bindings, delegates, or fenced",
                path.display()
            )))
        }
    };
    let delegates = match data.remove("delegates") {
        None => Obj::new(),
        Some(Value::Object(map)) => map,
        _ => {
            return Err(PmError::usage(format!(
                "{}: malformed bindings, delegates, or fenced",
                path.display()
            )))
        }
    };
    let fenced = match data.remove("fenced") {
        None => Vec::new(),
        Some(Value::Array(list)) => list,
        _ => {
            return Err(PmError::usage(format!(
                "{}: malformed bindings, delegates, or fenced",
                path.display()
            )))
        }
    };
    Ok(obj([
        ("schema_version", Value::from(1)),
        ("bindings", Value::Object(bindings)),
        ("delegates", Value::Object(delegates)),
        ("fenced", Value::Array(fenced)),
    ]))
}

pub fn write_sessions(base: &Path, data: &Obj) -> Res<()> {
    write_json(&base.join(SESSIONS_FILE), &Value::Object(data.clone()))
}

/// Resolve session ID from argument or harness environment variable.
pub fn session_from_env(harness: &str, session: Option<&str>) -> Res<String> {
    let var = match harness {
        "codex" => Some("CODEX_THREAD_ID"),
        "claude" => Some("CLAUDE_CODE_SESSION_ID"),
        _ => None,
    };
    let resolved = session
        .filter(|s| !strip(s).is_empty())
        .map(String::from)
        .or_else(|| {
            var.and_then(|v| std::env::var(v).ok())
                .filter(|s| !strip(s).is_empty())
        });
    let Some(raw) = resolved else {
        return Err(PmError::usage(
            "session bind needs --session (or run inside the session, which sets CODEX_THREAD_ID for \
             Codex and CLAUDE_CODE_SESSION_ID for Claude Code)",
        ));
    };
    let trimmed = strip(&raw).to_string();
    if !is_plain_name(&trimmed) {
        return Err(PmError::usage(format!(
            "not a session id: {}",
            repr_str(&trimmed)
        )));
    }
    Ok(trimmed)
}

/// Return the fence record if `(harness, session)` was fenced off from `campaign` (or any campaign).
pub fn is_fenced(data: &Obj, harness: &str, session: &str, campaign: Option<&str>) -> Option<Obj> {
    if session.is_empty() {
        return None;
    }
    let bindings = data.get("bindings").and_then(Value::as_object);
    for item in data.get("fenced").and_then(Value::as_array)? {
        let Some(entry) = item.as_object() else {
            continue;
        };
        if entry.text("harness") != Some(harness) || entry.text("session") != Some(session) {
            continue;
        }
        if let Some(target_camp) = campaign {
            if entry.text("campaign") != Some(target_camp) {
                continue;
            }
        }
        let entry_camp = entry.text("campaign").unwrap_or("");
        if let Some(current) = bindings
            .and_then(|b| b.get(entry_camp))
            .and_then(Value::as_object)
        {
            if current.text("harness") == Some(harness) && current.text("session") == Some(session)
            {
                continue;
            }
        }
        return Some(entry.clone());
    }
    None
}

pub fn is_session_fenced(base: &Path, instance: &str, harness: &str, session: &str) -> Res<bool> {
    Ok(is_fenced(&read_sessions(base)?, harness, session, Some(instance)).is_some())
}

fn caller_session_env() -> (Option<String>, Option<String>) {
    if let Ok(pm_sess) = std::env::var("PM_SESSION") {
        if !pm_sess.is_empty() {
            let pm_harness = std::env::var("PM_HARNESS").ok().filter(|s| !s.is_empty());
            return (pm_harness, Some(strip(&pm_sess).to_string()));
        }
    }
    if let Ok(claude_sid) = std::env::var("CLAUDE_CODE_SESSION_ID") {
        if !claude_sid.is_empty() {
            return (
                Some("claude".to_string()),
                Some(strip(&claude_sid).to_string()),
            );
        }
    }
    if let Ok(codex_sid) = std::env::var("CODEX_THREAD_ID") {
        if !codex_sid.is_empty() {
            return (
                Some("codex".to_string()),
                Some(strip(&codex_sid).to_string()),
            );
        }
    }
    (None, None)
}

/// Refuse writes from a fenced session or stale `PM_FENCING_TOKEN`.
pub fn check_session_fence(
    base: &Path,
    instance: &str,
    harness: Option<&str>,
    session: Option<&str>,
) -> Res<()> {
    if !base.join(SESSIONS_FILE).is_file() {
        return Ok(());
    }
    let data = read_sessions(base)?;
    let binding = data
        .get("bindings")
        .and_then(Value::as_object)
        .and_then(|b| b.get(instance))
        .and_then(Value::as_object);
    if let (Ok(env_token), Some(binding_obj)) = (std::env::var("PM_FENCING_TOKEN"), binding) {
        if !env_token.is_empty() {
            let given_token = strip(&env_token).parse::<i64>().map_err(|_| {
                PmError::refused(
                    "session-fenced",
                    vec![
                        ("campaign", Value::from(instance)),
                        ("reason", Value::from("invalid-fencing-token")),
                    ],
                )
            })?;
            let current_token = binding_obj
                .get("fencing_token")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if given_token != current_token {
                return Err(PmError::refused(
                    "session-fenced",
                    vec![
                        ("campaign", Value::from(instance)),
                        ("given_token", Value::from(given_token)),
                        (
                            "current_token",
                            binding_obj
                                .get("fencing_token")
                                .cloned()
                                .unwrap_or(Value::Null),
                        ),
                    ],
                ));
            }
        }
    }
    let (resolved_harness, resolved_session) = match session {
        Some(s) => (harness.map(String::from), Some(s.to_string())),
        None => {
            let (env_h, env_s) = caller_session_env();
            (harness.map(String::from).or(env_h), env_s)
        }
    };
    let Some(sess) = resolved_session.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    for item in data.list("fenced") {
        let Some(entry) = item.as_object() else {
            continue;
        };
        if entry.text("campaign") != Some(instance) || entry.text("session") != Some(sess.as_str())
        {
            continue;
        }
        if let Some(ref h) = resolved_harness {
            if entry.text("harness") != Some(h.as_str()) {
                continue;
            }
        }
        if let Some(b) = binding {
            let same_sess = b.text("session") == Some(sess.as_str());
            let same_h = resolved_harness
                .as_deref()
                .is_none_or(|h| b.text("harness") == Some(h));
            if same_sess && same_h {
                continue;
            }
        }
        return Err(PmError::refused(
            "session-fenced",
            vec![
                ("campaign", Value::from(instance)),
                (
                    "harness",
                    entry.get("harness").cloned().unwrap_or(Value::Null),
                ),
                ("session", Value::from(sess)),
                (
                    "current_token",
                    binding
                        .and_then(|b| b.get("fencing_token"))
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
            ],
        ));
    }
    Ok(())
}

/// Validate 1:1 session-to-campaign invariant without mutating state.
pub fn validate_session_bind(
    base: &Path,
    paths: &Paths,
    instance: &str,
    harness: &str,
    session: &str,
) -> Res<()> {
    let data = read_sessions(base)?;
    if is_fenced(&data, harness, session, Some(instance)).is_some() {
        return Err(PmError::refused(
            "session-fenced",
            vec![
                ("campaign", Value::from(instance)),
                ("harness", Value::from(harness)),
                ("session", Value::from(session)),
            ],
        ));
    }
    let actives: HashSet<String> = active_instances(base)?.into_iter().collect();
    if let Some(bindings) = data.get("bindings").and_then(Value::as_object) {
        for (other_camp, other_val) in bindings {
            if other_camp == instance {
                continue;
            }
            let Some(other_binding) = other_val.as_object() else {
                continue;
            };
            if other_binding.text("harness") == Some(harness)
                && other_binding.text("session") == Some(session)
            {
                let other_open = actives.contains(other_camp) || {
                    let events = read_events(&base.join(other_camp).join("journey.jsonl"))?;
                    campaign_state(&json_list(&events))? == Some("open")
                };
                if other_open {
                    return Err(PmError::refused(
                        "session-already-bound",
                        vec![
                            ("harness", Value::from(harness)),
                            ("session", Value::from(session)),
                            ("campaign", Value::from(other_camp.as_str())),
                        ],
                    ));
                }
            }
        }
        if let Some(existing) = bindings.get(instance).and_then(Value::as_object) {
            if existing.text("harness") != Some(harness)
                || existing.text("session") != Some(session)
            {
                let current = obj([
                    (
                        "harness",
                        existing.get("harness").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "session",
                        existing.get("session").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "fencing_token",
                        existing
                            .get("fencing_token")
                            .cloned()
                            .unwrap_or(Value::Null),
                    ),
                ]);
                return Err(PmError::refused(
                    "campaign-already-bound",
                    vec![
                        ("campaign", Value::from(instance)),
                        ("current", Value::Object(current)),
                        (
                            "hint",
                            Value::from(format!(
                                "use explicit handover: {} --instance {instance} \
                                 session handover --harness {harness} --session {session} --ref <approval>",
                                pm_prefix(paths, base, None)
                            )),
                        ),
                    ],
                ));
            }
        }
    }
    Ok(())
}

fn sync_campaign_binding(
    camp: &mut Campaign,
    binding: &Obj,
    sync_watch: bool,
    hold_camp_lock: bool,
) -> Res<Option<Obj>> {
    let apply_sync = |camp: &mut Campaign| -> Res<Option<Obj>> {
        let mut monitor = camp.monitor()?;
        monitor.insert(
            "session".into(),
            binding.get("session").cloned().unwrap_or(Value::Null),
        );
        camp.save_monitor(&monitor)?;
        if !sync_watch {
            return Ok(None);
        }
        let mut state = load_state(camp)?;
        let harness = binding.text("harness").unwrap_or("");
        let session = binding.text("session").unwrap_or("");
        let mut candidate = obj([
            ("harness", Value::from(harness)),
            ("session", Value::from(session)),
            (
                "transcript",
                Value::from(find_transcript(harness, session)?),
            ),
            ("pid", binding.get("pid").cloned().unwrap_or(Value::Null)),
            (
                "pid_start",
                binding.get("pid_start").cloned().unwrap_or(Value::Null),
            ),
            (
                "pid_ns",
                binding.get("pid_ns").cloned().unwrap_or(Value::Null),
            ),
            (
                "since",
                binding.get("updated_utc").cloned().unwrap_or(Value::Null),
            ),
        ]);
        let opened = window_opened(state.part("bound"), &candidate, &System)?;
        candidate.set("opened", opened);
        state.set("bound", candidate.clone());
        state.unset(&[
            "message",
            "transcript",
            "writer",
            "nudge",
            "last_delivery",
            "chat",
        ]);
        state.set("resumed_interrupts", 0);
        state.set("dry", Vec::<Value>::new());
        state.set("subagents", Obj::new());
        state.set("earlier", Vec::<Value>::new());
        save_state(camp, &state)?;
        drop_outbox(camp)?;
        Ok(Some(candidate))
    };
    if hold_camp_lock {
        let _guard = camp.lock(None)?;
        apply_sync(camp)
    } else {
        apply_sync(camp)
    }
}

/// Options for binding a session to a campaign instance.
pub struct BindOptions<'a> {
    pub pid: Option<i64>,
    pub sync_watch: bool,
    pub executor: &'a str,
    pub camp_locked: bool,
}

/// Bind `(harness, session)` to `instance` with strict 1:1 invariant enforcement.
pub fn bind_session(
    base: &Path,
    paths: &Paths,
    instance: &str,
    harness: &str,
    session: &str,
    opts: BindOptions<'_>,
    camp: Option<&mut Campaign>,
) -> Res<(Obj, Option<Obj>)> {
    if !HARNESSES.contains(&harness) {
        return Err(PmError::usage(format!(
            "unknown harness: {}",
            repr_str(harness)
        )));
    }
    if !is_plain_name(session) {
        return Err(PmError::usage(format!(
            "not a session id: {}",
            repr_str(session)
        )));
    }
    let _root = lock::take_root(base, None)?;
    // Validate the campaign exists before touching _sessions.json (R1-5).
    let mut owned_camp = match camp {
        Some(_) => None,
        None => Some(Campaign::open_instance(
            base,
            opts.executor,
            paths,
            Some(instance),
        )?),
    };
    validate_session_bind(base, paths, instance, harness, session)?;
    let mut data = read_sessions(base)?;
    let moment = stamp_now()?;
    let resolved_pid = match opts.pid {
        Some(p) => Some(p),
        None => System.harness_process(harness)?,
    };
    let procs = ProcTree::default();
    let pid_start = match resolved_pid.filter(|p| *p != 0) {
        Some(p) => procs.process_start(&p.to_string())?,
        None => None,
    };
    let pid_ns = procs.pid_namespace()?;
    let existing = data
        .part("bindings")
        .and_then(|b| b.get(instance))
        .and_then(Value::as_object)
        .cloned();
    let binding = if let Some(mut prev) = existing {
        prev.set("pid", resolved_pid);
        prev.set("pid_ns", pid_ns);
        prev.set("pid_start", pid_start);
        prev.set("updated_utc", moment);
        prev
    } else {
        let prev_max = data
            .list("fenced")
            .iter()
            .filter_map(Value::as_object)
            .filter(|e| e.text("campaign") == Some(instance))
            .filter_map(|e| e.get("fencing_token").and_then(Value::as_i64))
            .max()
            .unwrap_or(0);
        obj([
            ("campaign", Value::from(instance)),
            ("harness", Value::from(harness)),
            ("session", Value::from(session)),
            ("pid", Value::from(resolved_pid)),
            ("pid_ns", Value::from(pid_ns)),
            ("pid_start", Value::from(pid_start)),
            ("fencing_token", Value::from(prev_max + 1)),
            ("bound_utc", Value::from(moment.as_str())),
            ("updated_utc", Value::from(moment)),
            ("handover", Value::Null),
        ])
    };
    if let Some(bindings) = data.part_mut("bindings") {
        bindings.set(instance, binding.clone());
    }
    write_sessions(base, &data)?;
    let target_camp = match camp {
        Some(c) => c,
        None => owned_camp
            .as_mut()
            .ok_or_else(|| PmError::Internal("missing campaign handle".into()))?,
    };
    let watch_bound =
        sync_campaign_binding(target_camp, &binding, opts.sync_watch, !opts.camp_locked)?;
    Ok((binding, watch_bound))
}

/// Remove `instance` binding and its delegates from `_sessions.json`.
pub fn unbind_session(base: &Path, instance: &str) -> Res<Option<Obj>> {
    let _root = lock::take_root(base, None)?;
    if !base.join(SESSIONS_FILE).is_file() {
        return Ok(None);
    }
    let mut data = read_sessions(base)?;
    let removed = data
        .part_mut("bindings")
        .and_then(|b| b.shift_remove(instance))
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
    let mut changed = removed.is_some();
    if let Some(delegates) = data.part_mut("delegates") {
        let before = delegates.len();
        delegates
            .retain(|_, val| val.as_object().and_then(|o| o.text("campaign")) != Some(instance));
        if delegates.len() != before {
            changed = true;
        }
    }
    if changed {
        write_sessions(base, &data)?;
    }
    Ok(removed)
}

/// Check whether the bound session process or campaign background work is still active.
pub fn session_work_active(camp: &Campaign, binding: &Obj) -> Res<Obj> {
    let procs = ProcTree::default();
    let state = if watched(camp) {
        Some(load_state(camp)?)
    } else {
        None
    };
    let watch_bound = state.as_ref().and_then(|s| s.part("bound"));
    let mut proc_alive = false;
    if let Some(wb) = watch_bound {
        if wb.text("session") == binding.text("session") {
            if wb.text("harness") == Some("codex") {
                if let Some(transcript) = wb.text("transcript").filter(|t| !t.is_empty()) {
                    if System.transcript_held(transcript, None)? == Some(true) {
                        proc_alive = true;
                    }
                }
            }
            if !proc_alive && wb.get("pid").is_some_and(truthy) {
                proc_alive = procs.record_alive(Some(wb))? != Some(false);
            }
        }
    }
    if !proc_alive && binding.get("pid").is_some_and(truthy) {
        proc_alive = procs.record_alive(Some(binding))? != Some(false);
    }
    let listener_alive = match state.as_ref().and_then(|s| s.part("listener")) {
        Some(listener) => procs.record_alive(Some(listener))? == Some(true),
        None => false,
    };
    let mut groups = camp.group_names()?;
    groups.push(FINAL.to_string());
    let mut running_gates = Vec::new();
    for name in groups {
        if running_elsewhere(&camp.gate(&name)?)? {
            running_gates.push(name);
        }
    }
    let mut worker_running = false;
    let mut waits_count = 0usize;
    if let Some(ref st) = state {
        if let Some(worker) = st.part("worker") {
            worker_running = worker.flag("intent") || probe_worker(camp, worker)?.running;
        }
        waits_count = live_waits(st, &stamp_now()?)?.len();
    }
    let session_live = proc_alive || listener_alive;
    let active = session_live || !running_gates.is_empty() || worker_running || waits_count > 0;
    Ok(obj([
        ("active", Value::Bool(active)),
        ("session_alive", Value::Bool(session_live)),
        (
            "running_gates",
            Value::Array(running_gates.into_iter().map(Value::from).collect()),
        ),
        ("worker_running", Value::Bool(worker_running)),
        ("live_waits", Value::from(waits_count)),
    ]))
}

fn handover_yield_text(base: &Path, paths: &Paths, instance: &str, binding: &Obj) -> String {
    let handover = binding.part("handover");
    let to_h = handover.and_then(|h| h.text("to_harness")).unwrap_or("?");
    let to_s = handover.and_then(|h| h.text("to_session")).unwrap_or("?");
    let ref_str = handover.and_then(|h| h.text("ref")).unwrap_or("");
    let from_h = binding.text("harness").unwrap_or("");
    let from_s = binding.text("session").unwrap_or("");
    format!(
        "[{TOOL}] 캠페인 {instance}의 소유권 인계 요청({to_h}:{to_s}, 근거: {ref_str})이 접수되었다. \
         진행 중 작업을 즉시 멈추고 `{} session yield --harness {from_h} --session {from_s}`를 실행해 양보한다.",
        pm_prefix(paths, base, Some(instance))
    )
}

/// Return immediate stop-and-yield text if `(harness, session)` has a pending handover request.
pub fn handover_notice(
    base: &Path,
    paths: &Paths,
    instance: &str,
    harness: &str,
    session: &str,
) -> Res<Option<String>> {
    if !base.join(SESSIONS_FILE).is_file() || session.is_empty() {
        return Ok(None);
    }
    let data = read_sessions(base)?;
    let Some(binding) = data
        .part("bindings")
        .and_then(|b| b.get(instance))
        .and_then(Value::as_object)
    else {
        return Ok(None);
    };
    if binding.text("harness") != Some(harness) || binding.text("session") != Some(session) {
        return Ok(None);
    }
    if binding
        .part("handover")
        .is_some_and(|h| h.text("status") == Some("requested"))
    {
        return Ok(Some(handover_yield_text(base, paths, instance, binding)));
    }
    Ok(None)
}

pub fn cmd_session_bind(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let harness = args.opt("--harness").unwrap_or("");
    let session = session_from_env(harness, args.opt("--session"))?;
    let pid = args.opt("--pid").map(parse_int).transpose()?;
    let (binding, _) = bind_session(
        base,
        paths,
        &instance,
        harness,
        &session,
        BindOptions {
            pid,
            sync_watch: true,
            executor,
            camp_locked: false,
        },
        None,
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("binding", Value::Object(binding)),
    ]))
}

pub fn cmd_session_unbind(base: &Path, _executor: &str, paths: &Paths, args: &Args) -> Out {
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let removed = unbind_session(base, &instance)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("unbound", Value::from(instance)),
        ("previous", removed.map_or(Value::Null, Value::Object)),
    ]))
}

pub fn cmd_session_list(base: &Path, _executor: &str, _paths: &Paths, _args: &Args) -> Out {
    let data = read_sessions(base)?;
    let actives = active_instances(base)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        (
            "active",
            Value::Array(actives.into_iter().map(Value::from).collect()),
        ),
        (
            "bindings",
            data.get("bindings")
                .cloned()
                .unwrap_or(Value::Object(Obj::new())),
        ),
        (
            "delegates",
            data.get("delegates")
                .cloned()
                .unwrap_or(Value::Object(Obj::new())),
        ),
        (
            "fenced",
            data.get("fenced")
                .cloned()
                .unwrap_or(Value::Array(Vec::new())),
        ),
    ]))
}

pub fn cmd_session_bind_delegate(base: &Path, _executor: &str, paths: &Paths, args: &Args) -> Out {
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let harness = args.opt("--harness").unwrap_or("");
    let session = strip(args.opt("--session").unwrap_or(""));
    if session.is_empty() || session.contains('*') || !is_plain_name(session) {
        return Err(PmError::usage(format!(
            "delegate session must be an explicit session id (no wildcards): {}",
            repr_str(session)
        )));
    }
    let _root = lock::take_root(base, None)?;
    let mut data = read_sessions(base)?;
    let parent_session = data
        .part("bindings")
        .and_then(|b| b.get(&instance))
        .and_then(Value::as_object)
        .and_then(|b| b.text("session"))
        .map(String::from)
        .ok_or_else(|| {
            PmError::refused(
                "campaign-not-bound",
                vec![
                    ("campaign", Value::from(instance.as_str())),
                    ("hint", Value::from("bind the parent session first")),
                ],
            )
        })?;
    let actives: HashSet<String> = active_instances(base)?.into_iter().collect();
    if let Some(bindings) = data.part("bindings") {
        for (other_camp, other_val) in bindings {
            if other_camp != &instance && actives.contains(other_camp) {
                if let Some(ob) = other_val.as_object() {
                    if ob.text("harness") == Some(harness) && ob.text("session") == Some(session) {
                        return Err(PmError::refused(
                            "session-already-bound",
                            vec![
                                ("harness", Value::from(harness)),
                                ("session", Value::from(session)),
                                ("campaign", Value::from(other_camp.as_str())),
                            ],
                        ));
                    }
                }
            }
        }
    }
    let key = format!("{harness}:{session}");
    if let Some(existing_del) = data
        .part("delegates")
        .and_then(|d| d.get(&key))
        .and_then(Value::as_object)
    {
        if let Some(other_camp) = existing_del.text("campaign") {
            if other_camp != instance && actives.contains(other_camp) {
                return Err(PmError::refused(
                    "delegate-already-bound",
                    vec![
                        ("harness", Value::from(harness)),
                        ("session", Value::from(session)),
                        ("campaign", Value::from(other_camp)),
                    ],
                ));
            }
        }
    }
    let record = obj([
        ("campaign", Value::from(instance)),
        ("harness", Value::from(harness)),
        ("session", Value::from(session)),
        ("parent_session", Value::from(parent_session)),
        ("bound_utc", Value::from(stamp_now()?)),
    ]);
    if let Some(delegates) = data.part_mut("delegates") {
        delegates.set(&key, record.clone());
    }
    write_sessions(base, &data)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("delegate", Value::Object(record)),
    ]))
}

pub fn cmd_session_yield(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let harness = args.opt("--harness").unwrap_or("");
    let session = session_from_env(harness, args.opt("--session"))?;
    let _root = lock::take_root(base, None)?;
    let mut data = read_sessions(base)?;
    let handover_out = {
        let Some(binding) = data
            .part_mut("bindings")
            .and_then(|b| b.get_mut(&instance))
            .and_then(Value::as_object_mut)
        else {
            return Err(PmError::refused(
                "not-session-owner",
                vec![
                    ("campaign", Value::from(instance)),
                    ("harness", Value::from(harness)),
                    ("session", Value::from(session)),
                ],
            ));
        };
        if binding.text("harness") != Some(harness)
            || binding.text("session") != Some(session.as_str())
        {
            return Err(PmError::refused(
                "not-session-owner",
                vec![
                    ("campaign", Value::from(instance)),
                    ("harness", Value::from(harness)),
                    ("session", Value::from(session)),
                ],
            ));
        }
        let moment = stamp_now()?;
        let yielded_by = format!("{harness}:{session}");
        if let Some(handover) = binding.part_mut("handover") {
            handover.set("yielded_utc", moment.as_str());
            handover.set("yielded_by", yielded_by);
            handover.set("status", "yielded");
        } else {
            binding.set(
                "handover",
                obj([
                    ("status", Value::from("yielded")),
                    ("yielded_utc", Value::from(moment.as_str())),
                    ("yielded_by", Value::from(yielded_by)),
                ]),
            );
        }
        binding.set("updated_utc", moment);
        binding.get("handover").cloned().unwrap_or(Value::Null)
    };
    write_sessions(base, &data)?;
    let mut camp = Campaign::open_instance(base, executor, paths, Some(&instance))?;
    let _guard = camp.lock(None)?;
    camp.emit(
        "session-yield",
        vec![
            ("harness", Value::from(harness)),
            ("session", Value::from(session.as_str())),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("yielded")),
        ("campaign", Value::from(instance)),
        ("harness", Value::from(harness)),
        ("session", Value::from(session)),
        ("handover", handover_out),
    ]))
}

fn deliver_handover_notice(
    camp: &Campaign,
    old_binding: &Obj,
    notice: &str,
) -> Res<Option<String>> {
    if old_binding.text("harness") == Some("codex") {
        let old_session = old_binding.text("session").unwrap_or("");
        return match queue_message(camp, old_session, notice, &System) {
            Ok(err) => Ok(err),
            Err(err) => Ok(Some(err.described())),
        };
    }
    let outbox = obj([
        ("tick", Value::from(0)),
        ("kind", Value::from("handover-request")),
        ("message", Value::from(notice)),
        ("utc", Value::from(stamp_now()?)),
    ]);
    write_json(&camp.dir.join(OUTBOX_FILE), &Value::Object(outbox))?;
    Ok(None)
}

pub fn cmd_session_handover(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let ref_str = strip(args.opt("--ref").unwrap_or(""));
    if ref_str.is_empty() {
        return Err(PmError::refused(
            "handover-approval-required",
            vec![(
                "hint",
                Value::from("explicit handover requires --ref <approval>"),
            )],
        ));
    }
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let new_harness = args.opt("--harness").unwrap_or("");
    let new_session = session_from_env(new_harness, args.opt("--session"))?;
    let subaction = args.opt_pos(0);
    let mode = args.opt("--mode").unwrap_or("auto");
    let pid = args.opt("--pid").map(parse_int).transpose()?;

    let _root = lock::take_root(base, None)?;
    let mut data = read_sessions(base)?;
    let old = data
        .part("bindings")
        .and_then(|b| b.get(&instance))
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| {
            PmError::refused(
                "campaign-not-bound",
                vec![
                    ("campaign", Value::from(instance.as_str())),
                    (
                        "hint",
                        Value::from("use `session bind` for an unbound campaign"),
                    ),
                ],
            )
        })?;
    let actives: HashSet<String> = active_instances(base)?.into_iter().collect();
    if let Some(bindings) = data.part("bindings") {
        for (other_camp, other_val) in bindings {
            if other_camp != &instance && actives.contains(other_camp) {
                if let Some(ob) = other_val.as_object() {
                    if ob.text("harness") == Some(new_harness)
                        && ob.text("session") == Some(new_session.as_str())
                    {
                        return Err(PmError::refused(
                            "session-already-bound",
                            vec![
                                ("harness", Value::from(new_harness)),
                                ("session", Value::from(new_session)),
                                ("campaign", Value::from(other_camp.as_str())),
                            ],
                        ));
                    }
                }
            }
        }
    }

    let mut camp = Campaign::open_instance(base, executor, paths, Some(&instance))?;
    let work = session_work_active(&camp, &old)?;
    let pending = old.part("handover").cloned();
    let yielded = pending
        .as_ref()
        .is_some_and(|p| p.text("status") == Some("yielded"));
    let work_active = work.flag("active");
    let session_alive = work.flag("session_alive");
    let has_bg_work = !work.list("running_gates").is_empty()
        || work.flag("worker_running")
        || work.count("live_waits") > 0;

    let old_h = old.text("harness").unwrap_or("").to_string();
    let old_s = old.text("session").unwrap_or("").to_string();

    let wants_request = subaction == Some("request")
        || (subaction.is_none() && mode == "live")
        || (subaction.is_none() && mode == "auto" && work_active && !yielded);

    if wants_request {
        let moment = stamp_now()?;
        let handover_obj = obj([
            ("to_harness", Value::from(new_harness)),
            ("to_session", Value::from(new_session.as_str())),
            ("to_pid", Value::from(pid)),
            ("ref", Value::from(ref_str)),
            ("requested_utc", Value::from(moment.as_str())),
            ("yielded_utc", Value::Null),
            ("yielded_by", Value::Null),
            ("status", Value::from("requested")),
        ]);
        let mut updated_old = old.clone();
        updated_old.set("handover", handover_obj.clone());
        updated_old.set("updated_utc", moment);
        if let Some(bindings) = data.part_mut("bindings") {
            bindings.set(&instance, updated_old.clone());
        }
        write_sessions(base, &data)?;
        let notice = handover_yield_text(base, paths, &instance, &updated_old);
        let decision = append_coord_decision(
            base,
            executor,
            CoordDecision {
                to: &instance,
                kind: "handover-request",
                text: &format!(
                    "handover requested for {instance}: {old_h}:{old_s} -> {new_harness}:{new_session}"
                ),
                ref_str: Some(ref_str),
                from_campaign: Some(&instance),
                resource: None,
            },
        )?;
        let delivery_error = deliver_handover_notice(&camp, &updated_old, &notice)?;
        {
            let _guard = camp.lock(None)?;
            camp.emit(
                "session-handover-request",
                vec![
                    ("from_harness", Value::from(old_h.as_str())),
                    ("from_session", Value::from(old_s.as_str())),
                    ("to_harness", Value::from(new_harness)),
                    ("to_session", Value::from(new_session.as_str())),
                    ("ref", Value::from(ref_str)),
                ],
            )?;
        }
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("handover-requested")),
            ("campaign", Value::from(instance)),
            (
                "from",
                Value::Object(obj([
                    ("harness", Value::from(old_h)),
                    ("session", Value::from(old_s)),
                ])),
            ),
            (
                "to",
                Value::Object(obj([
                    ("harness", Value::from(new_harness)),
                    ("session", Value::from(new_session)),
                ])),
            ),
            ("work", Value::Object(work)),
            ("handover", Value::Object(handover_obj)),
            ("decision", Value::Object(decision)),
            ("delivery_error", Value::from(delivery_error)),
        ]));
    }

    if subaction == Some("complete") {
        if let Some(ref pend) = pending {
            if let Some(exp_h) = pend.text("to_harness").filter(|s| !s.is_empty()) {
                let exp_s = pend.text("to_session");
                if exp_h != new_harness || exp_s != Some(new_session.as_str()) {
                    return Err(PmError::refused(
                        "handover-target-mismatch",
                        vec![
                            (
                                "expected",
                                Value::Object(obj([
                                    ("harness", Value::from(exp_h)),
                                    (
                                        "session",
                                        pend.get("to_session").cloned().unwrap_or(Value::Null),
                                    ),
                                ])),
                            ),
                            (
                                "given",
                                Value::Object(obj([
                                    ("harness", Value::from(new_harness)),
                                    ("session", Value::from(new_session)),
                                ])),
                            ),
                        ],
                    ));
                }
            }
        }
        if session_alive && !yielded {
            return Err(PmError::refused(
                "handover-waiting-yield",
                vec![
                    ("campaign", Value::from(instance)),
                    ("work", Value::Object(work)),
                    (
                        "hint",
                        Value::from("old session must run `session yield` or exit first"),
                    ),
                ],
            ));
        }
    } else if mode == "dead" && work_active {
        return Err(PmError::refused(
            "handover-work-active",
            vec![
                ("campaign", Value::from(instance)),
                ("work", Value::Object(work)),
                (
                    "hint",
                    Value::from(
                        "old session or work is still active; run `session handover request`",
                    ),
                ),
            ],
        ));
    }
    if has_bg_work {
        return Err(PmError::refused(
            "handover-work-active",
            vec![
                ("campaign", Value::from(instance)),
                ("work", Value::Object(work)),
                (
                    "hint",
                    Value::from("wait for active gate, worker, or wait targets to finish"),
                ),
            ],
        ));
    }

    let old_token = old
        .get("fencing_token")
        .and_then(Value::as_i64)
        .filter(|t| *t != 0)
        .unwrap_or(1);
    let new_token = old_token + 1;
    let moment = stamp_now()?;
    let mut fenced_list = data.list("fenced").to_vec();
    if (old_h.as_str(), old_s.as_str()) != (new_harness, new_session.as_str()) {
        fenced_list.push(Value::Object(obj([
            ("campaign", Value::from(instance.as_str())),
            ("harness", Value::from(old_h.as_str())),
            ("session", Value::from(old_s.as_str())),
            ("fencing_token", Value::from(old_token)),
            ("fenced_utc", Value::from(moment.as_str())),
        ])));
    }
    fenced_list.retain(|entry| {
        let Some(o) = entry.as_object() else {
            return true;
        };
        !(o.text("campaign") == Some(instance.as_str())
            && o.text("harness") == Some(new_harness)
            && o.text("session") == Some(new_session.as_str()))
    });
    data.set("fenced", fenced_list);
    if let Some(delegates) = data.part_mut("delegates") {
        delegates.retain(|_, val| {
            val.as_object().and_then(|o| o.text("campaign")) != Some(instance.as_str())
        });
    }
    let resolved_pid = match pid {
        Some(p) => Some(p),
        None => System.harness_process(new_harness)?,
    };
    let procs = ProcTree::default();
    let pid_start = match resolved_pid.filter(|p| *p != 0) {
        Some(p) => procs.process_start(&p.to_string())?,
        None => None,
    };
    let new_binding = obj([
        ("campaign", Value::from(instance.as_str())),
        ("harness", Value::from(new_harness)),
        ("session", Value::from(new_session.as_str())),
        ("pid", Value::from(resolved_pid)),
        ("pid_ns", Value::from(procs.pid_namespace()?)),
        ("pid_start", Value::from(pid_start)),
        ("fencing_token", Value::from(new_token)),
        ("bound_utc", Value::from(moment.as_str())),
        ("updated_utc", Value::from(moment)),
        ("handover", Value::Null),
    ]);
    if let Some(bindings) = data.part_mut("bindings") {
        bindings.set(&instance, new_binding.clone());
    }
    write_sessions(base, &data)?;
    {
        let _guard = camp.lock(None)?;
        sync_campaign_binding(&mut camp, &new_binding, true, false)?;
        camp.emit(
            "session-handover",
            vec![
                ("from_harness", Value::from(old_h.as_str())),
                ("from_session", Value::from(old_s.as_str())),
                ("to_harness", Value::from(new_harness)),
                ("to_session", Value::from(new_session.as_str())),
                ("fencing_token", Value::from(new_token)),
                ("ref", Value::from(ref_str)),
                ("path", Value::from(if yielded { "live" } else { "dead" })),
            ],
        )?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("handed-over")),
        ("campaign", Value::from(instance)),
        ("fencing_token", Value::from(new_token)),
        (
            "from",
            Value::Object(obj([
                ("harness", Value::from(old_h)),
                ("session", Value::from(old_s)),
            ])),
        ),
        (
            "to",
            Value::Object(obj([
                ("harness", Value::from(new_harness)),
                ("session", Value::from(new_session)),
            ])),
        ),
        ("binding", Value::Object(new_binding)),
    ]))
}

fn lease_path(base: &Path, resource: &str) -> Res<PathBuf> {
    if !is_plain_name(resource) {
        return Err(PmError::usage(format!(
            "not a resource name: {}",
            repr_str(resource)
        )));
    }
    Ok(base
        .join(RESOURCES_DIR)
        .join(format!("{resource}.lease.json")))
}

/// True when the lease holder's process, systemd unit, or `remote_ref` is still active.
pub fn holder_live(holder: Option<&Obj>) -> Res<bool> {
    let Some(holder) = holder else {
        return Ok(false);
    };
    if holder.get("pid").is_some_and(truthy)
        && ProcTree::default().record_alive(Some(holder))? != Some(false)
    {
        return Ok(true);
    }
    if let Some(unit) = holder.text("unit").filter(|u| !u.is_empty()) {
        if unit_state(unit) != UnitState::Ended {
            return Ok(true);
        }
    }
    if let Some(raw_ref) = holder.text("remote_ref") {
        let ref_str = strip(raw_ref);
        if !ref_str.is_empty() {
            let ref_path = Path::new(ref_str);
            let looks_like_path = ref_str.starts_with('/')
                || ref_str.starts_with("./")
                || ref_str.starts_with("../")
                || (ref_str.contains('/') && ref_path.parent().is_some_and(Path::exists));
            if looks_like_path {
                return Ok(ref_path.exists());
            }
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn lease_expired(lease: &Obj, moment: Option<Moment>) -> Res<bool> {
    let Some(exp) = lease.text("expires_utc").and_then(parse_time) else {
        return Ok(false);
    };
    let current = match moment {
        Some(m) => m,
        None => now()?,
    };
    Ok(current >= exp)
}

/// Maximum local timestamp accepted by ISO 8601 / Python `datetime` (`9999-12-31T23:59:59.999999`).
const MAX_DATETIME_US: i64 = 253_402_300_799_999_999;
/// Minimum local timestamp accepted by ISO 8601 / Python `datetime` (`0001-01-01T00:00:00.000000`).
const MIN_DATETIME_US: i64 = -62_135_596_800_000_000;
/// Maximum TTL span across the full `0001..=9999` calendar range, in seconds.
const MAX_LEASE_TTL_S: f64 = (MAX_DATETIME_US - MIN_DATETIME_US) as f64 / 1e6;

fn lease_ttl_seconds(args: &Args) -> Res<f64> {
    let ttl_s = args.opt("--ttl-seconds");
    let ttl_m = args.opt("--ttl-minutes");
    if ttl_s.is_some() && ttl_m.is_some() {
        return Err(PmError::usage(
            "use either --ttl-seconds or --ttl-minutes, not both",
        ));
    }
    if let Some(raw) = ttl_s {
        let val = parse_float(raw)?;
        if !val.is_finite() || val <= 0.0 {
            return Err(PmError::usage("--ttl-seconds must be positive"));
        }
        if val > MAX_LEASE_TTL_S {
            return Err(PmError::usage("--ttl-seconds is out of range"));
        }
        return Ok(val);
    }
    if let Some(raw) = ttl_m {
        let val = parse_float(raw)?;
        if !val.is_finite() || val <= 0.0 {
            return Err(PmError::usage("--ttl-minutes must be positive"));
        }
        let secs = val * 60.0;
        if !secs.is_finite() || secs > MAX_LEASE_TTL_S {
            return Err(PmError::usage("--ttl-minutes is out of range"));
        }
        return Ok(secs);
    }
    Ok(DEFAULT_LEASE_TTL_S)
}

fn lease_expiry_moment(moment: Moment, ttl_s: f64) -> Res<Moment> {
    if !ttl_s.is_finite() || ttl_s <= 0.0 {
        return Err(PmError::usage("lease TTL must be positive"));
    }
    let exp_us_f = (ttl_s * 1e6).round_ties_even();
    if !exp_us_f.is_finite() || exp_us_f < 0.0 || exp_us_f >= i64::MAX as f64 {
        return Err(PmError::usage("lease TTL is out of range"));
    }
    let exp_us = exp_us_f as i64;
    let utc_us = moment
        .utc_us
        .checked_add(exp_us)
        .ok_or_else(|| PmError::usage("lease TTL is out of range"))?;
    let local_us = utc_us
        .checked_add(moment.offset_us)
        .ok_or_else(|| PmError::usage("lease TTL is out of range"))?;
    if !(MIN_DATETIME_US..=MAX_DATETIME_US).contains(&local_us) {
        return Err(PmError::usage("lease TTL is out of range"));
    }
    Ok(Moment {
        utc_us,
        offset_us: moment.offset_us,
    })
}

fn queue_insert(
    queue: &[Value],
    campaign: &str,
    cell: &str,
    priority: i64,
    requested_utc: &str,
) -> (Vec<Value>, usize) {
    let mut cleaned: Vec<Obj> = queue
        .iter()
        .filter_map(Value::as_object)
        .filter(|entry| entry.text("campaign") != Some(campaign))
        .cloned()
        .collect();
    cleaned.push(obj([
        ("campaign", Value::from(campaign)),
        ("cell", Value::from(cell)),
        ("priority", Value::from(priority)),
        ("requested_utc", Value::from(requested_utc)),
    ]));
    cleaned.sort_by(|a, b| {
        let pa = a.count("priority");
        let pb = b.count("priority");
        let ta = a.text("requested_utc").unwrap_or("");
        let tb = b.text("requested_utc").unwrap_or("");
        pb.cmp(&pa).then_with(|| ta.cmp(tb))
    });
    let pos = cleaned
        .iter()
        .position(|item| item.text("campaign") == Some(campaign))
        .map_or(cleaned.len(), |idx| idx + 1);
    (cleaned.into_iter().map(Value::Object).collect(), pos)
}

fn annotate_lease(lease: &Obj) -> Res<Obj> {
    let holder = lease.part("holder");
    let mut out = lease.clone();
    out.set(
        "expired",
        if holder.is_some() {
            lease_expired(lease, None)?
        } else {
            false
        },
    );
    out.set(
        "holder_live",
        if holder.is_some() {
            holder_live(holder)?
        } else {
            false
        },
    );
    Ok(out)
}

pub fn list_resources(base: &Path) -> Res<Vec<Obj>> {
    let folder = base.join(RESOURCES_DIR);
    if !folder.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(&folder).map_err(|e| PmError::os(&e))? {
        let path = entry.map_err(|e| PmError::os(&e))?.path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".lease.json"))
        {
            paths.push(path);
        }
    }
    paths.sort();
    let mut items = Vec::new();
    for path in paths {
        if let Value::Object(data) = read_json(&path, None)? {
            items.push(annotate_lease(&data)?);
        }
    }
    Ok(items)
}

pub fn campaign_resources(base: &Path, instance: &str) -> Res<Obj> {
    let mut holding = Vec::new();
    let mut queued = Vec::new();
    for item in list_resources(base)? {
        if let Some(holder) = item.part("holder") {
            if holder.text("campaign") == Some(instance) {
                holding.push(Value::Object(obj([
                    (
                        "resource",
                        item.get("resource").cloned().unwrap_or(Value::Null),
                    ),
                    ("cell", holder.get("cell").cloned().unwrap_or(Value::Null)),
                    (
                        "expires_utc",
                        item.get("expires_utc").cloned().unwrap_or(Value::Null),
                    ),
                    (
                        "expired",
                        item.get("expired").cloned().unwrap_or(Value::Bool(false)),
                    ),
                ])));
            }
        }
        for (idx, waiter) in item.list("queue").iter().enumerate() {
            if let Some(w) = waiter.as_object() {
                if w.text("campaign") == Some(instance) {
                    queued.push(Value::Object(obj([
                        (
                            "resource",
                            item.get("resource").cloned().unwrap_or(Value::Null),
                        ),
                        ("cell", w.get("cell").cloned().unwrap_or(Value::Null)),
                        (
                            "priority",
                            w.get("priority").cloned().unwrap_or(Value::from(0)),
                        ),
                        ("queue_pos", Value::from(idx + 1)),
                    ])));
                }
            }
        }
    }
    Ok(obj([
        ("holding", Value::Array(holding)),
        ("queued", Value::Array(queued)),
    ]))
}

pub fn cmd_resource_lease(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let resource = args.pos(0);
    let path = lease_path(base, resource)?;
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let cell = args.opt("--cell").unwrap_or("");
    if cell.is_empty() || !is_plain_name(cell) {
        return Err(PmError::usage(format!(
            "not a cell name: {}",
            repr_str(cell)
        )));
    }
    let ttl_s = lease_ttl_seconds(args)?;
    let pid = args.opt("--pid").map(parse_int).transpose()?;
    let unit = args.opt("--unit");
    let remote_ref = args.opt("--remote-ref");
    let priority = args
        .opt("--priority")
        .map(parse_int)
        .transpose()?
        .unwrap_or(0);

    let _root = lock::take_root(base, None)?;
    check_session_fence(base, &instance, None, None)?;
    let sessions = read_sessions(base)?;
    let binding = sessions
        .part("bindings")
        .and_then(|b| b.get(&instance))
        .and_then(Value::as_object);
    let moment = now()?;
    let now_iso = stamp(moment);
    let exp_iso = stamp(lease_expiry_moment(moment, ttl_s)?);
    let existing = if path.is_file() {
        match read_json(&path, None)? {
            Value::Object(map) => Some(map),
            _ => None,
        }
    } else {
        None
    };
    let procs = ProcTree::default();
    let has_pid = pid.is_some_and(|p| p != 0);
    let pid_ns = if has_pid {
        procs.pid_namespace()?
    } else {
        None
    };
    let pid_start = match pid.filter(|p| *p != 0) {
        Some(p) => procs.process_start(&p.to_string())?,
        None => None,
    };
    let new_holder = obj([
        ("campaign", Value::from(instance.as_str())),
        ("cell", Value::from(cell)),
        (
            "harness",
            binding
                .and_then(|b| b.get("harness"))
                .cloned()
                .unwrap_or(Value::Null),
        ),
        (
            "session",
            binding
                .and_then(|b| b.get("session"))
                .cloned()
                .unwrap_or(Value::Null),
        ),
        ("pid", Value::from(pid)),
        ("pid_ns", Value::from(pid_ns)),
        ("pid_start", Value::from(pid_start)),
        ("unit", Value::from(unit)),
        ("remote_ref", Value::from(remote_ref)),
    ]);

    let Some(mut existing_obj) = existing.filter(|e| e.part("holder").is_some()) else {
        let queue: Vec<Value> = if path.is_file() {
            match read_json(&path, None)? {
                Value::Object(prev) => prev
                    .list("queue")
                    .iter()
                    .filter(|q| {
                        q.as_object().and_then(|o| o.text("campaign")) != Some(instance.as_str())
                    })
                    .cloned()
                    .collect(),
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let lease = obj([
            ("schema_version", Value::from(1)),
            ("resource", Value::from(resource)),
            ("holder", Value::Object(new_holder)),
            ("acquired_utc", Value::from(now_iso.as_str())),
            ("heartbeat_utc", Value::from(now_iso)),
            ("expires_utc", Value::from(exp_iso)),
            ("queue", Value::Array(queue)),
        ]);
        write_json(&path, &Value::Object(lease.clone()))?;
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("leased")),
            ("resource", Value::from(resource)),
            ("lease", Value::Object(annotate_lease(&lease)?)),
        ]));
    };

    let current_holder = existing_obj.part("holder").cloned().unwrap_or_default();
    if current_holder.text("campaign") == Some(instance.as_str()) {
        let mut merged_holder = current_holder;
        merged_holder.set("cell", cell);
        if let Some(h) = binding.and_then(|b| b.get("harness")).filter(|v| truthy(v)) {
            merged_holder.set("harness", h.clone());
        }
        if let Some(s) = binding.and_then(|b| b.get("session")).filter(|v| truthy(v)) {
            merged_holder.set("session", s.clone());
        }
        if let Some(p) = pid {
            merged_holder.set("pid", p);
            merged_holder.set("pid_ns", procs.pid_namespace()?);
            merged_holder.set("pid_start", procs.process_start(&p.to_string())?);
        }
        if let Some(u) = unit {
            merged_holder.set("unit", u);
        }
        if let Some(r) = remote_ref {
            merged_holder.set("remote_ref", r);
        }
        existing_obj.set("holder", merged_holder);
        existing_obj.set("heartbeat_utc", now_iso);
        existing_obj.set("expires_utc", exp_iso);
        write_json(&path, &Value::Object(existing_obj.clone()))?;
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("renewed")),
            ("resource", Value::from(resource)),
            ("lease", Value::Object(annotate_lease(&existing_obj)?)),
        ]));
    }

    if !lease_expired(&existing_obj, Some(moment))? {
        let (queue, pos) = queue_insert(
            existing_obj.list("queue"),
            &instance,
            cell,
            priority,
            &now_iso,
        );
        existing_obj.set("queue", queue.clone());
        write_json(&path, &Value::Object(existing_obj.clone()))?;
        return Err(PmError::refused(
            "resource-busy",
            vec![
                ("resource", Value::from(resource)),
                ("holder", Value::Object(current_holder)),
                (
                    "expires_utc",
                    existing_obj
                        .get("expires_utc")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                ("queue_pos", Value::from(pos)),
                ("queue", Value::Array(queue)),
            ],
        ));
    }

    if holder_live(Some(&current_holder))? {
        let (queue, pos) = queue_insert(
            existing_obj.list("queue"),
            &instance,
            cell,
            priority,
            &now_iso,
        );
        existing_obj.set("queue", queue);
        write_json(&path, &Value::Object(existing_obj.clone()))?;
        return Err(PmError::refused(
            "resource-expired-but-live",
            vec![
                ("resource", Value::from(resource)),
                ("holder", Value::Object(current_holder)),
                (
                    "expires_utc",
                    existing_obj
                        .get("expires_utc")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                ("queue_pos", Value::from(pos)),
                (
                    "hint",
                    Value::from(
                        "holder is still alive; wait, ask holder to yield, or release with --force-ref <approval>",
                    ),
                ),
            ],
        ));
    }

    let queue: Vec<Value> = existing_obj
        .list("queue")
        .iter()
        .filter(|q| q.as_object().and_then(|o| o.text("campaign")) != Some(instance.as_str()))
        .cloned()
        .collect();
    let lease = obj([
        ("schema_version", Value::from(1)),
        ("resource", Value::from(resource)),
        ("holder", Value::Object(new_holder)),
        ("acquired_utc", Value::from(now_iso.as_str())),
        ("heartbeat_utc", Value::from(now_iso)),
        ("expires_utc", Value::from(exp_iso)),
        ("queue", Value::Array(queue)),
    ]);
    write_json(&path, &Value::Object(lease.clone()))?;
    if base.join(&instance).join("campaign.json").is_file() {
        let mut camp = Campaign::open_instance(base, executor, paths, Some(&instance))?;
        let _guard = camp.lock(None)?;
        camp.emit(
            "resource-reclaimed",
            vec![
                ("resource", Value::from(resource)),
                (
                    "from_campaign",
                    current_holder
                        .get("campaign")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "from_cell",
                    current_holder.get("cell").cloned().unwrap_or(Value::Null),
                ),
                ("to_campaign", Value::from(instance.as_str())),
                ("to_cell", Value::from(cell)),
            ],
        )?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("reclaimed-and-leased")),
        ("resource", Value::from(resource)),
        ("reclaimed_from", Value::Object(current_holder)),
        ("lease", Value::Object(annotate_lease(&lease)?)),
    ]))
}

pub fn cmd_resource_heartbeat(base: &Path, _executor: &str, paths: &Paths, args: &Args) -> Out {
    let resource = args.pos(0);
    let path = lease_path(base, resource)?;
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let ttl_s = lease_ttl_seconds(args)?;
    let _root = lock::take_root(base, None)?;
    check_session_fence(base, &instance, None, None)?;
    if !path.is_file() {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", Value::Null),
            ],
        ));
    }
    let Value::Object(mut lease) = read_json(&path, None)? else {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", Value::Null),
            ],
        ));
    };
    let holder = lease.part("holder").cloned();
    if holder.as_ref().and_then(|h| h.text("campaign")) != Some(instance.as_str()) {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", holder.map_or(Value::Null, Value::Object)),
            ],
        ));
    }
    let moment = now()?;
    let exp_iso = stamp(lease_expiry_moment(moment, ttl_s)?);
    lease.set("heartbeat_utc", stamp(moment));
    lease.set("expires_utc", exp_iso);
    write_json(&path, &Value::Object(lease.clone()))?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("renewed")),
        ("resource", Value::from(resource)),
        ("lease", Value::Object(annotate_lease(&lease)?)),
    ]))
}

pub fn cmd_resource_release(base: &Path, _executor: &str, paths: &Paths, args: &Args) -> Out {
    let resource = args.pos(0);
    let path = lease_path(base, resource)?;
    let force_ref = match args.opt("--force-ref") {
        Some(raw) => {
            let trimmed = strip(raw);
            if trimmed.is_empty() {
                return Err(PmError::usage("--force-ref must be non-empty"));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    let instance = if force_ref.is_some() {
        merged_instance(args).map(String::from)
    } else {
        Some(resolve_instance(base, paths, merged_instance(args))?)
    };
    let reason = args.opt("--reason");
    let _root = lock::take_root(base, None)?;
    if let Some(ref inst) = instance {
        check_session_fence(base, inst, None, None)?;
    }
    if !path.is_file() {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("already-free")),
            ("resource", Value::from(resource)),
        ]));
    }
    let Value::Object(mut lease) = read_json(&path, None)? else {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("already-free")),
            ("resource", Value::from(resource)),
        ]));
    };
    let Some(holder) = lease.part("holder").cloned() else {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("outcome", Value::from("already-free")),
            ("resource", Value::from(resource)),
        ]));
    };
    if force_ref.is_none() && holder.text("campaign") != instance.as_deref() {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", Value::Object(holder)),
            ],
        ));
    }
    let queue = lease.list("queue").to_vec();
    let next_waiter = queue.first().cloned().unwrap_or(Value::Null);
    if !queue.is_empty() {
        lease.set("holder", Value::Null);
        lease.set("acquired_utc", Value::Null);
        lease.set("heartbeat_utc", Value::Null);
        lease.set("expires_utc", Value::Null);
        lease.set(
            "last_released",
            obj([
                ("by", holder.get("campaign").cloned().unwrap_or(Value::Null)),
                ("utc", Value::from(stamp_now()?)),
                ("reason", Value::from(reason)),
                ("force_ref", Value::from(force_ref.as_deref())),
            ]),
        );
        write_json(&path, &Value::Object(lease))?;
    } else {
        remove_if_present(&path)?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("released")),
        ("resource", Value::from(resource)),
        ("released_from", Value::Object(holder)),
        ("next_waiter", next_waiter),
        ("reason", Value::from(reason)),
        ("force_ref", Value::from(force_ref)),
    ]))
}

pub fn cmd_resource_yield(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let resource = args.pos(0);
    let path = lease_path(base, resource)?;
    let to = args.opt("--to").unwrap_or("");
    if !is_plain_name(to) {
        return Err(PmError::usage(format!(
            "not a campaign name: {}",
            repr_str(to)
        )));
    }
    let reason = strip(args.opt("--reason").unwrap_or(""));
    if reason.is_empty() {
        return Err(PmError::usage("resource yield needs --reason"));
    }
    let instance = resolve_instance(base, paths, merged_instance(args))?;
    let _root = lock::take_root(base, None)?;
    check_session_fence(base, &instance, None, None)?;
    if !path.is_file() {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", Value::Null),
            ],
        ));
    }
    let Value::Object(mut lease) = read_json(&path, None)? else {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", Value::Null),
            ],
        ));
    };
    let holder = lease.part("holder").cloned();
    if holder.as_ref().and_then(|h| h.text("campaign")) != Some(instance.as_str()) {
        return Err(PmError::refused(
            "not-resource-holder",
            vec![
                ("resource", Value::from(resource)),
                ("campaign", Value::from(instance)),
                ("holder", holder.map_or(Value::Null, Value::Object)),
            ],
        ));
    }
    let decision = append_coord_decision(
        base,
        executor,
        CoordDecision {
            to,
            kind: "yield",
            text: &format!("yielded resource {resource} from {instance} to {to}: {reason}"),
            ref_str: args.opt("--ref"),
            from_campaign: Some(&instance),
            resource: Some(resource),
        },
    )?;
    let mut queue: Vec<Value> = lease
        .list("queue")
        .iter()
        .filter(|q| q.is_object())
        .cloned()
        .collect();
    if let Some(idx) = queue
        .iter()
        .position(|q| q.as_object().and_then(|o| o.text("campaign")) == Some(to))
    {
        let target_entry = queue.remove(idx);
        queue.insert(0, target_entry);
    }
    if !queue.is_empty() {
        lease.set("holder", Value::Null);
        lease.set("acquired_utc", Value::Null);
        lease.set("heartbeat_utc", Value::Null);
        lease.set("expires_utc", Value::Null);
        lease.set("queue", queue);
        lease.set(
            "last_released",
            obj([
                ("by", Value::from(instance.as_str())),
                ("to", Value::from(to)),
                ("utc", Value::from(stamp_now()?)),
                ("reason", Value::from(reason)),
            ]),
        );
        write_json(&path, &Value::Object(lease))?;
    } else {
        remove_if_present(&path)?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("outcome", Value::from("yielded")),
        ("resource", Value::from(resource)),
        ("from", Value::from(instance)),
        ("to", Value::from(to)),
        ("reason", Value::from(reason)),
        ("decision", Value::Object(decision)),
    ]))
}

pub fn cmd_resource_list(base: &Path, _executor: &str, _paths: &Paths, _args: &Args) -> Out {
    let items: Vec<Value> = list_resources(base)?
        .into_iter()
        .map(Value::Object)
        .collect();
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("resources", Value::Array(items)),
    ]))
}

pub fn cmd_resource_status(base: &Path, _executor: &str, _paths: &Paths, args: &Args) -> Out {
    let Some(resource) = args.opt_pos(0) else {
        let items: Vec<Value> = list_resources(base)?
            .into_iter()
            .map(Value::Object)
            .collect();
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("resources", Value::Array(items)),
        ]));
    };
    let path = lease_path(base, resource)?;
    if !path.is_file() {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("resource", Value::from(resource)),
            ("state", Value::from("free")),
            ("lease", Value::Null),
        ]));
    }
    let annotated = match read_json(&path, None)? {
        Value::Object(lease) => Some(annotate_lease(&lease)?),
        _ => None,
    };
    let state = if annotated.as_ref().and_then(|l| l.part("holder")).is_some() {
        "leased"
    } else {
        "free"
    };
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("resource", Value::from(resource)),
        ("state", Value::from(state)),
        ("lease", annotated.map_or(Value::Null, Value::Object)),
    ]))
}

pub fn coord_path(base: &Path) -> PathBuf {
    base.join(COORD_DIR).join(COORD_FILE)
}

/// Read append-only coordination decisions, folding ack records into each decision's `acks` list.
pub fn read_coord_decisions(base: &Path) -> Res<Vec<Obj>> {
    let path = coord_path(base);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let raw = fs::read(&path).map_err(|e| PmError::os(&e))?;
    let text = String::from_utf8(raw).map_err(|e| {
        PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            crate::py::decode_error(&e)
        ))
    })?;
    let mut decisions: Vec<Obj> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();
    for line in splitlines(&text) {
        if strip(line).is_empty() {
            continue;
        }
        let Some(Value::Object(entry)) = parse_or_skip(line)? else {
            continue;
        };
        if eq_str(entry.get("type"), "ack") {
            let target_id = entry.get("id").map(py_str).unwrap_or_default();
            if let Some(&idx) = index_by_id.get(&target_id) {
                let ack_obj = Value::Object(obj([
                    (
                        "campaign",
                        entry.get("campaign").cloned().unwrap_or(Value::Null),
                    ),
                    ("by", entry.get("by").cloned().unwrap_or(Value::Null)),
                    ("utc", entry.get("utc").cloned().unwrap_or(Value::Null)),
                ]));
                if let Some(Value::Array(acks)) = decisions[idx].get_mut("acks") {
                    acks.push(ack_obj);
                }
            }
            continue;
        }
        let ident = entry
            .get("id")
            .filter(|v| !v.is_null())
            .map(py_str)
            .unwrap_or_default();
        if ident.is_empty() {
            continue;
        }
        let existing_acks = entry
            .get("acks")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut folded = entry;
        folded.set("acks", existing_acks);
        let idx = decisions.len();
        decisions.push(folded);
        index_by_id.insert(ident, idx);
    }
    Ok(decisions)
}

/// Input fields for recording one coordination decision.
pub struct CoordDecision<'a> {
    pub to: &'a str,
    pub kind: &'a str,
    pub text: &'a str,
    pub ref_str: Option<&'a str>,
    pub from_campaign: Option<&'a str>,
    pub resource: Option<&'a str>,
}

pub fn append_coord_decision(base: &Path, executor: &str, input: CoordDecision<'_>) -> Res<Obj> {
    if !COORD_KINDS.contains(&input.kind) {
        return Err(PmError::usage(format!(
            "coord kind must be one of {}",
            COORD_KINDS.join(", ")
        )));
    }
    let cleaned_text = strip(input.text);
    if cleaned_text.is_empty() {
        return Err(PmError::usage("coord add needs non-empty --text"));
    }
    if input.to != "all" && !is_plain_name(input.to) {
        return Err(PmError::usage(format!(
            "invalid --to target: {}",
            repr_str(input.to)
        )));
    }
    let _root = lock::take_root(base, None)?;
    let existing = read_coord_decisions(base)?;
    let ident = format!("d{}", existing.len() + 1);
    let refs: Vec<Value> = match input.ref_str.map(strip).filter(|s| !s.is_empty()) {
        Some(r) => vec![Value::from(r)],
        None => Vec::new(),
    };
    let mut entry = obj([
        ("id", Value::from(ident)),
        ("utc", Value::from(stamp_now()?)),
        ("by", Value::from(executor)),
        ("campaigns", Value::Array(vec![Value::from(input.to)])),
        ("kind", Value::from(input.kind)),
        ("text", Value::from(cleaned_text)),
        ("refs", Value::Array(refs)),
    ]);
    if let Some(fc) = input.from_campaign.filter(|s| !s.is_empty()) {
        entry.set("from", fc);
    }
    if let Some(res) = input.resource.filter(|s| !s.is_empty()) {
        entry.set("resource", res);
    }
    let path = coord_path(base);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| PmError::os(&e))?;
    }
    let line = encode(&(compact(&Value::Object(entry.clone())) + "\n"))?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|e| PmError::os(&e))?;
    file.write_all(line.as_bytes())
        .map_err(|e| PmError::os(&e))?;
    entry.set("acks", Vec::<Value>::new());
    Ok(entry)
}

pub fn cmd_coord_add(base: &Path, executor: &str, _paths: &Paths, args: &Args) -> Out {
    let from_camp = match merged_instance(args) {
        Some(inst) => Some(inst.to_string()),
        None => {
            let actives = active_instances(base)?;
            if actives.len() == 1 {
                Some(actives[0].clone())
            } else {
                None
            }
        }
    };
    let entry = append_coord_decision(
        base,
        executor,
        CoordDecision {
            to: args.opt("--to").unwrap_or(""),
            kind: args.opt("--kind").unwrap_or(""),
            text: args.opt("--text").unwrap_or(""),
            ref_str: args.opt("--ref"),
            from_campaign: from_camp.as_deref(),
            resource: None,
        },
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("decision", Value::Object(entry)),
    ]))
}

pub fn cmd_coord_ack(base: &Path, executor: &str, _paths: &Paths, args: &Args) -> Out {
    let ident = strip(args.pos(0)).to_string();
    let camp_id = match merged_instance(args) {
        Some(inst) => inst.to_string(),
        None => {
            let actives = active_instances(base)?;
            if actives.len() == 1 {
                actives[0].clone()
            } else {
                "unknown".to_string()
            }
        }
    };
    let _root = lock::take_root(base, None)?;
    let existing = read_coord_decisions(base)?;
    if !existing
        .iter()
        .any(|item| item.text("id") == Some(ident.as_str()))
    {
        return Err(PmError::refused(
            "unknown-decision",
            vec![("id", Value::from(ident))],
        ));
    }
    let utc = stamp_now()?;
    let ack = obj([
        ("type", Value::from("ack")),
        ("id", Value::from(ident.as_str())),
        ("utc", Value::from(utc.as_str())),
        ("by", Value::from(executor)),
        ("campaign", Value::from(camp_id.as_str())),
    ]);
    let path = coord_path(base);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| PmError::os(&e))?;
    }
    let line = encode(&(compact(&Value::Object(ack)) + "\n"))?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|e| PmError::os(&e))?;
    file.write_all(line.as_bytes())
        .map_err(|e| PmError::os(&e))?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("acked", Value::from(ident)),
        ("campaign", Value::from(camp_id)),
        ("utc", Value::from(utc)),
    ]))
}

pub fn cmd_coord_list(base: &Path, _executor: &str, _paths: &Paths, args: &Args) -> Out {
    let mut items = read_coord_decisions(base)?;
    if let Some(camp_filter) = args.opt("--campaign") {
        items.retain(|d| {
            let camps = d.list("campaigns");
            camps
                .iter()
                .any(|c| c.as_str() == Some("all") || c.as_str() == Some(camp_filter))
                || d.text("from") == Some(camp_filter)
        });
    }
    if let Some(kind_filter) = args.opt("--kind") {
        items.retain(|d| d.text("kind") == Some(kind_filter));
    }
    if args.flag("--unacked") {
        if let Some(camp_filter) = args.opt("--campaign") {
            items.retain(|d| {
                !d.list("acks")
                    .iter()
                    .any(|a| a.as_object().and_then(|o| o.text("campaign")) == Some(camp_filter))
            });
        } else {
            items.retain(|d| d.list("acks").is_empty());
        }
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        (
            "decisions",
            Value::Array(items.into_iter().map(Value::Object).collect()),
        ),
    ]))
}

/// Parse `skill-activation.yaml` (`skills` set and `mcp` server map).
pub fn parse_skill_activation_yaml(root: &Path) -> Res<(HashSet<String>, HashMap<String, String>)> {
    let path = root.join(SKILL_KNOB_FILE);
    if !path.is_file() {
        return Ok((HashSet::new(), HashMap::new()));
    }
    let raw = fs::read(&path).map_err(|e| PmError::os(&e))?;
    let text = String::from_utf8(raw).map_err(|e| {
        PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            crate::py::decode_error(&e)
        ))
    })?;
    let mut optional = HashSet::new();
    let mut mcp_servers = HashMap::new();
    let mut section: Option<&str> = None;
    let mut current_mcp_skill: Option<String> = None;
    for line in splitlines(&text) {
        let trimmed = strip(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') {
            let key = line.split_once(':').map_or(line, |(k, _)| k).trim();
            section = match key {
                "skills" => Some("skills"),
                "mcp" => Some("mcp"),
                _ => None,
            };
            current_mcp_skill = None;
            continue;
        }
        if section == Some("skills") {
            if let Ok(Some(caps)) = skill_line_re().captures(line) {
                if let Some(m) = caps.get(1) {
                    optional.insert(m.as_str().to_string());
                }
            }
        } else if section == Some("mcp") {
            if !line.starts_with("    ") {
                if let Ok(Some(caps)) = skill_line_re().captures(line) {
                    if let Some(m) = caps.get(1) {
                        current_mcp_skill = Some(m.as_str().to_string());
                        continue;
                    }
                }
            }
            if let Some(ref skill) = current_mcp_skill {
                if let Ok(Some(caps)) = mcp_server_re().captures(line) {
                    if let Some(m) = caps.get(1) {
                        mcp_servers.insert(skill.clone(), m.as_str().to_string());
                    }
                }
            }
        }
    }
    Ok((optional, mcp_servers))
}

fn knob_root(base: &Path, paths: &Paths) -> PathBuf {
    let parent = base.parent().unwrap_or(Path::new("/"));
    if parent.join(SKILL_KNOB_FILE).is_file() {
        return parent.to_path_buf();
    }
    let default_campaigns = realpath(&paths.repo.join("campaigns"));
    if realpath(base) == default_campaigns && paths.repo.join(SKILL_KNOB_FILE).is_file() {
        return paths.repo.clone();
    }
    parent.to_path_buf()
}

/// Read a campaign's `activation.json` (both 1.6.0 `manifest` and 1.5.0 `open` formats).
pub fn campaign_allowed_skills(base: &Path, instance: &str) -> Res<Obj> {
    let path = base.join(instance).join("activation.json");
    if !path.is_file() {
        return Ok(Obj::new());
    }
    let fallback = Value::Object(Obj::new());
    let Value::Object(data) = read_json(&path, Some(&fallback))? else {
        return Ok(Obj::new());
    };
    let state = data.text("state");
    let mode = data.text("mode");
    if matches!(state, Some("paused" | "closed")) {
        return Ok(Obj::new());
    }
    if state != Some("open") && mode != Some("manifest") {
        return Ok(Obj::new());
    }
    let Some(requested) = data.get("requested").and_then(Value::as_array) else {
        return Ok(Obj::new());
    };
    let manifest = data.part("manifest");
    let parent = base.parent().unwrap_or(Path::new("/"));
    let mut result = Obj::new();
    for item in requested {
        let Some(skill) = item.as_str() else {
            continue;
        };
        if !is_plain_name(skill) {
            continue;
        }
        if let Some(entry) = manifest
            .and_then(|m| m.get(skill))
            .and_then(Value::as_object)
        {
            result.insert(skill.to_string(), Value::Object(entry.clone()));
        } else {
            let entry_path = parent.join("skills").join(skill).join("SKILL.md");
            result.insert(
                skill.to_string(),
                Value::Object(obj([("entrypoint", Value::from(path_text(&entry_path)))])),
            );
        }
    }
    Ok(result)
}

/// Resolve `(campaign_id, binding, fence_entry)` for a hook payload.
pub fn resolve_session_campaign(
    base: &Path,
    harness: &str,
    payload: &Obj,
) -> Res<(Option<String>, Option<Obj>, Option<Obj>)> {
    let actives = active_instances(base)?;
    let active_set: HashSet<String> = actives.into_iter().collect();
    let data = read_sessions(base)?;

    if std::env::var_os("PM_WORKER").is_some_and(|v| !v.is_empty()) {
        if let Ok(worker_inst) = std::env::var("PM_INSTANCE") {
            if !worker_inst.is_empty() && active_set.contains(&worker_inst) {
                let binding = data
                    .part("bindings")
                    .and_then(|b| b.get(&worker_inst))
                    .and_then(Value::as_object)
                    .cloned();
                return Ok((Some(worker_inst), binding, None));
            }
        }
    }

    let session = payload
        .get("session_id")
        .filter(|v| truthy(v))
        .or_else(|| payload.get("conversationId").filter(|v| truthy(v)))
        .map(|v| strip(&py_str(v)).to_string())
        .unwrap_or_default();
    if session.is_empty() {
        return Ok((None, None, None));
    }

    if let Some(bindings) = data.part("bindings") {
        for (camp_id, val) in bindings {
            if !active_set.contains(camp_id) {
                continue;
            }
            if let Some(b) = val.as_object() {
                if b.text("harness") == Some(harness) && b.text("session") == Some(session.as_str())
                {
                    return Ok((Some(camp_id.clone()), Some(b.clone()), None));
                }
            }
        }
    }

    let del_key = format!("{harness}:{session}");
    if let Some(delegate) = data
        .part("delegates")
        .and_then(|d| d.get(&del_key))
        .and_then(Value::as_object)
    {
        if let Some(camp_id) = delegate.text("campaign") {
            if active_set.contains(camp_id) {
                let binding = data
                    .part("bindings")
                    .and_then(|b| b.get(camp_id))
                    .and_then(Value::as_object)
                    .cloned();
                return Ok((Some(camp_id.to_string()), binding, None));
            }
        }
    }

    if harness == "codex" {
        let mut transcript = payload
            .get("transcript_path")
            .filter(|v| truthy(v))
            .or_else(|| payload.get("transcriptPath").filter(|v| truthy(v)))
            .map(py_str);
        if transcript.is_none() && is_plain_name(&session) {
            transcript = find_transcript("codex", &session)?;
        }
        if let Some(path_str) = transcript {
            let meta = session_meta(&PathBuf::from(os_text(&path_str)))?;
            let parent_sid = meta
                .get("parent_thread_id")
                .filter(|v| truthy(v))
                .or_else(|| meta.get("session_id").filter(|v| truthy(v)))
                .map(py_str);
            if let Some(parent) = parent_sid.filter(|p| p != &session) {
                if let Some(bindings) = data.part("bindings") {
                    for (camp_id, val) in bindings {
                        if !active_set.contains(camp_id) {
                            continue;
                        }
                        if let Some(b) = val.as_object() {
                            if b.text("harness") == Some("codex")
                                && b.text("session") == Some(parent.as_str())
                            {
                                return Ok((Some(camp_id.clone()), Some(b.clone()), None));
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(fenced) = is_fenced(&data, harness, &session, None) {
        if let Some(camp_id) = fenced.text("campaign") {
            if active_set.contains(camp_id) {
                return Ok((Some(camp_id.to_string()), None, Some(fenced)));
            }
        }
    }

    Ok((None, None, None))
}

fn collect_strings(value: &Value, depth: usize, out: &mut Vec<String>) {
    if depth > 8 {
        return;
    }
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Object(map) => {
            for item in map.values() {
                collect_strings(item, depth + 1, out);
            }
        }
        Value::Array(list) => {
            for item in list {
                collect_strings(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn extract_tool_name(payload: &Obj) -> String {
    let tool_call = payload.part("toolCall");
    let raw = payload
        .get("tool_name")
        .filter(|v| truthy(v))
        .or_else(|| payload.get("toolName").filter(|v| truthy(v)))
        .or_else(|| {
            tool_call
                .and_then(|tc| tc.get("name"))
                .filter(|v| truthy(v))
        })
        .or_else(|| {
            tool_call
                .and_then(|tc| tc.get("toolName"))
                .filter(|v| truthy(v))
        })
        .or_else(|| payload.get("tool").filter(|v| truthy(v)))
        .or_else(|| payload.get("stepType").filter(|v| truthy(v)))
        .or_else(|| {
            payload
                .part("tool_info")
                .and_then(|ti| ti.get("tool_name"))
                .filter(|v| truthy(v))
        })
        .map(py_str)
        .unwrap_or_default();
    let lower = strip(&raw).to_lowercase();
    if let Some(stripped) = lower.strip_prefix("cortex_step_type_") {
        stripped.to_string()
    } else {
        lower
    }
}

fn parse_tool_input_value(val: &Value) -> Option<Obj> {
    match val {
        Value::Object(map) => Some(map.clone()),
        Value::String(s) if !strip(s).is_empty() => match parse_or_skip(s) {
            Ok(Some(Value::Object(parsed))) => Some(parsed),
            Ok(Some(_)) => None,
            Ok(None) | Err(_) => Some(obj([("raw", Value::from(s.as_str()))])),
        },
        _ => None,
    }
}

fn extract_tool_input(payload: &Obj) -> Obj {
    for key in ["tool_input", "toolInput", "input", "arguments", "tool_info"] {
        if let Some(val) = payload.get(key) {
            if let Some(parsed) = parse_tool_input_value(val) {
                return parsed;
            }
        }
    }
    if let Some(tool_call) = payload.part("toolCall") {
        for key in ["args", "input", "arguments"] {
            if let Some(val) = tool_call.get(key) {
                if let Some(parsed) = parse_tool_input_value(val) {
                    return parsed;
                }
            }
        }
    }
    Obj::new()
}

fn extract_mcp_server(payload: &Obj, tool_input: &Obj) -> Option<String> {
    let mut containers: Vec<&Obj> = vec![tool_input, payload];
    for nested_key in ["mcpTool", "mcp_tool", "mcp"] {
        if let Some(nested) = tool_input.part(nested_key) {
            containers.push(nested);
        }
        if let Some(top_nested) = payload.part(nested_key) {
            containers.push(top_nested);
        }
    }
    for box_obj in containers {
        for key in [
            "ServerName",
            "serverName",
            "server_name",
            "server",
            "mcpServer",
            "mcp_server",
        ] {
            if let Some(val) = box_obj.text(key) {
                let trimmed = strip(val);
                if !trimmed.is_empty() {
                    return Some(trimmed.to_lowercase());
                }
            }
        }
    }
    None
}

fn is_yield_command(tool_input: &Obj) -> bool {
    let mut strings = Vec::new();
    collect_strings(&Value::Object(tool_input.clone()), 0, &mut strings);
    strings
        .iter()
        .any(|text| text.contains("session") && text.contains("yield"))
}

/// Return `Some(reason)` to deny a tool call, or `None` to allow.
pub fn pre_tool_decision(
    base: &Path,
    paths: &Paths,
    harness: &str,
    payload: &Obj,
) -> Res<Option<String>> {
    let (camp_id, binding, fence) = resolve_session_campaign(base, harness, payload)?;
    let tool_name = extract_tool_name(payload);
    let tool_input = extract_tool_input(payload);

    if fence.is_some() {
        let camp_shown = camp_id.as_deref().unwrap_or("None");
        let tool_shown = if tool_name.is_empty() {
            "tool"
        } else {
            tool_name.as_str()
        };
        return Ok(Some(format!(
            "[{TOOL}] session-fenced: 캠페인 {camp_shown}의 소유권이 다른 세션으로 이관되어 \
             이 세션의 도구 호출({tool_shown})을 차단한다."
        )));
    }

    if let Some(ref b) = binding {
        if b.part("handover")
            .is_some_and(|h| h.text("status") == Some("requested"))
        {
            let session = payload
                .get("session_id")
                .filter(|v| truthy(v))
                .or_else(|| payload.get("conversationId").filter(|v| truthy(v)))
                .map(py_str)
                .unwrap_or_default();
            if b.text("session") == Some(session.as_str()) && !is_yield_command(&tool_input) {
                return Ok(Some(handover_yield_text(
                    base,
                    paths,
                    camp_id.as_deref().unwrap_or(""),
                    b,
                )));
            }
        }
    }

    let (optional_skills, mcp_map) = parse_skill_activation_yaml(&knob_root(base, paths))?;
    if optional_skills.is_empty() {
        return Ok(None);
    }

    let allowed: HashSet<String> = match camp_id.as_deref() {
        Some(id) => campaign_allowed_skills(base, id)?
            .into_iter()
            .map(|(k, _)| k)
            .collect(),
        None => HashSet::new(),
    };
    let denied: HashSet<String> = optional_skills.difference(&allowed).cloned().collect();
    if denied.is_empty() {
        return Ok(None);
    }
    let camp_label = camp_id.as_deref().unwrap_or("unbound");

    if matches!(tool_name.as_str(), "skill" | "use_skill" | "invoke_skill") {
        let req = tool_input
            .get("skill")
            .filter(|v| truthy(v))
            .or_else(|| tool_input.get("name").filter(|v| truthy(v)))
            .or_else(|| tool_input.get("skill_name").filter(|v| truthy(v)))
            .map(|v| strip(&py_str(v)).to_string())
            .unwrap_or_default();
        let short = req.rsplit_once(':').map_or(req.as_str(), |(_, tail)| tail);
        if denied.contains(&req) || denied.contains(short) {
            let hit = if denied.contains(&req) {
                req.as_str()
            } else {
                short
            };
            return Ok(Some(format!(
                "[{TOOL}] optional skill '{hit}' is not selected for this session \
                 (campaign={camp_label})"
            )));
        }
    }

    // Check direct canonical skill path references in file or shell tool arguments.
    let mut input_strings = Vec::new();
    collect_strings(&Value::Object(tool_input.clone()), 0, &mut input_strings);
    for text in &input_strings {
        for caps in skill_path_re().captures_iter(text).flatten() {
            if let Some(m) = caps.get(1) {
                let skill_name = m.as_str();
                if denied.contains(skill_name) {
                    return Ok(Some(format!(
                        "[{TOOL}] access to unselected optional skill path 'skills/{skill_name}/' \
                         is denied (campaign={camp_label})"
                    )));
                }
            }
        }
    }

    let allowed_servers: HashSet<String> = allowed
        .iter()
        .filter_map(|s| mcp_map.get(s))
        .map(|srv| srv.to_lowercase())
        .collect();
    let mut denied_servers: Vec<(String, String)> = denied
        .iter()
        .filter_map(|s| {
            let srv = mcp_map.get(s)?.to_lowercase();
            if allowed_servers.contains(&srv) {
                None
            } else {
                Some((srv, s.clone()))
            }
        })
        .collect();
    denied_servers.sort();
    if !denied_servers.is_empty() {
        for (srv, skill_name) in &denied_servers {
            if tool_name.starts_with(&format!("mcp__{srv}__"))
                || tool_name.starts_with(&format!("{srv}:"))
            {
                return Ok(Some(format!(
                    "[{TOOL}] MCP server '{srv}' (optional skill '{skill_name}') \
                     is not selected for this session (campaign={camp_label})"
                )));
            }
        }
        if matches!(tool_name.as_str(), "mcp_tool" | "call_mcp_tool") {
            if let Some(srv) = extract_mcp_server(payload, &tool_input) {
                if let Some((_, skill_name)) = denied_servers.iter().find(|(s, _)| s == &srv) {
                    return Ok(Some(format!(
                        "[{TOOL}] MCP server '{srv}' (optional skill '{skill_name}') \
                         is not selected for this session (campaign={camp_label})"
                    )));
                }
            }
        }
    }

    Ok(None)
}

/// Emit `{"decision": "allow"}` for `agy` PreToolUse fail-open or allow.
pub fn emit_agy_allow() {
    let mut stdout = std::io::stdout().lock();
    if let Err(err) = stdout
        .write_all(b"{\"decision\": \"allow\"}\n")
        .and_then(|()| stdout.flush())
    {
        let _ = writeln!(
            std::io::stderr(),
            "[{TOOL}] pre-tool-hook allow write error: {err}"
        );
    }
}

/// PreToolUse hook entry point. Fails open and always exits 0.
pub fn pre_tool_hook(base: &Path, harness: &str, _executor: &str, paths: &Paths) {
    let outcome = std::panic::catch_unwind(|| -> Res<Option<Value>> {
        let payload = crate::hook::read_payload()?;
        if let Some(reason) = pre_tool_decision(base, paths, harness, &payload)? {
            let out = if harness == "agy" {
                json!({"decision": "deny", "reason": reason})
            } else {
                json!({
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason,
                    }
                })
            };
            return Ok(Some(out));
        }
        Ok(None)
    })
    .unwrap_or_else(|_| Err(PmError::Internal("panic".into())));

    match outcome {
        Ok(Some(out)) => {
            if let Ok(line) = encode(&(compact(&out) + "\n")) {
                let mut stdout = std::io::stdout().lock();
                if let Err(err) = stdout
                    .write_all(line.as_bytes())
                    .and_then(|()| stdout.flush())
                {
                    crate::hook::record_failure(base, "pre-tool-hook", &err.to_string(), None);
                    if harness == "agy" {
                        emit_agy_allow();
                    }
                }
            } else if harness == "agy" {
                emit_agy_allow();
            }
        }
        Ok(None) => {
            if harness == "agy" {
                emit_agy_allow();
            }
        }
        Err(err) => {
            crate::hook::record_failure(base, "pre-tool-hook", &err.described(), None);
            if harness == "agy" {
                emit_agy_allow();
            }
        }
    }
}
