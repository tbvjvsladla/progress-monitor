//! What a person decided for the whole campaign: the briefing period, the policy on
//! cell changes and worker permissions, and approvals given in advance.

use serde_json::Value;

use crate::campaign::Campaign;
use crate::cli::Args;
use crate::commands::{positive_or_null, Out};
use crate::error::{PmError, Res};
use crate::py::{as_list, contains, eq_str, need, obj, py_str, strip, truthy, Obj};
use crate::APPROVAL_KINDS;

/// `value or {}` for a declared object.
pub fn declared(camp: &Campaign, key: &str) -> Res<Obj> {
    match camp.decl.get(key) {
        Some(value) if truthy(value) => Ok(crate::py::as_obj(value)?.clone()),
        _ => Ok(Obj::new()),
    }
}

pub fn cmd_briefing_set(camp: &mut Campaign, args: &Args) -> Out {
    let (minutes, on_phase) = (args.opt("--every-minutes"), args.opt("--on-phase"));
    if minutes.is_none() && on_phase.is_none() {
        return Err(PmError::usage(
            "briefing set needs --every-minutes or --on-phase",
        ));
    }
    let _guard = camp.lock(None)?;
    let mut briefing = obj([
        ("on_phase", Value::Bool(true)),
        ("every_hours", Value::Null),
    ]);
    briefing.extend(declared(camp, "briefing")?);
    if let Some(minutes) = minutes {
        let minutes = positive_or_null(minutes)?;
        if minutes.is_null() {
            briefing.insert("every_hours".into(), Value::Null);
        }
        briefing.insert("every_minutes".into(), minutes);
    }
    if let Some(on) = on_phase {
        briefing.insert("on_phase".into(), Value::Bool(on == "true"));
    }
    let briefing = Value::Object(briefing);
    camp.decl.insert("briefing".into(), briefing.clone());
    camp.save_decl()?;
    let reference = Value::from(args.opt("--ref"));
    camp.emit(
        "briefing-set",
        vec![("briefing", briefing.clone()), ("ref", reference)],
    )?;
    Ok(obj([("ok", Value::Bool(true)), ("briefing", briefing)]))
}

pub fn cmd_policy_set(camp: &mut Campaign, args: &Args) -> Out {
    let reference = args.opt("--ref").unwrap_or("");
    if strip(reference).is_empty() {
        return Err(PmError::usage(
            "policy set needs --ref (where the user's decision is recorded)",
        ));
    }
    let changes: Vec<(&str, Value)> = [
        ("cell_changes", args.opt("--cell-changes")),
        ("worker_permission", args.opt("--worker-permission")),
    ]
    .into_iter()
    .filter_map(|(key, value)| Some((key, Value::from(value?))))
    .collect();
    if changes.is_empty() {
        return Err(PmError::usage(
            "policy set needs --cell-changes or --worker-permission",
        ));
    }
    let _guard = camp.lock(None)?;
    let mut decisions = declared(camp, "decisions")?;
    for (key, value) in &changes {
        decisions.insert((*key).to_string(), value.clone());
    }
    let decisions = Value::Object(decisions);
    camp.decl.insert("decisions".into(), decisions.clone());
    camp.save_decl()?;
    let mut fields = vec![("ref", Value::from(reference))];
    fields.extend(changes);
    camp.emit("policy-set", fields)?;
    Ok(obj([("ok", Value::Bool(true)), ("decisions", decisions)]))
}

/// Whether a cell change needs a person's answer first (`decisions.cell_changes: ask`).
pub fn asks_for_cell_changes(camp: &Campaign) -> Res<bool> {
    Ok(eq_str(
        declared(camp, "decisions")?.get("cell_changes"),
        "ask",
    ))
}

/// Under `decisions.cell_changes: ask`, a cell change needs the reference of the person's answer.
pub fn require_cell_decision(
    camp: &mut Campaign,
    change: &str,
    question: &str,
    reference: Option<&str>,
) -> Res<()> {
    if !asks_for_cell_changes(camp)? {
        return Ok(());
    }
    let asked: Vec<Obj> = camp
        .hitls()?
        .into_iter()
        .filter(|h| eq_str(h.get("kind"), "cell-change") && eq_str(h.get("change"), change))
        .collect();
    let given = strip(reference.unwrap_or(""));
    let allowed = |answer: &Obj| answer.get("allow") == Some(&Value::Bool(true));
    let denied = asked
        .iter()
        .filter_map(|h| h["answer"].as_object())
        .any(|answer| !allowed(answer));
    if !denied && !given.is_empty() {
        return Ok(());
    }
    if let Some(last) = asked.last().filter(|_| denied) {
        // after a no, only the ref of a later yes counts
        let id = last.get("id").cloned().unwrap_or(Value::Null);
        match last["answer"].as_object() {
            Some(answer) if !allowed(answer) => {
                if given.is_empty() {
                    return Err(PmError::refused(
                        "cell-change-denied",
                        vec![("change", Value::from(change)), ("hitl", id)],
                    ));
                }
            }
            Some(answer) if given == strip(&answer.get("ref").map_or("None".into(), py_str)) => {
                return Ok(())
            }
            _ => {
                let hint = "repeat with the --ref of the person's --allow answer to this question";
                return Err(needs_user(camp, change, id, hint)?);
            }
        }
    }
    let ident = camp.open_hitl(
        "cell-change",
        question,
        vec![("change", Value::from(change))],
    )?;
    let hint = "ask the person, then repeat with --ref; go on with the other work meanwhile";
    Err(needs_user(camp, change, ident, hint)?)
}

