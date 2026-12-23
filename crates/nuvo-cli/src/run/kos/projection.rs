// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use nuvo_cli::rpc::{Ack, Admission, Disposition, Record, Refusal, Stage, StoreError};
use serde_json::{Value, json};

use super::authority::Binding;

pub(super) fn admission(
    binding: &Binding,
    events: &[Value],
    receipt: Option<Vec<u8>>,
) -> Result<Admission, StoreError> {
    let last = events.last().ok_or(StoreError)?;
    let mut accepted = events.iter().filter(|event| event["event"] == "accepted");
    let mut claimed = events.iter().filter(|event| event["event"] == "claimed");
    let accepted_once = accepted.next().ok_or(StoreError)?;
    let claim = claimed.next().ok_or(StoreError)?;
    if accepted.next().is_some()
        || claimed.next().is_some()
        || accepted_once["data"]["source"] != "kos"
        || accepted_once["data"]["profile_sha256"] != binding.scope["profile_sha256"]
        || claim["actor"] != "kos"
        || claim["data"] != binding.claim
        || last["identity"] != binding.identity
    {
        return Err(StoreError);
    }

    let mut state = json!({
        "schema_version":1,"identity":binding.identity,"lease_generation":last["lease_generation"],
        "last_seq":last["seq"],"phase":"accepted","profile_sha256":binding.scope["profile_sha256"],
        "claim_state":"claimed","claim":binding.claim,"next_turn_index":1,
        "pending_effects":[],"active_skills":[],"rpc_commands":[],
        "return":{"owner":"kos","state":"not_ready"}
    });
    let mut commands = BTreeMap::<&str, Value>::new();
    let mut capabilities = None;
    for event in events {
        let data = &event["data"];
        match event["event"].as_str() {
            Some("rpc_command_recorded") => {
                let id = data["command"]["command_id"].as_str().ok_or(StoreError)?;
                let mut entry = json!({
                    "command":data["command"],"recorded_seq":event["seq"],
                    "acknowledgement":"recorded","disposition":"pending"
                });
                if let Some(input) = data.get("pending_input") {
                    entry["pending_input"] = input.clone();
                }
                if commands.insert(id, entry).is_some() {
                    return Err(StoreError);
                }
            }
            Some("rpc_command_acknowledged" | "rpc_command_disposition") => {
                let id = data["command"]["command_id"].as_str().ok_or(StoreError)?;
                let entry = commands.get_mut(id).ok_or(StoreError)?;
                if entry["command"] != data["command"] {
                    return Err(StoreError);
                }
                if event["event"] == "rpc_command_acknowledged" {
                    if entry["acknowledgement"] != "recorded" {
                        return Err(StoreError);
                    }
                    entry["acknowledgement"] = data["disposition"].clone();
                    entry["ack_seq"] = event["seq"].clone();
                } else if entry["acknowledgement"] != "accepted"
                    || entry["disposition"] != "pending"
                {
                    return Err(StoreError);
                }
                if event["event"] == "rpc_command_disposition" || data["disposition"] == "refused" {
                    entry["disposition"] = data["disposition"].clone();
                    entry["disposition_seq"] = event["seq"].clone();
                    entry
                        .as_object_mut()
                        .ok_or(StoreError)?
                        .remove("pending_input");
                    if let Some(refusal) = data.get("refusal") {
                        entry["refusal"] = refusal.clone();
                    }
                }
            }
            Some("capabilities_negotiated") => {
                capabilities = data["result"]["capabilities_sha256"]
                    .as_str()
                    .map(str::to_owned)
                    .filter(|_| data["result"]["status"] == "ready");
                state["capabilities"] = data["result"].clone();
            }
            Some("turn_started") => {
                state["phase"] = json!("running");
                state["active_turn_id"] = data["turn_id"].clone();
            }
            Some("run_status_changed") => {
                state["phase"] = data["phase"].clone();
                if let Some(reason) = data.get("reason") {
                    state["held_reason"] = reason.clone();
                }
            }
            Some("run_terminal") => {
                state["phase"] = json!("sealing");
                state["outcome"] = data["outcome"].clone();
                state["terminal_seq"] = event["seq"].clone();
                let fields = state.as_object_mut().ok_or(StoreError)?;
                fields.remove("active_turn_id");
                fields.remove("held_reason");
                state["next_turn_index"] = json!(2);
            }
            Some("receipt_sealed") => {
                state["phase"] = json!("terminal");
                state["receipt"] = data.clone();
                state["return"]["state"] = json!("receipt_ready");
            }
            _ => {}
        }
    }
    let mut commands: Vec<_> = commands.into_values().collect();
    commands.sort_by_key(|command| command["recorded_seq"].as_u64().unwrap_or_default());
    state["rpc_commands"] = json!(commands);
    if receipt.is_some() && state["phase"] != "terminal" {
        return Err(StoreError);
    }
    Ok(Admission {
        identity: binding.identity.clone(),
        claim: binding.claim.clone(),
        scope: binding.scope.clone(),
        build: binding.build.clone(),
        effective: binding.effective.clone(),
        state,
        receipt,
        capability_digest: capabilities,
    })
}

