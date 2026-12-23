// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeMap, io::Cursor};

use nuvo_cli::rpc::{
    self, Ack, Admission, Backend, Disposition, Record, Refusal, Stage, StoreError,
};
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

#[path = "support/integrated_start.rs"]
mod integrated_start;

const NONCE: &str = "01890abc-def0-7123-8abc-1234567890ab";
const BUILD: &str = "0123456789012345678901234567890123456789";

struct Fixture {
    admission: Admission,
    events: Vec<(&'static str, Value)>,
    entries: BTreeMap<String, Record>,
    staged: BTreeMap<String, Value>,
    turns: usize,
    steers_queued: usize,
    steers_applied: usize,
    stale: bool,
    lose_ack_once: bool,
}

fn binding() -> Admission {
    let identity = json!({
        "mode":"kos-integrated","run_id":"run-fixture","project_id":"fixture",
        "worker":"agent@fixture","row_id":"00000000-0000-4000-8000-000000000001",
        "admission_id":"admission-fixture","binding_generation":1
    });
    let scope = json!({
        "profile_sha256":"a".repeat(64),"provider_slot":"fixture","provider_credential_ref":"fixture-opaque-ref",
        "read_set":["docs/text"],"write_set":[]
    });
    let claim = json!({"cortex_round":1,"claim_incarnation":1,"claimant":"agent@fixture"});
    let state = json!({
        "schema_version":1,"identity":identity,"lease_generation":1,"last_seq":5,"phase":"accepted",
        "profile_sha256": "a".repeat(64),"claim_state":"claimed","claim":claim,
        "next_turn_index":1,"pending_effects":[],"active_skills":[],"rpc_commands":[],
        "return":{"owner":"kos","state":"not_ready"}
    });
    let effective = json!({
        "protocol_range":{"min":1,"max":3},
        "signals":["turn/started","turn/completed"],
        "tool_schema_digests":[{"tool":"read","sha256":"b".repeat(64)}],
        "skill_digests":[],
        "profile_sha256":"a".repeat(64),"scope_sha256":"c".repeat(64),
        "sandbox_profile":{"id":"fixture","sha256":"d".repeat(64)},
        "supports":{"resume_owned_journal":true,"portable_import":false,"effort_changes":false,"provider_changes":false}
    });
    Admission {
        identity,
        scope,
        claim,
        state,
        effective,
        build: json!({"version":env!("CARGO_PKG_VERSION"),"commit":BUILD}),
        receipt: None,
        capability_digest: None,
    }
}

impl Fixture {
    fn new() -> Self {
        Self {
            admission: binding(),
            events: Vec::new(),
            entries: BTreeMap::new(),
            staged: BTreeMap::new(),
            turns: 0,
            steers_queued: 0,
            steers_applied: 0,
            stale: false,
            lose_ack_once: false,
        }
    }

    fn at_boundary(&mut self) {
        if self.steers_queued == self.steers_applied {
            return;
        }
        let record = self.entries["steer-one"].command.clone();
        self.append(
            "rpc_command_disposition",
            json!({
                "command":record,"disposition":"applied","applied_turn_id":"turn-one"
            }),
        )
        .unwrap();
        self.entries.get_mut("steer-one").unwrap().disposition = Disposition::Applied;
        self.steers_applied += 1;
    }
}

impl Backend for Fixture {
    fn observe(&mut self) -> Result<Admission, Refusal> {
        if self.stale {
            return Err(Refusal::new("stale_binding", "admission"));
        }
        Ok(self.admission.clone())
    }

    fn lookup(&mut self, id: &str) -> Result<Option<Record>, StoreError> {
        Ok(self.entries.get(id).cloned())
    }

    fn stage(&mut self, _: &'static str, payload: &Value) -> Result<String, StoreError> {
        let id = format!("stage-{}", self.staged.len());
        self.staged.insert(id.clone(), payload.clone());
        Ok(id)
    }

    fn check_stage(&mut self, staged: &Stage, payload: &Value) -> Result<bool, StoreError> {
        Ok(self.staged.get(&staged.input_ref) == Some(payload))
    }

