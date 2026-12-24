//! Cross-campaign read-only invariant check (`check_campaign --cross`).

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::Value;

use super::{
    blank, file_name, is_dir, is_file, load_json, parse_json, read_utf8, sorted_entries, Finding,
    Findings, LintError, LintResult,
};
use crate::multi::{canonical_targets, HARNESSES};
use crate::py::{is_int, is_plain_name, py_repr, py_str, repr_str, splitlines, strip};
use crate::time::parse_time;

fn valid_iso_tz(value: Option<&Value>) -> bool {
    let Some(Value::String(s)) = value else {
        return false;
    };
    let trimmed = strip(s);
    !trimmed.is_empty() && parse_time(trimmed).is_some()
}

fn format_owners(owners: &[String]) -> String {
    let inner: Vec<String> = owners.iter().map(|o| repr_str(o)).collect();
    format!("[{}]", inner.join(", "))
}

/// Read-only cross-campaign check: `ACTIVE`, target exclusivity, `_sessions.json`,
/// `_resources`, and `_coord`.
pub fn check_cross(base: &Path) -> LintResult<(Vec<String>, Vec<Finding>)> {
    let mut findings = Findings::default();

    let mut actives: Vec<String> = Vec::new();
    let mut seen_active: HashSet<String> = HashSet::new();
    let active_file = base.join("ACTIVE");
    if is_file(&active_file) {
        let text = read_utf8(&active_file)?;
        for (idx, raw) in splitlines(&text).into_iter().enumerate() {
            let number = idx + 1;
            let name = strip(raw);
            if name.is_empty() {
                continue;
            }
            if !is_plain_name(name) {
                findings.add(
                    "active-invalid",
                    format!("ACTIVE:{number}"),
                    format!("invalid instance name: {}", repr_str(name)),
                );
                continue;
            }
            if !seen_active.insert(name.to_string()) {
                findings.add(
                    "active-duplicate",
                    format!("ACTIVE:{number}"),
                    format!("duplicate active instance: {}", repr_str(name)),
                );
                continue;
            }
            actives.push(name.to_string());
            let inst_dir = base.join(name);
            if !is_file(&inst_dir.join("campaign.json")) {
                findings.add(
                    "active-missing",
                    format!("ACTIVE:{number}"),
                    format!("active instance missing campaign.json: {}", repr_str(name)),
                );
            }
        }
    }

    let mut target_owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in &actives {
        let decl_path = base.join(name).join("campaign.json");
        if !is_file(&decl_path) {
            continue;
        }
        let decl = match load_json(&decl_path) {
            Ok(Value::Object(map)) => map,
            Ok(_) => {
                findings.add(
                    "active-unreadable",
                    format!("{name}/campaign.json"),
                    "campaign.json must be an object",
                );
                continue;
            }
            Err(LintError::Unreadable(msg)) => {
                findings.add("active-unreadable", format!("{name}/campaign.json"), msg);
                continue;
            }
            Err(err) => return Err(err),
        };
        let keys =
            canonical_targets(base, &decl).map_err(|e| LintError::Internal(e.described()))?;
        for key in keys {
            target_owners.entry(key).or_default().push(name.clone());
        }
    }
    for (target_key, owners) in &target_owners {
        if owners.len() > 1 {
            findings.add(
                "target-overlap",
                "ACTIVE",
                format!(
                    "target {} is owned by multiple active campaigns: {}",
                    repr_str(target_key),
                    format_owners(owners)
                ),
            );
        }
    }

    let sessions_path = base.join("_sessions.json");
    if is_file(&sessions_path) {
        let sdata = match load_json(&sessions_path) {
            Ok(val) => Some(val),
            Err(LintError::Unreadable(msg)) => {
                findings.add("session-invalid", "_sessions.json", msg);
                None
            }
            Err(err) => return Err(err),
        };
        match sdata {
            Some(Value::Object(map)) => {
                let valid_ver = map.get("schema_version").and_then(Value::as_i64) == Some(1);
                let Some(bindings) = map.get("bindings").and_then(Value::as_object) else {
                    findings.add(
                        "session-invalid",
                        "_sessions.json",
                        "expected schema_version 1 and bindings object",
                    );
                    return finish_resources_and_coord(base, actives, findings);
                };
                if !valid_ver {
                    findings.add(
                        "session-invalid",
                        "_sessions.json",
                        "expected schema_version 1 and bindings object",
                    );
                } else {
                    let mut pair_owners: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
                    for (camp_key, rec_val) in bindings {
                        let Some(rec) = rec_val.as_object() else {
                            findings.add(
                                "session-invalid",
                                "_sessions.json",
                                format!("binding for {} must be an object", repr_str(camp_key)),
                            );
                            continue;
                        };
                        if rec.get("campaign").and_then(Value::as_str) != Some(camp_key.as_str()) {
                            findings.add(
                                "session-invalid",
                                "_sessions.json",
                                format!(
                                    "binding key {} mismatches campaign field",
                                    repr_str(camp_key)
                                ),
                            );
                        }
                        let harness = rec.get("harness").and_then(Value::as_str);
                        let session = rec.get("session");
                        let token = rec.get("fencing_token");
                        if !harness.is_some_and(|h| HARNESSES.contains(&h)) || blank(session) {
                            findings.add(
                                "session-invalid",
                                "_sessions.json",
                                format!(
                                    "binding {} needs valid harness and session",
                                    repr_str(camp_key)
                                ),
                            );
                        }
                        let token_ok =
                            token.is_some_and(|t| is_int(t) && t.as_i64().is_some_and(|v| v >= 1));
                        if !token_ok {
                            findings.add(
                                "session-invalid",
                                "_sessions.json",
                                format!(
                                    "binding {} needs positive integer fencing_token",
                                    repr_str(camp_key)
                                ),
                            );
                        }
                        if !is_dir(&base.join(camp_key)) {
                            findings.add(
                                "session-orphan",
                                "_sessions.json",
                                format!(
                                    "binding {} points to missing campaign folder",
                                    repr_str(camp_key)
                                ),
                            );
                        }
                        if let (Some(h), Some(Value::String(s))) = (harness, session) {
                            if seen_active.contains(camp_key) {
                                pair_owners
                                    .entry((h.to_string(), s.clone()))
                                    .or_default()
                                    .push(camp_key.clone());
                            }
                        }
                    }
                    for ((harness, session), owners) in &pair_owners {
                        if owners.len() > 1 {
                            findings.add(
                                "session-duplicate",
                                "_sessions.json",
                                format!(
                                    "session {harness}:{session} is bound to multiple active campaigns: {}",
                                    format_owners(owners)
                                ),
                            );
                        }
                    }
                    match map.get("delegates") {
                        None => {}
                        Some(Value::Object(delegates)) => {
                            for (del_key, dval) in delegates {
                                let Some(drec) = dval.as_object() else {
                                    findings.add(
                                        "delegate-invalid",
                                        "_sessions.json",
                                        format!("delegate {} must be an object", repr_str(del_key)),
                                    );
                                    continue;
                                };
                                let dh = drec.get("harness").and_then(Value::as_str);
                                let ds_val = drec.get("session");
                                let ds_str = ds_val.map(py_str).unwrap_or_default();
                                let dc = drec.get("campaign");
                                if !dh.is_some_and(|h| HARNESSES.contains(&h))
                                    || blank(ds_val)
                                    || ds_str.contains('*')
                                    || !is_plain_name(&ds_str)
                                {
                                    findings.add(
                                        "delegate-invalid",
                                        "_sessions.json",
                                        format!(
                                            "delegate {} has invalid harness or session",
                                            repr_str(del_key)
                                        ),
                                    );
                                }
                                let dh_shown =
                                    drec.get("harness").map_or("None".to_string(), py_str);
                                let ds_shown =
                                    drec.get("session").map_or("None".to_string(), py_str);
                                if del_key != &format!("{dh_shown}:{ds_shown}") {
                                    findings.add(
                                        "delegate-invalid",
                                        "_sessions.json",
                                        format!(
                                            "delegate key {} mismatches harness:session",
                                            repr_str(del_key)
                                        ),
                                    );
                                }
                                match dc.and_then(Value::as_str) {
                                    Some(camp_str) if bindings.contains_key(camp_str) => {
                                        if let (Some(h), Some(Value::String(s))) = (dh, ds_val) {
                                            if let Some(owners) =
                                                pair_owners.get(&(h.to_string(), s.clone()))
                                            {
                                                if owners.iter().any(|o| o != camp_str) {
                                                    findings.add(
                                                        "delegate-invalid",
                                                        "_sessions.json",
                                                        format!(
                                                            "delegate {} collides with active binding for another campaign",
                                                            repr_str(del_key)
                                                        ),
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    _ => {
                                        findings.add(
                                            "delegate-invalid",
                                            "_sessions.json",
                                            format!(
                                                "delegate {} references unbound campaign {}",
                                                repr_str(del_key),
                                                dc.map_or("None".to_string(), py_repr)
                                            ),
                                        );
                                    }
                                }
                            }
                        }
                        Some(_) => {
                            findings.add(
                                "delegate-invalid",
                                "_sessions.json",
                                "delegates must be an object",
                            );
                        }
                    }
                }
            }
            Some(_) => {
                findings.add("session-invalid", "_sessions.json", "must be a JSON object");
            }
            None => {}
        }
    }

    finish_resources_and_coord(base, actives, findings)
}

fn finish_resources_and_coord(
    base: &Path,
    actives: Vec<String>,
    mut findings: Findings,
) -> LintResult<(Vec<String>, Vec<Finding>)> {
    let res_dir = base.join("_resources");
    if is_dir(&res_dir) {
        for lease_path in sorted_entries(&res_dir)? {
            let fname = file_name(&lease_path);
            let Some(expected_res) = fname.strip_suffix(".lease.json") else {
                continue;
            };
            let rel = format!("_resources/{fname}");
            let ldata = match load_json(&lease_path) {
                Ok(val) => val,
                Err(LintError::Unreadable(msg)) => {
                    findings.add("resource-invalid", rel, msg);
                    continue;
                }
                Err(err) => return Err(err),
            };
            let Some(map) = ldata.as_object() else {
                findings.add("resource-invalid", rel, "expected schema_version 1 object");
                continue;
            };
            if map.get("schema_version").and_then(Value::as_i64) != Some(1) {
                findings.add("resource-invalid", rel, "expected schema_version 1 object");
                continue;
            }
            if map.get("resource").and_then(Value::as_str) != Some(expected_res)
                || !is_plain_name(expected_res)
            {
                findings.add(
                    "resource-invalid",
                    rel.clone(),
                    format!(
                        "resource field {} mismatches filename",
                        map.get("resource").map_or("None".to_string(), py_repr)
                    ),
                );
            }
            if let Some(holder_val) = map.get("holder").filter(|v| !v.is_null()) {
                match holder_val.as_object() {
                    Some(holder)
                        if !blank(holder.get("campaign")) && !blank(holder.get("cell")) =>
                    {
                        let camp_str = holder.get("campaign").map(py_str).unwrap_or_default();
                        if !is_dir(&base.join(&camp_str)) {
                            findings.add(
                                "resource-invalid",
                                rel.clone(),
                                format!("holder campaign folder missing: {}", repr_str(&camp_str)),
                            );
                        }
                    }
                    _ => {
                        findings.add(
                            "resource-invalid",
                            rel.clone(),
                            "holder must have campaign and cell",
                        );
                    }
                }
                if !valid_iso_tz(map.get("expires_utc")) {
                    findings.add(
                        "resource-invalid",
                        rel.clone(),
                        "leased resource requires timezone-aware expires_utc",
                    );
                }
            }
            match map.get("queue") {
                Some(Value::Array(queue)) => {
                    for (idx, waiter_val) in queue.iter().enumerate() {
                        let Some(waiter) = waiter_val.as_object() else {
                            findings.add(
                                "resource-invalid",
                                rel.clone(),
                                format!("queue[{idx}] needs campaign and cell"),
                            );
                            continue;
                        };
                        if blank(waiter.get("campaign")) || blank(waiter.get("cell")) {
                            findings.add(
                                "resource-invalid",
                                rel.clone(),
                                format!("queue[{idx}] needs campaign and cell"),
                            );
                        } else if waiter.get("priority").is_some_and(|p| !is_int(p)) {
                            findings.add(
                                "resource-invalid",
                                rel.clone(),
                                format!("queue[{idx}] priority must be an integer"),
                            );
                        } else if !valid_iso_tz(waiter.get("requested_utc")) {
                            findings.add(
                                "resource-invalid",
                                rel.clone(),
                                format!("queue[{idx}] needs timezone-aware requested_utc"),
                            );
                        }
                    }
                }
                _ => {
                    findings.add("resource-invalid", rel, "queue must be a list");
                }
            }
        }
    }

    let coord_file = base.join("_coord").join("decisions.jsonl");
    if is_file(&coord_file) {
        let text = read_utf8(&coord_file)?;
        for (idx, raw) in splitlines(&text).into_iter().enumerate() {
            let number = idx + 1;
            if strip(raw).is_empty() {
                continue;
            }
            let rel = format!("_coord/decisions.jsonl:{number}");
            let Some(val) = parse_json(raw)? else {
                findings.add("coord-invalid", rel, "line is not JSON");
                continue;
            };
            match val.as_object() {
                Some(entry) if !blank(entry.get("id")) && valid_iso_tz(entry.get("utc")) => {}
                _ => {
                    findings.add(
                        "coord-invalid",
                        rel,
                        "entry needs id and timezone-aware utc",
                    );
                }
            }
        }
    }

    Ok((actives, findings.0))
}
