//! Cell types (`type set`/`type backfill`), item-level verification plans and closures
//! (`verify plan`/`verify close`), 3-tier coverage/deps reuse, overlay comparison,
//! deterministic receipts index (`index rebuild`/`history`), `receipts import`, and
//! `gate run` integration for verify cells.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use fancy_regex::Regex;
use serde_json::{json, Value};

use crate::campaign::{read_events, Campaign};
use crate::cli::Args;
use crate::commands::Out;
use crate::error::{PmError, Res};
use crate::jsonio::{
    digest, digest_bytes, encode, read_json, sorted_compact, sorted_tight, write_json, JsonError,
};
use crate::paths::{normalise, resolve};
use crate::proc::{
    capture_bytes_input, execute_with_env, git, git_blob_id, git_raw, CapturedBytes,
};
use crate::py::{
    eq_str, is_digits, is_int, is_plain_name, need, obj, opt_truthy, py_eq, py_str, repr_str,
    strip, Obj,
};
use crate::time::{parse_time, stamp_now};
use crate::{CELL_TYPES, SCHEMA};

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn diag_name_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[-_])(diag|diagnose|debug|probe|investigate)(?:[-_]|$)")
            .expect("valid static diagnostic name regex")
    })
}

fn hunk_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
            .expect("valid static unified diff hunk regex")
    })
}

fn sha256_line_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^([0-9a-fA-F]{64})\s+\*?(.+)$").expect("valid static sha256sum line regex")
    })
}

/// Scratch directory removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn create(prefix: &str) -> Res<Self> {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("{prefix}{}-{n}", std::process::id()));
        if let Err(err) = fs::remove_dir_all(&path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(PmError::os(&err));
            }
        }
        fs::create_dir_all(&path).map_err(|e| PmError::os(&e))?;
        Ok(TempDir(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// -- cell types

/// Return a contradiction message from the closed list, or `None` if consistent.
pub fn cell_type_contradiction(
    cell_type: Option<&str>,
    run_cfg: Option<&Value>,
    group_checks: &[String],
) -> Option<&'static str> {
    let cell_type = cell_type?;
    let has_run = matches!(run_cfg, Some(Value::Object(m)) if !m.is_empty());
    let has_plan =
        matches!(run_cfg, Some(Value::Object(m)) if m.get("plan").is_some_and(|v| !v.is_null()));
    match cell_type {
        "verify" => {
            if !has_run && group_checks.is_empty() {
                return Some("verify cell has neither run nor group checks");
            }
        }
        "measure" => {
            if run_cfg.is_some_and(|v| !v.is_null()) {
                let kind_is_measure =
                    matches!(run_cfg, Some(Value::Object(m)) if eq_str(m.get("kind"), "measure"));
                if !kind_is_measure || has_plan {
                    return Some("measure cell run must have kind 'measure' and no run.plan");
                }
            }
        }
        "diagnose" if has_plan => {
            return Some("diagnose cell cannot declare run.plan");
        }
        _ => {}
    }
    None
}

/// True when the cell is eligible for `verify plan` / `verify close`.
pub fn is_verify_eligible(camp: &Campaign, cell: &Obj) -> bool {
    let run_cfg = cell.get("run");
    let has_plan = matches!(run_cfg, Some(Value::Object(m)) if matches!(m.get("plan"), Some(Value::Object(_))));
    if eq_str(cell.get("type"), "verify") {
        return true;
    }
    let enforced = camp
        .decl
        .get("type_enforced")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    !enforced && matches!(cell.get("type"), None | Some(Value::Null)) && has_plan
}

/// True when the cell is verify-eligible and declares `run.plan`.
pub fn is_verify_plan_cell(camp: &Campaign, cell: &Obj) -> bool {
    let run_cfg = cell.get("run");
    is_verify_eligible(camp, cell)
        && matches!(run_cfg, Some(Value::Object(m)) if matches!(m.get("plan"), Some(Value::Object(_))))
}

pub fn cmd_type_set(camp: &mut Campaign, args: &Args) -> Out {
    let cell_name = args.pos(0);
    let cell_type = args.pos(1);
    let reason = args.opt("--reason").unwrap_or("");
    if strip(reason).is_empty() {
        return Err(PmError::usage("type set needs a non-empty --reason"));
    }
    if !CELL_TYPES.contains(&cell_type) {
        return Err(PmError::usage(format!(
            "cell type must be one of {}",
            CELL_TYPES.join(", ")
        )));
    }
    let _guard = camp.lock(None)?;
    let idx = camp.cell_index(&Value::from(cell_name))?;
    let group_name = py_str(need(camp.cell_at(idx), "group")?);
    let group_checks = camp.group_checks(&group_name)?;
    let run_cfg = camp.cell_at(idx).get("run").cloned();
    if let Some(problem) = cell_type_contradiction(Some(cell_type), run_cfg.as_ref(), &group_checks)
    {
        return Err(PmError::refused(
            "cell-type-contradiction",
            vec![
                ("cell", Value::from(cell_name)),
                ("type", Value::from(cell_type)),
                ("reason", Value::from(problem)),
            ],
        ));
    }
    let previous = camp
        .cell_at(idx)
        .get("type")
        .cloned()
        .unwrap_or(Value::Null);
    camp.cell_at_mut(idx)
        .insert("type".into(), Value::from(cell_type));
    camp.save_decl()?;
    camp.emit(
        "cell-type-set",
        vec![
            ("cell", Value::from(cell_name)),
            ("from", previous.clone()),
            ("to", Value::from(cell_type)),
            ("reason", Value::from(reason)),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", Value::from(cell_name)),
        ("from", previous),
        ("to", Value::from(cell_type)),
    ]))
}

pub fn cmd_type_backfill(camp: &mut Campaign, args: &Args) -> Out {
    let apply = args.flag("--apply");
    let _guard = camp.lock(None)?;
    let mut proposed: Vec<(String, &'static str, &'static str)> = Vec::new();
    let mut review_candidates: Vec<Value> = Vec::new();
    let mut candidate_names: Vec<Value> = Vec::new();

    for cell in camp.cells()? {
        if opt_truthy(cell.get("type")) {
            continue;
        }
        let name = py_str(need(&cell, "cell")?);
        let run_cfg = cell.get("run");
        let group_name = py_str(need(&cell, "group")?);
        let group_checks = camp.group_checks(&group_name)?;
        if let Some(Value::Object(run_map)) = run_cfg {
            if eq_str(run_map.get("kind"), "measure") {
                if run_map.get("plan").is_some_and(|v| !v.is_null()) {
                    review_candidates.push(json!({
                        "cell": name,
                        "suggested": "measure",
                        "reason": "measure-with-plan",
                    }));
                    candidate_names.push(Value::from(name));
                } else {
                    proposed.push((name, "measure", "run.kind == measure"));
                }
                continue;
            }
            if eq_str(run_map.get("kind"), "functional")
                || run_map.get("plan").is_some_and(|v| !v.is_null())
            {
                proposed.push((name, "verify", "run.kind == functional or run.plan"));
                continue;
            }
        }
        if !opt_truthy(run_cfg) {
            let is_diag = diag_name_regex().is_match(&name).unwrap_or(false);
            if is_diag {
                review_candidates.push(json!({
                    "cell": name,
                    "suggested": "diagnose",
                    "reason": "diagnostic-name-pattern",
                }));
                candidate_names.push(Value::from(name));
            } else {
                proposed.push((name, "build", "no-run-default-build"));
            }
        } else {
            let problem = cell_type_contradiction(Some("verify"), run_cfg, &group_checks);
            review_candidates.push(json!({
                "cell": name,
                "suggested": Value::Null,
                "reason": problem.unwrap_or("ambiguous-run"),
            }));
            candidate_names.push(Value::from(name));
        }
    }

    if apply {
        for (name, ctype, _) in &proposed {
            let idx = camp.cell_index(&Value::from(name.as_str()))?;
            camp.cell_at_mut(idx)
                .insert("type".into(), Value::from(*ctype));
        }
        camp.save_decl()?;
        let applied_event: Vec<Value> = proposed
            .iter()
            .map(|(cell, ctype, _)| json!({"cell": cell, "type": ctype}))
            .collect();
        camp.emit(
            "type-backfill",
            vec![
                ("applied", Value::Array(applied_event)),
                ("review_candidates", Value::Array(candidate_names)),
            ],
        )?;
    }

    let proposed_json: Vec<Value> = proposed
        .iter()
        .map(|(cell, ctype, reason)| json!({"cell": cell, "type": ctype, "reason": reason}))
        .collect();
    let applied_count = if apply { proposed.len() } else { 0 };
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("mode", Value::from(if apply { "apply" } else { "dry-run" })),
        ("proposed", Value::Array(proposed_json)),
        ("review_candidates", Value::Array(review_candidates)),
        ("applied", Value::from(applied_count)),
    ]))
}

// -- paths, commits, catalog

pub fn normalize_rel_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut cleaned = strip(&replaced);
    while let Some(rest) = cleaned.strip_prefix("./") {
        cleaned = rest;
    }
    cleaned.trim_start_matches('/').to_string()
}

pub fn resolve_commit(root: &Path, rev: &str) -> Res<String> {
    let spec = format!("{rev}^{{commit}}");
    let (code, out) = git(root, &["rev-parse", "--verify", &spec])?;
    if code != 0 || out.is_empty() {
        return Err(PmError::usage(format!(
            "cannot resolve git commit {} in {}",
            repr_str(rev),
            root.display()
        )));
    }
    Ok(out)
}

