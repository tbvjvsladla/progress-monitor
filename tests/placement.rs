//! A cell that requires an environment its group cannot have: refused up front, never retried.

mod common;

use common::Sandbox;
use serde_json::{json, Value};

/// The usual sandbox where only group g-b provides `multi`, opened or not.
fn placed(opened: bool) -> Sandbox {
    let sb = Sandbox::with(json!({}), false, &[]);
    sb.edit_decl(|d| {
        let groups = d["groups"].as_array_mut().unwrap();
        let g_b = groups.iter_mut().find(|g| g["group"] == "g-b").unwrap();
        g_b["provides"] = json!(["multi"]);
    });
    if opened {
        sb.ok(&["open"]);
    }
    sb
}

#[test]
fn open_refuses_a_requirement_no_earlier_group_provides() {
    let sb = placed(false);
    sb.set_cell("a1", json!({"requires": ["multi"]})); // g-a does not wait for g-b
    let data = sb.no(&["open"]);
    assert_eq!(
        (&data["refused"], &data["cells"]),
        (&json!("environment-unavailable"), &json!({"a1": ["multi"]}))
    );
    // now it waits for the group that provides
    sb.set_cell("a1", json!({"requires": ["multi"], "needs": ["b1"]}));
    sb.ok(&["open"]);
}

#[test]
fn running_change_is_not_retried_but_handed_over() {
    let sb = placed(true);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    sb.ok(&["phase", "close", "a1", "prepare"]);
    sb.ok(&["phase", "start", "a1", "change"]);
    sb.set_cell("a1", json!({"requires": ["multi"]})); // the hidden dependency surfaces mid-run
    let refused = sb.no(&["phase", "close", "a1", "change"]);
    let problems: Vec<&str> = refused["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap())
        .collect();
    assert!(problems.join(" ").contains("requires multi"));
    assert_eq!(
        sb.no(&["phase", "retry", "a1", "change"])["refused"],
        "conditions-unmet"
    );
    assert_eq!(sb.kinds_of("a1"), ["misplaced"]); // no phase-running, so no retry
    let status = sb.ok(&["status"]);
    let cells = status["cells"].as_array().unwrap();
    let cell = cells.iter().find(|c| c["cell"] == "a1").unwrap();
    assert_eq!(cell["missing_environments"], json!(["multi"]));
    for _ in 0..8 {
        sb.hook();
    }
    let hangs: Vec<Value> = sb
        .events("hang")
        .into_iter()
        .filter(|e| e["item"].as_str().unwrap().starts_with("misplaced"))
        .map(|e| e["directive"].clone())
        .collect();
    assert!(!hangs.is_empty());
    assert!(hangs.iter().all(|directive| directive == "bypass"));
    sb.ok(&[
        "hitl",
        "open",
        "--cell",
        "a1",
        "--kind",
        "placement",
        "--question",
        "where does it go?",
    ]);
    assert!(!sb.kinds().contains(&"misplaced".to_string()));
}

#[test]
fn add_and_move_check_the_destination() {
    let sb = placed(true);
    let spec = sb.spec("a3", "g-a", json!({"requires": ["multi"]}));
    let data = sb.no(&["cell", "add", &spec]);
    assert_eq!(
        (&data["refused"], &data["missing"]),
        (&json!("environment-unavailable"), &json!(["multi"]))
    );
    sb.ok(&[
        "cell",
        "add",
        &sb.spec("b2", "g-b", json!({"requires": ["multi"]})),
    ]);
    assert_eq!(sb.cell("b2")["requires"], json!(["multi"]));
    sb.set_cell("a1", json!({"requires": ["multi"]}));
    sb.ok(&[
        "cell",
        "move",
        "a1",
        "g-b",
        "--reason",
        "multi exists only from g-b",
    ]);
    assert_eq!(
        sb.no(&["cell", "move", "b2", "g-a", "--reason", "back"])["refused"],
        "environment-unavailable"
    );
    sb.assert_lint();
}
