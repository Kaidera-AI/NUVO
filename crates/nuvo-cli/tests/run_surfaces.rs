// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

const ROW: &str = "01890abc-def0-7123-8abc-000000000001";

fn root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--fixture-root"])
        .arg(root.canonicalize().unwrap())
        .args(args)
        .env_clear()
        .output()
        .unwrap()
}

fn server(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join("server.json")).unwrap()).unwrap()
}

#[test]
fn standalone_command_yields_a_receipt_without_a_cortex_adapter() {
    let work = root();
    fs::write(work.path().join("task.txt"), "Synthetic standalone task").unwrap();
    let result = run(work.path(), &["--task", "task.txt"]);
    assert!(result.status.success(), "{:?}", result.status.code());
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["identity"]["mode"], "standalone");
    assert_eq!(receipt["outcome"], "completed");
    assert_eq!(
        receipt["model_calls"][0]["served_model"]["model"],
        "gateway/Exact-Model"
    );
    assert!(!work.path().join("server.json").exists());
    assert!(work.path().join("state").exists());
}

#[test]
fn exact_run_once_recovers_one_commit_and_one_pickup_after_lost_notification() {
    let work = root();
    let first = run(work.path(), &["--row", ROW, "--once", "--fixture-cut"]);
    assert_eq!(first.status.code(), Some(71));
    assert!(first.stdout.is_empty());
    let before = server(work.path());
    assert_eq!(before["commits"], 1);
    assert_eq!(before["pickups"], 0);
    assert_eq!(before["claims"], 1);
    assert_eq!(before["rows"][0]["reviewed"], true);

    let resumed = run(work.path(), &["--row", ROW, "--once"]);
    assert!(resumed.status.success(), "{:?}", resumed.status.code());
    let receipt: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(receipt["identity"]["row_id"], ROW);
    assert_eq!(receipt["model_calls"].as_array().unwrap().len(), 1);
    let reissued = run(work.path(), &["--row", ROW, "--once"]);
    assert!(reissued.status.success());
    assert_eq!(reissued.stdout, resumed.stdout);
    let after = server(work.path());
    assert_eq!(after["commits"], 1);
    assert_eq!(after["claims"], 1);
    assert_eq!(after["pickups"], 1);
}

#[test]
fn supervised_run_drains_actionable_rows_and_leaves_record_untouched() {
    let work = root();
    let result = run(work.path(), &[]);
    assert!(result.status.success(), "{:?}", result.status.code());
    let receipts: Vec<Value> = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["identity"]["row_id"], ROW);
    let state = server(work.path());
    assert_eq!(state["claims"], 2);
    assert_eq!(state["commits"], 2);
    assert_eq!(state["pickups"], 2);
}

#[test]
fn exact_row_requires_once_and_standalone_is_exclusive() {
    let work = root();
    for args in [
        &["--row", ROW][..],
        &["--row", ROW, "--once", "--task", "task.txt"][..],
        &["--once"][..],
    ] {
        assert_eq!(run(work.path(), args).status.code(), Some(2));
    }
    assert!(!work.path().join("state").exists());
    assert!(!work.path().join("server.json").exists());
}

#[test]
fn direct_command_without_an_admitted_backend_refuses() {
    let result = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--row", ROW, "--once"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(result.stdout.is_empty());
    assert_eq!(result.stderr, b"cortex_contract_missing\n");
}

#[test]
fn incompatible_chosen_model_is_refused_before_creating_run_state() {
    let temp = root();
    let base = temp.path().canonicalize().unwrap();
    let state = base.join("new-state");
    let profile = base.join("profile.json");
    fs::write(&profile, serde_json::json!({
        "schema_version":1, "workspace":base, "journal_root":state,
        "provider_catalogue":{"slots":[{
            "id":"fixture", "provider":"fixture", "wire":"openai-chat-completions",
            "base_url":"http://127.0.0.1:9/v1", "models":["gateway/Qualified"], "auth":"loopback-without-key"
        }]}, "slot":"fixture", "requested_model":"gateway/Qualified",
        "read":[{"file":"task.txt"}]
    }).to_string()).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(base.join("task.txt"), "Synthetic standalone task").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--task", "task.txt", "--config"])
        .arg(profile)
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert_eq!(result.stderr, b"invalid_run_profile\n");
    assert!(!state.exists());
}

#[test]
fn standalone_refuses_an_untrusted_parent_before_creating_the_journal() {
    let scratch = root();
    let local = scratch.path().canonicalize().unwrap();
    let parent = local.join("parent");
    let workspace = parent.join("workspace");
    let journal = local.join("journal");
    let profile = local.join("profile.json");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
    fs::write(
        &profile,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "workspace": workspace, "journal_root": journal,
            "provider_catalogue": {}, "slot": "fixture", "requested_model": "fixture",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .arg("run")
        .arg("--config")
        .arg(&profile)
        .args(["--task", "task.txt"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stderr, b"guard_denied\n");
    assert!(!journal.exists());
}