fn load_catalog(root: &Path, harness_commit: &str, catalog_ref: &str) -> Res<Vec<Obj>> {
    if strip(catalog_ref).is_empty() {
        return Err(PmError::usage("run.plan.catalog must be a non-empty path"));
    }
    let path = Path::new(catalog_ref);
    let raw = if path.is_absolute() {
        read_json(path, None)?
    } else {
        let rel = normalize_rel_path(catalog_ref);
        let spec = format!("{harness_commit}:{rel}");
        let (code, content) = git_raw(root, &["show", &spec])?;
        if code == 0 {
            crate::jsonio::parse(&content).map_err(|err| match err {
                JsonError::Decode(reason) => {
                    PmError::usage(format!("{harness_commit}:{rel}: not JSON ({reason})"))
                }
                JsonError::Other(text) => PmError::Internal(text),
            })?
        } else {
            read_json(&root.join(&rel), None)?
        }
    };
    let items_val = match &raw {
        Value::Object(m) => m.get("items").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    let Value::Array(items) = items_val else {
        return Err(PmError::usage(format!(
            "catalog {}: expected list or object with 'items' list",
            repr_str(catalog_ref)
        )));
    };
    let mut validated = Vec::with_capacity(items.len());
    for entry in items {
        let Value::Object(map) = entry else {
            return Err(PmError::usage(format!(
                "catalog {}: each item needs a non-empty string 'id'",
                repr_str(catalog_ref)
            )));
        };
        let valid_id = matches!(map.get("id"), Some(Value::String(s)) if !strip(s).is_empty());
        if !valid_id {
            return Err(PmError::usage(format!(
                "catalog {}: each item needs a non-empty string 'id'",
                repr_str(catalog_ref)
            )));
        }
        validated.push(map);
    }
    Ok(validated)
}

fn vec_contains_py(list: &[Value], needle: &Value) -> bool {
    list.iter().any(|v| py_eq(v, needle))
}

fn filter_catalog_items(items: &[Obj], plan_cfg: &Obj) -> Res<(Vec<Obj>, HashSet<String>)> {
    let layer = plan_cfg.get("layer").filter(|v| !v.is_null());
    let version = plan_cfg.get("version").filter(|v| !v.is_null());
    let common_axes = match plan_cfg.get("common_axes") {
        None | Some(Value::Null) => Obj::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => return Err(PmError::usage("run.plan.common_axes must be a JSON object")),
    };
    let axis_filters = match plan_cfg.get("axis_filters") {
        None | Some(Value::Null) => Obj::new(),
        Some(Value::Object(m)) => m.clone(),
        _ => {
            return Err(PmError::usage(
                "run.plan.axis_filters must be a JSON object",
            ))
        }
    };

    let mut filter_keys = HashSet::new();
    let mut resolved_filters: Vec<(String, Vec<Value>)> = Vec::new();
    for (field, spec) in &axis_filters {
        let allowed = match spec {
            Value::String(spec_key) if common_axes.contains_key(spec_key) => {
                let raw_allowed = &common_axes[spec_key];
                if let Value::Array(arr) = raw_allowed {
                    filter_keys.insert(spec_key.clone());
                    arr.clone()
                } else {
                    vec![raw_allowed.clone()]
                }
            }
            Value::Array(arr) => arr.clone(),
            other => vec![other.clone()],
        };
        resolved_filters.push((field.clone(), allowed));
    }

    let mut selected = Vec::new();
    for item in items {
        if item.get("active") == Some(&Value::Bool(false)) {
            continue;
        }
        if let Some(req_layer) = layer {
            match item.get("layer") {
                Some(Value::Array(arr)) => {
                    if !vec_contains_py(arr, req_layer) {
                        continue;
                    }
                }
                other => {
                    if !py_eq(other.unwrap_or(&Value::Null), req_layer) {
                        continue;
                    }
                }
            }
        }
        if let Some(req_ver) = version {
            if let Some(applies) = item.get("applies").filter(|v| !v.is_null()) {
                match applies {
                    Value::String(s) if s == "any" => {}
                    Value::String(_) => {
                        if !py_eq(applies, req_ver) {
                            continue;
                        }
                    }
                    Value::Array(arr) => {
                        if !vec_contains_py(arr, &Value::from("any"))
                            && !vec_contains_py(arr, req_ver)
                        {
                            continue;
                        }
                    }
                    _ => continue,
                }
            }
        }
        let mut matched = true;
        for (field, allowed) in &resolved_filters {
            if let Some(val) = item.get(field).filter(|v| !v.is_null()) {
                match val {
                    Value::Array(arr) => {
                        if !arr.iter().any(|v| vec_contains_py(allowed, v)) {
                            matched = false;
                            break;
                        }
                    }
                    other => {
                        if !vec_contains_py(allowed, other) {
                            matched = false;
                            break;
                        }
                    }
                }
            }
        }
        if matched {
            selected.push(item.clone());
        }
    }
    Ok((selected, filter_keys))
}

fn plan_arms(plan_cfg: &Obj) -> Res<Vec<Obj>> {
    let Some(raw_arms) = plan_cfg.get("arms").filter(|v| !v.is_null()) else {
        return Ok(vec![obj([
            ("arm", Value::from("default")),
            ("axes", Value::Object(Obj::new())),
        ])]);
    };
    let Value::Array(entries) = raw_arms else {
        return Err(PmError::usage("run.plan.arms must be a non-empty list"));
    };
    if entries.is_empty() {
        return Err(PmError::usage("run.plan.arms must be a non-empty list"));
    }
    let mut normalized = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    for entry in entries {
        let Value::Object(map) = entry else {
            return Err(PmError::usage(
                "each entry in run.plan.arms needs a non-empty string 'arm'",
            ));
        };
        let Some(Value::String(raw_id)) = map.get("arm") else {
            return Err(PmError::usage(
                "each entry in run.plan.arms needs a non-empty string 'arm'",
            ));
        };
        let arm_id = strip(raw_id).to_string();
        if arm_id.is_empty() {
            return Err(PmError::usage(
                "each entry in run.plan.arms needs a non-empty string 'arm'",
            ));
        }
        if !is_plain_name(&arm_id) {
            return Err(PmError::usage(format!(
                "arm name {} must be a plain file name",
                repr_str(&arm_id)
            )));
        }
        if !seen.insert(arm_id.clone()) {
            return Err(PmError::usage(format!(
                "duplicate arm name {}",
                repr_str(&arm_id)
            )));
        }
        let axes = match map.get("axes") {
            None | Some(Value::Null) => Obj::new(),
            Some(Value::Object(m)) => m.clone(),
            _ => {
                return Err(PmError::usage(format!(
                    "arm {}: axes must be a JSON object",
                    repr_str(&arm_id)
                )))
            }
        };
        normalized.push(obj([
            ("arm", Value::from(arm_id)),
            ("axes", Value::Object(axes)),
        ]));
    }
    Ok(normalized)
}

fn build_item_key(
    camp: &mut Campaign,
    harness_commit: &str,
    catalog_item: &Obj,
    merged_axes: &Obj,
    plan_cfg: &Obj,
) -> Res<(Value, String)> {
    let root = camp.root.clone();
    let tc_paths: Vec<String> = match catalog_item.get("test_code") {
        Some(Value::String(s)) if !strip(s).is_empty() => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .map(py_str)
            .filter(|s| !strip(s).is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let mut test_code = Obj::new();
    for p in tc_paths {
        let id = camp.git_object_id(&root, harness_commit, &p)?;
        test_code.insert(p, id.map_or(Value::Null, Value::from));
    }
    let mut harness = Obj::new();
    if let Some(Value::Array(paths)) = plan_cfg.get("harness_paths") {
        for raw in paths {
            let p = py_str(raw);
            let id = camp.git_object_id(&root, harness_commit, &p)?;
            harness.insert(p, id.map_or(Value::Null, Value::from));
        }
    }
    let mut materials = Obj::new();
    if let Some(Value::Array(paths)) = plan_cfg.get("materials") {
        for raw in paths {
            let p = py_str(raw);
            let id = camp.git_object_id(&root, harness_commit, &p)?;
            materials.insert(p, id.map_or(Value::Null, Value::from));
        }
    }
    let key_obj = Value::Object(obj([
        ("id", catalog_item["id"].clone()),
        ("axes", Value::Object(merged_axes.clone())),
        ("catalog_item", Value::Object(catalog_item.clone())),
        ("test_code", Value::Object(test_code)),
        ("harness", Value::Object(harness)),
        ("materials", Value::Object(materials)),
    ]));
    let sha = digest(&key_obj)?;
    Ok((key_obj, sha))
}

fn match_accepted(plan_cfg: &Obj, item_id: &str, axes: &Obj) -> Option<Value> {
    let Value::Array(entries) = plan_cfg.get("accepted")? else {
        return None;
    };
    for entry in entries {
        let Some(map) = entry.as_object() else {
            continue;
        };
        if !eq_str(map.get("item"), item_id) {
            continue;
        }
        let matches_axes = match map.get("axes") {
            None | Some(Value::Null) => true,
            Some(Value::Object(req)) => req
                .iter()
                .all(|(k, v)| py_eq(axes.get(k).unwrap_or(&Value::Null), v)),
            _ => false,
        };
        if matches_axes {
            let quote = map
                .get("quote")
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
                .unwrap_or_default();
            let reference = map
                .get("ref")
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
                .unwrap_or_default();
            return Some(json!({"quote": quote, "ref": reference}));
        }
    }
    None
}

// -- coverage line ranges and 3-tier code change detection

fn expand_ranges(ranges: &Value) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    let Value::Array(entries) = ranges else {
        return out;
    };
    for entry in entries {
        if is_int(entry) {
            if let Some(n) = entry.as_i64() {
                if n > 0 {
                    out.insert(n);
                }
            }
        } else if let Value::Array(pair) = entry {
            if pair.len() == 2 && is_int(&pair[0]) && is_int(&pair[1]) {
                if let (Some(low), Some(high)) = (pair[0].as_i64(), pair[1].as_i64()) {
                    if low > 0 && high >= low {
                        for line in low..=high {
                            out.insert(line);
                        }
                    }
                }
            }
        }
    }
    out
}

fn compress_lines(lines: &Value) -> Vec<Value> {
    let expanded = expand_ranges(lines);
    let mut iter = expanded.into_iter();
    let Some(first) = iter.next() else {
        return Vec::new();
    };
    let mut ranges = Vec::new();
    let mut start = first;
    let mut end = first;
    for line_no in iter {
        if line_no <= end + 1 {
            end = end.max(line_no);
        } else {
            ranges.push(json!([start, end]));
            start = line_no;
            end = line_no;
        }
    }
    ranges.push(json!([start, end]));
    ranges
}

type DiffChanges = (Vec<String>, BTreeMap<String, BTreeSet<i64>>);

fn parse_diff_changes(
    root: &Path,
    prev_commit: &str,
    curr_commit: &str,
    deps_root: Option<&str>,
) -> Res<DiffChanges> {
    let norm_root = deps_root
        .filter(|s| !strip(s).is_empty())
        .map(normalize_rel_path)
        .unwrap_or_default();
    let has_path_filter = !norm_root.is_empty() && norm_root != ".";

    let mut ns_args = vec![
        "-c",
        "core.quotepath=false",
        "diff",
        "--name-status",
        "-M",
        prev_commit,
        curr_commit,
    ];
    if has_path_filter {
        ns_args.push("--");
        ns_args.push(&norm_root);
    }
    let (code, status_out) = git_raw(root, &ns_args)?;
    if code != 0 {
        return Err(PmError::usage(format!(
            "git diff --name-status failed between {prev_commit} and {curr_commit}"
        )));
    }
    let mut added_or_deleted = BTreeSet::new();
    for line in status_out.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let status = parts[0];
        if status.starts_with('A') || status.starts_with('D') {
            added_or_deleted.insert(normalize_rel_path(parts[1]));
        }
    }

    let mut diff_args = vec![
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.noprefix=false",
        "diff",
        "-U0",
        "--no-color",
        "-M",
        prev_commit,
        curr_commit,
    ];
    if has_path_filter {
        diff_args.push("--");
        diff_args.push(&norm_root);
    }
    let (code, diff_out) = git_raw(root, &diff_args)?;
    if code != 0 {
        return Err(PmError::usage(format!(
            "git diff -U0 failed between {prev_commit} and {curr_commit}"
        )));
    }

    let mut modified: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let mut current_old: Option<String> = None;
    let mut in_header = false;
    let hunk_re = hunk_regex();
    for line in diff_out.lines() {
        if line.starts_with("diff --git ") {
            in_header = true;
            current_old = None;
        } else if in_header && line.starts_with("--- ") {
            let raw_path = strip(line[4..].split('\t').next().unwrap_or(""));
            if raw_path == "/dev/null" {
                current_old = None;
            } else if let Some(stripped) = raw_path.strip_prefix("a/") {
                current_old = Some(normalize_rel_path(stripped));
            } else {
                current_old = Some(normalize_rel_path(raw_path));
            }
        } else if line.starts_with("@@ ") {
            in_header = false;
            let Some(old_path) = current_old.as_ref() else {
                continue;
            };
            let Ok(Some(caps)) = hunk_re.captures(line) else {
                continue;
            };
            let Some(old_start) = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok()) else {
                continue;
            };
            let old_count = caps
                .get(2)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1);
            let bucket = modified.entry(old_path.clone()).or_default();
            if old_count == 0 {
                for adj in [old_start, old_start + 1] {
                    if adj > 0 {
                        bucket.insert(adj);
                    }
                }
            } else {
                for line_no in old_start..(old_start + old_count) {
                    bucket.insert(line_no);
                }
            }
        }
    }
    Ok((added_or_deleted.into_iter().collect(), modified))
}

struct ChangeContext<'a> {
    prev_commit: &'a str,
    curr_commit: &'a str,
    catalog_item: &'a Obj,
    plan_cfg: &'a Obj,
    arm: &'a str,
    origin_coverage: Option<&'a str>,
}

fn evaluate_code_change(
    camp: &mut Campaign,
    ctx: &ChangeContext<'_>,
    diff_cache: &mut HashMap<(String, String, Option<String>), DiffChanges>,
    cov_cache: &mut HashMap<String, Value>,
) -> Res<(bool, Vec<String>)> {
    let prev_commit = ctx.prev_commit;
    let curr_commit = ctx.curr_commit;
    let catalog_item = ctx.catalog_item;
    let plan_cfg = ctx.plan_cfg;
    let arm = ctx.arm;
    let origin_coverage = ctx.origin_coverage;
    if prev_commit == curr_commit {
        return Ok((false, Vec::new()));
    }
    let deps_root = plan_cfg
        .get("deps_root")
        .and_then(Value::as_str)
        .map(str::to_string);
    let item_id = py_str(need(catalog_item, "id")?);

    let mut cov_entry: Option<Obj> = None;
    if let Some(cov_rel) = origin_coverage {
        if !cov_cache.contains_key(cov_rel) {
            let cov_path = camp.dir.join(crate::jsonio::os_text(cov_rel));
            let val = if cov_path.is_file() {
                read_json(&cov_path, None)?
            } else {
                Value::Object(Obj::new())
            };
            cov_cache.insert(cov_rel.to_string(), val);
        }
        if let Some(Value::Object(cov_doc)) = cov_cache.get(cov_rel) {
            if let Some(Value::Object(cov_items)) = cov_doc.get("items") {
                if let Some(Value::Object(entry)) = cov_items.get(&format!("{arm}::{item_id}")) {
                    cov_entry = Some(entry.clone());
                }
            }
        }
    }

    if let Some(entry) = cov_entry {
        if eq_str(entry.get("status"), "complete") {
            let cache_key = (
                prev_commit.to_string(),
                curr_commit.to_string(),
                deps_root.clone(),
            );
            if !diff_cache.contains_key(&cache_key) {
                let changes =
                    parse_diff_changes(&camp.root, prev_commit, curr_commit, deps_root.as_deref())?;
                diff_cache.insert(cache_key.clone(), changes);
            }
            let (added_or_deleted, modified) = &diff_cache[&cache_key];
            if !added_or_deleted.is_empty() {
                return Ok((
                    true,
                    added_or_deleted
                        .iter()
                        .take(3)
                        .map(|p| format!("file-added-or-deleted: {p}"))
                        .collect(),
                ));
            }
            let mut cov_files: HashMap<String, BTreeSet<i64>> = HashMap::new();
            if let Some(Value::Object(files_map)) = entry.get("files") {
                for (k, v) in files_map {
                    cov_files.insert(normalize_rel_path(k), expand_ranges(v));
                }
            }
            let mut hits = Vec::new();
            for (path, mod_lines) in modified {
                let Some(covered) = cov_files.get(path) else {
                    continue;
                };
                for line_no in mod_lines.intersection(covered) {
                    hits.push(format!("covered-line: {path}:{line_no}"));
                    if hits.len() >= 3 {
                        return Ok((true, hits));
                    }
                }
            }
            if !hits.is_empty() {
                return Ok((true, hits));
            }
            return Ok((false, Vec::new()));
        }
    }

    let root = camp.root.clone();
    if let Some(Value::Array(deps)) = catalog_item.get("deps") {
        if !deps.is_empty() {
            let mut changed_deps = Vec::new();
            for dep in deps {
                let dep_str = py_str(dep);
                let prev_id = camp.git_object_id(&root, prev_commit, &dep_str)?;
                let curr_id = camp.git_object_id(&root, curr_commit, &dep_str)?;
                if prev_id.is_none() || curr_id.is_none() || prev_id != curr_id {
                    changed_deps.push(format!("dep-changed: {dep_str}"));
                }
            }
            if !changed_deps.is_empty() {
                changed_deps.truncate(3);
                return Ok((true, changed_deps));
            }
            return Ok((false, Vec::new()));
        }
    }

    if let Some(dr) = deps_root.as_deref() {
        if !strip(dr).is_empty() {
            let prev_tree = camp.git_object_id(&root, prev_commit, dr)?;
            let curr_tree = camp.git_object_id(&root, curr_commit, dr)?;
            if prev_tree.is_none() || curr_tree.is_none() || prev_tree != curr_tree {
                return Ok((true, vec![format!("deps-root-changed: {dr}")]));
            }
            return Ok((false, Vec::new()));
        }
    }

    Ok((true, vec!["no-change-basis".to_string()]))
}

