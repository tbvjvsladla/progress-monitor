//! Integration tests for progress-monitor 2.4.0 features:
//! cell types, verify plan/close, 3-tier coverage/deps reuse, overlay comparison,
//! unexpected-items/--allow-extra, receipts import + manifest, index rebuild,
//! history, gate run integration, and Antigravity CLI (agy) stop-hook & init.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;

use common::{clean_command, s, Sandbox, PM};
use progress_monitor::jsonio::digest_bytes;
use serde_json::{json, Value};

fn setup_verify_sandbox() -> (Sandbox, Value) {
    let sb = Sandbox::new();
    sb.commit(
        "src/mod_a.py",
        "def f1():\n    return 1\n\ndef f2():\n    return 2\n",
        "add mod_a",
    );
    sb.commit("src/mod_b.py", "def g1():\n    return 10\n", "add mod_b");
    sb.commit("src/mod_c.py", "def h1():\n    return 100\n", "add mod_c");
    sb.commit("tests/test_a.py", "assert True\n", "add test_a");
    sb.commit("harness/runner.py", "print('runner')\n", "add runner");
    let catalog = json!({
        "items": [
            {"id": "item.cov", "layer": "core", "applies": ["1.0", "2.0"], "mode": "fast",
             "test_code": "tests/test_a.py"},
            {"id": "item.dep", "layer": "core", "applies": "any", "mode": "fast",
             "deps": ["src/mod_b.py"], "test_code": "tests/test_a.py"},
            {"id": "item.root", "layer": "core", "applies": "any", "mode": "fast"},
            {"id": "item.flaky", "layer": "core", "applies": "any", "flaky": true},
            {"id": "item.inactive", "layer": "core", "applies": "any", "active": false},
            {"id": "item.wrong_layer", "layer": "other", "applies": "any"},
            {"id": "item.wrong_ver", "layer": "core", "applies": ["3.0"]},
            {"id": "item.filtered_mode", "layer": "core", "applies": "any", "mode": "slow"},
        ]
    });
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&catalog).unwrap() + "\n"),
        "add catalog",
    );
    let plan_cfg = json!({
        "catalog": "catalog.json",
        "layer": "core",
        "version": "1.0",
        "deps_root": "src",
        "harness_paths": ["harness/runner.py"],
        "common_axes": {"suite": "smoke", "allowed_modes": ["fast"]},
        "axis_filters": {"mode": "allowed_modes"},
        "arms": [{"arm": "arm1", "axes": {"profile": "p1"}}],
        "pass_equivalents": ["EQUIV_OK"],
        "accepted": [{"item": "item.dep", "axes": {"profile": "p1"}, "quote": "known issue", "ref": "plan §2"}],
    });
    sb.set_cell(
        "b1",
        json!({"type": "verify", "run": {"kind": "functional", "plan": plan_cfg}}),
    );
    sb.set_cell("a1", json!({"type": "build"}));
    (sb, plan_cfg)
}

fn by_item(rows: &Value) -> HashMap<String, Value> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| (r["item"].as_str().unwrap().to_string(), r.clone()))
        .collect()
}

#[test]
fn type_enforced_cell_add_and_contradictions() {
    let sb = Sandbox::new();
    sb.edit_decl(|d| {
        d["type_enforced"] = json!(true);
        for c in d["cells"].as_array_mut().unwrap() {
            c["type"] = json!("build");
        }
    });
    let err = sb.no_code(&["cell", "add", &sb.spec("a3", "g-a", json!({}))], 2);
    assert!(err["error"]
        .as_str()
        .unwrap()
        .contains("cell-type-required"));
    let bad = sb.no_code(
        &[
            "cell",
            "add",
            &sb.spec("a3", "g-a", json!({"type": "bogus"})),
        ],
        2,
    );
    assert!(bad["error"].as_str().unwrap().contains("spec.type"));

    let diag_bad = sb.no(&[
        "cell",
        "add",
        &sb.spec(
            "d1",
            "g-a",
            json!({"type": "diagnose", "run": {"plan": {"catalog": "cat.json"}}}),
        ),
    ]);
    assert_eq!(diag_bad["refused"], "cell-type-contradiction");
    let meas_bad = sb.no(&[
        "cell",
        "add",
        &sb.spec(
            "m1",
            "g-a",
            json!({"type": "measure", "run": {"kind": "functional"}}),
        ),
    ]);
    assert_eq!(meas_bad["refused"], "cell-type-contradiction");

    let added = sb.ok(&[
        "cell",
        "add",
        &sb.spec("a3", "g-a", json!({"type": "verify"})),
    ]);
    assert_eq!(added["type"], "verify");
    assert_eq!(sb.cell("a3")["type"], "verify");
    assert_eq!(sb.events("cell-add").last().unwrap()["type"], "verify");
    let status = sb.ok(&["status"]);
    let status_cell = status["cells"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["cell"] == "a3")
        .unwrap();
    assert_eq!(status_cell["type"], "verify");
    sb.assert_lint();
}