    fn append(&mut self, kind: &'static str, data: Value) -> Result<u64, StoreError> {
        let sequence = self.admission.state["last_seq"].as_u64().unwrap() + 1;
        if kind == "capabilities_negotiated" {
            let command = data["command"]["command_id"].as_str().unwrap();
            self.entries.get_mut(command).unwrap().negotiation =
                Some((sequence, data["result"].clone()));
        }
        self.events.push((kind, data));
        self.admission.state["last_seq"] = json!(sequence);
        Ok(sequence)
    }

    fn record(&mut self, record: Record) -> Result<(), StoreError> {
        self.append("rpc_command_recorded", record.event())?;
        let id = record.command["command_id"].as_str().unwrap().to_owned();
        assert!(self.entries.insert(id, record).is_none());
        Ok(())
    }

    fn acknowledge(&mut self, command: &Value, ack: &Ack) -> Result<u64, StoreError> {
        if std::mem::take(&mut self.lose_ack_once) {
            return Err(StoreError);
        }
        let seq = self.append("rpc_command_acknowledged", ack.event(command))?;
        let record = self
            .entries
            .get_mut(command["command_id"].as_str().unwrap())
            .unwrap();
        record.ack = Some((seq, ack.clone()));
        if matches!(ack, Ack::Refused(_)) {
            record.disposition = Disposition::Refused;
        }
        Ok(seq)
    }

    fn apply(&mut self, record: &Record, _: &Value, result: &Value) -> Result<(), StoreError> {
        let command = &record.command;
        match command["method"].as_str().unwrap() {
            "thread/start" => {
                if result["capabilities"]["status"] == "ready" {
                    self.admission.capability_digest =
                        result["capabilities"]["capabilities_sha256"]
                            .as_str()
                            .map(str::to_owned);
                } else {
                    self.admission.capability_digest = None;
                }
                let last = self.admission.state["last_seq"].clone();
                self.admission.state = result["state"].clone();
                self.admission.state["last_seq"] = last;
            }
            "turn/start" => {
                self.turns += 1;
                self.admission.state["active_turn_id"] = command["turn_id"].clone();
            }
            "turn/steer" => match command["action"].as_str().unwrap() {
                "steer" => {
                    self.steers_queued += 1;
                    return Ok(());
                }
                "pause" => self.admission.state["phase"] = json!("paused"),
                "resume" => self.admission.state["phase"] = json!("accepted"),
                _ => panic!("unknown fixture action"),
            },
            "turn/interrupt" => {}
            _ => panic!("unknown fixture method"),
        }
        self.append(
            "rpc_command_disposition",
            json!({"command":command,"disposition":"applied"}),
        )?;
        self.entries
            .get_mut(command["command_id"].as_str().unwrap())
            .unwrap()
            .disposition = Disposition::Applied;
        Ok(())
    }