// -- overlay comparison

fn strip_dotted_path(obj: &mut Value, dotted: &str) {
    let parts: Vec<&str> = dotted.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return;
    }
    let mut cur = obj;
    for part in &parts[..parts.len() - 1] {
        match cur {
            Value::Object(map) => {
                if let Some(next) = map.get_mut(*part) {
                    cur = next;
                } else {
                    return;
                }
            }
            _ => return,
        }
    }
    if let Value::Object(map) = cur {
        map.shift_remove(parts[parts.len() - 1]);
    }
}

fn normalize_ignore_fields(raw: Option<&Value>) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    let Some(Value::Object(map)) = raw else {
        return out;
    };
    for (key, fields) in map {
        if let Value::Array(arr) = fields {
            let items: Vec<String> = arr
                .iter()
                .map(py_str)
                .filter(|s| !strip(s).is_empty())
                .collect();
            out.insert(normalize_rel_path(key), items);
        }
    }
    out
}

fn ignore_fields_to_value(fields: &BTreeMap<String, Vec<String>>) -> Value {
    let mut map = Obj::new();
    for (k, list) in fields {
        map.insert(
            k.clone(),
            Value::Array(list.iter().map(|s| Value::from(s.as_str())).collect()),
        );
    }
    Value::Object(map)
}

fn normalize_overlay_bytes(
    rel_path: &str,
    raw: &[u8],
    ignore_fields: &BTreeMap<String, Vec<String>>,
) -> Vec<u8> {
    let Some(fields) = ignore_fields.get(rel_path) else {
        return raw.to_vec();
    };
    if fields.is_empty() {
        return raw.to_vec();
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    let Ok(mut parsed) = crate::jsonio::parse(text) else {
        return raw.to_vec();
    };
    for dotted in fields {
        strip_dotted_path(&mut parsed, dotted);
    }
    let tight = sorted_tight(&parsed);
    encode(&tight).map_or_else(|_| raw.to_vec(), String::into_bytes)
}

fn resolve_overlay_path(ref_str: &str, base: &Path) -> Res<PathBuf> {
    let path = normalise(&crate::jsonio::os_text(ref_str));
    if path.is_absolute() {
        return Ok(path);
    }
    let candidate = base.join(&path);
    if candidate.exists() {
        return Ok(candidate);
    }
    resolve(&path).map_err(PmError::usage)
}

fn walk_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Res<()> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|e| PmError::os(&e))?
        .map(|entry| entry.map(|e| e.path()).map_err(|e| PmError::os(&e)))
        .collect::<Res<_>>()?;
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            walk_files(root, &entry, out)?;
        } else if entry.is_file() {
            let rel_path = entry
                .strip_prefix(root)
                .map_err(|e| PmError::usage(e.to_string()))?;
            let rel = normalize_rel_path(&crate::jsonio::path_text(rel_path));
            let bytes = fs::read(&entry).map_err(|e| PmError::os(&e))?;
            out.insert(rel, bytes);
        }
    }
    Ok(())
}