fn needs_user(camp: &mut Campaign, change: &str, hitl: Value, hint: &str) -> Res<PmError> {
    Ok(PmError::refused(
        "cell-change-needs-user",
        vec![
            ("change", Value::from(change)),
            ("hitl", hitl),
            ("actionable", public_actionable(camp)?),
            ("hint", Value::from(hint)),
        ],
    ))
}

/// The approvals given in advance that nobody revoked.
fn active_approvals(camp: &mut Campaign) -> Res<Vec<Obj>> {
    let revoked: Vec<Value> = camp
        .events_named("approval-revoke")?
        .iter()
        .map(|e| e.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    let mut approvals = camp.events_named("approval")?;
    approvals.retain(|e| !contains(&revoked, e.get("id").unwrap_or(&Value::Null)));
    Ok(approvals)
}

/// What the main agent can do without a person, as commands print it.
pub fn public_actionable(camp: &mut Campaign) -> Res<Value> {
    let mut items = crate::status::actionable(camp)?;
    for item in &mut items {
        item.shift_remove("key");
    }
    Ok(crate::pause::json_list(&items))
}

pub fn cmd_approval_add(camp: &mut Campaign, args: &Args) -> Out {
    let kinds: Vec<&str> = args
        .opt("--kinds")
        .unwrap_or("")
        .split(',')
        .map(strip)
        .filter(|kind| !kind.is_empty())
        .collect();
    let mut unknown: Vec<&str> = kinds
        .iter()
        .copied()
        .filter(|kind| !APPROVAL_KINDS.contains(kind))
        .collect();
    unknown.sort_by(|a, b| crate::jsonio::py_cmp(a, b));
    unknown.dedup();
    if kinds.is_empty() || !unknown.is_empty() {
        return Err(PmError::refused(
            "kind-not-approvable",
            vec![
                ("kinds", Value::from(unknown)),
                ("allowed", Value::from(APPROVAL_KINDS.to_vec())),
            ],
        ));
    }
    let reference = args.opt("--ref").unwrap_or("");
    if strip(reference).is_empty() {
        return Err(PmError::usage(
            "approval add needs --ref (where the user's approval is recorded)",
        ));
    }
    let _guard = camp.lock(None)?;
    let cells = args.opts("--cell");
    for name in cells {
        camp.cell(name)?;
    }
    let ident = Value::from(format!("a{}", camp.events_named("approval")?.len() + 1));
    let (kinds, cells) = (Value::from(kinds), Value::from(cells.to_vec()));
    camp.emit(
        "approval",
        vec![
            ("id", ident.clone()),
            ("kinds", kinds.clone()),
            ("cells", cells.clone()),
            ("ref", Value::from(reference)),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("id", ident),
        ("kinds", kinds),
        ("cells", cells),
    ]))
}

pub fn cmd_approval_revoke(camp: &mut Campaign, args: &Args) -> Out {
    let id = args.pos(0);
    let _guard = camp.lock(None)?;
    if !active_approvals(camp)?
        .iter()
        .any(|approval| eq_str(approval.get("id"), id))
    {
        return Err(PmError::refused(
            "no-active-approval",
            vec![("id", Value::from(id))],
        ));
    }
    let reason = Value::from(args.opt("--reason"));
    camp.emit(
        "approval-revoke",
        vec![("id", Value::from(id)), ("reason", reason)],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("id", Value::from(id)),
        ("revoked", Value::Bool(true)),
    ]))
}

/// The reply to a hand-over of a kind the person approved for this cell in advance.
pub fn already_approved(camp: &mut Campaign, kind: &str, cell: &str) -> Res<Option<Obj>> {
    if !APPROVAL_KINDS.contains(&kind) {
        return Ok(None);
    }
    camp.cell(cell)?;
    for approval in active_approvals(camp)? {
        let covers = |field: &str, name: &str| -> Res<bool> {
            Ok(contains(
                as_list(need(&approval, field)?)?,
                &Value::from(name),
            ))
        };
        if covers("kinds", kind)? && covers("cells", cell)? {
            return Ok(Some(obj([
                ("ok", Value::Bool(true)),
                ("already_approved", Value::Bool(true)),
                ("approval", need(&approval, "id")?.clone()),
                ("ref", need(&approval, "ref")?.clone()),
                ("cell", Value::from(cell)),
                ("actionable", public_actionable(camp)?),
            ])));
        }
    }
    Ok(None)
}
