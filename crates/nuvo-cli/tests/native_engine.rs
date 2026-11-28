// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;

const READ_FIXTURE: &str = "guarded-fixture.txt";
const READ_BYTES: &str = "a synthetic authorized snapshot";

fn run(root: &Path, scenario: &str) -> Output {
    fs::write(root.join(READ_FIXTURE), READ_BYTES).unwrap();
    Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["__engine-fixture", scenario])
        .arg(root.canonicalize().unwrap())
        .env_clear()
        .output()
        .unwrap()
}

fn journal(root: &Path) -> Vec<Value> {
    let run = fs::read_dir(root.join("state"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    fs::read_to_string(run.path().join("journal.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn binary_routes_provider_tool_and_final_turn_through_verified_evidence() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let result = run(root.path(), "read");
    assert!(result.status.success(), "{:?}", result.status.code());
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["outcome"], "completed");
    assert_eq!(receipt["model_calls"].as_array().unwrap().len(), 2);
    assert_eq!(
        receipt["model_calls"][0]["chosen_model"]["model"],
        "requested"
    );
    assert_eq!(
        receipt["model_calls"][0]["served_model"]["model"],
        "gateway/Exact-Model"
    );
    assert_eq!(receipt["tokens"]["known_input_tokens"], 6);
    assert_eq!(receipt["input_hashes"].as_array().unwrap().len(), 2);
    assert!(!String::from_utf8_lossy(&result.stdout).contains(READ_BYTES));

    let records = journal(root.path());
    let admitted = records
        .iter()
        .find(|event| event["event"] == "file_input_admitted")
        .unwrap();
    let result = records
        .iter()
        .find(|event| event["event"] == "tool_result")
        .unwrap();
    assert_eq!(result["data"]["outcome"], "succeeded");
    assert_eq!(
        result["data"]["file_inputs"][0]["admitted_seq"],
        admitted["seq"]
    );
    assert!(admitted["data"]["recorded_seq"].as_u64() < admitted["seq"].as_u64());
    assert!(admitted["seq"].as_u64() < result["seq"].as_u64());
    assert_eq!(records.last().unwrap()["event"], "receipt_sealed");
}

#[test]
fn unrecordable_served_name_parks_before_a_tool_or_seal() {
    for scenario in ["bad-model", "filtered-model"] {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let result = run(root.path(), scenario);
        assert_eq!(result.status.code(), Some(4));
        assert!(result.stdout.is_empty());
        let records = journal(root.path());
        assert!(records.iter().any(
            |event| event["event"] == "run_status_changed" && event["data"]["phase"] == "held"
        ));
        assert!(!records.iter().any(|event| matches!(
            event["event"].as_str(),
            Some("tool_result" | "run_terminal" | "receipt_sealed")
        )));
        assert!(
            !records
                .iter()
                .any(|event| event["data"].get("served_model").is_some())
        );
    }
}

#[test]
fn binary_records_denial_without_releasing_file_contents() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let result = run(root.path(), "denied");
    assert!(result.status.success());
    let records = journal(root.path());
    let denial = records
        .iter()
        .find(|event| event["event"] == "tool_result")
        .unwrap();
    assert_eq!(denial["data"]["outcome"], "refused");
    assert_eq!(denial["data"]["refusal"]["code"], "path_out_of_scope");
    assert!(
        !records
            .iter()
            .any(|event| event["event"] == "file_input_admitted")
    );
}

#[test]
fn binary_seals_the_confirmed_write_only_after_the_effect_intent() {
    let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let result = run(root.path(), "write");
    assert!(result.status.success());
    assert_eq!(
        fs::read_to_string(root.path().join("guarded-output.txt")).unwrap(),
        "synthetic guarded effect"
    );
    let records = journal(root.path());
    let find = |kind| {
        records
            .iter()
            .find(|event| event["event"].as_str() == Some(kind))
            .unwrap()
    };
    let intent = find("effect_intent");
    let confirmed = find("effect_confirmed");
    assert_eq!(
        intent["data"]["idempotency_key"],
        confirmed["data"]["idempotency_key"]
    );
    assert!(intent["seq"].as_u64() < confirmed["seq"].as_u64());
    assert!(confirmed["seq"].as_u64() < find("tool_result")["seq"].as_u64());
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["files_written"][0]["path"], "guarded-output.txt");
    assert_eq!(
        receipt["files_written"][0]["confirmed_seq"],
        confirmed["seq"]
    );
}