fn has_parent_dir(rel: &str) -> bool {
    Path::new(rel)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn load_tar_overlay(archive: &Path) -> Res<BTreeMap<String, Vec<u8>>> {
    let mut list_cmd = Command::new("tar");
    list_cmd
        .args(["--quoting-style=literal", "-tf"])
        .arg(archive);
    let names_raw = match capture_bytes_input(list_cmd, None, Duration::from_secs(60)) {
        CapturedBytes::Done { status, stdout, .. } if status.success() => {
            String::from_utf8_lossy(&stdout).into_owned()
        }
        _ => {
            return Err(PmError::usage(format!(
                "overlay_ref not found or unsupported: {}",
                archive.display()
            )))
        }
    };

    let mut verbose_cmd = Command::new("tar");
    verbose_cmd
        .args(["--quoting-style=literal", "-tvf"])
        .arg(archive);
    let verbose_raw = match capture_bytes_input(verbose_cmd, None, Duration::from_secs(60)) {
        CapturedBytes::Done { status, stdout, .. } if status.success() => {
            String::from_utf8_lossy(&stdout).into_owned()
        }
        _ => {
            return Err(PmError::usage(format!(
                "overlay_ref not found or unsupported: {}",
                archive.display()
            )))
        }
    };

    let names: Vec<&str> = names_raw.lines().collect();
    let verbose_lines: Vec<&str> = verbose_raw.lines().collect();
    if names.len() != verbose_lines.len() {
        return Err(PmError::usage(format!(
            "overlay_ref tar listing mismatch: {}",
            archive.display()
        )));
    }

    let mut regular_members: Vec<(String, String)> = Vec::new();
    for (orig, meta) in names.into_iter().zip(verbose_lines) {
        if !meta.starts_with('-') {
            continue;
        }
        let rel = normalize_rel_path(orig);
        if rel.is_empty() || has_parent_dir(&rel) {
            continue;
        }
        regular_members.push((orig.to_string(), rel));
    }
    regular_members.sort_by(|a, b| a.0.cmp(&b.0));

    let mut found = BTreeMap::new();
    if regular_members.is_empty() {
        return Ok(found);
    }

    let temp = TempDir::create("pm-overlay-")?;
    let mut member_list = String::new();
    for (orig, _) in &regular_members {
        member_list.push_str(orig);
        member_list.push('\n');
    }
    let mut extract_cmd = Command::new("tar");
    extract_cmd.args([
        "-xf",
        &archive.to_string_lossy(),
        "-C",
        &temp.path().to_string_lossy(),
        "--no-same-owner",
        "--no-same-permissions",
        "--overwrite",
        "--no-wildcards",
        "--verbatim-files-from",
        "-T",
        "-",
    ]);
    match capture_bytes_input(
        extract_cmd,
        Some(member_list.as_bytes()),
        Duration::from_secs(120),
    ) {
        CapturedBytes::Done { status, .. } if status.success() => {}
        CapturedBytes::Done { stderr, .. } => {
            return Err(PmError::usage(format!(
                "failed to extract overlay tar {}: {}",
                archive.display(),
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        CapturedBytes::Timeout => {
            return Err(PmError::usage(format!(
                "overlay tar extraction timed out: {}",
                archive.display()
            )));
        }
        CapturedBytes::Failed(err) => return Err(PmError::os(&err)),
    }

    for (_, rel) in regular_members {
        let extracted = temp.path().join(&rel);
        if extracted.is_file() {
            let bytes = fs::read(&extracted).map_err(|e| PmError::os(&e))?;
            found.insert(rel, bytes);
        }
    }
    Ok(found)
}

fn load_overlay_raw(ref_path: &Path) -> Res<BTreeMap<String, Vec<u8>>> {
    if ref_path.is_dir() {
        let mut found = BTreeMap::new();
        walk_files(ref_path, ref_path, &mut found)?;
        return Ok(found);
    }
    if ref_path.is_file() {
        return load_tar_overlay(ref_path);
    }
    Err(PmError::usage(format!(
        "overlay_ref not found or unsupported: {}",
        ref_path.display()
    )))
}

struct OverlaySnapshot {
    oids: BTreeMap<String, String>,
    norm: BTreeMap<String, Vec<u8>>,
}

fn overlay_snapshot(
    ref_path: &Path,
    ignore_fields: &BTreeMap<String, Vec<String>>,
) -> Res<OverlaySnapshot> {
    let raw_map = load_overlay_raw(ref_path)?;
    let mut norm = BTreeMap::new();
    let mut oids = BTreeMap::new();
    for (rel, data) in raw_map {
        let normalized = normalize_overlay_bytes(&rel, &data, ignore_fields);
        let oid = git_blob_id(&normalized)?;
        norm.insert(rel.clone(), normalized);
        oids.insert(rel, oid);
    }
    Ok(OverlaySnapshot { oids, norm })
}

fn oid_map_to_value(oids: &BTreeMap<String, String>) -> Value {
    let mut map = Obj::new();
    for (k, v) in oids {
        map.insert(k.clone(), Value::from(v.as_str()));
    }
    Value::Object(map)
}

fn compare_overlays(
    curr_ref: Option<&Path>,
    curr_norm: Option<&BTreeMap<String, Vec<u8>>>,
    curr_oids: Option<&BTreeMap<String, String>>,
    prev_overlay: Option<&Value>,
    ignore_fields: &BTreeMap<String, Vec<String>>,
) -> Res<Vec<String>> {
    let empty_oids = BTreeMap::new();
    let curr_oids = curr_oids.unwrap_or(&empty_oids);
    let Some(Value::Object(prev_map)) = prev_overlay else {
        return Ok(curr_oids.keys().cloned().collect());
    };
    let prev_files: Option<BTreeMap<String, String>> = match prev_map.get("files") {
        Some(Value::Object(m)) => Some(m.iter().map(|(k, v)| (k.clone(), py_str(v))).collect()),
        _ => None,
    };
    if let (Some(Value::String(prev_ref_str)), Some(curr_path), Some(curr_norm)) =
        (prev_map.get("ref"), curr_ref, curr_norm)
    {
        if !prev_ref_str.is_empty() {
            let prev_path = Path::new(prev_ref_str);
            if prev_path.exists() {
                let prev_resolved = resolve(prev_path).ok();
                let curr_resolved = resolve(curr_path).ok();
                if prev_resolved.is_some() && prev_resolved != curr_resolved {
                    let prev_raw = load_overlay_raw(prev_path)?;
                    let mut prev_norm = BTreeMap::new();
                    let mut prev_computed_oids = BTreeMap::new();
                    for (rel, data) in prev_raw {
                        let normalized = normalize_overlay_bytes(&rel, &data, ignore_fields);
                        if prev_files.is_some() {
                            prev_computed_oids.insert(rel.clone(), git_blob_id(&normalized)?);
                        }
                        prev_norm.insert(rel, normalized);
                    }
                    let intact = prev_files
                        .as_ref()
                        .is_none_or(|recorded| *recorded == prev_computed_oids);
                    if intact {
                        let mut keys: BTreeSet<&String> = BTreeSet::new();
                        keys.extend(curr_norm.keys());
                        keys.extend(prev_norm.keys());
                        return Ok(keys
                            .into_iter()
                            .filter(|p| curr_norm.get(*p) != prev_norm.get(*p))
                            .cloned()
                            .collect());
                    }
                }
            }
        }
    }
    let Some(prev_files) = prev_files else {
        return Ok(curr_oids.keys().cloned().collect());
    };
    let mut keys: BTreeSet<&String> = BTreeSet::new();
    keys.extend(curr_oids.keys());
    keys.extend(prev_files.keys());
    Ok(keys
        .into_iter()
        .filter(|p| curr_oids.get(*p) != prev_files.get(*p))
        .cloned()
        .collect())
}

fn find_arm_overlay(out_root: &Path, arm_id: &str, single_arm: bool) -> Option<PathBuf> {
    let mut bases = vec![out_root.join(arm_id)];
    if single_arm {
        bases.push(out_root.to_path_buf());
    }
    let names = ["overlay", "overlay.tar", "overlay.tar.gz", "overlay.tgz"];
    for base in bases {
        for name in names {
            let candidate = base.join(name);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

// -- manifest verification (external_constraint: sha256sum format)

fn verify_manifest(manifest_path: &Path, manifest_root: &Path) -> Res<Vec<Value>> {
    if !manifest_path.is_file() {
        return Err(PmError::usage(format!(
            "manifest file missing: {}",
            manifest_path.display()
        )));
    }
    let root_resolved = resolve(manifest_root).map_err(PmError::usage)?;
    let content = fs::read_to_string(manifest_path).map_err(|e| PmError::os(&e))?;
    let line_re = sha256_line_regex();
    let mut mismatches = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip(raw_line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(Some(caps)) = line_re.captures(line) else {
            return Err(PmError::usage(format!(
                "{}:{line_no}: malformed sha256sum line",
                manifest_path.display()
            )));
        };
        let expected = caps.get(1).map_or("", |m| m.as_str()).to_ascii_lowercase();
        let rel = strip(caps.get(2).map_or("", |m| m.as_str())).to_string();
        let target = resolve(&root_resolved.join(&rel)).map_err(PmError::usage)?;
        if !target.starts_with(&root_resolved) || !target.is_file() {
            mismatches.push(json!({
                "path": rel,
                "expected": expected,
                "actual": Value::Null,
                "reason": "missing",
            }));
            continue;
        }
        let bytes = fs::read(&target).map_err(|e| PmError::os(&e))?;
        let actual = digest_bytes(&bytes);
        if actual != expected {
            mismatches.push(json!({
                "path": rel,
                "expected": expected,
                "actual": actual,
                "reason": "digest-mismatch",
            }));
        }
    }
    Ok(mismatches)
}

// -- verify receipts, aggregation, index

fn chrono_key(entry: &Obj, time_field: &str) -> (i64, String, i64) {
    let ts = entry
        .get(time_field)
        .and_then(Value::as_str)
        .and_then(parse_time)
        .map_or(i64::MIN, |m| m.utc_us);
    let cell = entry.get("cell").map(py_str).unwrap_or_default();
    let n = entry.get("n").and_then(Value::as_i64).unwrap_or(0);
    (ts, cell, n)
}

fn all_verify_receipts(camp: &Campaign) -> Res<Vec<Obj>> {
    let mut found: Vec<Obj> = camp
        .all_receipts()?
        .into_iter()
        .filter(|r| eq_str(r.get("kind"), "verify-items"))
        .collect();
    found.sort_by_key(|r| chrono_key(r, "ended"));
    Ok(found)
}

fn latest_prior_item<'a>(
    camp: &Campaign,
    arm: &str,
    item_id: &str,
    item_key_sha: &str,
    receipts: &'a [Obj],
) -> Res<Option<(&'a Obj, &'a Obj)>> {
    for receipt in receipts.iter().rev() {
        let cell_name = receipt
            .get("cell")
            .or_else(|| receipt.get("check"))
            .map(py_str)
            .unwrap_or_default();
        if !camp.usable(receipt, Some(&cell_name))? {
            continue;
        }
        if let Some(Value::Array(items)) = receipt.get("items") {
            for entry in items {
                let Some(map) = entry.as_object() else {
                    continue;
                };
                if map.get("extra") == Some(&Value::Bool(true)) {
                    continue;
                }
                if eq_str(map.get("arm"), arm)
                    && eq_str(map.get("item"), item_id)
                    && eq_str(map.get("item_key_sha256"), item_key_sha)
                {
                    return Ok(Some((receipt, map)));
                }
            }
        }
    }
    Ok(None)
}

fn aggregate_verify_result(
    items: &[Obj],
    extra_items: &[Obj],
    pass_equiv: &HashSet<String>,
) -> &'static str {
    let mut has_error = false;
    for entry in items.iter().chain(extra_items.iter()) {
        if opt_truthy(entry.get("accepted")) {
            continue;
        }
        let res = entry.get("result").and_then(Value::as_str);
        if res == Some("FAIL") {
            return "FAIL";
        }
        if res != Some("PASS") && !res.is_some_and(|r| pass_equiv.contains(r)) {
            has_error = true;
        }
    }
    if has_error {
        "ERROR"
    } else {
        "PASS"
    }
}

fn index_entries_for_receipt(receipt: &Obj) -> Vec<Value> {
    if !eq_str(receipt.get("kind"), "verify-items") {
        return Vec::new();
    }
    let cell_val = receipt
        .get("cell")
        .or_else(|| receipt.get("check"))
        .cloned()
        .unwrap_or(Value::Null);
    let n_val = receipt.get("n").cloned().unwrap_or(Value::Null);
    let receipt_path = receipt.get("_path").cloned().unwrap_or_else(|| {
        Value::from(format!(
            "receipts/{}/{}.json",
            py_str(&cell_val),
            py_str(&n_val)
        ))
    });
    let utc = receipt.get("ended").cloned().unwrap_or(Value::Null);
    let source_commit = receipt.get("source_commit").cloned().unwrap_or(Value::Null);
    let harness_commit = receipt
        .get("harness_commit")
        .cloned()
        .unwrap_or(Value::Null);
    let imported = Value::Bool(opt_truthy(receipt.get("imported")));

    let mut entries = Vec::new();
    for (extra_flag, key) in [(false, "items"), (true, "extra_items")] {
        let Some(Value::Array(bucket)) = receipt.get(key) else {
            continue;
        };
        for item in bucket {
            let Some(map) = item.as_object() else {
                continue;
            };
            let axes = match map.get("axes") {
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => Value::Object(Obj::new()),
            };
            let extra = extra_flag || opt_truthy(map.get("extra"));
            entries.push(Value::Object(obj([
                ("utc", utc.clone()),
                ("cell", cell_val.clone()),
                ("n", n_val.clone()),
                ("receipt", receipt_path.clone()),
                ("source_commit", source_commit.clone()),
                ("harness_commit", harness_commit.clone()),
                ("imported", imported.clone()),
                ("arm", map.get("arm").cloned().unwrap_or(Value::Null)),
                ("item", map.get("item").cloned().unwrap_or(Value::Null)),
                ("axes", axes),
                (
                    "item_key_sha256",
                    map.get("item_key_sha256").cloned().unwrap_or(Value::Null),
                ),
                (
                    "disposition",
                    map.get("disposition").cloned().unwrap_or(Value::Null),
                ),
                ("result", map.get("result").cloned().unwrap_or(Value::Null)),
                (
                    "accepted",
                    map.get("accepted").cloned().unwrap_or(Value::Null),
                ),
                ("extra", Value::Bool(extra)),
            ])));
        }
    }
    entries
}

fn rebuild_receipts_index(camp: &Campaign) -> Res<Obj> {
    let receipts = all_verify_receipts(camp)?;
    let mut lines = String::new();
    let mut count = 0usize;
    for receipt in &receipts {
        for entry in index_entries_for_receipt(receipt) {
            let line = encode(&sorted_compact(&entry))?;
            lines.push_str(&line);
            lines.push('\n');
            count += 1;
        }
    }
    let path = camp.dir.join("receipts-index.jsonl");
    let temp = camp.dir.join("receipts-index.jsonl.tmp");
    fs::write(&temp, lines).map_err(|e| PmError::os(&e))?;
    fs::rename(&temp, &path).map_err(|e| PmError::os(&e))?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("index", Value::from("receipts-index.jsonl")),
        ("entries", Value::from(count)),
        ("receipts", Value::from(receipts.len())),
    ]))
}

fn append_receipts_index(camp: &Campaign, receipt: &Obj) -> Res<()> {
    let path = camp.dir.join("receipts-index.jsonl");
    if !path.is_file() {
        rebuild_receipts_index(camp)?;
        return Ok(());
    }
    let entries = index_entries_for_receipt(receipt);
    if entries.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&path)
        .map_err(|e| PmError::os(&e))?;
    for entry in entries {
        let line = encode(&sorted_compact(&entry))?;
        writeln!(file, "{line}").map_err(|e| PmError::os(&e))?;
    }
    Ok(())
}

fn next_numbered(folder: &Path, dirs: bool) -> Res<i64> {
    if !folder.is_dir() {
        return Ok(1);
    }
    let mut max_n = 0i64;
    for entry in fs::read_dir(folder).map_err(|e| PmError::os(&e))? {
        let entry = entry.map_err(|e| PmError::os(&e))?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if dirs {
            if path.is_dir() && is_digits(&name) {
                if let Ok(n) = name.parse::<i64>() {
                    max_n = max_n.max(n);
                }
            }
        } else if path.is_file() {
            if let Some(stem) = name.strip_suffix(".json") {
                if is_digits(stem) {
                    if let Ok(n) = stem.parse::<i64>() {
                        max_n = max_n.max(n);
                    }
                }
            }
        }
    }
    Ok(max_n + 1)
}

// -- verify plan

pub struct VerifyPlanOptions<'a> {
    pub full: bool,
    pub reason: Option<&'a str>,
    pub overlay_ref: Option<&'a str>,
    pub source_commit: Option<&'a str>,
    pub harness_commit: Option<&'a str>,
}

pub fn create_verify_plan(
    camp: &mut Campaign,
    cell_name: &str,
    opts: VerifyPlanOptions<'_>,
) -> Res<Obj> {
    if opts.full && opts.reason.is_none_or(|r| strip(r).is_empty()) {
        return Err(PmError::usage("verify plan --full needs --reason"));
    }
    let _guard = camp.lock(None)?;
    let cell = camp.cell(cell_name)?;
    if !is_verify_eligible(camp, &cell) {
        return Err(PmError::refused(
            "cell-not-verify",
            vec![
                ("cell", Value::from(cell_name)),
                ("type", cell.get("type").cloned().unwrap_or(Value::Null)),
            ],
        ));
    }
    let plan_cfg = match cell.get("run").and_then(Value::as_object) {
        Some(run_map) => match run_map.get("plan").and_then(Value::as_object) {
            Some(plan_map) => plan_map.clone(),
            None => {
                return Err(PmError::usage(format!(
                    "cell {} has no run.plan declaration",
                    repr_str(cell_name)
                )))
            }
        },
        None => {
            return Err(PmError::usage(format!(
                "cell {} has no run.plan declaration",
                repr_str(cell_name)
            )))
        }
    };

    let src_rev = opts
        .source_commit
        .map(str::to_string)
        .or_else(|| {
            plan_cfg
                .get("source_commit")
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
        })
        .unwrap_or_else(|| "HEAD".to_string());
    let src_commit = resolve_commit(&camp.root, &src_rev)?;

    let hrn_rev = opts
        .harness_commit
        .map(str::to_string)
        .or_else(|| {
            plan_cfg
                .get("harness_commit")
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
        })
        .unwrap_or_else(|| src_commit.clone());
    let hrn_commit = resolve_commit(&camp.root, &hrn_rev)?;

    let catalog_ref = plan_cfg
        .get("catalog")
        .filter(|v| opt_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_default();
    let catalog_items = load_catalog(&camp.root, &hrn_commit, &catalog_ref)?;
    let (selected_items, filter_keys) = filter_catalog_items(&catalog_items, &plan_cfg)?;
    let arms = plan_arms(&plan_cfg)?;

    let mut common_axes = Obj::new();
    if let Some(Value::Object(raw_common)) = plan_cfg.get("common_axes") {
        for (k, v) in raw_common {
            if !filter_keys.contains(k) {
                common_axes.insert(k.clone(), v.clone());
            }
        }
    }
    let ignore_fields = normalize_ignore_fields(plan_cfg.get("overlay_ignore_fields"));
    let pass_equiv: HashSet<String> = plan_cfg
        .get("pass_equivalents")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let plan_flaky: HashSet<String> = plan_cfg
        .get("flaky")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();

    let eff_overlay_ref = opts.overlay_ref.map(str::to_string).or_else(|| {
        plan_cfg
            .get("overlay_ref")
            .filter(|v| !v.is_null())
            .map(py_str)
    });
    let mut curr_overlay_path: Option<PathBuf> = None;
    let mut curr_overlay_oids: Option<BTreeMap<String, String>> = None;
    let mut curr_overlay_norm: Option<BTreeMap<String, Vec<u8>>> = None;
    let mut plan_overlay_record: Value = Value::Null;
    if let Some(ov_ref) = eff_overlay_ref.as_deref() {
        let ov_path = resolve_overlay_path(ov_ref, &camp.root)?;
        let snap = overlay_snapshot(&ov_path, &ignore_fields)?;
        plan_overlay_record = Value::Object(obj([
            ("ref", Value::from(crate::jsonio::path_text(&ov_path))),
            ("files", oid_map_to_value(&snap.oids)),
        ]));
        curr_overlay_path = Some(ov_path);
        curr_overlay_oids = Some(snap.oids);
        curr_overlay_norm = Some(snap.norm);
    }

    let prior_receipts = all_verify_receipts(camp)?;
    let mut diff_cache: HashMap<(String, String, Option<String>), DiffChanges> = HashMap::new();
    let mut cov_cache: HashMap<String, Value> = HashMap::new();
    let mut rows: Vec<Obj> = Vec::new();
    let (mut c_run, mut c_flaky, mut c_reused, mut c_inherited_fail) = (0i64, 0i64, 0i64, 0i64);

    for arm_entry in &arms {
        let arm_id = py_str(&arm_entry["arm"]);
        let mut merged_axes = common_axes.clone();
        if let Some(Value::Object(arm_axes)) = arm_entry.get("axes") {
            for (k, v) in arm_axes {
                merged_axes.insert(k.clone(), v.clone());
            }
        }
        for catalog_item in &selected_items {
            let item_id = py_str(&catalog_item["id"]);
            let (_key_obj, item_key_sha) =
                build_item_key(camp, &hrn_commit, catalog_item, &merged_axes, &plan_cfg)?;
            let accepted = match_accepted(&plan_cfg, &item_id, &merged_axes).unwrap_or(Value::Null);
            let is_flaky = catalog_item.get("flaky") == Some(&Value::Bool(true))
                || plan_flaky.contains(&item_id)
                || plan_flaky.contains(&format!("{arm_id}:{item_id}"));

            let prior = latest_prior_item(camp, &arm_id, &item_id, &item_key_sha, &prior_receipts)?;
            let mut prior_receipt_path = Value::Null;
            let mut prior_result = Value::Null;
            let mut prior_error: Option<String> = None;
            let mut origin_receipt = Value::Null;
            let mut origin_source_commit = Value::Null;
            let mut origin_coverage = Value::Null;
            let mut origin_overlay = Value::Null;

            if let Some((p_rec, p_item)) = prior {
                prior_receipt_path = p_rec.get("_path").cloned().unwrap_or(Value::Null);
                prior_result = p_item.get("result").cloned().unwrap_or(Value::Null);
                prior_error = p_item
                    .get("error")
                    .filter(|v| opt_truthy(Some(v)))
                    .map(py_str);
                origin_receipt = p_item
                    .get("origin_receipt")
                    .filter(|v| opt_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| prior_receipt_path.clone());
                origin_source_commit = p_item
                    .get("origin_source_commit")
                    .filter(|v| opt_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| p_rec.get("source_commit").cloned().unwrap_or(Value::Null));
                origin_coverage = if p_item.contains_key("origin_coverage") {
                    p_item["origin_coverage"].clone()
                } else {
                    p_rec
                        .get("coverage_sidecar")
                        .cloned()
                        .unwrap_or(Value::Null)
                };
                origin_overlay = if p_item.contains_key("origin_overlay") {
                    p_item["origin_overlay"].clone()
                } else {
                    p_rec.get("overlay").cloned().unwrap_or(Value::Null)
                };
            }

            let prior_res_str = prior_result.as_str();
            let (disposition, why): (&str, Vec<String>) = if opts.full {
                (
                    "run",
                    vec![format!("forced-full: {}", opts.reason.unwrap_or(""))],
                )
            } else if is_flaky {
                ("flaky-run", vec!["flaky-marked".to_string()])
            } else if prior.is_none() {
                ("run", vec!["no-prior-result".to_string()])
            } else if prior_res_str == Some("ERROR")
                || (prior_res_str != Some("PASS")
                    && prior_res_str != Some("FAIL")
                    && !prior_res_str.is_some_and(|r| pass_equiv.contains(r)))
            {
                let msg = match prior_error {
                    Some(tag) => format!("prior-error: {tag}"),
                    None => "prior-error".to_string(),
                };
                ("run", vec![msg])
            } else {
                let overlay_diff = if curr_overlay_path.is_some() {
                    compare_overlays(
                        curr_overlay_path.as_deref(),
                        curr_overlay_norm.as_ref(),
                        curr_overlay_oids.as_ref(),
                        if origin_overlay.is_null() {
                            None
                        } else {
                            Some(&origin_overlay)
                        },
                        &ignore_fields,
                    )?
                } else {
                    Vec::new()
                };
                if !overlay_diff.is_empty() {
                    (
                        "run",
                        overlay_diff
                            .into_iter()
                            .take(3)
                            .map(|p| format!("overlay-changed: {p}"))
                            .collect(),
                    )
                } else {
                    let prev_src = origin_source_commit.as_str().unwrap_or("");
                    let ctx = ChangeContext {
                        prev_commit: prev_src,
                        curr_commit: &src_commit,
                        catalog_item,
                        plan_cfg: &plan_cfg,
                        arm: &arm_id,
                        origin_coverage: origin_coverage.as_str(),
                    };
                    let (changed, change_why) =
                        evaluate_code_change(camp, &ctx, &mut diff_cache, &mut cov_cache)?;
                    if changed {
                        ("run", change_why.into_iter().take(3).collect())
                    } else if prior_res_str == Some("PASS")
                        || prior_res_str.is_some_and(|r| pass_equiv.contains(r))
                    {
                        (
                            "reused",
                            vec![format!("reused-from: {}", py_str(&origin_receipt))],
                        )
                    } else {
                        (
                            "inherited-fail",
                            vec![format!("inherited-fail-from: {}", py_str(&origin_receipt))],
                        )
                    }
                }
            };

            match disposition {
                "run" => c_run += 1,
                "flaky-run" => c_flaky += 1,
                "reused" => c_reused += 1,
                "inherited-fail" => c_inherited_fail += 1,
                _ => {}
            }
            let why_vals: Vec<Value> = why.into_iter().take(3).map(Value::from).collect();
            rows.push(obj([
                ("arm", Value::from(arm_id.as_str())),
                ("item", Value::from(item_id.as_str())),
                ("axes", Value::Object(merged_axes.clone())),
                ("item_key_sha256", Value::from(item_key_sha)),
                ("disposition", Value::from(disposition)),
                ("why", Value::Array(why_vals)),
                ("accepted", accepted),
                ("prior_receipt", prior_receipt_path),
                ("prior_result", prior_result),
                ("origin_receipt", origin_receipt),
                ("origin_source_commit", origin_source_commit),
                ("origin_coverage", origin_coverage),
                ("origin_overlay", origin_overlay),
            ]));
        }
    }

    let to_run = c_run + c_flaky;
    let reused_all = to_run == 0;
    let counts_summary = Value::Object(obj([
        ("run", Value::from(c_run)),
        ("flaky-run", Value::from(c_flaky)),
        ("reused", Value::from(c_reused)),
        ("inherited-fail", Value::from(c_inherited_fail)),
        ("total", Value::from(rows.len())),
        ("to_run", Value::from(to_run)),
    ]));
    let plan_n = next_numbered(&camp.dir.join("plans").join(cell_name), true)?;
    let plan_dir = camp
        .dir
        .join("plans")
        .join(cell_name)
        .join(plan_n.to_string());
    let plan_rel = format!("plans/{cell_name}/{plan_n}/plan.json");

    let mut pass_equiv_sorted: Vec<String> = pass_equiv.into_iter().collect();
    pass_equiv_sorted.sort();
    let rows_val = Value::Array(rows.iter().cloned().map(Value::Object).collect());
    let arms_val = Value::Array(arms.iter().cloned().map(Value::Object).collect());

    let plan_doc = Value::Object(obj([
        ("schema_version", Value::from(SCHEMA)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(plan_n)),
        ("created", Value::from(stamp_now()?)),
        ("source_commit", Value::from(src_commit.as_str())),
        ("harness_commit", Value::from(hrn_commit.as_str())),
        ("full", Value::Bool(opts.full)),
        (
            "reason",
            if opts.full {
                opts.reason.map_or(Value::Null, Value::from)
            } else {
                Value::Null
            },
        ),
        (
            "deps_root",
            plan_cfg.get("deps_root").cloned().unwrap_or(Value::Null),
        ),
        ("overlay", plan_overlay_record),
        (
            "overlay_ignore_fields",
            ignore_fields_to_value(&ignore_fields),
        ),
        (
            "pass_equivalents",
            Value::Array(pass_equiv_sorted.into_iter().map(Value::from).collect()),
        ),
        ("arms", arms_val),
        ("items", rows_val.clone()),
        ("counts", counts_summary.clone()),
        ("reused_all", Value::Bool(reused_all)),
    ]));
    write_json(&plan_dir.join("plan.json"), &plan_doc)?;

    let mut arm_files = Obj::new();
    for arm_entry in &arms {
        let arm_id = py_str(&arm_entry["arm"]);
        let arm_run: Vec<Value> = rows
            .iter()
            .filter(|r| {
                eq_str(r.get("arm"), &arm_id)
                    && (eq_str(r.get("disposition"), "run")
                        || eq_str(r.get("disposition"), "flaky-run"))
            })
            .map(|r| {
                Value::Object(obj([
                    ("id", r["item"].clone()),
                    ("axes", r["axes"].clone()),
                    ("disposition", r["disposition"].clone()),
                    ("item_key_sha256", r["item_key_sha256"].clone()),
                ]))
            })
            .collect();
        let arm_rel = format!("plans/{cell_name}/{plan_n}/{arm_id}.items.json");
        let arm_doc = Value::Object(obj([
            ("schema_version", Value::from(SCHEMA)),
            ("cell", Value::from(cell_name)),
            ("plan", Value::from(plan_n)),
            ("arm", Value::from(arm_id.as_str())),
            ("source_commit", Value::from(src_commit.as_str())),
            ("harness_commit", Value::from(hrn_commit.as_str())),
            ("items", Value::Array(arm_run)),
        ]));
        write_json(&plan_dir.join(format!("{arm_id}.items.json")), &arm_doc)?;
        arm_files.insert(arm_id, Value::from(arm_rel));
    }

    camp.emit(
        "verify-plan",
        vec![
            ("cell", Value::from(cell_name)),
            ("n", Value::from(plan_n)),
            ("source_commit", Value::from(src_commit.as_str())),
            ("harness_commit", Value::from(hrn_commit.as_str())),
            ("to_run", Value::from(to_run)),
            ("reused_all", Value::Bool(reused_all)),
            ("plan", Value::from(plan_rel.as_str())),
        ],
    )?;

    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(plan_n)),
        ("plan", Value::from(plan_rel)),
        ("arm_files", Value::Object(arm_files)),
        ("source_commit", Value::from(src_commit)),
        ("harness_commit", Value::from(hrn_commit)),
        ("counts", counts_summary),
        ("reused_all", Value::Bool(reused_all)),
        ("items", rows_val),
    ]))
}