    fn replay_id(&mut self) -> Result<String, StoreError> {
        Ok(format!(
            "01890abc-def0-7123-8abc-{:012x}",
            self.events.len()
        ))
    }
}

fn request(method: &str, id: u64, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn thread(machine: &Fixture, id: &str, operation: &str) -> Value {
    request(
        "thread/start",
        1,
        json!({
            "command_id":id,"operation":operation,"identity":machine.admission.identity,
            "scope":machine.admission.scope,"claim":machine.admission.claim,
            "capabilities":{"bootstrap_nonce":NONCE,"required":machine.admission.effective,"expected_build":machine.admission.build}
        }),
    )
}

fn turn(digest: &str, command: &str, generation: u64) -> Value {
    request(
        "turn/start",
        2,
        json!({
            "run_id":"run-fixture","binding_generation":generation,"command_id":command,"turn_id":"turn-one",
            "task_id":"task-one","input":"synthetic task","capabilities_sha256":digest,
            "chosen_model":{"wire":"openai-chat-completions","provider":"fixture","model":"requested"}
        }),
    )
}

fn control(command: &str, action: &str) -> Value {
    let mut params =
        json!({"run_id":"run-fixture","binding_generation":1,"command_id":command,"action":action});
    if action == "steer" {
        params["instruction"] = json!("synthetic steering");
        params["turn_id"] = json!("turn-one");
    }
    request("turn/steer", 3, params)
}

fn dispatch(fixture: &mut Fixture, request: Value) -> Value {
    let filter = ExclusionFilter::default();
    let input = serde_json::to_vec(&request).unwrap();
    let reply = rpc::dispatch(fixture, &filter, &input);
    let result: Value = serde_json::from_slice(&reply).unwrap();
    assert!(nuvo_journal::valid_rpc(&result), "{result}");
    result
}

fn ready(fixture: &mut Fixture) -> String {
    let frame = thread(fixture, "bootstrap", "start");
    let reply = dispatch(fixture, frame);
    assert_eq!(reply["result"]["capabilities"]["bootstrap_nonce"], NONCE);
    assert_eq!(reply["result"]["capabilities"]["selected_protocol"], 3);
    reply["result"]["capabilities"]["capabilities_sha256"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn reason(value: &Value) -> &str {
    value["error"]["data"]["code"].as_str().unwrap()
}

#[test]
fn bootstrap_records_ready_or_parked_before_ack() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    assert_eq!(digest.len(), 64);
    assert_eq!(
        fixture.events.iter().map(|e| e.0).collect::<Vec<_>>(),
        [
            "rpc_command_recorded",
            "capabilities_negotiated",
            "rpc_command_acknowledged",
            "rpc_command_disposition"
        ]
    );
    assert!(
        !serde_json::to_string(&fixture.events)
            .unwrap()
            .contains("fixture-opaque-ref")
    );
    let mut fixture = Fixture::new();
    let mut frame = thread(&fixture, "bad-bootstrap", "start");
    frame["params"]["capabilities"]["required"]["supports"]["provider_changes"] = json!(true);
    let reply = dispatch(&mut fixture, frame);
    assert_eq!(reply["result"]["capabilities"]["status"], "parked");
    assert_eq!(reply["result"]["state"]["phase"], "held");
    assert_eq!(fixture.turns, 0);
}

#[test]
fn held_boundary_refuses_before_turn_scheduling() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    fixture.admission.state["phase"] = json!("held");
    fixture.admission.state["held_reason"] = json!({"code":"work_held","stage":"turn"});
    let reply = dispatch(&mut fixture, turn(&digest, "held-command", 1));
    assert_eq!(reason(&reply), "work_held");
    assert!(reply["error"]["data"]["ack_seq"].is_number());
    assert_eq!(fixture.turns, 0);
}

#[test]
fn stale_binding_cannot_write_a_command_or_schedule_a_turn() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    let before = fixture.events.len();
    assert_eq!(
        reason(&dispatch(&mut fixture, turn(&digest, "stale-command", 2))),
        "stale_binding"
    );
    assert_eq!(fixture.events.len(), before);
    fixture.stale = true;
    assert_eq!(
        reason(&dispatch(&mut fixture, turn(&digest, "revoked-command", 1))),
        "stale_binding"
    );
    assert_eq!(fixture.events.len(), before);
    assert_eq!(fixture.turns, 0);
}

#[test]
fn pause_fences_new_turns_and_preserves_claim_until_resume() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    assert_eq!(
        dispatch(&mut fixture, control("pause-one", "pause"))["result"]["disposition"],
        "accepted"
    );
    assert_eq!(
        reason(&dispatch(&mut fixture, turn(&digest, "paused-turn", 1))),
        "binding_paused"
    );
    assert_eq!(fixture.admission.state["claim_state"], "claimed");
    assert_eq!(fixture.turns, 0);
    assert_eq!(
        dispatch(&mut fixture, control("resume-one", "resume"))["result"]["disposition"],
        "accepted"
    );
    assert_eq!(
        dispatch(&mut fixture, turn(&digest, "next-turn", 1))["result"]["disposition"],
        "accepted"
    );
    assert_eq!(fixture.turns, 1);
}