#[test]
fn type_set_and_backfill() {
    let sb = Sandbox::new();
    sb.ok(&["cell", "add", &sb.spec("diag-net", "g-a", json!({}))]);
    sb.ok(&[
        "cell",
        "add",
        &sb.spec("perf-1", "g-b", json!({"run": {"kind": "measure"}})),
    ]);
    sb.ok(&[
        "cell",
        "add",
        &sb.spec("func-1", "g-b", json!({"run": {"kind": "functional"}})),
    ]);

    let dry = sb.ok(&["type", "backfill"]);
    assert_eq!(dry["mode"], "dry-run");
    assert_eq!(dry["applied"], 0);
    let proposed_map: HashMap<String, String> = dry["proposed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["cell"].as_str().unwrap().to_string(),
                p["type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(proposed_map["a1"], "build");
    assert_eq!(proposed_map["perf-1"], "measure");
    assert_eq!(proposed_map["func-1"], "verify");
    assert!(!proposed_map.contains_key("diag-net"));
    let candidates: Vec<&str> = dry["review_candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["cell"].as_str().unwrap())
        .collect();
    assert_eq!(candidates, vec!["diag-net"]);
    assert!(sb.cell("a1").get("type").is_none());

    let applied = sb.ok(&["type", "backfill", "--apply"]);
    assert_eq!(applied["mode"], "apply");
    assert_eq!(
        applied["applied"].as_u64().unwrap() as usize,
        proposed_map.len()
    );
    assert_eq!(sb.cell("a1")["type"], "build");
    assert_eq!(sb.cell("perf-1")["type"], "measure");
    assert_eq!(sb.cell("func-1")["type"], "verify");
    assert!(sb.cell("diag-net").get("type").is_none());
    assert_eq!(sb.events("type-backfill").len(), 1);

    sb.ok(&[
        "type",
        "set",
        "diag-net",
        "diagnose",
        "--reason",
        "confirmed diagnostic cell",
    ]);
    assert_eq!(sb.cell("diag-net")["type"], "diagnose");
    assert_eq!(sb.events("cell-type-set").last().unwrap()["to"], "diagnose");

    sb.set_group("g-b", &[]);
    let refused = sb.no(&[
        "type",
        "set",
        "b1",
        "verify",
        "--reason",
        "no checks or run",
    ]);
    assert_eq!(refused["refused"], "cell-type-contradiction");

    sb.edit_decl(|d| d["type_enforced"] = json!(true));
    sb.assert_lint();
}

#[test]
fn verify_eligibility_and_filtering() {
    let (sb, _) = setup_verify_sandbox();
    let refused = sb.no(&["verify", "plan", "a1"]);
    assert_eq!(refused["refused"], "cell-not-verify");

    let res = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(res["reused_all"], false);
    let item_ids: Vec<&str> = res["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["item"].as_str().unwrap())
        .collect();
    assert_eq!(
        item_ids,
        vec!["item.cov", "item.dep", "item.root", "item.flaky"]
    );
    let map = by_item(&res["items"]);
    assert_eq!(
        map["item.cov"]["axes"],
        json!({"suite": "smoke", "profile": "p1"})
    );
    assert_eq!(map["item.flaky"]["disposition"], "flaky-run");
    assert_eq!(map["item.cov"]["disposition"], "run");
    assert_eq!(map["item.cov"]["why"], json!(["no-prior-result"]));
    assert_eq!(
        map["item.dep"]["accepted"],
        json!({"quote": "known issue", "ref": "plan §2"})
    );

    let arm_file = Sandbox::read(&sb.inst.join(res["arm_files"]["arm1"].as_str().unwrap()));
    let arm_ids: Vec<&str> = arm_file["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert_eq!(arm_ids, item_ids);
}

#[test]
fn three_tier_reuse_coverage_insertion_add_delete_and_full() {
    let (sb, _) = setup_verify_sandbox();
    sb.edit_decl(|d| {
        let cell = d["cells"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c["cell"] == "b1")
            .unwrap();
        cell["run"]["plan"]["accepted"] = json!([]);
        cell["run"]["plan"]["flaky"] = json!([]);
    });
    let mut cat = Sandbox::read(&sb.target.join("catalog.json"));
    for entry in cat["items"].as_array_mut().unwrap() {
        if entry["id"] == "item.flaky" {
            entry["active"] = json!(false);
        }
    }
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "disable flaky for tier test",
    );

    let p1 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p1["counts"]["to_run"], 3);

    let out1 = sb.tmp.join("out1");
    fs::create_dir(&out1).unwrap();
    Sandbox::write(
        &out1.join("items.json"),
        &json!({
            "env": {"host": "node-1", "driver": "1.0"},
            "items": [
                {"item": "item.cov", "result": "EQUIV_OK"},
                {"item": "item.dep", "result": "PASS"},
                {"item": "item.root", "result": "FAIL"},
            ]
        }),
    );
    Sandbox::write(
        &out1.join("coverage.json"),
        &json!({
            "items": {
                "item.cov": {"status": "complete", "files": {"src/mod_a.py": [1, 2]}},
                "item.dep": {"status": "partial", "files": {"src/mod_b.py": [1]}},
            }
        }),
    );
    let c1 = sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out1),
        "--ref",
        "runs/r1.md",
    ]);
    assert_eq!(c1["result"], "FAIL");
    let sidecar_rel = c1["coverage_sidecar"].as_str().unwrap();
    let cov_doc = Sandbox::read(&sb.inst.join(sidecar_rel));
    assert_eq!(
        cov_doc["items"]["arm1::item.cov"]["files"]["src/mod_a.py"],
        json!([[1, 2]])
    );

    sb.commit(
        "src/mod_a.py",
        "def f1():\n    return 1\n\ndef f2():\n    return 222\n",
        "edit uncovered line",
    );
    let p2 = sb.ok(&["verify", "plan", "b1"]);
    let m2 = by_item(&p2["items"]);
    assert_eq!(m2["item.cov"]["disposition"], "reused");
    assert_eq!(m2["item.dep"]["disposition"], "reused");
    assert_eq!(m2["item.root"]["disposition"], "run");
    assert!(m2["item.root"]["why"][0]
        .as_str()
        .unwrap()
        .starts_with("deps-root-changed:"));

    let out2 = sb.tmp.join("out2");
    fs::create_dir(&out2).unwrap();
    Sandbox::write(
        &out2.join("items.json"),
        &json!({"items": [{"item": "item.root", "result": "PASS"}]}),
    );
    let c2 = sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out2),
        "--ref",
        "runs/r2.md",
    ]);
    assert_eq!(c2["result"], "PASS");

    let p3 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p3["reused_all"], true);
    let c3 = sb.ok(&["verify", "close", "b1", "--ref", "runs/r3-reused.md"]);
    assert_eq!(c3["result"], "PASS");

    sb.commit(
        "src/mod_a.py",
        "def f1():\n    return 1\n    # inserted\n\ndef f2():\n    return 222\n",
        "pure insertion adjacent to covered line 2",
    );
    let p4 = sb.ok(&["verify", "plan", "b1"]);
    let m4 = by_item(&p4["items"]);
    assert_eq!(m4["item.cov"]["disposition"], "run");
    assert!(m4["item.cov"]["why"][0]
        .as_str()
        .unwrap()
        .starts_with("covered-line: src/mod_a.py:"));
    assert_eq!(m4["item.dep"]["disposition"], "reused");

    sb.commit("src/mod_b.py", "def g1():\n    return 99\n", "edit mod_b");
    let p5 = sb.ok(&["verify", "plan", "b1"]);
    let m5 = by_item(&p5["items"]);
    assert_eq!(m5["item.dep"]["disposition"], "run");
    assert_eq!(m5["item.dep"]["why"], json!(["dep-changed: src/mod_b.py"]));

    sb.commit("src/new_file.py", "X = 1\n", "add new file under deps_root");
    let p6 = sb.ok(&["verify", "plan", "b1"]);
    let m6 = by_item(&p6["items"]);
    assert_eq!(m6["item.cov"]["disposition"], "run");
    assert_eq!(
        m6["item.cov"]["why"],
        json!(["file-added-or-deleted: src/new_file.py"])
    );

    let p_full = sb.ok(&[
        "verify",
        "plan",
        "b1",
        "--full",
        "--reason",
        "release check",
    ]);
    assert_eq!(p_full["counts"]["run"], 3);
    assert_eq!(
        p_full["items"][0]["why"],
        json!(["forced-full: release check"])
    );
}

