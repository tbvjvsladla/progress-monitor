//! Where a cell can run and what a phase waits for.
//!
//! These are pure judgments on the declaration and on the phase and gate states read
//! for them, all as JSON values the way the baseline's functions took them. A value of
//! another shape gets the baseline's error, so every case recorded from the baseline
//! runs through them as it was recorded.

use serde_json::{json, Value};

use crate::error::{PmError, Res};
use crate::py::{
    as_obj, eq_str, hashable, iterate, list_or_empty, need, py_eq, py_lt, py_repr, py_sort, py_str,
    same_or_eq, truthy, type_name, Obj,
};

/// `value[key]` for a text key.
fn subscript<'a>(value: &'a Value, key: &str) -> Res<&'a Value> {
    let message = match value {
        Value::Object(map) => return need(map, key),
        Value::Array(_) => "list indices must be integers or slices, not str".into(),
        Value::String(_) => "string indices must be integers, not 'str'".into(),
        other => format!("'{}' object is not subscriptable", type_name(other)),
    };
    Err(PmError::Internal(format!("TypeError: {message}")))
}

/// `mapping.get(key)`: only a dict has it, the key must be hashable, and only a text key
/// can match the text keys of a JSON object.
fn lookup<'a>(mapping: &'a Value, key: &Value) -> Res<Option<&'a Value>> {
    let map = as_obj(mapping)?;
    Ok(hashable(key)?.as_str().and_then(|text| map.get(text)))
}

/// `entry.get(key)`, None when absent.
fn field(entry: &Obj, key: &str) -> Value {
    entry.get(key).cloned().unwrap_or(Value::Null)
}

/// `entry.get("state", "open") == state`.
fn state_is(entry: &Obj, state: &str) -> bool {
    entry
        .get("state")
        .map_or(state == "open", |s| eq_str(Some(s), state))
}

/// `value or []`, passed on as it is.
fn or_empty(value: Option<&Value>) -> Value {
    value
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or_else(|| json!([]))
}

/// `value in a_set`: members compare as dict keys do (`1`, `1.0` and `True` are one).
fn in_set(set: &[Value], value: &Value) -> Res<bool> {
    let value = hashable(value)?;
    Ok(set.iter().any(|member| same_or_eq(member, value)))
}

/// `a_set.add(value)`, keeping the order members came in.
fn add(set: &mut Vec<Value>, value: Value) -> Res<()> {
    if !in_set(set, &value)? {
        set.push(value);
    }
    Ok(())
}

/// The cell's entry in the declaration; a name the declaration lacks is an error.
pub fn declared_cell(decl: &Value, name: &Value) -> Res<Obj> {
    for entry in iterate(subscript(decl, "cells")?)? {
        let entry = as_obj(&entry)?;
        if py_eq(&field(entry, "cell"), name) {
            return Ok(entry.clone());
        }
    }
    Err(PmError::Internal(format!(
        "ValueError: unknown cell {}",
        py_repr(name)
    )))
}

/// What cells of these groups can count on, sorted: the provides of each group and of
/// every group it waits for through the needs of its live members. Group names the
/// declaration lacks are passed over; a need naming an undeclared cell is an error.
pub fn group_environments(decl: &Value, groups: &Value) -> Res<Vec<Value>> {
    let (mut seen, mut found) = (Vec::new(), Vec::new());
    let mut todo = iterate(groups)?;
    while let Some(name) = todo.pop() {
        if in_set(&seen, &name)? {
            continue;
        }
        let mut group = None;
        for entry in iterate(subscript(decl, "groups")?)? {
            if py_eq(&field(as_obj(&entry)?, "group"), &name) {
                group = Some(entry);
                break;
            }
        }
        let Some(group) = group else { continue };
        add(&mut seen, name.clone())?;
        for env in list_or_empty(as_obj(&group)?.get("provides"))? {
            add(&mut found, env)?;
        }
        for member in iterate(subscript(decl, "cells")?)? {
            let member = as_obj(&member)?;
            if py_eq(&field(member, "group"), &name) && !state_is(member, "cancelled") {
                for need in list_or_empty(member.get("needs"))? {
                    todo.push(field(&declared_cell(decl, &need)?, "group"));
                }
            }
        }
    }
    py_sort(&mut found, py_lt)?;
    Ok(found)
}