pub fn cmd_verify_plan(camp: &mut Campaign, args: &Args) -> Out {
    create_verify_plan(
        camp,
        args.pos(0),
        VerifyPlanOptions {
            full: args.flag("--full"),
            reason: args.opt("--reason"),
            overlay_ref: args.opt("--overlay-ref"),
            source_commit: args.opt("--source-commit"),
            harness_commit: args.opt("--harness-commit"),
        },
    )
}

// -- arm result loaders

fn load_arm_items_file(
    out_root: &Path,
    arm_id: &str,
    single_arm: bool,
) -> Res<(Option<Vec<Obj>>, Obj)> {
    let mut candidates = vec![out_root.join(arm_id).join("items.json")];
    if single_arm {
        candidates.push(out_root.join("items.json"));
    }
    let Some(target) = candidates.into_iter().find(|p| p.is_file()) else {
        return Ok((None, Obj::new()));
    };
    let raw = read_json(&target, None)?;
    let env = match &raw {
        Value::Object(m) => match m.get("env") {
            Some(Value::Object(e)) => e.clone(),
            _ => Obj::new(),
        },
        _ => Obj::new(),
    };
    let entries = match raw {
        Value::Object(mut m) => m.shift_remove("items").unwrap_or(Value::Null),
        other => other,
    };
    let Value::Array(entries) = entries else {
        return Err(PmError::usage(format!(
            "{}: expected list or object with 'items' list",
            target.display()
        )));
    };
    let mut parsed = Vec::with_capacity(entries.len());
    for entry in entries {
        let Value::Object(map) = entry else {
            return Err(PmError::usage(format!(
                "{}: each item result must be a JSON object",
                target.display()
            )));
        };
        let ident = map
            .get("item")
            .filter(|v| opt_truthy(Some(v)))
            .or_else(|| map.get("id").filter(|v| opt_truthy(Some(v))));
        let Some(Value::String(ident_str)) = ident else {
            return Err(PmError::usage(format!(
                "{}: each item result needs 'item' or 'id'",
                target.display()
            )));
        };
        if strip(ident_str).is_empty() {
            return Err(PmError::usage(format!(
                "{}: each item result needs 'item' or 'id'",
                target.display()
            )));
        }
        let valid_res = matches!(map.get("result"), Some(Value::String(r)) if !strip(r).is_empty());
        if !valid_res {
            return Err(PmError::usage(format!(
                "{}: item {} needs a string 'result'",
                target.display(),
                repr_str(ident_str)
            )));
        }
        let mut norm = obj([("item", Value::from(ident_str.as_str()))]);
        for (k, v) in map {
            if k != "item" && k != "id" {
                norm.insert(k, v);
            }
        }
        parsed.push(norm);
    }
    Ok((Some(parsed), env))
}