#[test]
fn overlay_dir_and_tar_ignore_fields_and_close_mismatch() {
    let (sb, _) = setup_verify_sandbox();
    let cat = json!({"items": [{"id": "item.ov", "layer": "core", "applies": "any", "deps": ["src/mod_a.py"]}]});
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "single item catalog",
    );
    sb.edit_decl(|d| {
        let cell = d["cells"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c["cell"] == "b1")
            .unwrap();
        cell["run"]["plan"]["overlay_ignore_fields"] =
            json!({"meta/info.json": ["label", "build.stamp"]});
        cell["run"]["plan"]["accepted"] = json!([]);
    });

    let ov1 = sb.tmp.join("ov1");
    fs::create_dir_all(ov1.join("meta")).unwrap();
    fs::write(
        ov1.join("meta/info.json"),
        serde_json::to_string(&json!({"label": "rc1", "build": {"stamp": "t1", "abi": 1}}))
            .unwrap(),
    )
    .unwrap();
    fs::write(ov1.join("bin.dat"), b"\x00\x01\x02").unwrap();

    let p1 = sb.ok(&["verify", "plan", "b1", "--overlay-ref", &s(&ov1)]);
    assert_eq!(p1["counts"]["to_run"], 1);
    let out1 = sb.tmp.join("out_ov1");
    fs::create_dir(&out1).unwrap();
    Sandbox::write(
        &out1.join("items.json"),
        &json!({"items": [{"item": "item.ov", "result": "PASS"}]}),
    );
    sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out1),
        "--ref",
        "runs/ov1.md",
    ]);

    let ov2_dir = sb.tmp.join("ov2_src");
    fs::create_dir_all(ov2_dir.join("meta")).unwrap();
    fs::write(
        ov2_dir.join("meta/info.json"),
        serde_json::to_string(&json!({"label": "rc2", "build": {"stamp": "t2", "abi": 1}}))
            .unwrap(),
    )
    .unwrap();
    fs::write(ov2_dir.join("bin.dat"), b"\x00\x01\x02").unwrap();
    let ov2_tar = sb.tmp.join("ov2.tar.gz");
    let tar_status = Command::new("tar")
        .args([
            "-czf",
            &s(&ov2_tar),
            "-C",
            &s(&ov2_dir),
            "meta/info.json",
            "bin.dat",
        ])
        .status()
        .expect("run tar");
    assert!(tar_status.success());

    let p2 = sb.ok(&["verify", "plan", "b1", "--overlay-ref", &s(&ov2_tar)]);
    assert_eq!(p2["reused_all"], true);
    assert_eq!(p2["items"][0]["disposition"], "reused");

    let ov3 = sb.tmp.join("ov3");
    fs::create_dir_all(ov3.join("meta")).unwrap();
    fs::write(
        ov3.join("meta/info.json"),
        serde_json::to_string(&json!({"label": "rc3", "build": {"stamp": "t3", "abi": 1}}))
            .unwrap(),
    )
    .unwrap();
    fs::write(ov3.join("bin.dat"), b"\x00\x01\xff").unwrap();
    let p3 = sb.ok(&["verify", "plan", "b1", "--overlay-ref", &s(&ov3)]);
    assert_eq!(p3["reused_all"], false);
    assert_eq!(p3["items"][0]["why"], json!(["overlay-changed: bin.dat"]));

    let p4 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p4["reused_all"], true);
    let out4 = sb.tmp.join("out_ov4");
    fs::create_dir_all(out4.join("overlay/meta")).unwrap();
    fs::copy(
        ov3.join("meta/info.json"),
        out4.join("overlay/meta/info.json"),
    )
    .unwrap();
    fs::copy(ov3.join("bin.dat"), out4.join("overlay/bin.dat")).unwrap();
    let c4 = sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out4),
        "--ref",
        "runs/ov4.md",
    ]);
    assert_eq!(c4["result"], "ERROR");
    let rec4 = Sandbox::read(&sb.inst.join(c4["receipt"].as_str().unwrap()));
    assert_eq!(rec4["items"][0]["error"], "overlay-mismatch");

    let p5 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p5["reused_all"], false);
    assert_eq!(p5["items"][0]["disposition"], "run");
    assert!(p5["items"][0]["why"][0]
        .as_str()
        .unwrap()
        .contains("overlay-mismatch"));
}

