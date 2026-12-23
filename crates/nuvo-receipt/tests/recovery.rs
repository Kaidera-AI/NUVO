// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{cell::Cell, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use nuvo_journal::{Writer, valid_receipt};
use nuvo_receipt::{
    CommittedEvidence, EvidenceReader, FinishOutcome, RecoveryError, finish, finish_in_window,
    recover_direct, recover_integrated, seal, verify_sealed_prefix,
};
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

const TIME: &str = "2026-11-28T04:46:00Z";
const RUN: &str = "01890abc-def0-7123-8abc-1234567890ab";
const ROW: &str = "01890abc-def0-7123-8abc-1234567890ac";
const KEY: &str = "01890abc-def0-7123-8abc-1234567890cd";
const HASH: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORKER: &str = "fixture@demo";

fn writer(root: &Path, mode: &str) -> Writer {
    let mut identity = json!({"mode":mode,"run_id":RUN});
    if mode != "standalone" {
        identity["project_id"] = json!("demo");
        identity["worker"] = json!(WORKER);
        identity["row_id"] = json!(ROW);
        identity["admission_id"] = json!("admission-1");
        identity["binding_generation"] = json!(1);
    }
    Writer::acquire(root, identity, TIME, ExclusionFilter::default()).unwrap()
}

fn add(w: &mut Writer, event: &str, data: Value) -> u64 {
    w.append_fact("nuvo", event, TIME, data).unwrap()
}

fn completed(w: &mut Writer, mode: &str) {
    let accepted = if mode == "standalone" {
        json!({"source":"operator"})
    } else {
        json!({"source":if mode == "kos-integrated" {"kos"} else {"operator"},"profile_sha256":HASH})
    };
    add(w, "accepted", accepted);
    add(
        w,
        "input_recorded",
        json!({"kind":"task","input_id":"task-1","sha256":HASH}),
    );
    if mode != "standalone" {
        w.append_fact(
            if mode == "kos-integrated" {
                "kos"
            } else {
                "nuvo"
            },
            "claimed",
            TIME,
            claim(),
        )
        .unwrap();
    }
    add(
        w,
        "turn_started",
        json!({"turn_id":"turn-1","turn_index":1,
        "chosen_model":{"wire":"openai-responses","provider":"fixture","model":"requested"}}),
    );
    add(
        w,
        "model_settled",
        json!({"turn_id":"turn-1","model_call_id":"model-1","outcome":"completed","elapsed_ms":1,
        "served_model":{"wire":"openai-responses","provider":"fixture","model":"gateway/served"},
        "usage":{"input_tokens":2,"output_tokens":3}}),
    );
}

fn claim() -> Value {
    json!({"cortex_round":7,"claim_incarnation":9,"claimant":WORKER})
}

fn terminal(w: &mut Writer) {
    add(
        w,
        "run_terminal",
        json!({"outcome":"completed","elapsed_ms":2}),
    );
}

#[test]
fn kos_fixture_matches_sealed_run_receipt() {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut w = writer(root.path(), "kos-integrated");
    let skill_digest = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    add(
        &mut w,
        "accepted",
        json!({"source":"kos","profile_sha256":HASH}),
    );
    add(
        &mut w,
        "input_recorded",
        json!({"kind":"task","input_id":"task-1","sha256":HASH}),
    );
    w.append_fact("kos", "claimed", TIME, claim()).unwrap();
    add(
        &mut w,
        "turn_started",
        json!({"turn_id":"turn-1","turn_index":1,
        "chosen_model":{"wire":"openai-responses","provider":"fixture","model":"requested"}}),
    );
    add(
        &mut w,
        "input_recorded",
        json!({"kind":"skill","input_id":"skill-1","sha256":HASH}),
    );
    add(
        &mut w,
        "skill_loaded",
        json!({"task_id":"task-1","slug":"fixture","sha256":skill_digest}),
    );
    add(
        &mut w,
        "skill_dropped",
        json!({"task_id":"task-1","slug":"fixture","sha256":skill_digest,"reason":"interrupted"}),
    );
    add(
        &mut w,
        "run_stopped",
        json!({"turn_id":"turn-1","reason":"security_revoke"}),
    );
    let sealed = finish(&mut w, TIME, "interrupted", 2).unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/kos-run-receipt-v1.json")).unwrap();
    assert!(valid_receipt(&fixture));
    let archived = serde_json_canonicalizer::to_vec(&fixture).unwrap();
    assert_eq!(sealed.canonical_json, archived);
    let reconstructed = verify_sealed_prefix(w.events(), &archived, w.filter()).unwrap();
    assert_eq!(reconstructed.canonical_json, archived);
    assert_eq!(
        reconstructed.digest_hex(),
        "f67d475acb91884ddb52c494d3d51f8e7fbe3b2f394632abdad19516386e7ad5"
    );
}

