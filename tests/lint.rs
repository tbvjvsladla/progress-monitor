//! Campaign lint.

mod common;

use std::fs;

use common::Sandbox;

#[test]
fn lint_skips_delegated_scratch_trees() {
    let sb = Sandbox::new();
    let scratch = sb.inst.join("cells/a1/delegate/1/tmp/cache/note.md");
    fs::create_dir_all(scratch.parent().unwrap()).unwrap();
    fs::write(&scratch, "<<FILL>>\n").unwrap();
    sb.assert_lint(); // the delegated scratch tree is skipped
    fs::write(sb.inst.join("cells/a1/note.md"), "<<FILL>>\n").unwrap();
    let report = sb.assert_lint_code(1); // the same text in the cell folder is caught
    let found: Vec<(&str, &str)> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["rule"].as_str().unwrap(), f["path"].as_str().unwrap()))
        .collect();
    assert_eq!(found, [("placeholder-left", "cells/a1/note.md")]);
}