#[test]
fn unexpected_items_refused_and_allow_extra_and_accepted_verdict() {
    let (sb, _) = setup_verify_sandbox();
    let cat = json!({"items": [{"id": "item.dep", "layer": "core", "applies": "any", "deps": ["src/mod_b.py"]}]});
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "single dep catalog",
    );
    sb.ok(&["verify", "plan", "b1"]);

    let out = sb.tmp.join("out_extra");
    fs::create_dir(&out).unwrap();
    Sandbox::write(
        &out.join("items.json"),
        &json!({"items": [
            {"item": "item.dep", "result": "FAIL"},
            {"item": "item.rogue", "result": "PASS"},
        ]}),
    );
    let refused = sb.no(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out),
        "--ref",
        "runs/e1.md",
    ]);
    assert_eq!(refused["refused"], "unexpected-items");

    let closed = sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out),
        "--ref",
        "runs/e1.md",
        "--allow-extra",
    ]);
    assert_eq!(closed["result"], "PASS");
    assert_eq!(closed["extra_items"], 1);
    let rec = Sandbox::read(&sb.inst.join(closed["receipt"].as_str().unwrap()));
    assert_eq!(rec["extra_items"][0]["reusable"], false);

    let p2 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p2["items"][0]["disposition"], "inherited-fail");
    assert!(!p2["items"][0]["accepted"].is_null());
}

