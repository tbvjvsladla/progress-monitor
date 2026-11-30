//! Every case recorded from the baseline's pure judgments of pause and resume
//! (`tests/fixtures/pause_cases.jsonl`: the calls of its tests, edge cases written for
//! it and generated inputs) runs through `progress_monitor::pause` and gives the
//! recorded result, or an error of the recorded type.
//!
//! A case line is `{"fn", "args", "ok"}` or `{"fn", "args", "error": "Type: message"}`.
//! Values JSON cannot hold are marked: `{"$float": text}` a float, `{"$num": text}` a
//! float such as `Infinity` or `-0`, `{"$undefined": true}` an absent value.

use progress_monitor::error::PmError;
use progress_monitor::pause;
use progress_monitor::time::parse_time;
use serde_json::Value;

const CASES: &str = include_str!("fixtures/pause_cases.jsonl");

/// The float a number or a `$float`/`$num` mark holds.
fn float(value: &Value) -> f64 {
    let text = match value {
        Value::Number(n) => n.to_string(),
        Value::Object(mark) => match (mark.get("$float"), mark.get("$num")) {
            (Some(Value::String(t)), None) | (None, Some(Value::String(t))) => t.clone(),
            _ => panic!("not a float mark: {value}"),
        },
        _ => panic!("not a float: {value}"),
    };
    match text.as_str() {
        "Infinity" => f64::INFINITY,
        "-Infinity" => f64::NEG_INFINITY,
        "NaN" => f64::NAN,
        other => other
            .parse()
            .unwrap_or_else(|_| panic!("not a float text: {other}")),
    }
}

/// An optional text argument: absent or null is None.
fn optional_text(value: &Value) -> Option<&str> {
    match value {
        Value::Null => None,
        Value::Object(mark) if mark.get("$undefined") == Some(&Value::Bool(true)) => None,
        Value::String(text) => Some(text),
        other => panic!("not an optional text: {other}"),
    }
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a text: {value}"))
}

/// What one call gave: `Ok` with the result as the case writes it, or the error's type name.
fn run(name: &str, args: &[Value]) -> Result<Value, String> {
    let error_type = |err: PmError| match err {
        PmError::Internal(message) => message
            .split_once(": ")
            .map_or(message.clone(), |(kind, _)| kind.to_string()),
        other => format!("{other:?}"),
    };
    let got = match name {
        // the executor's reading of a time; the baseline's datetime has no JSON form
        "parse_time" => Ok(Value::from(
            args[0].as_str().and_then(parse_time).map(|_| "a time"),
        )),
        "campaign_state" => pause::campaign_state(&args[0]).map(Value::from),
        "pause_spans" => pause::pause_spans(&args[0], text(&args[1])).map(Value::Array),
        "answered_waits" => pause::answered_waits(&args[0], text(&args[1])).map(Value::Array),
        "covered_seconds" => {
            pause::covered_seconds(&args[0], text(&args[1]), text(&args[2])).map(Value::from)
        }
        "phase_overdue" => pause::phase_overdue(
            optional_text(&args[0]),
            text(&args[1]),
            float(&args[2]),
            &args[3],
        )
        .map(Value::Bool),
        other => panic!("no such function in the cases: {other}"),
    };
    got.map_err(error_type)
}

/// The recorded result in the form [`run`] gives it.
fn expected(name: &str, case: &Value) -> Result<Value, String> {
    if let Some(error) = case.get("error") {
        let error = text(error);
        return Err(error
            .split_once(": ")
            .map_or(error, |(kind, _)| kind)
            .to_string());
    }
    let ok = case
        .get("ok")
        .unwrap_or_else(|| panic!("no result: {case}"));
    Ok(match name {
        "parse_time" if !ok.is_null() => panic!("a recorded time result: {case}"),
        "covered_seconds" => Value::from(float(ok)),
        _ => ok.clone(),
    })
}

#[test]
fn recorded_cases_of_the_baseline_match() {
    let mut count = 0;
    let mut failures = Vec::new();
    for line in CASES.lines().filter(|l| !l.trim().is_empty()) {
        let case: Value = serde_json::from_str(line).expect("a case line is JSON");
        let name = text(&case["fn"]);
        let args = case["args"].as_array().expect("args is a list");
        let (want, got) = (expected(name, &case), run(name, args));
        if want != got {
            failures.push(format!("{line}\n  got {got:?}"));
        }
        count += 1;
    }
    assert_eq!(count, 1211, "the fixture holds every recorded case");
    assert!(
        failures.is_empty(),
        "{} of {count} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}