#[test]
fn reconstructs_archived_seal_with_legacy_chosen_model() {
    // Freeze a synthetic prefix and seal in the legacy v1 format.
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/legacy-chosen-model-seal-v1.json")).unwrap();
    let events = fixture["events"].as_array().unwrap();
    let archived = &fixture["receipt"];
    let calls = archived["model_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["chosen_model"]["model"], "requested");
    assert!(valid_receipt(archived));

    let bytes = serde_json_canonicalizer::to_vec(archived).unwrap();
    let reconstructed = verify_sealed_prefix(events, &bytes, &ExclusionFilter::default()).unwrap();
    assert_eq!(reconstructed.canonical_json, bytes);
    assert_eq!(reconstructed.through_seq(), 8);
    assert_eq!(
        reconstructed.digest_hex(),
        "db11e002ee1a81d159fde80bc9b1df93b453cc17a2ba21102504082a705670cf"
    );
}

#[test]
fn return_child() {
    let Ok(root) = std::env::var("NUVO_SYNTHETIC_RETURN_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let mode = std::env::var("NUVO_SYNTHETIC_RETURN_MODE").unwrap();
    let mut w = writer(root, &mode);
    completed(&mut w, &mode);
    let receipt = finish(&mut w, TIME, "completed", 2).unwrap();
    if mode == "direct-cortex" {
        add(
            &mut w,
            "return_intent",
            json!({"idempotency_key":KEY,"claim":claim(),"receipt":{
                "through_seq":receipt.through_seq(),"receipt_sha256":receipt.digest_hex()
            }}),
        );
    }
    // This file stands for the return owner's durable commit before notification.
    use std::io::Write;
    let mut owner = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join("committed"))
        .unwrap();
    write!(
        owner,
        "{} {}",
        receipt.digest_hex(),
        receipt.canonical_json.len()
    )
    .unwrap();
    owner.sync_all().unwrap();
    std::process::exit(72);
}

fn kill_after_commit(root: &Path, mode: &str) -> (String, u64) {
    let exit = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "return_child"])
        .env("NUVO_SYNTHETIC_RETURN_ROOT", root)
        .env("NUVO_SYNTHETIC_RETURN_MODE", mode)
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(72));
    let committed = fs::read_to_string(root.join("committed")).unwrap();
    let (digest, size) = committed.split_once(' ').unwrap();
    (digest.into(), size.parse().unwrap())
}

fn pickup(root: &Path) -> bool {
    fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join("pickup"))
        .is_ok()
}

struct Cortex {
    evidence: Option<CommittedEvidence>,
    reads: u32,
}

impl EvidenceReader for Cortex {
    fn read_committed(&mut self, row_id: &str) -> Result<Option<CommittedEvidence>, RecoveryError> {
        assert_eq!(row_id, ROW);
        self.reads += 1;
        Ok(self.evidence.clone())
    }
}

#[test]
fn boundary_b_direct_reads_same_claim_round_and_does_not_post_again() {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let (digest, size) = kill_after_commit(root.path(), "direct-cortex");
    let mut w = writer(root.path(), "direct-cortex");
    let mut cortex = Cortex {
        reads: 0,
        evidence: Some(CommittedEvidence {
            row_id: ROW.into(),
            run_id: RUN.into(),
            author: WORKER.into(),
            round: 8,
            incarnation: 9,
            receipt_sha256: digest.clone(),
            receipt_size: size,
        }),
    };
    assert!(recover_direct(&mut w, TIME, &mut cortex).is_err());
    cortex.evidence.as_mut().unwrap().round = 7;
    assert_eq!(
        recover_direct(&mut w, TIME, &mut cortex)
            .unwrap()
            .digest_hex(),
        digest
    );
    assert_eq!(cortex.reads, 2);
    assert!(pickup(root.path()));
    assert_eq!(
        recover_direct(&mut w, TIME, &mut cortex)
            .unwrap()
            .digest_hex(),
        digest
    );
    assert!(!pickup(root.path()));
    assert_eq!(cortex.reads, 2);
    assert_eq!(
        w.events()
            .iter()
            .filter(|e| e["event"] == "returned")
            .count(),
        1
    );
}