#[test]
fn diff_deleted_double_dash_line_does_not_clobber_header() {
    let sb = Sandbox::new();
    sb.commit(
        "a/query.sql",
        "-- header comment\nSELECT 1;\nSELECT 2;\nSELECT 3;\n",
        "add sql",
    );
    let cat = json!({"items": [{"id": "item.sql", "layer": "core", "applies": "any"}]});
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "add catalog",
    );
    sb.set_cell(
        "b1",
        json!({
            "type": "verify",
            "run": {
                "kind": "functional",
                "plan": {
                    "catalog": "catalog.json",
                    "layer": "core",
                    "deps_root": "a",
                    "arms": [{"arm": "arm1", "axes": {}}],
                }
            }
        }),
    );
    sb.ok(&["verify", "plan", "b1"]);

    let out1 = sb.tmp.join("out_sql1");
    fs::create_dir(&out1).unwrap();
    Sandbox::write(
        &out1.join("items.json"),
        &json!({"items": [{"item": "item.sql", "result": "PASS"}]}),
    );
    Sandbox::write(
        &out1.join("coverage.json"),
        &json!({"items": {"item.sql": {"status": "complete", "files": {"a/query.sql": [4]}}}}),
    );
    sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&out1),
        "--ref",
        "runs/sql1.md",
    ]);

    sb.git(&["config", "diff.noprefix", "true"]);
    sb.commit(
        "a/query.sql",
        "SELECT 1;\nSELECT 2;\nSELECT 4;\n",
        "delete -- line and edit covered line 4",
    );
    let p2 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p2["reused_all"], false);
    assert_eq!(p2["items"][0]["disposition"], "run");
    assert_eq!(
        p2["items"][0]["why"],
        json!(["covered-line: a/query.sql:4"])
    );
}

