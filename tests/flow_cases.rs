//! Every case recorded from the baseline's pure judgments of placement and phase
//! conditions (`tests/fixtures/flow_cases.jsonl`: the calls of its tests, edge cases
//! written for it and generated inputs) runs through `progress_monitor::flow` and gives
//! the recorded result, or an error of the recorded type.
//!
//! A case line is `{"fn", "args", "ok"}` or `{"fn", "args", "error": "Type: message"}`.
//! A dict whose keys are not all texts is written `{"$dict": [[key, value], ...]}`.

use progress_monitor::error::{PmError, Res};
use progress_monitor::flow;
use progress_monitor::py::{as_obj, py_str};
use serde_json::{json, Value};

const CASES: &str = include_str!("fixtures/flow_cases.jsonl");

/// The misplaced cells as a case writes that dict.
fn dict(pairs: Vec<(Value, Vec<Value>)>) -> Value {
    if pairs.iter().all(|(key, _)| key.is_string()) {
        let fields = pairs.into_iter().map(|(k, v)| (py_str(&k), json!(v)));
        return Value::Object(fields.collect());
    }
    let pairs: Vec<Value> = pairs.into_iter().map(|(k, v)| json!([k, v])).collect();
    json!({ "$dict": pairs })
}

fn call(name: &str, args: &[Value]) -> Res<Value> {
    Ok(match name {
        "declared_cell" => Value::Object(flow::declared_cell(&args[0], &args[1])?),
        "group_environments" => json!(flow::group_environments(&args[0], &args[1])?),
        "missing_environments" => json!(flow::missing_environments(
            &args[0], &args[1], &args[2], &args[3]
        )?),
        "misplaced" => json!(flow::misplaced(&args[0], as_obj(&args[1])?)?),
        "misplaced_cells" => dict(flow::misplaced_cells(&args[0])?),
        "held_groups" => {
            let held = flow::held_groups(&args[0], &args[1])?;
            json!({"gates": held.gates, "members": held.members})
        }
        "phase_blockers" => json!(flow::phase_blockers(
            &args[0], &args[1], &args[2], &args[3], &args[4]
        )?),
        other => panic!("no such function in the cases: {other}"),
    })
}

/// The exception type of an error text (`Type: message`).
fn error_type(message: &str) -> String {
    message
        .split_once(": ")
        .map_or(message, |(kind, _)| kind)
        .to_string()
}

/// What one call gave: the result, or the error's type name.
fn run(name: &str, args: &[Value]) -> Result<Value, String> {
    call(name, args).map_err(|err| match err {
        PmError::Internal(message) => error_type(&message),
        other => format!("{other:?}"),
    })
}

/// The recorded result in the form [`run`] gives it.
fn expected(case: &Value) -> Result<Value, String> {
    match (case.get("ok"), case.get("error").and_then(Value::as_str)) {
        (_, Some(error)) => Err(error_type(error)),
        (Some(ok), None) => Ok(ok.clone()),
        _ => panic!("no result: {case}"),
    }
}

#[test]
fn recorded_cases_of_the_baseline_match() {
    let mut count = 0;
    let mut failures = Vec::new();
    for line in CASES.lines().filter(|l| !l.trim().is_empty()) {
        let case: Value = serde_json::from_str(line).expect("a case line is JSON");
        let name = case["fn"].as_str().expect("fn is a text");
        let args = case["args"].as_array().expect("args is a list");
        let (want, got) = (expected(&case), run(name, args));
        if want != got {
            failures.push(format!("{line}\n  got {got:?}"));
        }
        count += 1;
    }
    assert_eq!(count, 1388, "the fixture holds every recorded case");
    assert!(
        failures.is_empty(),
        "{} of {count} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