/// The required environments that neither the group nor any group it waits for
/// provides: a dependency the declaration does not show, or one nothing provides.
/// Nothing is read when nothing is required.
pub fn missing_environments(
    decl: &Value,
    group: &Value,
    needs: &Value,
    requires: &Value,
) -> Res<Vec<Value>> {
    if !truthy(requires) {
        return Ok(Vec::new());
    }
    let mut groups = vec![group.clone()];
    for need in iterate(needs)? {
        groups.push(field(&declared_cell(decl, &need)?, "group"));
    }
    let have = group_environments(decl, &Value::Array(groups))?;
    let mut lacking = iterate(requires)?;
    lacking.retain(|env| !have.iter().any(|h| same_or_eq(h, env)));
    Ok(lacking)
}

/// What the declared cell requires and its place cannot have.
pub fn misplaced(decl: &Value, cell: &Obj) -> Res<Vec<Value>> {
    let (needs, requires) = (or_empty(cell.get("needs")), or_empty(cell.get("requires")));
    missing_environments(decl, &field(cell, "group"), &needs, &requires)
}

/// Every declared cell, in declaration order, that requires what its place cannot have,
/// with what is missing. A name given twice keeps its first place and its last value.
pub fn misplaced_cells(decl: &Value) -> Res<Vec<(Value, Vec<Value>)>> {
    let mut wrong: Vec<(Value, Vec<Value>)> = Vec::new();
    for entry in iterate(subscript(decl, "cells")?)? {
        let entry = as_obj(&entry)?;
        let lacking = misplaced(decl, entry)?;
        if lacking.is_empty() {
            continue;
        }
        let name = hashable(&field(entry, "cell"))?.clone();
        match wrong.iter_mut().find(|(key, _)| same_or_eq(key, &name)) {
            Some(slot) => slot.1 = lacking,
            None => wrong.push((name, lacking)),
        }
    }
    Ok(wrong)
}

/// The groups a person's decision holds, in declaration order. A group with no live
/// member holds nothing.
#[derive(Debug, Default)]
pub struct Held {
    /// Groups whose gate is held: a live member is stopped or waiting, or the gate waits.
    pub gates: Vec<Value>,
    /// Groups whose members are held as well: a live member is stopped, or the gate waits.
    pub members: Vec<Value>,
}

/// [`Held`] by the declared cells' states and `gates`, which maps a group to its gate
/// state (pending when absent).
pub fn held_groups(decl: &Value, gates: &Value) -> Res<Held> {
    let mut held = Held::default();
    for group in iterate(subscript(decl, "groups")?)? {
        let name = field(as_obj(&group)?, "group");
        let mut states = Vec::new();
        for cell in iterate(subscript(decl, "cells")?)? {
            let cell = as_obj(&cell)?;
            if py_eq(&field(cell, "group"), &name) && !state_is(cell, "cancelled") {
                states.push(cell.get("state").cloned().unwrap_or_else(|| json!("open")));
            }
        }
        let has = |state: &str| states.iter().any(|s| eq_str(Some(s), state));
        if states.is_empty() {
            continue;
        } else if has("stopped") || eq_str(lookup(gates, &name)?, "waiting") {
            held.gates.push(name.clone());
            held.members.push(name);
        } else if has("waiting") {
            held.gates.push(name);
        }
    }
    Ok(held)
}