#[test]
fn receipts_import_manifest_index_rebuild_and_history() {
    let sb = Sandbox::new();
    sb.commit("src/core.py", "VAL = 1\n", "add core");
    let cat = json!({"items": [{"id": "it.one", "layer": "core", "applies": "any", "deps": ["src/core.py"]}]});
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "add catalog",
    );
    let plan_cfg = json!({
        "catalog": "catalog.json",
        "layer": "core",
        "deps_root": "src",
        "arms": [{"arm": "a", "axes": {"runner": "v2"}}],
    });
    sb.set_cell(
        "b1",
        json!({"type": "verify", "run": {"kind": "functional", "plan": plan_cfg}}),
    );

    let seed_out = sb.tmp.join("seed_out");
    fs::create_dir(&seed_out).unwrap();
    let items_path = seed_out.join("items.json");
    Sandbox::write(
        &items_path,
        &json!({"items": [{"item": "it.one", "result": "PASS"}]}),
    );
    let manifest = sb.tmp.join("MANIFEST.sha256");
    let digest = digest_bytes(&fs::read(&items_path).unwrap());
    fs::write(&manifest, format!("{digest}  items.json\n")).unwrap();

    let imp = sb.ok(&[
        "receipts",
        "import",
        "b1",
        "--out",
        &s(&seed_out),
        "--ref",
        "runs/seed.md",
        "--manifest",
        &s(&manifest),
        "--manifest-root",
        &s(&seed_out),
    ]);
    assert_eq!(imp["imported"], true);
    assert_eq!(imp["result"], "PASS");

    fs::write(&manifest, format!("{}  items.json\n", "0".repeat(64))).unwrap();
    let bad = sb.no(&[
        "receipts",
        "import",
        "b1",
        "--out",
        &s(&seed_out),
        "--ref",
        "runs/seed2.md",
        "--manifest",
        &s(&manifest),
        "--manifest-root",
        &s(&seed_out),
    ]);
    assert_eq!(bad["refused"], "manifest-mismatch");

    let p1 = sb.ok(&["verify", "plan", "b1"]);
    assert_eq!(p1["reused_all"], true);
    assert_eq!(p1["items"][0]["disposition"], "reused");

    let idx = sb.inst.join("receipts-index.jsonl");
    assert!(idx.is_file());
    fs::remove_file(&idx).unwrap();
    let hist = sb.ok(&[
        "history",
        "--item",
        "it.one",
        "--axis",
        "runner=v2",
        "--cell",
        "b1",
    ]);
    assert_eq!(hist["count"], 1);
    assert_eq!(hist["entries"][0]["imported"], true);
    assert!(idx.is_file());

    let rebuilt = sb.ok(&["index", "rebuild"]);
    assert_eq!(rebuilt["entries"], 1);
}