#[test]
fn steer_is_deferred_and_replayed_without_duplicate_application() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    dispatch(&mut fixture, turn(&digest, "start-one", 1));
    let initial = dispatch(&mut fixture, control("steer-one", "steer"));
    assert_eq!((fixture.steers_queued, fixture.steers_applied), (1, 0));
    assert_eq!(
        fixture.entries["steer-one"].disposition,
        Disposition::Pending
    );
    fixture.at_boundary();
    let mut replay = control("steer-one", "steer");
    replay["id"] = json!(99);
    let duplicate = dispatch(&mut fixture, replay.clone());
    assert_eq!(duplicate["id"], 99);
    assert_eq!(initial["result"]["ack_seq"], duplicate["result"]["ack_seq"]);
    replay["params"]["instruction"] = json!("changed steering");
    assert_eq!(reason(&dispatch(&mut fixture, replay)), "command_conflict");
    assert_eq!((fixture.steers_queued, fixture.steers_applied), (1, 1));
    assert!(
        !serde_json::to_string(&fixture.events)
            .unwrap()
            .contains("synthetic steering")
    );
}

#[test]
fn digest_mismatch_and_duplicate_turn_have_no_extra_effect() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    assert_eq!(
        reason(&dispatch(
            &mut fixture,
            turn(&"0".repeat(64), "wrong-pin", 1)
        )),
        "capability_mismatch"
    );
    let response = dispatch(&mut fixture, turn(&digest, "start-one", 1));
    let replay = dispatch(&mut fixture, turn(&digest, "start-one", 1));
    assert_eq!(response["result"], replay["result"]);
    assert_eq!(fixture.turns, 1);
}

#[test]
fn integrated_terminal_notification_preserves_the_original_receipt_and_served_name() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    dispatch(&mut fixture, turn(&digest, "start-one", 1));
    use std::{fs::Permissions, os::unix::fs::PermissionsExt};

    const TIME: &str = "2026-11-28T00:00:00Z";
    let scratch = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let mut writer = nuvo_journal::Writer::acquire(
        &scratch.path().canonicalize().unwrap(),
        fixture.admission.identity.clone(),
        TIME,
        ExclusionFilter::default(),
    )
    .unwrap();
    for (actor, event, data) in [
        (
            "nuvo",
            "accepted",
            json!({"source":"kos","profile_sha256":"a".repeat(64)}),
        ),
        ("kos", "claimed", fixture.admission.claim.clone()),
        (
            "nuvo",
            "input_recorded",
            json!({"kind":"task","input_id":"task-one","sha256":"0".repeat(64)}),
        ),
        (
            "nuvo",
            "turn_started",
            json!({"turn_id":"turn-one","turn_index":1,
            "chosen_model":{"wire":"openai-chat-completions","provider":"fixture","model":"requested"}}),
        ),
        (
            "nuvo",
            "model_settled",
            json!({"turn_id":"turn-one","model_call_id":"call-one","outcome":"completed","elapsed_ms":100,
            "served_model":{"wire":"openai-chat-completions","provider":"fixture","model":"Router/Model:rev"},
            "usage":{"input_tokens":1,"output_tokens":2}}),
        ),
    ] {
        writer.append_fact(actor, event, TIME, data).unwrap();
    }
    nuvo_receipt::finish(&mut writer, "2026-11-28T00:00:01Z", "completed", 1000).unwrap();
    let terminal = nuvo_receipt::recover_integrated(&mut writer, TIME).unwrap();
    let bytes = terminal.receipt.canonical_json.clone();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    fixture
        .admission
        .state
        .as_object_mut()
        .unwrap()
        .remove("active_turn_id");
    fixture.admission.state["phase"] = json!("terminal");
    fixture.admission.state["outcome"] = json!("completed");
    fixture.admission.state["terminal_seq"] = json!(terminal.receipt.through_seq());
    fixture.admission.state["last_seq"] = json!(writer.events().len());
    fixture.admission.state["next_turn_index"] = json!(2);
    fixture.admission.state["return"] = json!({"owner":"kos","state":"receipt_ready"});
    fixture.admission.state["receipt"] = json!({
        "through_seq":terminal.receipt.through_seq(),"receipt_sha256":rpc::digest(&bytes)
    });
    fixture.admission.receipt = Some(bytes.clone());

    let frame = rpc::terminal_notification(&fixture.admission, &writer, &terminal).unwrap();
    let frame: Value = serde_json::from_slice(&frame).unwrap();
    assert!(nuvo_journal::valid_rpc(&frame));
    assert_eq!(frame["method"], "turn/completed");
    assert_eq!(frame["params"]["turn_id"], "turn-one");
    assert_eq!(frame["params"]["seq"], terminal.receipt.through_seq());
    assert_ne!(frame["params"]["seq"], fixture.admission.state["last_seq"]);
    assert_eq!(
        frame["params"]["receipt"]["model_calls"][0]["served_model"]["model"],
        "Router/Model:rev"
    );
    assert_eq!(
        serde_json_canonicalizer::to_vec(&frame["params"]["receipt"]).unwrap(),
        bytes
    );
    let resume = thread(&fixture, "resume-status", "resume");
    assert_eq!(dispatch(&mut fixture, resume)["result"]["receipt"], receipt);
    assert_eq!(fixture.turns, 1);

    let mut mismatched = fixture.admission.clone();
    mismatched.state["last_seq"] = json!(writer.events().len() + 1);
    assert!(rpc::terminal_notification(&mismatched, &writer, &terminal).is_err());

    let mut mismatched = fixture.admission.clone();
    mismatched.state["next_turn_index"] = json!(3);
    assert!(rpc::terminal_notification(&mismatched, &writer, &terminal).is_err());

    let mut mismatched = fixture.admission.clone();
    let mut changed_receipt = receipt.clone();
    changed_receipt["model_calls"][0]["turn_id"] = json!("different-turn");
    let changed_bytes = serde_json_canonicalizer::to_vec(&changed_receipt).unwrap();
    mismatched.state["receipt"]["receipt_sha256"] = json!(rpc::digest(&changed_bytes));
    mismatched.receipt = Some(changed_bytes);
    assert!(rpc::terminal_notification(&mismatched, &writer, &terminal).is_err());
}

