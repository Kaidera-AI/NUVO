// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::{
    GENERATION, Integrated, Issuer, RpcProcess, START, assert_no_new_dispatch, canonical,
    complete_model, count, rpc, terminal, wait_until,
};
use serde_json::{Value, json};

const TURN_A: &str = "turn-fixture";

fn assert_original_outcome(fixture: &Integrated, receipt: &[u8]) {
    let events = fixture.events();
    for kind in ["rpc_command_acknowledged", "rpc_command_disposition"] {
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event["event"] == kind && event["data"]["command"]["command_id"] == START
                })
                .count(),
            1,
            "original start has one {kind}"
        );
    }
    assert_eq!(count(&events, &["model_dispatch_intent"]), 1);
    assert_eq!(fixture.receipt_on_disk().as_slice(), receipt);
    fixture.no_pending_provider_call();
}

fn assert_transport_fenced_after_authority_withdrawal() {
    let fixture = Integrated::new();
    let mut grant = fixture.admission();
    grant["launch_id"] = json!(uuid::Uuid::now_v7().to_string());
    let mut renewals = None;
    let channel = Issuer::open_scripted(grant, None, move |probe, current| {
        if probe["phase"] == "dispatch_model" {
            renewals = Some(0);
        } else if probe["phase"] == "renew"
            && let Some(count) = &mut renewals
        {
            *count += 1;
            // The engine and gateway each check the window. HTTP transport
            // checks it again past the optional resolver and before its POST.
            if *count == 3 {
                current["permissions"]["start"] = json!(false);
            }
        }
    });
    let mut active = RpcProcess::open_with_channel(Some(&fixture.profile), Some(channel));
    let capabilities = fixture.ready(&mut active);
    let start = fixture.turn_frame(2, &capabilities);
    assert_eq!(active.reply(&start)["result"]["disposition"], "accepted");
    let held = wait_until(|| {
        fixture.events().into_iter().find(|event| {
            event["event"] == "run_status_changed" && event["data"]["phase"] == "held"
        })
    });
    assert_eq!(held["data"]["reason"]["code"], "work_held");
    assert_eq!(held["data"]["reason"]["stage"], "provider");
    assert_eq!(count(&fixture.events(), &["model_dispatch_intent"]), 1);
    assert!(!fixture.journal.join("receipt.json").exists());
    fixture.no_pending_provider_call();
}

#[test]
fn a_repeated_start_gets_the_first_answer_and_its_receipt() {
    let fixture = Integrated::new();
    let grant = fixture.admission();
    let mut first = fixture.launch_with(grant.clone(), None);
    let capabilities = fixture.ready(&mut first);
    let start = fixture.turn_frame(2, &capabilities);
    let ack = first.reply(&start)["result"]["ack_seq"]
        .as_u64()
        .expect("admitted start");
    complete_model(fixture.wait_for_provider());
    let receipt = canonical(&terminal(&mut first)["receipt"]);
    let mut replay = start.clone();
    replay["id"] = json!(3);
    assert_eq!(first.reply(&replay)["result"]["ack_seq"], ack);
    drop(first);

    let mut read_grant = grant;
    let sealed: Value = serde_json::from_slice(&receipt).unwrap();
    read_grant["read_seal"] = json!({
        "receipt_sha256": rpc::digest(&receipt), "through_seq": sealed["through_seq"]
    });
    let mut restarted = fixture.launch_with(read_grant.clone(), None);
    let resumed = restarted.reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(canonical(&resumed["result"]["receipt"]), receipt);
    replay["id"] = json!(5);
    assert_eq!(restarted.reply(&replay)["result"]["ack_seq"], ack);
    assert_original_outcome(&fixture, &receipt);

    let mut wrong_run = fixture.turn_frame(6, &capabilities);
    wrong_run["params"]["command_id"] = json!("wrong-scope-start");
    wrong_run["params"]["run_id"] = json!("01890abc-def0-7123-8abc-1234567890af");
    assert_eq!(
        restarted.reply(&wrong_run)["error"]["data"]["code"],
        "scope_mismatch"
    );
    let mut fresh = fixture.turn_frame(7, &capabilities);
    fresh["params"]["command_id"] = json!("start-without-current-grant");
    assert_eq!(
        RpcProcess::open(None).reply(&fresh)["error"]["data"]["code"],
        "authority_missing"
    );
    let mut expired = read_grant.clone();
    expired["expires_utc"] = json!("2000-01-01T00:00:00Z");
    assert_eq!(
        fixture.launch_with(expired, None).reply(&fresh)["error"]["data"]["code"],
        "authority_missing"
    );
    assert_transport_fenced_after_authority_withdrawal();
}

#[test]
fn a_held_turn_stays_closed_after_a_restart() {
    let fixture = Integrated::new();
    let mut grant = fixture.admission();
    grant["freshness_ms"] = json!(5000);

    let mut original = fixture.launch_with(grant.clone(), None);
    let capabilities = fixture.ready(&mut original);
    original.send(&fixture.turn_frame(2, &capabilities));
    let _pending = fixture.wait_for_provider();
    let active = fixture.events();
    let dispatch_a = active
        .iter()
        .find(|event| event["event"] == "model_dispatch_intent")
        .unwrap();
    assert_eq!(dispatch_a["data"]["turn_id"], TURN_A);

    // A second process may not start the same work beside it.
    let mut early = fixture.launch_with(grant.clone(), None);
    let blocked = early.reply(&fixture.thread_frame(4, "start"));
    assert_eq!(blocked["error"]["data"]["code"], "work_held");
    drop(early);
    assert_no_new_dispatch(&fixture, &active);

    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let mut stale = revoke.clone();
    stale["id"] = json!(5);
    stale["params"]["binding_generation"] = json!(GENERATION + 1);
    assert_eq!(
        original.reply(&stale)["error"]["data"]["code"],
        "stale_binding"
    );
    assert_eq!(count(&fixture.events(), &["run_stopped"]), 0);
    original.send(&revoke);
    let held = wait_until(|| {
        let events = fixture.events();
        events
            .iter()
            .any(|event| event["event"] == "run_status_changed" && event["data"]["phase"] == "held")
            .then_some(events)
    });
    let stop = held
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    assert_eq!(stop["data"]["turn_id"], TURN_A);
    assert_eq!(stop["identity"]["binding_generation"], GENERATION);
    assert_eq!(stop["data"]["reason"], "security_revoke");
    assert_eq!(
        stop["data"]["command_sha256"],
        rpc::interrupt_digest(&stop["identity"], &revoke["params"]).unwrap()
    );
    assert_eq!(
        count(&held, &["model_settled", "run_terminal", "receipt_sealed"]),
        0
    );
    assert!(!fixture.journal.join("receipt.json").exists());
    assert_no_new_dispatch(&fixture, &active);

    let mut read_grant = grant;
    read_grant["permissions"]["start"] = json!(false);
    let mut recovered = fixture.launch_with(read_grant, None);
    let unresolved = recovered.reply(&fixture.thread_frame(8, "resume"));
    assert_eq!(unresolved["error"]["data"]["code"], "work_held");
    drop(recovered);
    assert_no_new_dispatch(&fixture, &held);
}