fn load_arm_coverage_file(
    out_root: &Path,
    arm_id: &str,
    single_arm: bool,
) -> Res<HashMap<String, Obj>> {
    let mut candidates = vec![out_root.join(arm_id).join("coverage.json")];
    if single_arm {
        candidates.push(out_root.join("coverage.json"));
    }
    let Some(target) = candidates.into_iter().find(|p| p.is_file()) else {
        return Ok(HashMap::new());
    };
    let raw = read_json(&target, None)?;
    let Value::Object(raw_map) = raw else {
        return Err(PmError::usage(format!(
            "{}: coverage.json must be a JSON object",
            target.display()
        )));
    };
    let source = if let Some(items) = raw_map.get("items") {
        items.clone()
    } else {
        Value::Object(raw_map)
    };
    let mut out = HashMap::new();
    let compress_entry = |entry: &Obj| -> Obj {
        let status = entry
            .get("status")
            .filter(|v| opt_truthy(Some(v)))
            .map(py_str)
            .unwrap_or_else(|| "complete".to_string());
        let mut files = Obj::new();
        if let Some(Value::Object(files_raw)) = entry.get("files") {
            for (k, v) in files_raw {
                files.insert(normalize_rel_path(k), Value::Array(compress_lines(v)));
            }
        }
        obj([
            ("status", Value::from(status)),
            ("files", Value::Object(files)),
        ])
    };
    match source {
        Value::Object(map) => {
            for (item_id, entry) in map {
                if let Value::Object(entry_map) = entry {
                    out.insert(item_id, compress_entry(&entry_map));
                }
            }
        }
        Value::Array(list) => {
            for entry in list {
                let Value::Object(entry_map) = entry else {
                    continue;
                };
                let ident = entry_map
                    .get("item")
                    .filter(|v| opt_truthy(Some(v)))
                    .or_else(|| entry_map.get("id").filter(|v| opt_truthy(Some(v))));
                if let Some(Value::String(ident_str)) = ident {
                    if !strip(ident_str).is_empty() {
                        out.insert(ident_str.clone(), compress_entry(&entry_map));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(out)
}

fn load_arm_summary_file(out_root: &Path, arm_id: &str, single_arm: bool) -> Res<Obj> {
    let mut candidates = vec![out_root.join(arm_id).join("summary.json")];
    if single_arm {
        candidates.push(out_root.join("summary.json"));
    }
    let Some(target) = candidates.into_iter().find(|p| p.is_file()) else {
        return Ok(Obj::new());
    };
    let raw = read_json(&target, None)?;
    Ok(match raw {
        Value::Object(m) => m,
        _ => Obj::new(),
    })
}

// -- verify close

pub struct VerifyCloseOptions<'a> {
    pub out: Option<&'a str>,
    pub reference: &'a str,
    pub plan_n: Option<i64>,
    pub manifest: Option<&'a str>,
    pub manifest_root: Option<&'a str>,
    pub stats: Option<&'a str>,
    pub allow_extra: bool,
}

pub fn close_verify_run(
    camp: &mut Campaign,
    cell_name: &str,
    opts: VerifyCloseOptions<'_>,
) -> Res<Obj> {
    if strip(opts.reference).is_empty() {
        return Err(PmError::usage("verify close needs a non-empty --ref"));
    }
    let _guard = camp.lock(None)?;
    camp.cell(cell_name)?;
    let plans_root = camp.dir.join("plans").join(cell_name);
    let plan_n = match opts.plan_n {
        Some(n) => n,
        None => {
            let mut max_n: Option<i64> = None;
            if plans_root.is_dir() {
                for entry in fs::read_dir(&plans_root).map_err(|e| PmError::os(&e))? {
                    let entry = entry.map_err(|e| PmError::os(&e))?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if entry.path().is_dir() && is_digits(&name) {
                        if let Ok(n) = name.parse::<i64>() {
                            max_n = Some(max_n.map_or(n, |cur| cur.max(n)));
                        }
                    }
                }
            }
            match max_n {
                Some(n) => n,
                None => {
                    return Err(PmError::refused(
                        "no-verify-plan",
                        vec![("cell", Value::from(cell_name))],
                    ))
                }
            }
        }
    };

    let plan_rel = format!("plans/{cell_name}/{plan_n}/plan.json");
    let plan_path = camp.dir.join(&plan_rel);
    if !plan_path.is_file() {
        return Err(PmError::usage(format!(
            "{}: plan file missing",
            plan_path.display()
        )));
    }
    let plan_val = read_json(&plan_path, None)?;
    let Value::Object(plan_doc) = plan_val else {
        return Err(PmError::usage(format!(
            "{}: malformed plan file",
            plan_path.display()
        )));
    };
    let Some(Value::Array(plan_rows)) = plan_doc.get("items") else {
        return Err(PmError::usage(format!(
            "{}: malformed plan file",
            plan_path.display()
        )));
    };

    if let Some(m_str) = opts.manifest {
        let m_path = normalise(&crate::jsonio::os_text(m_str));
        let m_root = match opts.manifest_root {
            Some(r) => normalise(&crate::jsonio::os_text(r)),
            None => match opts.out {
                Some(o) => normalise(&crate::jsonio::os_text(o)),
                None => m_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| PathBuf::from(".")),
            },
        };
        let mismatches = verify_manifest(&m_path, &m_root)?;
        if !mismatches.is_empty() {
            return Err(PmError::refused(
                "manifest-mismatch",
                vec![("mismatches", Value::Array(mismatches))],
            ));
        }
    }

    let stats_data = match opts.stats {
        Some(s) => read_json(&normalise(&crate::jsonio::os_text(s)), None)?,
        None => Value::Null,
    };
    let reused_all = opt_truthy(plan_doc.get("reused_all"));
    let out_root: Option<PathBuf> = match opts.out {
        Some(o) => {
            let p = normalise(&crate::jsonio::os_text(o));
            if !p.is_dir() {
                return Err(PmError::usage(format!(
                    "{}: --out directory missing",
                    p.display()
                )));
            }
            Some(p)
        }
        None if reused_all => None,
        None => {
            return Err(PmError::usage(
                "verify close needs --out unless plan.reused_all is true",
            ))
        }
    };

    let arms: Vec<Obj> = match plan_doc.get("arms").and_then(Value::as_array) {
        Some(arr) if !arr.is_empty() => arr.iter().filter_map(|v| v.as_object().cloned()).collect(),
        _ => vec![obj([
            ("arm", Value::from("default")),
            ("axes", Value::Object(Obj::new())),
        ])],
    };
    let single_arm = arms.len() == 1;
    let ignore_fields = normalize_ignore_fields(plan_doc.get("overlay_ignore_fields"));
    let pass_equiv: HashSet<String> = plan_doc
        .get("pass_equivalents")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let plan_overlay = plan_doc.get("overlay").filter(|v| !v.is_null()).cloned();

    let number = next_numbered(&camp.dir.join("receipts").join(cell_name), false)?;
    let receipt_rel = format!("receipts/{cell_name}/{number}.json");
    let cov_rel = format!("receipts/{cell_name}/{number}.coverage.json");

    let mut rows_by_arm: HashMap<String, Vec<&Obj>> = HashMap::new();
    for a in &arms {
        rows_by_arm.insert(py_str(need(a, "arm")?), Vec::new());
    }
    for row in plan_rows {
        if let Some(map) = row.as_object() {
            rows_by_arm
                .entry(py_str(need(map, "arm")?))
                .or_default()
                .push(map);
        }
    }

    let mut arm_observed: HashMap<String, HashMap<String, Obj>> = HashMap::new();
    let mut arm_coverage: HashMap<String, HashMap<String, Obj>> = HashMap::new();
    let mut arm_env = Obj::new();
    let mut arm_overlay_rec: HashMap<String, Value> = HashMap::new();
    let mut arm_overlay_oids: HashMap<String, BTreeMap<String, String>> = HashMap::new();
    let mut arm_overlay_norm: HashMap<String, BTreeMap<String, Vec<u8>>> = HashMap::new();
    let mut arm_overlay_path: HashMap<String, PathBuf> = HashMap::new();
    let mut unexpected: Vec<Value> = Vec::new();
    let mut extra_items: Vec<Obj> = Vec::new();

    for arm_entry in &arms {
        let arm_id = py_str(need(arm_entry, "arm")?);
        let mut expected_run: HashSet<String> = HashSet::new();
        if let Some(rows) = rows_by_arm.get(&arm_id) {
            for r in rows {
                let disp = need(r, "disposition")?;
                if eq_str(Some(disp), "run") || eq_str(Some(disp), "flaky-run") {
                    expected_run.insert(py_str(need(r, "item")?));
                }
            }
        }
        let mut observed_map = HashMap::new();
        if let Some(root_dir) = out_root.as_deref() {
            let (loaded_items, items_env) = load_arm_items_file(root_dir, &arm_id, single_arm)?;
            if loaded_items.is_none() && !expected_run.is_empty() {
                return Err(PmError::usage(format!(
                    "missing items.json for arm {} under {}",
                    repr_str(&arm_id),
                    root_dir.display()
                )));
            }
            let summary = load_arm_summary_file(root_dir, &arm_id, single_arm)?;
            let mut merged_env = match summary.get("env") {
                Some(Value::Object(m)) => m.clone(),
                _ => Obj::new(),
            };
            for (k, v) in items_env {
                merged_env.insert(k, v);
            }
            if !merged_env.is_empty() {
                arm_env.insert(arm_id.clone(), Value::Object(merged_env));
            }
            arm_coverage.insert(
                arm_id.clone(),
                load_arm_coverage_file(root_dir, &arm_id, single_arm)?,
            );
            if let Some(ov_path) = find_arm_overlay(root_dir, &arm_id, single_arm) {
                let snap = overlay_snapshot(&ov_path, &ignore_fields)?;
                arm_overlay_rec.insert(
                    arm_id.clone(),
                    Value::Object(obj([
                        ("ref", Value::from(crate::jsonio::path_text(&ov_path))),
                        ("files", oid_map_to_value(&snap.oids)),
                    ])),
                );
                arm_overlay_oids.insert(arm_id.clone(), snap.oids);
                arm_overlay_norm.insert(arm_id.clone(), snap.norm);
                arm_overlay_path.insert(arm_id.clone(), ov_path);
            }
            for obs in loaded_items.unwrap_or_default() {
                let item_id = py_str(need(&obs, "item")?);
                if !expected_run.contains(&item_id) {
                    let obs_result = need(&obs, "result")?;
                    unexpected.push(json!({
                        "arm": arm_id,
                        "item": item_id,
                        "result": obs_result,
                    }));
                    if opts.allow_extra {
                        extra_items.push(obj([
                            ("arm", Value::from(arm_id.as_str())),
                            ("item", Value::from(item_id.as_str())),
                            (
                                "axes",
                                arm_entry
                                    .get("axes")
                                    .cloned()
                                    .unwrap_or_else(|| Value::Object(Obj::new())),
                            ),
                            ("item_key_sha256", Value::Null),
                            ("disposition", Value::from("extra")),
                            ("result", obs_result.clone()),
                            ("reusable", Value::Bool(false)),
                            ("extra", Value::Bool(true)),
                            ("accepted", Value::Null),
                            ("detail", obs.get("detail").cloned().unwrap_or(Value::Null)),
                            ("error", obs.get("error").cloned().unwrap_or(Value::Null)),
                        ]));
                    }
                } else {
                    observed_map.insert(item_id, obs);
                }
            }
        }
        arm_observed.insert(arm_id, observed_map);
    }

    if !unexpected.is_empty() && !opts.allow_extra {
        return Err(PmError::refused(
            "unexpected-items",
            vec![
                ("cell", Value::from(cell_name)),
                ("items", Value::Array(unexpected)),
            ],
        ));
    }

    let mut receipt_items: Vec<Obj> = Vec::new();
    let mut cov_sidecar_items = Obj::new();
    let (mut cnt_pass, mut cnt_fail, mut cnt_error, mut cnt_equiv) = (0i64, 0i64, 0i64, 0i64);
    let plan_src_commit = plan_doc
        .get("source_commit")
        .cloned()
        .unwrap_or(Value::Null);
    let plan_hrn_commit = plan_doc
        .get("harness_commit")
        .cloned()
        .unwrap_or(Value::Null);

    for row_val in plan_rows {
        let Some(row) = row_val.as_object() else {
            continue;
        };
        let arm_id = py_str(need(row, "arm")?);
        let item_id = py_str(need(row, "item")?);
        let disp = py_str(need(row, "disposition")?);
        let item_rec = if disp == "run" || disp == "flaky-run" {
            let obs = arm_observed.get(&arm_id).and_then(|m| m.get(&item_id));
            let eff_overlay = plan_overlay
                .clone()
                .or_else(|| arm_overlay_rec.get(&arm_id).cloned())
                .unwrap_or(Value::Null);
            match obs {
                None => obj([
                    ("arm", Value::from(arm_id.as_str())),
                    ("item", Value::from(item_id.as_str())),
                    ("axes", need(row, "axes")?.clone()),
                    ("item_key_sha256", need(row, "item_key_sha256")?.clone()),
                    ("disposition", Value::from(disp.as_str())),
                    ("why", need(row, "why")?.clone()),
                    ("result", Value::from("ERROR")),
                    ("error", Value::from("missing-from-output")),
                    (
                        "accepted",
                        row.get("accepted").cloned().unwrap_or(Value::Null),
                    ),
                    ("reusable", Value::Bool(false)),
                    ("extra", Value::Bool(false)),
                    ("origin_receipt", Value::from(receipt_rel.as_str())),
                    ("origin_source_commit", plan_src_commit.clone()),
                    ("origin_coverage", Value::Null),
                    ("origin_overlay", eff_overlay),
                ]),
                Some(obs) => {
                    let cov_info = arm_coverage.get(&arm_id).and_then(|m| m.get(&item_id));
                    let mut item_cov_ref = Value::Null;
                    let mut cov_status = "none".to_string();
                    if let Some(info) = cov_info {
                        cov_status = py_str(need(info, "status")?);
                        cov_sidecar_items.insert(
                            format!("{arm_id}::{item_id}"),
                            Value::Object(obj([
                                ("arm", Value::from(arm_id.as_str())),
                                ("item", Value::from(item_id.as_str())),
                                ("status", Value::from(cov_status.as_str())),
                                ("files", need(info, "files")?.clone()),
                            ])),
                        );
                        item_cov_ref = Value::from(cov_rel.as_str());
                    }
                    obj([
                        ("arm", Value::from(arm_id.as_str())),
                        ("item", Value::from(item_id.as_str())),
                        ("axes", need(row, "axes")?.clone()),
                        ("item_key_sha256", need(row, "item_key_sha256")?.clone()),
                        ("disposition", Value::from(disp.as_str())),
                        ("why", need(row, "why")?.clone()),
                        ("result", need(obs, "result")?.clone()),
                        ("error", obs.get("error").cloned().unwrap_or(Value::Null)),
                        ("detail", obs.get("detail").cloned().unwrap_or(Value::Null)),
                        (
                            "seconds",
                            obs.get("seconds").cloned().unwrap_or(Value::Null),
                        ),
                        (
                            "accepted",
                            row.get("accepted").cloned().unwrap_or(Value::Null),
                        ),
                        ("reusable", Value::Bool(true)),
                        ("extra", Value::Bool(false)),
                        ("coverage_status", Value::from(cov_status)),
                        ("origin_receipt", Value::from(receipt_rel.as_str())),
                        ("origin_source_commit", plan_src_commit.clone()),
                        ("origin_coverage", item_cov_ref),
                        ("origin_overlay", eff_overlay),
                    ])
                }
            }
        } else {
            let mut res = row.get("prior_result").cloned().unwrap_or(Value::Null);
            let mut err = Value::Null;
            let mut why = row.get("why").cloned().unwrap_or_else(|| json!([]));
            if plan_overlay.is_none() && arm_overlay_rec.contains_key(&arm_id) {
                let diff_files = compare_overlays(
                    arm_overlay_path.get(&arm_id).map(PathBuf::as_path),
                    arm_overlay_norm.get(&arm_id),
                    arm_overlay_oids.get(&arm_id),
                    row.get("origin_overlay").filter(|v| !v.is_null()),
                    &ignore_fields,
                )?;
                if !diff_files.is_empty() {
                    res = Value::from("ERROR");
                    err = Value::from("overlay-mismatch");
                    why = Value::Array(
                        diff_files
                            .into_iter()
                            .take(3)
                            .map(|p| Value::from(format!("overlay-mismatch: {p}")))
                            .collect(),
                    );
                }
            }
            obj([
                ("arm", Value::from(arm_id.as_str())),
                ("item", Value::from(item_id.as_str())),
                ("axes", need(row, "axes")?.clone()),
                ("item_key_sha256", need(row, "item_key_sha256")?.clone()),
                ("disposition", Value::from(disp.as_str())),
                ("why", why),
                ("result", res),
                ("error", err),
                (
                    "accepted",
                    row.get("accepted").cloned().unwrap_or(Value::Null),
                ),
                ("reusable", Value::Bool(true)),
                ("extra", Value::Bool(false)),
                (
                    "origin_receipt",
                    row.get("origin_receipt").cloned().unwrap_or(Value::Null),
                ),
                (
                    "origin_source_commit",
                    row.get("origin_source_commit")
                        .cloned()
                        .unwrap_or(Value::Null),
                ),
                (
                    "origin_coverage",
                    row.get("origin_coverage").cloned().unwrap_or(Value::Null),
                ),
                (
                    "origin_overlay",
                    row.get("origin_overlay").cloned().unwrap_or(Value::Null),
                ),
            ])
        };

        match item_rec.get("result").and_then(Value::as_str) {
            Some("PASS") => cnt_pass += 1,
            Some("FAIL") => cnt_fail += 1,
            Some("ERROR") => cnt_error += 1,
            Some(other) if pass_equiv.contains(other) => cnt_equiv += 1,
            _ => cnt_error += 1,
        }
        receipt_items.push(item_rec);
    }

    let written_cov = if !cov_sidecar_items.is_empty() {
        write_json(
            &camp.dir.join(&cov_rel),
            &Value::Object(obj([
                ("schema_version", Value::from(SCHEMA)),
                ("cell", Value::from(cell_name)),
                ("n", Value::from(number)),
                ("items", Value::Object(cov_sidecar_items)),
            ])),
        )?;
        Value::from(cov_rel.as_str())
    } else {
        Value::Null
    };

    let result_counts = Value::Object(obj([
        ("PASS", Value::from(cnt_pass)),
        ("FAIL", Value::from(cnt_fail)),
        ("ERROR", Value::from(cnt_error)),
        ("other_pass_equiv", Value::from(cnt_equiv)),
    ]));
    let cell_result = aggregate_verify_result(&receipt_items, &extra_items, &pass_equiv);
    let ended_at = stamp_now()?;
    let receipt_overlay = match plan_overlay {
        Some(ov) => ov,
        None if !arm_overlay_rec.is_empty() => {
            let mut m = Obj::new();
            for arm_entry in &arms {
                let arm_id = py_str(need(arm_entry, "arm")?);
                if let Some(ov) = arm_overlay_rec.get(&arm_id) {
                    m.insert(arm_id, ov.clone());
                }
            }
            Value::Object(m)
        }
        None => Value::Null,
    };
    let started = plan_doc
        .get("created")
        .filter(|v| opt_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::from(ended_at.as_str()));

    let mut receipt = obj([
        ("schema_version", Value::from(SCHEMA)),
        ("kind", Value::from("verify-items")),
        ("check", Value::from(cell_name)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(number)),
        ("scope", Value::from("verify")),
        ("plan", Value::from(plan_rel.as_str())),
        ("ref", Value::from(opts.reference)),
        ("source_commit", plan_src_commit),
        ("harness_commit", plan_hrn_commit),
        ("result", Value::from(cell_result)),
        ("reusable", Value::Bool(true)),
        ("imported", Value::Bool(false)),
        ("started", started),
        ("ended", Value::from(ended_at)),
        ("executor", Value::from(camp.executor.as_str())),
        ("overlay", receipt_overlay),
        ("env", Value::Object(arm_env)),
        ("stats", stats_data),
        ("coverage_sidecar", written_cov.clone()),
        (
            "items",
            Value::Array(receipt_items.into_iter().map(Value::Object).collect()),
        ),
        (
            "extra_items",
            Value::Array(extra_items.iter().cloned().map(Value::Object).collect()),
        ),
    ]);
    write_json(
        &camp.dir.join(&receipt_rel),
        &Value::Object(receipt.clone()),
    )?;
    receipt.insert("_path".into(), Value::from(receipt_rel.as_str()));
    append_receipts_index(camp, &receipt)?;
    camp.emit(
        "verify-close",
        vec![
            ("cell", Value::from(cell_name)),
            ("n", Value::from(number)),
            ("result", Value::from(cell_result)),
            ("receipt", Value::from(receipt_rel.as_str())),
            ("plan", Value::from(plan_rel)),
            ("ref", Value::from(opts.reference)),
            ("counts", result_counts.clone()),
            ("extra_items", Value::from(extra_items.len())),
        ],
    )?;

    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(number)),
        ("result", Value::from(cell_result)),
        ("receipt", Value::from(receipt_rel)),
        ("coverage_sidecar", written_cov),
        ("counts", result_counts),
        ("extra_items", Value::from(extra_items.len())),
    ]))
}