/// Why the cell's phase cannot start, go on or close. `phases` maps a cell to
/// `{phase: state}` and `gates` maps a group to its gate state (pending when absent);
/// they need only hold what the answer looks at.
pub fn phase_blockers(
    decl: &Value,
    phases: &Value,
    gates: &Value,
    cell: &Value,
    phase: &Value,
) -> Res<Vec<String>> {
    let entry = declared_cell(decl, cell)?;
    if !state_is(&entry, "open") {
        return Ok(vec![format!("cell is {}", py_str(&field(&entry, "state")))]);
    }
    let order = subscript(decl, "phases")?;
    let own = lookup(phases, cell)?.cloned().unwrap_or_else(|| json!({}));
    let Value::Array(order) = order else {
        let kind = type_name(order);
        return Err(PmError::Internal(format!(
            "AttributeError: '{kind}' object has no attribute 'index'"
        )));
    };
    let Some(at) = order.iter().position(|p| same_or_eq(p, phase)) else {
        return Err(PmError::Internal(format!(
            "ValueError: {} is not in list",
            py_repr(phase)
        )));
    };
    let mut problems = Vec::new();
    for earlier in &order[..at] {
        if !eq_str(lookup(&own, earlier)?, "done") {
            problems.push(format!("{} is not done", py_str(earlier)));
        }
    }
    if order.last().is_some_and(|last| py_eq(phase, last)) {
        let group = field(&entry, "group");
        for need in list_or_empty(entry.get("needs"))? {
            let other = declared_cell(decl, &need)?;
            let (name, need_group) = (py_str(&need), field(&other, "group"));
            if state_is(&other, "cancelled") {
                continue;
            } else if py_eq(&need_group, &group) {
                let need_phases = lookup(phases, &need)?.cloned().unwrap_or_else(|| json!({}));
                if !eq_str(lookup(&need_phases, phase)?, "done") {
                    problems.push(format!("needs {name}: its {} is not done", py_str(phase)));
                }
            } else if !eq_str(lookup(gates, &need_group)?, "passed") {
                problems.push(format!(
                    "needs {name}: gate {} is not passed",
                    py_str(&need_group)
                ));
            }
        }
        for env in misplaced(decl, &entry)? {
            let (env, group) = (py_str(&env), py_str(&group));
            problems.push(format!(
                "requires {env}: no group up to {group} provides it"
            ));
        }
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl() -> Value {
        json!({"phases": ["prepare", "change"],
               "groups": [{"group": "g-a"}, {"group": "g-b", "provides": ["multi"]}],
               "cells": [{"cell": "a1", "group": "g-a", "needs": ["b1"]},
                         {"cell": "a2", "group": "g-a", "requires": ["multi"]},
                         {"cell": "b1", "group": "g-b"}]})
    }

    #[test]
    fn a_group_has_what_its_members_wait_for() {
        let groups = json!(["g-a"]);
        assert_eq!(
            group_environments(&decl(), &groups).unwrap(),
            [json!("multi")]
        );
        assert!(misplaced_cells(&decl()).unwrap().is_empty());
        let mut alone = decl();
        alone["cells"][0]["needs"] = json!([]);
        let wrong = misplaced_cells(&alone).unwrap();
        assert_eq!(wrong, [(json!("a2"), vec![json!("multi")])]);
    }

    #[test]
    fn the_last_phase_waits_for_needs() {
        let (done, none) = (json!({"a1": {"prepare": "done"}}), json!({}));
        let (a1, change) = (json!("a1"), json!("change"));
        let got = phase_blockers(&decl(), &done, &none, &a1, &change).unwrap();
        assert_eq!(got, ["needs b1: gate g-b is not passed"]);
        let got = phase_blockers(&decl(), &none, &none, &a1, &json!("plan"));
        assert!(matches!(got, Err(PmError::Internal(m)) if m.starts_with("ValueError: ")));
    }

    #[test]
    fn a_stopped_member_holds_the_members_and_a_waiting_one_the_gate() {
        let mut d = decl();
        d["cells"][0]["state"] = json!("waiting");
        d["cells"][2]["state"] = json!("stopped");
        let held = held_groups(&d, &json!({})).unwrap();
        assert_eq!(held.gates, [json!("g-a"), json!("g-b")]);
        assert_eq!(held.members, [json!("g-b")]);
    }
}