#[test]
fn stdio_frames_fail_on_incomplete_lines_and_do_not_echo_private_values() {
    let mut fixture = Fixture::new();
    let request = thread(&fixture, "bootstrap", "start");
    let mut output = Vec::new();
    let frame = serde_json::to_vec(&request).unwrap();
    assert!(
        rpc::serve(
            &mut fixture,
            &ExclusionFilter::default(),
            Cursor::new(frame),
            &mut output
        )
        .is_err()
    );
    assert!(fixture.events.is_empty());
    let mut request = request;
    request["id"] = json!("fixture-sensitive-text");
    let filter = ExclusionFilter::new(["fixture-sensitive-text"]).unwrap();
    let reply = rpc::dispatch(
        &mut fixture,
        &filter,
        &serde_json::to_vec(&request).unwrap(),
    );
    assert!(
        !String::from_utf8(reply)
            .unwrap()
            .contains("fixture-sensitive-text")
    );
    assert!(fixture.events.is_empty());
}

#[test]
fn replay_of_pre_ack_bootstrap_reuses_the_durable_negotiation() {
    let mut fixture = Fixture::new();
    fixture.lose_ack_once = true;
    let frame = thread(&fixture, "recover-bootstrap", "start");
    let first = dispatch(&mut fixture, frame.clone());
    assert_eq!(first["error"]["code"], -32603);
    assert_eq!(fixture.events.len(), 2);
    let resumed = dispatch(&mut fixture, frame);
    assert_eq!(resumed["result"]["capabilities"]["status"], "ready");
    assert_eq!(
        fixture
            .events
            .iter()
            .filter(|event| event.0 == "capabilities_negotiated")
            .count(),
        1
    );
    assert_eq!(fixture.staged.len(), 1);
}

#[test]
fn started_notification_has_a_current_committed_turn_and_sequence() {
    let mut fixture = Fixture::new();
    let digest = ready(&mut fixture);
    dispatch(&mut fixture, turn(&digest, "start-one", 1));
    let mut params = json!({
        "run_id":"run-fixture","binding_generation":1,"turn_id":"turn-one",
        "seq":fixture.admission.state["last_seq"]
    });
    let filter = ExclusionFilter::default();
    let result =
        rpc::lifecycle_notification(&fixture.admission, "turn/started", params.clone(), &filter)
            .unwrap();
    let result: Value = serde_json::from_slice(&result).unwrap();
    assert!(nuvo_journal::valid_rpc(&result));
    assert_eq!(result["params"]["turn_id"], "turn-one");
    params["binding_generation"] = json!(2);
    assert!(
        rpc::lifecycle_notification(&fixture.admission, "turn/started", params, &filter).is_err()
    );
}