#[test]
fn boundary_b_integrated_replays_terminal_receipt_and_kos_owns_pickup() {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let (digest, size) = kill_after_commit(root.path(), "kos-integrated");
    let mut w = writer(root.path(), "kos-integrated");
    let first = recover_integrated(&mut w, TIME).unwrap();
    assert_eq!(first.receipt.digest_hex(), digest);
    assert_eq!(first.receipt.canonical_json.len() as u64, size);
    assert_eq!(first.outcome, "completed");
    let state = json!({
        "schema_version":1, "identity":w.identity(), "lease_generation":w.generation(),
        "last_seq":w.events().len(), "phase":"terminal", "profile_sha256":HASH,
        "claim_state":"claimed", "claim":claim(), "next_turn_index":2,
        "pending_effects":[], "active_skills":[], "rpc_commands":[],
        "outcome":"completed", "terminal_seq":first.receipt.through_seq(),
        "receipt":{"through_seq":first.receipt.through_seq(),"receipt_sha256":digest},
        "return":{"owner":"kos","state":"receipt_ready"}
    });
    let rpc: Value =
        serde_json::from_slice(&first.encode_notification(&w, &state).unwrap()).unwrap();
    assert_eq!(rpc["params"]["turn_id"], "turn-1");
    assert_eq!(rpc["params"]["seq"], first.receipt.through_seq());
    assert_eq!(rpc["params"]["state"]["return"]["owner"], "kos");
    assert_eq!(
        serde_json_canonicalizer::to_vec(&rpc["params"]["receipt"]).unwrap(),
        first.receipt.canonical_json
    );
    assert!(pickup(root.path()));
    assert_eq!(
        recover_integrated(&mut w, TIME)
            .unwrap()
            .receipt
            .canonical_json,
        first.receipt.canonical_json
    );
    assert!(!pickup(root.path()));
    assert!(
        !w.events()
            .iter()
            .any(|e| matches!(e["event"].as_str(), Some("return_intent" | "returned")))
    );
}

#[test]
fn pre_seal_missing_file_fact_fails_even_with_contiguous_events_and_successful_read() {
    for with_fact in [true, false] {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let mut w = writer(root.path(), "standalone");
        completed(&mut w, "standalone");
        let fact_seq = if with_fact {
            add(
                &mut w,
                "input_recorded",
                json!({"kind":"file","input_id":"file-1","sha256":HASH,"turn_id":"turn-1","call_id":"read-1"}),
            )
        } else {
            // No skipped sequence and the task digest remains at seq 3.
            3
        };
        let admission = add(
            &mut w,
            "file_input_admitted",
            json!({"turn_id":"turn-1","call_id":"read-1","input_id":"file-1","recorded_seq":fact_seq}),
        );
        add(
            &mut w,
            "tool_result",
            json!({"turn_id":"turn-1","call_id":"read-1","tool":"read","outcome":"succeeded",
            "file_inputs":[{"input_id":"file-1","admitted_seq":admission}]}),
        );
        if !with_fact {
            assert!(finish(&mut w, TIME, "completed", 2).is_err());
            assert!(
                !w.events()
                    .iter()
                    .any(|event| event["event"] == "run_terminal")
            );
        }
        terminal(&mut w);
        let result = seal(&mut w, TIME);
        if with_fact {
            let receipt: Value = serde_json::from_slice(&result.unwrap().canonical_json).unwrap();
            assert_eq!(receipt["input_hashes"].as_array().unwrap().len(), 2);
            assert_eq!(
                receipt["model_calls"][0]["served_model"]["model"],
                "gateway/served"
            );
        } else {
            assert!(result.is_err());
            assert!(w.read_receipt().unwrap().is_none());
        }
    }
}

#[test]
fn expiry_on_either_side_of_terminal_preserves_the_recovered_journal() {
    for open_checks in [1usize, 2, 3] {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let mut original = writer(root.path(), "direct-cortex");
        completed(&mut original, "direct-cortex");
        let remaining = Cell::new(open_checks);
        let result = finish_in_window(&mut original, TIME, "completed", 2, &|| {
            let checks = remaining.get();
            remaining.set(checks.saturating_sub(1usize));
            checks > 0
        })
        .unwrap();
        if open_checks == 1 {
            assert!(matches!(result, FinishOutcome::ExpiredBeforeTerminal));
            assert!(
                original
                    .events()
                    .iter()
                    .all(|event| event["event"] != "run_terminal")
            );
        } else {
            assert!(matches!(result, FinishOutcome::ExpiredAfterTerminal));
        }
        let generation = original.generation();
        drop(original);

        let mut recovered = writer(root.path(), "direct-cortex");
        assert_eq!(recovered.generation(), generation + 1);
        if open_checks == 1 {
            assert!(matches!(
                seal(&mut recovered, TIME),
                Err(nuvo_receipt::ReceiptError::TerminalEvidence)
            ));
        } else {
            let receipt = seal(&mut recovered, TIME).unwrap();
            assert_eq!(
                receipt.canonical_json,
                recovered.read_receipt().unwrap().unwrap()
            );
            assert_eq!(receipt.sha256, seal(&mut recovered, TIME).unwrap().sha256);
            assert_eq!(
                recovered
                    .events()
                    .iter()
                    .filter(|event| event["event"] == "receipt_sealed")
                    .count(),
                1
            );
        }
    }
}