#[test]
fn gate_run_local_verify_cmd_and_external_verify_cell() {
    let sb = Sandbox::new();
    sb.commit("src/core.py", "VAL = 1\n", "add core");
    let cat = json!({"items": [{"id": "it.one", "layer": "core", "applies": "any", "deps": ["src/core.py"]}]});
    sb.commit(
        "catalog.json",
        &(serde_json::to_string_pretty(&cat).unwrap() + "\n"),
        "add catalog",
    );
    let counter = sb.tmp.join("run_count.txt");
    let runner_script = sb.tmp.join("local_runner.py");
    fs::write(
        &runner_script,
        format!(
            "import json, os\n\
             from pathlib import Path\n\
             cnt = Path({:?})\n\
             cnt.write_text(str(int(cnt.read_text()) + 1 if cnt.exists() else 1))\n\
             out = Path(os.environ['PM_VERIFY_OUT'])\n\
             plan = json.loads(Path(os.environ['PM_VERIFY_PLAN']).read_text())\n\
             to_run = [r['item'] for r in plan['items'] if r['disposition'] in ('run', 'flaky-run')]\n\
             (out / 'items.json').write_text(json.dumps({{'items': [{{'item': i, 'result': 'PASS'}} for i in to_run]}}))\n",
            s(&counter)
        ),
    )
    .unwrap();
    let plan_cfg = json!({
        "catalog": "catalog.json",
        "layer": "core",
        "deps_root": "src",
        "arms": [{"arm": "a", "axes": {}}],
    });
    sb.set_group("g-b", &[]);
    sb.set_cell(
        "b1",
        json!({
            "type": "verify",
            "run": {
                "kind": "functional",
                "cmd": format!("python3 -B {}", s(&runner_script)),
                "plan": plan_cfg,
            }
        }),
    );
    sb.finish(&["b1"]);

    let g1 = sb.ok(&["gate", "run", "g-b"]);
    assert_eq!(g1["state"], "passed");
    assert_eq!(fs::read_to_string(&counter).unwrap(), "1");
    assert_eq!(sb.cell("b1")["state"], "closed");
    sb.assert_lint();

    sb.ok(&["gate", "reopen", "g-b", "--reason", "recheck"]);
    let g2 = sb.ok(&["gate", "run", "g-b"]);
    assert_eq!(g2["state"], "passed");
    assert_eq!(fs::read_to_string(&counter).unwrap(), "1");
    assert_eq!(g2["checks"][0]["reason"], "reused-all");
    sb.assert_lint();

    sb.ok(&["gate", "reopen", "g-b", "--reason", "switch external"]);
    sb.set_cell(
        "b1",
        json!({"type": "verify", "run": {"kind": "functional", "plan": plan_cfg}}),
    );
    sb.commit(
        "src/core.py",
        "VAL = 2\n",
        "move head so old receipt does not match",
    );
    let pending = sb.no(&["gate", "run", "g-b"]);
    assert_eq!(pending["refused"], "gate-pending");
    assert_eq!(pending["checks"][0]["reason"], "no-verify-receipt");

    sb.ok(&["verify", "plan", "b1"]);
    let ext_out = sb.tmp.join("ext_out");
    fs::create_dir(&ext_out).unwrap();
    Sandbox::write(
        &ext_out.join("items.json"),
        &json!({"items": [{"item": "it.one", "result": "PASS"}]}),
    );
    sb.ok(&[
        "verify",
        "close",
        "b1",
        "--out",
        &s(&ext_out),
        "--ref",
        "runs/ext.md",
    ]);
    let g3 = sb.ok(&["gate", "run", "g-b"]);
    assert_eq!(g3["state"], "passed");
    sb.assert_lint();
}

