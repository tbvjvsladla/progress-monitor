//! Pause and resume, and the time a phase is not charged for.
//!
//! These are pure judgments on JSON values as the baseline's functions took them:
//! journey events and hand-overs as objects, times as their ISO 8601 text, lengths in
//! seconds. A value of another shape gets the baseline's error, so every case recorded
//! from the baseline runs through them as it was recorded. Spans come back as JSON
//! lists of two texts, `[from, to]`.

use serde_json::Value;

use crate::error::{PmError, Res};
use crate::py::{as_obj, iterate, type_name, Obj};
use crate::time::{parse_time, Moment};

/// The events that move a whole campaign; the last one says whether it is open or paused.
pub const CAMPAIGN_EVENTS: [&str; 3] = ["campaign-open", "campaign-pause", "campaign-resume"];

/// The journey's objects as the JSON list these functions take.
pub fn json_list(items: &[Obj]) -> Value {
    Value::Array(items.iter().cloned().map(Value::Object).collect())
}

/// `low, high = item` for any iterable of two values.
fn unpack_pair(item: &Value) -> Res<(Value, Value)> {
    if matches!(item, Value::Null | Value::Bool(_) | Value::Number(_)) {
        return Err(PmError::Internal(format!(
            "TypeError: cannot unpack non-iterable {} object",
            type_name(item)
        )));
    }
    match <[Value; 2]>::try_from(iterate(item)?) {
        Ok([low, high]) => Ok((low, high)),
        Err(values) if values.len() < 2 => Err(PmError::Internal(format!(
            "ValueError: not enough values to unpack (expected 2, got {})",
            values.len()
        ))),
        Err(_) => Err(PmError::Internal(
            "ValueError: too many values to unpack (expected 2)".into(),
        )),
    }
}

/// `item.get(key)`: only an object has fields.
fn field<'a>(item: &'a Value, key: &str) -> Res<Option<&'a Value>> {
    Ok(as_obj(item)?.get(key))
}

/// The time a value holds, if it is a text the baseline read as one.
fn moment_of(value: Option<&Value>) -> Option<Moment> {
    value.and_then(Value::as_str).and_then(parse_time)
}

/// The text of a value that reads as a time.
fn time_text(value: Option<&Value>) -> Option<&str> {
    moment_of(value).and(value.and_then(Value::as_str))
}

fn span(from: &str, to: &str) -> Value {
    Value::Array(vec![Value::from(from), Value::from(to)])
}

/// `timedelta.total_seconds()`: the microseconds over 10**6, rounded once.
/// (`us as f64 / 1e6` rounds twice beyond 2**53 microseconds.)
fn total_seconds(us: i64) -> f64 {
    let sign = if us < 0 { "-" } else { "" };
    let us = us.unsigned_abs();
    format!("{sign}{}.{:06}", us / 1_000_000, us % 1_000_000)
        .parse()
        .expect("a sign, digits, a point and six digits read as a float")
}

/// "open" or "paused" by the last campaign-level event, or None before the campaign is opened.
pub fn campaign_state(events: &Value) -> Res<Option<&'static str>> {
    let mut state = None;
    for event in &iterate(events)? {
        match field(event, "event")? {
            Some(Value::String(name)) if CAMPAIGN_EVENTS.contains(&name.as_str()) => {
                state = Some(if name == "campaign-pause" {
                    "paused"
                } else {
                    "open"
                });
            }
            _ => {}
        }
    }
    Ok(state)
}

/// Each pause of the campaign as `[its campaign-pause time, the next campaign-resume time]`,
/// or `[…, moment]` for the pause that has not ended. A pause replaces one still open
/// before it; a pause whose time cannot be read starts nothing, and a resume whose time
/// cannot be read ends the pause without a span.
pub fn pause_spans(events: &Value, moment: &str) -> Res<Vec<Value>> {
    let mut spans = Vec::new();
    let mut start: Option<String> = None;
    for event in &iterate(events)? {
        let (name, utc) = (field(event, "event")?, field(event, "utc")?);
        match name.and_then(Value::as_str) {
            Some("campaign-pause") => start = time_text(utc).map(String::from),
            Some("campaign-resume") => {
                if let (Some(from), Some(to)) = (start.take(), time_text(utc)) {
                    spans.push(span(&from, to));
                }
            }
            _ => {}
        }
    }
    if let Some(from) = start {
        spans.push(span(&from, moment));
    }
    Ok(spans)
}

/// `[asked, answered]` for each answered hand-over of the cell whose two times can be read.
pub fn answered_waits(hitls: &Value, cell: &str) -> Res<Vec<Value>> {
    let mut spans = Vec::new();
    for wait in &iterate(hitls)? {
        let answer = field(wait, "answer")?;
        let of_cell = matches!(field(wait, "cell")?, Some(Value::String(name)) if name == cell);
        let Some(answer @ Value::Object(_)) = answer else {
            continue;
        };
        if !of_cell {
            continue;
        }
        let (asked, answered) = (field(wait, "utc")?, field(answer, "utc")?);
        if let (Some(asked), Some(answered)) = (time_text(asked), time_text(answered)) {
            spans.push(span(asked, answered));
        }
    }
    Ok(spans)
}

/// The seconds inside `[start, end]` that any span covers, counting overlaps once.
/// 0.0 when `start` or `end` cannot be read; a span whose times cannot be read covers nothing.
pub fn covered_seconds(spans: &Value, start: &str, end: &str) -> Res<f64> {
    let (Some(first), Some(last)) = (parse_time(start), parse_time(end)) else {
        return Ok(0.0);
    };
    // each readable span cut to [first, last], as (low, high) microseconds since the epoch
    let mut clipped = Vec::new();
    for item in &iterate(spans)? {
        let (low, high) = unpack_pair(item)?;
        if let (Some(low), Some(high)) = (moment_of(Some(&low)), moment_of(Some(&high))) {
            let (low, high) = (low.utc_us.max(first.utc_us), high.utc_us.min(last.utc_us));
            if high > low {
                clipped.push((low, high));
            }
        }
    }
    clipped.sort_unstable();
    let (mut covered_us, mut covered_to): (i64, Option<i64>) = (0, None);
    for (low, high) in clipped {
        match covered_to {
            Some(edge) if low < edge => {
                if high > edge {
                    covered_us += high - edge;
                    covered_to = Some(high);
                }
            }
            _ => {
                covered_us += high - low;
                covered_to = Some(high);
            }
        }
    }
    Ok(total_seconds(covered_us))
}

/// Past the phase budget once the time the spans cover (answered waits, pauses) is taken off.
/// False when either time cannot be read; the spans are read only past the budget.
pub fn phase_overdue(
    started: Option<&str>,
    moment: &str,
    budget_seconds: f64,
    spans: &Value,
) -> Res<bool> {
    let Some(started) = started else {
        return Ok(false);
    };
    let (Some(begun), Some(current)) = (parse_time(started), parse_time(moment)) else {
        return Ok(false);
    };
    let elapsed = total_seconds(current.utc_us - begun.utc_us);
    if elapsed <= budget_seconds {
        return Ok(false);
    }
    Ok(elapsed - covered_seconds(spans, started, moment)? > budget_seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seconds_are_rounded_once() {
        assert_eq!(total_seconds(9_007_199_254_740_993), 9_007_199_254.740_993);
        assert_ne!(
            9_007_199_254_740_993_i64 as f64 / 1e6,
            9_007_199_254.740_993
        );
        assert_eq!(total_seconds(-1), -0.000_001);
        assert_eq!(total_seconds(0), 0.0);
    }
}