pub(super) fn lookup(
    binding: &Binding,
    events: &[Value],
    id: &str,
) -> Result<Option<Record>, StoreError> {
    let matches = |event: &&Value| event["data"]["command"]["command_id"] == id;
    let mut record: Option<Record> = None;
    for event in events.iter().filter(matches) {
        let data = &event["data"];
        let sequence = event["seq"].as_u64().ok_or(StoreError)?;
        if let Some(previous) = record.as_ref()
            && data["command"] != previous.command
        {
            return Err(StoreError);
        }
        match event["event"].as_str() {
            Some("rpc_command_recorded") if record.is_none() => {
                let pending = data.get("pending_input").map(stage).transpose()?;
                record = Some(Record {
                    command: data["command"].clone(),
                    pending,
                    ack: None,
                    negotiation: None,
                    disposition: Disposition::Pending,
                });
            }
            Some("capabilities_negotiated") => {
                let record = record.as_mut().ok_or(StoreError)?;
                if record
                    .negotiation
                    .replace((sequence, data["result"].clone()))
                    .is_some()
                {
                    return Err(StoreError);
                }
            }
            Some("rpc_command_acknowledged") => {
                let record = record.as_mut().ok_or(StoreError)?;
                let ack = if data["disposition"] == "accepted" {
                    accepted_reply(binding, events, record)?
                } else {
                    Ack::Refused(refusal(&data["refusal"])?)
                };
                if record.ack.replace((sequence, ack)).is_some() {
                    return Err(StoreError);
                }
                if data["disposition"] == "refused" {
                    record.disposition = Disposition::Refused;
                }
            }
            Some("rpc_command_disposition") => {
                let record = record.as_mut().ok_or(StoreError)?;
                record.disposition = match data["disposition"].as_str() {
                    Some("applied") => Disposition::Applied,
                    Some("refused") => Disposition::Refused,
                    _ => return Err(StoreError),
                };
            }
            Some("rpc_command_replay_checked" | "rpc_start_validated") => {}
            _ => return Err(StoreError),
        }
    }
    Ok(record)
}

fn stage(value: &Value) -> Result<Stage, StoreError> {
    let kind = match value["kind"].as_str() {
        Some("bootstrap") => "bootstrap",
        Some("task") => "task",
        _ => return Err(StoreError),
    };
    Ok(Stage {
        kind,
        input_ref: value["input_ref"].as_str().ok_or(StoreError)?.to_owned(),
        input_sha256: value["input_sha256"].as_str().ok_or(StoreError)?.to_owned(),
    })
}

fn accepted_reply(binding: &Binding, events: &[Value], record: &Record) -> Result<Ack, StoreError> {
    let method = record.command["method"].as_str().ok_or(StoreError)?;
    let reply = match method {
        "thread/start" => {
            let (sequence, result) = record.negotiation.as_ref().ok_or(StoreError)?;
            let mut state = admission(
                binding,
                events
                    .get(..usize::try_from(*sequence).map_err(|_| StoreError)?)
                    .ok_or(StoreError)?,
                None,
            )?
            .state;
            state["rpc_commands"]
                .as_array_mut()
                .ok_or(StoreError)?
                .retain(|entry| entry["command"]["command_id"] != record.command["command_id"]);
            if result["status"] == "parked" {
                state["phase"] = json!("held");
                state["held_reason"] = result["refusal"].clone();
            }
            json!({"method":method,"state":state,"capabilities":result})
        }
        "turn/start" => json!({
            "method":method,"run_id":binding.identity["run_id"],"disposition":"accepted",
            "turn_id":record.command["turn_id"]
        }),
        _ => return Err(StoreError),
    };
    Ok(Ack::Accepted(reply))
}

fn refusal(value: &Value) -> Result<Refusal, StoreError> {
    let code = match value["code"].as_str() {
        Some("binding_paused") => "binding_paused",
        Some("work_held") => "work_held",
        Some("not_eligible") => "not_eligible",
        Some("capability_missing") => "capability_missing",
        Some("capability_mismatch") => "capability_mismatch",
        Some("input_unavailable") => "input_unavailable",
        _ => return Err(StoreError),
    };
    let stage = match value["stage"].as_str() {
        Some("turn") => "turn",
        Some("admission") => "admission",
        Some("recovery") => "recovery",
        _ => return Err(StoreError),
    };
    Ok(Refusal::new(code, stage))
}