pub fn cmd_verify_close(camp: &mut Campaign, args: &Args) -> Out {
    let plan_n = match args.opt("--plan") {
        Some(text) => Some(
            text.trim()
                .parse::<i64>()
                .map_err(|_| PmError::usage(format!("invalid --plan value: {text}")))?,
        ),
        None => None,
    };
    close_verify_run(
        camp,
        args.pos(0),
        VerifyCloseOptions {
            out: args.opt("--out"),
            reference: args.opt("--ref").unwrap_or(""),
            plan_n,
            manifest: args.opt("--manifest"),
            manifest_root: args.opt("--manifest-root"),
            stats: args.opt("--stats"),
            allow_extra: args.flag("--allow-extra"),
        },
    )
}

// -- index rebuild, history, receipts import

pub fn cmd_index_rebuild(camp: &mut Campaign, _args: &Args) -> Out {
    let _guard = camp.lock(None)?;
    rebuild_receipts_index(camp)
}

pub fn cmd_history(camp: &mut Campaign, args: &Args) -> Out {
    let item = args.opt("--item").unwrap_or("");
    if strip(item).is_empty() {
        return Err(PmError::usage("history needs a non-empty --item"));
    }
    let mut axis_filters: Obj = Obj::new();
    for raw in args.opts("--axis") {
        let Some((key, value)) = raw.split_once('=') else {
            return Err(PmError::usage(format!(
                "invalid --axis {}: expected key=value",
                repr_str(raw)
            )));
        };
        let key = strip(key);
        if key.is_empty() {
            return Err(PmError::usage(format!(
                "invalid --axis {}: empty key",
                repr_str(raw)
            )));
        }
        axis_filters.insert(key.to_string(), Value::from(value));
    }
    let cell_filter = args.opt("--cell");
    let index_path = camp.dir.join("receipts-index.jsonl");
    if !index_path.is_file() {
        let _guard = camp.lock(None)?;
        if !index_path.is_file() {
            rebuild_receipts_index(camp)?;
        }
    }
    let mut matched = Vec::new();
    for entry in read_events(&index_path)? {
        if !eq_str(entry.get("item"), item) {
            continue;
        }
        if let Some(cell) = cell_filter {
            if !eq_str(entry.get("cell"), cell) {
                continue;
            }
        }
        let axes = match entry.get("axes") {
            Some(Value::Object(m)) => m,
            _ => {
                if !axis_filters.is_empty() {
                    continue;
                }
                matched.push(entry);
                continue;
            }
        };
        let axis_ok = axis_filters.iter().all(|(k, v)| {
            let expected = v.as_str().unwrap_or("");
            let actual = axes.get(k).map_or_else(|| "None".to_string(), py_str);
            actual == expected
        });
        if !axis_ok {
            continue;
        }
        matched.push(entry);
    }
    matched.sort_by_key(|e| chrono_key(e, "utc"));
    let count = matched.len();
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("item", Value::from(item)),
        (
            "filters",
            Value::Object(obj([
                ("cell", cell_filter.map_or(Value::Null, Value::from)),
                ("axes", Value::Object(axis_filters)),
            ])),
        ),
        (
            "entries",
            Value::Array(matched.into_iter().map(Value::Object).collect()),
        ),
        ("count", Value::from(count)),
    ]))
}