#[test]
fn agy_stop_hook_contract_and_init_all() {
    let sb = Sandbox::new();
    let (code, data) = sb.pm_stdin(
        &["stop-hook", "--harness", "agy"],
        &json!({"conversationId": "c1", "terminationReason": "USER_CANCELED"}).to_string(),
    );
    assert_eq!((code, data), (0, Some(json!({}))));
    assert!(sb.monitor()["session"].is_null());

    let (code, data) = sb.pm_stdin(
        &["stop-hook", "--harness", "agy"],
        &json!({"conversationId": "c1", "terminationReason": "NO_TOOL_CALL", "fullyIdle": false})
            .to_string(),
    );
    assert_eq!((code, data), (0, Some(json!({}))));
    assert_eq!(sb.monitor()["session"], "c1");

    let (code, data) = sb.pm_stdin(
        &["stop-hook", "--harness", "agy"],
        &json!({"conversationId": "c1", "terminationReason": "NO_TOOL_CALL", "fullyIdle": true})
            .to_string(),
    );
    assert_eq!(code, 0);
    let data = data.unwrap();
    assert_eq!(data["decision"], "continue");
    assert!(data["reason"].as_str().unwrap().contains("phase start"));

    let (code, data) = sb.pm_stdin(
        &["stop-hook", "--harness", "agy"],
        &json!({"conversationId": "c2", "terminationReason": "NO_TOOL_CALL"}).to_string(),
    );
    assert_eq!((code, data), (0, Some(json!({}))));

    fs::remove_file(sb.base.join("ACTIVE")).unwrap();
    let (code, data) = sb.pm_stdin(
        &["stop-hook", "--harness", "agy"],
        &json!({"conversationId": "c1"}).to_string(),
    );
    assert_eq!((code, data), (0, Some(json!({}))));

    // init --harness both keeps claude+codex; --harness all adds agy (.agents/hooks.json)
    let project = sb.tmp.join("init_project");
    fs::create_dir(&project).unwrap();
    let both = clean_command(PM)
        .args(["init", "--harness", "both"])
        .env("PM_PROJECT_ROOT", &project)
        .output()
        .expect("run pm init both");
    assert!(both.status.success());
    let both_json: Value = serde_json::from_slice(&both.stdout).unwrap();
    let both_names: Vec<&str> = both_json["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["harness"].as_str().unwrap())
        .collect();
    assert_eq!(both_names, vec!["claude", "codex"]);

    let all = clean_command(PM)
        .args(["init", "--harness", "all", "--apply"])
        .env("PM_PROJECT_ROOT", &project)
        .output()
        .expect("run pm init all");
    assert!(all.status.success());
    let all_json: Value = serde_json::from_slice(&all.stdout).unwrap();
    let all_names: Vec<&str> = all_json["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["harness"].as_str().unwrap())
        .collect();
    assert_eq!(all_names, vec!["claude", "codex", "agy"]);

    let agy_file = project.join(".agents").join("hooks.json");
    assert!(Path::new(&agy_file).is_file());
    let agy_cfg: Value = serde_json::from_str(&fs::read_to_string(&agy_file).unwrap()).unwrap();
    let stop_entry = &agy_cfg["progress-monitor"]["Stop"][0];
    assert_eq!(stop_entry["type"], "command");
    assert!(stop_entry["command"]
        .as_str()
        .unwrap()
        .contains("stop-hook --harness agy"));
}

#[test]
fn verify_close_corrupted_plan_returns_key_error() {
    let (sb, _) = setup_verify_sandbox();
    let plan_dir = sb.inst.join("plans/b1/1");
    fs::create_dir_all(&plan_dir).unwrap();
    let out_dir = sb.tmp.join("corrupt_out");
    fs::create_dir(&out_dir).unwrap();
    Sandbox::write(&out_dir.join("items.json"), &json!({"items": []}));

    let cases = [
        (
            "arm",
            json!({
                "arms": [{}],
                "items": [],
                "reused_all": true,
            }),
        ),
        (
            "arm",
            json!({
                "arms": [{"arm": "arm1", "axes": {}}],
                "items": [{}],
                "reused_all": true,
            }),
        ),
        (
            "disposition",
            json!({
                "arms": [{"arm": "arm1", "axes": {}}],
                "items": [{"arm": "arm1"}],
                "reused_all": true,
            }),
        ),
        (
            "item",
            json!({
                "arms": [{"arm": "arm1", "axes": {}}],
                "items": [{"arm": "arm1", "disposition": "run"}],
                "reused_all": false,
            }),
        ),
        (
            "axes",
            json!({
                "arms": [{"arm": "arm1", "axes": {}}],
                "items": [{"arm": "arm1", "item": "item.cov", "disposition": "run"}],
                "reused_all": false,
            }),
        ),
        (
            "axes",
            json!({
                "arms": [{"arm": "arm1", "axes": {}}],
                "items": [{"arm": "arm1", "item": "item.cov", "disposition": "reused"}],
                "reused_all": true,
            }),
        ),
    ];

    for (missing_key, plan_doc) in cases {
        Sandbox::write(&plan_dir.join("plan.json"), &plan_doc);
        let err = sb.no_code(
            &[
                "verify",
                "close",
                "b1",
                "--out",
                &s(&out_dir),
                "--ref",
                "runs/corrupt.md",
            ],
            2,
        );
        assert_eq!(err["ok"], false);
        assert_eq!(
            err["error"],
            format!("KeyError: '{missing_key}'"),
            "plan_doc={plan_doc}"
        );
    }
}