pub fn cmd_receipts_import(camp: &mut Campaign, args: &Args) -> Out {
    let cell_name = args.pos(0);
    let reference = args.opt("--ref").unwrap_or("");
    if strip(reference).is_empty() {
        return Err(PmError::usage("receipts import needs a non-empty --ref"));
    }
    let out_str = args.opt("--out").unwrap_or("");
    let out_root = normalise(&crate::jsonio::os_text(out_str));
    if !out_root.is_dir() {
        return Err(PmError::usage(format!(
            "{}: --out directory missing",
            out_root.display()
        )));
    }
    let _guard = camp.lock(None)?;
    let cell = camp.cell(cell_name)?;
    if let Some(m_str) = args.opt("--manifest") {
        let m_path = normalise(&crate::jsonio::os_text(m_str));
        let m_root = match args.opt("--manifest-root") {
            Some(r) => normalise(&crate::jsonio::os_text(r)),
            None => out_root.clone(),
        };
        let mismatches = verify_manifest(&m_path, &m_root)?;
        if !mismatches.is_empty() {
            return Err(PmError::refused(
                "manifest-mismatch",
                vec![("mismatches", Value::Array(mismatches))],
            ));
        }
    }

    let plan_cfg: Option<Obj> = cell
        .get("run")
        .and_then(Value::as_object)
        .and_then(|r| r.get("plan"))
        .and_then(Value::as_object)
        .cloned();
    let src_rev = args
        .opt("--source-commit")
        .map(str::to_string)
        .or_else(|| {
            plan_cfg
                .as_ref()
                .and_then(|p| p.get("source_commit"))
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
        })
        .unwrap_or_else(|| "HEAD".to_string());
    let src_commit = resolve_commit(&camp.root, &src_rev)?;

    let hrn_rev = args
        .opt("--harness-commit")
        .map(str::to_string)
        .or_else(|| {
            plan_cfg
                .as_ref()
                .and_then(|p| p.get("harness_commit"))
                .filter(|v| opt_truthy(Some(v)))
                .map(py_str)
        })
        .unwrap_or_else(|| src_commit.clone());
    let hrn_commit = resolve_commit(&camp.root, &hrn_rev)?;

    let ignore_fields = plan_cfg
        .as_ref()
        .map(|p| normalize_ignore_fields(p.get("overlay_ignore_fields")))
        .unwrap_or_default();
    let pass_equiv: HashSet<String> = plan_cfg
        .as_ref()
        .and_then(|p| p.get("pass_equivalents"))
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let arms = match plan_cfg.as_ref() {
        Some(p) => plan_arms(p)?,
        None => vec![obj([
            ("arm", Value::from("default")),
            ("axes", Value::Object(Obj::new())),
        ])],
    };
    let single_arm = arms.len() == 1;

    let mut catalog_by_id: HashMap<String, Obj> = HashMap::new();
    let mut common_axes = Obj::new();
    if let Some(p) = plan_cfg.as_ref() {
        if let Some(cat_ref) = p.get("catalog").filter(|v| opt_truthy(Some(v))).map(py_str) {
            let cat_items = load_catalog(&camp.root, &hrn_commit, &cat_ref)?;
            let (selected, filter_keys) = filter_catalog_items(&cat_items, p)?;
            for it in selected {
                catalog_by_id.insert(py_str(&it["id"]), it);
            }
            for it in cat_items {
                catalog_by_id.entry(py_str(&it["id"])).or_insert(it);
            }
            if let Some(Value::Object(raw_common)) = p.get("common_axes") {
                for (k, v) in raw_common {
                    if !filter_keys.contains(k) {
                        common_axes.insert(k.clone(), v.clone());
                    }
                }
            }
        }
    }

    let number = next_numbered(&camp.dir.join("receipts").join(cell_name), false)?;
    let receipt_rel = format!("receipts/{cell_name}/{number}.json");
    let mut imported_items: Vec<Obj> = Vec::new();
    let mut arm_env = Obj::new();
    let mut arm_overlay_rec = Obj::new();

    for arm_entry in &arms {
        let arm_id = py_str(&arm_entry["arm"]);
        let mut merged_axes = common_axes.clone();
        if let Some(Value::Object(arm_axes)) = arm_entry.get("axes") {
            for (k, v) in arm_axes {
                merged_axes.insert(k.clone(), v.clone());
            }
        }
        let (loaded, items_env) = load_arm_items_file(&out_root, &arm_id, single_arm)?;
        let summary = load_arm_summary_file(&out_root, &arm_id, single_arm)?;
        let mut merged_env = match summary.get("env") {
            Some(Value::Object(m)) => m.clone(),
            _ => Obj::new(),
        };
        for (k, v) in items_env {
            merged_env.insert(k, v);
        }
        if !merged_env.is_empty() {
            arm_env.insert(arm_id.clone(), Value::Object(merged_env));
        }
        let mut arm_ov = Value::Null;
        if let Some(ov_path) = find_arm_overlay(&out_root, &arm_id, single_arm) {
            let snap = overlay_snapshot(&ov_path, &ignore_fields)?;
            let ov_val = Value::Object(obj([
                ("ref", Value::from(crate::jsonio::path_text(&ov_path))),
                ("files", oid_map_to_value(&snap.oids)),
            ]));
            arm_overlay_rec.insert(arm_id.clone(), ov_val.clone());
            arm_ov = ov_val;
        }
        for obs in loaded.unwrap_or_default() {
            let item_id = py_str(&obs["item"]);
            let (item_axes, item_key_sha, accepted) =
                match (plan_cfg.as_ref(), catalog_by_id.get(&item_id)) {
                    (Some(p), Some(cat_item)) => {
                        let (_k, sha) =
                            build_item_key(camp, &hrn_commit, cat_item, &merged_axes, p)?;
                        let acc = match_accepted(p, &item_id, &merged_axes).unwrap_or(Value::Null);
                        (merged_axes.clone(), sha, acc)
                    }
                    _ => {
                        let item_axes = match obs.get("axes") {
                            Some(Value::Object(m)) => m.clone(),
                            _ => merged_axes.clone(),
                        };
                        let sha = match obs.get("item_key_sha256").filter(|v| opt_truthy(Some(v))) {
                            Some(v) => py_str(v),
                            None => digest(&Value::Object(obj([
                                ("id", Value::from(item_id.as_str())),
                                ("axes", Value::Object(item_axes.clone())),
                            ])))?,
                        };
                        let acc = plan_cfg
                            .as_ref()
                            .and_then(|p| match_accepted(p, &item_id, &item_axes))
                            .unwrap_or(Value::Null);
                        (item_axes, sha, acc)
                    }
                };
            imported_items.push(obj([
                ("arm", Value::from(arm_id.as_str())),
                ("item", Value::from(item_id.as_str())),
                ("axes", Value::Object(item_axes)),
                ("item_key_sha256", Value::from(item_key_sha)),
                ("disposition", Value::from("imported")),
                ("why", json!(["imported-seed"])),
                ("result", obs["result"].clone()),
                ("error", obs.get("error").cloned().unwrap_or(Value::Null)),
                ("detail", obs.get("detail").cloned().unwrap_or(Value::Null)),
                ("accepted", accepted),
                ("reusable", Value::Bool(true)),
                ("extra", Value::Bool(false)),
                ("coverage_status", Value::from("none")),
                ("origin_receipt", Value::from(receipt_rel.as_str())),
                ("origin_source_commit", Value::from(src_commit.as_str())),
                ("origin_coverage", Value::Null),
                ("origin_overlay", arm_ov.clone()),
            ]));
        }
    }

    if imported_items.is_empty() {
        return Err(PmError::usage(format!(
            "no items found to import under {}",
            out_root.display()
        )));
    }
    let item_count = imported_items.len();
    let cell_result = aggregate_verify_result(&imported_items, &[], &pass_equiv);
    let ended_at = stamp_now()?;
    let overlay_val = if arm_overlay_rec.is_empty() {
        Value::Null
    } else {
        Value::Object(arm_overlay_rec)
    };
    let mut receipt = obj([
        ("schema_version", Value::from(SCHEMA)),
        ("kind", Value::from("verify-items")),
        ("check", Value::from(cell_name)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(number)),
        ("scope", Value::from("import")),
        ("plan", Value::Null),
        ("ref", Value::from(reference)),
        ("source_commit", Value::from(src_commit)),
        ("harness_commit", Value::from(hrn_commit)),
        ("result", Value::from(cell_result)),
        ("reusable", Value::Bool(true)),
        ("imported", Value::Bool(true)),
        ("started", Value::from(ended_at.as_str())),
        ("ended", Value::from(ended_at)),
        ("executor", Value::from(camp.executor.as_str())),
        ("overlay", overlay_val),
        ("env", Value::Object(arm_env)),
        ("stats", Value::Null),
        ("coverage_sidecar", Value::Null),
        (
            "items",
            Value::Array(imported_items.into_iter().map(Value::Object).collect()),
        ),
        ("extra_items", json!([])),
    ]);
    write_json(
        &camp.dir.join(&receipt_rel),
        &Value::Object(receipt.clone()),
    )?;
    receipt.insert("_path".into(), Value::from(receipt_rel.as_str()));
    append_receipts_index(camp, &receipt)?;
    camp.emit(
        "receipts-import",
        vec![
            ("cell", Value::from(cell_name)),
            ("n", Value::from(number)),
            ("result", Value::from(cell_result)),
            ("receipt", Value::from(receipt_rel.as_str())),
            ("ref", Value::from(reference)),
            ("items", Value::from(item_count)),
        ],
    )?;

    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", Value::from(cell_name)),
        ("n", Value::from(number)),
        ("result", Value::from(cell_result)),
        ("receipt", Value::from(receipt_rel)),
        ("imported", Value::Bool(true)),
        ("items", Value::from(item_count)),
    ]))
}

// -- gate run integration

/// Integrate a verify cell with `run.plan` into `gate run` (local `run.cmd` or standing external receipt).
pub fn run_gate_verify_cell(camp: &mut Campaign, group: &str, cell: &Obj) -> Res<Obj> {
    let cell_name = py_str(need(cell, "cell")?);
    let check_name = format!("verify:{cell_name}");
    let run_cfg = cell.get("run").and_then(Value::as_object);
    let plan_cfg = run_cfg
        .and_then(|r| r.get("plan"))
        .and_then(Value::as_object);
    let run_cmd = run_cfg
        .and_then(|r| r.get("cmd"))
        .and_then(Value::as_str)
        .filter(|s| !strip(s).is_empty());

    if let Some(cmd) = run_cmd {
        let plan_res = create_verify_plan(
            camp,
            &cell_name,
            VerifyPlanOptions {
                full: false,
                reason: None,
                overlay_ref: None,
                source_commit: None,
                harness_commit: None,
            },
        )?;
        let plan_n = plan_res["n"].as_i64().unwrap_or(1);
        if opt_truthy(plan_res.get("reused_all")) {
            let ref_label = format!("gate:{group}:reused-all");
            let close_res = close_verify_run(
                camp,
                &cell_name,
                VerifyCloseOptions {
                    out: None,
                    reference: &ref_label,
                    plan_n: Some(plan_n),
                    manifest: None,
                    manifest_root: None,
                    stats: None,
                    allow_extra: false,
                },
            )?;
            let res_str = close_res["result"].as_str().unwrap_or("ERROR");
            let outcome = match res_str {
                "PASS" => "reused",
                "ERROR" => "error",
                _ => "ran",
            };
            return Ok(obj([
                ("check", Value::from(check_name)),
                ("outcome", Value::from(outcome)),
                ("result", close_res["result"].clone()),
                ("receipt", close_res["receipt"].clone()),
                ("via", Value::Null),
                ("reason", Value::from("reused-all")),
            ]));
        }

        let out_dir = camp
            .dir
            .join("logs")
            .join(format!("verify-{cell_name}-{plan_n}-out"));
        fs::create_dir_all(&out_dir).map_err(|e| PmError::os(&e))?;
        let log_rel = format!("logs/verify-{cell_name}-{plan_n}.log");
        let plan_dir = camp
            .dir
            .join("plans")
            .join(&cell_name)
            .join(plan_n.to_string());
        let plan_full = camp.dir.join(py_str(&plan_res["plan"]));
        let timeout = run_cfg
            .and_then(|r| r.get("timeout_s"))
            .filter(|v| opt_truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| camp.budget_value("check_timeout_s"));

        let plan_full_s = crate::jsonio::path_text(&plan_full);
        let plan_dir_s = crate::jsonio::path_text(&plan_dir);
        let out_dir_s = crate::jsonio::path_text(&out_dir);
        let extra_env = [
            ("PM_VERIFY_CELL", cell_name.as_str()),
            ("PM_VERIFY_PLAN", plan_full_s.as_str()),
            ("PM_VERIFY_PLAN_DIR", plan_dir_s.as_str()),
            ("PM_VERIFY_OUT", out_dir_s.as_str()),
        ];
        let done = execute_with_env(
            cmd,
            &camp.root,
            &timeout,
            &camp.dir.join(&log_rel),
            Some(&extra_env),
        )?;
        if let Some(err) = done.error {
            return Ok(obj([
                ("check", Value::from(check_name)),
                ("outcome", Value::from("error")),
                ("result", Value::from("ERROR")),
                ("receipt", Value::Null),
                ("via", Value::Null),
                ("reason", Value::from(err)),
            ]));
        }
        let close_res = match close_verify_run(
            camp,
            &cell_name,
            VerifyCloseOptions {
                out: Some(&out_dir_s),
                reference: &log_rel,
                plan_n: Some(plan_n),
                manifest: None,
                manifest_root: None,
                stats: None,
                allow_extra: false,
            },
        ) {
            Ok(res) => res,
            Err(PmError::Refused(payload)) => {
                let reason = payload
                    .get("refused")
                    .map(py_str)
                    .unwrap_or_else(|| "refused".to_string());
                return Ok(obj([
                    ("check", Value::from(check_name)),
                    ("outcome", Value::from("ran")),
                    ("result", Value::from("FAIL")),
                    ("receipt", Value::Null),
                    ("via", Value::Null),
                    ("reason", Value::from(reason)),
                ]));
            }
            Err(PmError::Usage(msg)) => {
                return Ok(obj([
                    ("check", Value::from(check_name)),
                    ("outcome", Value::from("ran")),
                    ("result", Value::from("FAIL")),
                    ("receipt", Value::Null),
                    ("via", Value::Null),
                    ("reason", Value::from(msg)),
                ]));
            }
            Err(err) => return Err(err),
        };
        let outcome = if eq_str(close_res.get("result"), "ERROR") {
            "error"
        } else {
            "ran"
        };
        return Ok(obj([
            ("check", Value::from(check_name)),
            ("outcome", Value::from(outcome)),
            ("result", close_res["result"].clone()),
            ("receipt", close_res["receipt"].clone()),
            ("via", Value::Null),
            ("reason", Value::Null),
        ]));
    }

    let _guard = camp.lock(None)?;
    let src_rev = plan_cfg
        .and_then(|p| p.get("source_commit"))
        .filter(|v| opt_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_else(|| "HEAD".to_string());
    let src_commit = resolve_commit(&camp.root, &src_rev)?;
    let hrn_rev = plan_cfg
        .and_then(|p| p.get("harness_commit"))
        .filter(|v| opt_truthy(Some(v)))
        .map(py_str)
        .unwrap_or_else(|| src_commit.clone());
    let hrn_commit = resolve_commit(&camp.root, &hrn_rev)?;

    let mut standing = Vec::new();
    for r in all_verify_receipts(camp)? {
        let r_cell = r
            .get("cell")
            .or_else(|| r.get("check"))
            .map(py_str)
            .unwrap_or_default();
        if r_cell == cell_name
            && camp.usable(&r, Some(&cell_name))?
            && eq_str(r.get("source_commit"), &src_commit)
            && eq_str(r.get("harness_commit"), &hrn_commit)
        {
            standing.push(r);
        }
    }
    let Some(latest) = standing.last() else {
        return Ok(obj([
            ("check", Value::from(check_name)),
            ("outcome", Value::from("error")),
            ("result", Value::from("ERROR")),
            ("receipt", Value::Null),
            ("via", Value::Null),
            ("reason", Value::from("no-verify-receipt")),
        ]));
    };
    let receipt_path = latest.get("_path").cloned().unwrap_or(Value::Null);
    match latest.get("result").and_then(Value::as_str) {
        Some("PASS") => Ok(obj([
            ("check", Value::from(check_name)),
            ("outcome", Value::from("reused")),
            ("result", Value::from("PASS")),
            ("receipt", receipt_path),
            ("via", Value::Null),
            ("reason", Value::from("standing-verify-receipt")),
        ])),
        Some("FAIL") => Ok(obj([
            ("check", Value::from(check_name)),
            ("outcome", Value::from("ran")),
            ("result", Value::from("FAIL")),
            ("receipt", receipt_path),
            ("via", Value::Null),
            ("reason", Value::from("standing-verify-fail")),
        ])),
        _ => Ok(obj([
            ("check", Value::from(check_name)),
            ("outcome", Value::from("error")),
            ("result", Value::from("ERROR")),
            ("receipt", receipt_path),
            ("via", Value::Null),
            ("reason", Value::from("standing-verify-error")),
        ])),
    }
}
