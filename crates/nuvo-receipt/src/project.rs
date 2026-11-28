// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};

use nuvo_journal::{confirmed_files, valid_receipt};
use nuvo_secrets::{ExclusionFilter, Sink};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{ReceiptError, SealedReceipt, inputs::complete_inputs};

pub(crate) fn project(
    prefix: &[Value],
    filter: &ExclusionFilter,
) -> Result<SealedReceipt, ReceiptError> {
    let terminal = prefix.last().ok_or(ReceiptError::TerminalEvidence)?;
    if terminal["event"] != "run_terminal"
        || prefix[..prefix.len() - 1].iter().any(|e| {
            matches!(
                e["event"].as_str(),
                Some("run_terminal" | "receipt_sealed" | "return_intent" | "returned" | "reviewed")
            )
        })
    {
        return Err(ReceiptError::TerminalEvidence);
    }
    let identity = &terminal["identity"];
    let through_seq = terminal["seq"]
        .as_u64()
        .ok_or(ReceiptError::TerminalEvidence)?;
    let mut accepted = None;
    let mut models = Models::default();
    let mut skills = Skills::default();
    let mut observations = Vec::new();
    let mut refusals = Vec::new();

    for event in prefix {
        let kind = event["event"]
            .as_str()
            .ok_or(ReceiptError::TerminalEvidence)?;
        let data = &event["data"];
        let seq = event["seq"]
            .as_u64()
            .ok_or(ReceiptError::TerminalEvidence)?;
        match kind {
            "accepted" => {
                if accepted.replace(event).is_some() {
                    return Err(ReceiptError::TerminalEvidence);
                }
            }
            "turn_started" => models.turn(data)?,
            "model_settled" => models.settle(data)?,
            "tool_result" | "file_input_admitted" | "effect_intent" => {
                if !data["turn_id"]
                    .as_str()
                    .is_some_and(|id| models.chosen.contains_key(id))
                {
                    return Err(ReceiptError::TerminalEvidence);
                }
            }
            "skill_loaded" => skills.load(data, seq)?,
            "skill_dropped" => skills.drop_pin(data, seq)?,
            "refused" => refusals.push(json!({"seq":seq,"refusal":data})),
            _ => {}
        }
        if matches!(
            kind,
            "accepted"
                | "claimed"
                | "turn_started"
                | "model_settled"
                | "tool_result"
                | "effect_confirmed"
        ) {
            observations.push(json!({"seq":seq,"timestamp":event["timestamp"],"kind":kind}));
        }
    }
    let accepted = accepted.ok_or(ReceiptError::TerminalEvidence)?;
    let inputs = complete_inputs(prefix)?;
    let files = confirmed_files(prefix)?;
    let mut receipt = json!({
        "schema_version":1, "identity":identity, "through_seq":through_seq,
        "outcome":terminal["data"]["outcome"], "started_at":accepted["timestamp"],
        "settled_at":terminal["timestamp"], "elapsed_ms":terminal["data"]["elapsed_ms"],
        "model_calls":models.calls,
        "tokens":{"known_input_tokens":models.input,"known_output_tokens":models.output,
                  "calls_without_usage":models.missing},
        "files_written":files, "input_hashes":inputs, "refusals":refusals,
        "observations":observations, "skills_loaded":skills.finish()?,
    });
    if let Some(profile) = accepted["data"].get("profile_sha256") {
        receipt["profile_sha256"] = profile.clone();
    }
    if !valid_receipt(&receipt) {
        return Err(ReceiptError::Schema);
    }
    filter.check_value(Sink::Receipt, &receipt)?;
    let canonical_json =
        serde_json_canonicalizer::to_vec(&receipt).map_err(|_| ReceiptError::CanonicalJson)?;
    filter.check_bytes(Sink::Receipt, &canonical_json)?;
    let sha256 = Sha256::digest(&canonical_json).into();
    Ok(SealedReceipt {
        canonical_json,
        sha256,
        through_seq,
    })
}

#[derive(Default)]
struct Models<'a> {
    chosen: BTreeMap<&'a str, &'a Value>,
    settled: BTreeSet<(&'a str, &'a str)>,
    calls: Vec<Value>,
    input: u64,
    output: u64,
    missing: u64,
}

impl<'a> Models<'a> {
    fn turn(&mut self, data: &'a Value) -> Result<(), ReceiptError> {
        let id = data["turn_id"]
            .as_str()
            .ok_or(ReceiptError::ModelEvidence)?;
        if self.chosen.insert(id, &data["chosen_model"]).is_some() {
            return Err(ReceiptError::ModelEvidence);
        }
        Ok(())
    }

    fn settle(&mut self, data: &'a Value) -> Result<(), ReceiptError> {
        let turn = data["turn_id"]
            .as_str()
            .ok_or(ReceiptError::ModelEvidence)?;
        let call_id = data["model_call_id"]
            .as_str()
            .ok_or(ReceiptError::ModelEvidence)?;
        let chosen = self.chosen.get(turn).ok_or(ReceiptError::ModelEvidence)?;
        if !self.settled.insert((turn, call_id)) {
            return Err(ReceiptError::ModelEvidence);
        }
        let mut call = json!({
            "turn_id":turn,"model_call_id":call_id,"chosen_model":chosen,
            "outcome":data["outcome"],"elapsed_ms":data["elapsed_ms"],
        });
        if let Some(served) = data.get("served_model") {
            call["served_model"] = served.clone();
        }
        if let Some(usage) = data.get("usage") {
            self.input = sum(self.input, &usage["input_tokens"])?;
            self.output = sum(self.output, &usage["output_tokens"])?;
            call["usage"] = usage.clone();
        } else {
            self.missing = self
                .missing
                .checked_add(1)
                .ok_or(ReceiptError::ModelEvidence)?;
        }
        self.calls.push(call);
        Ok(())
    }
}

fn sum(total: u64, count: &Value) -> Result<u64, ReceiptError> {
    let count = count.as_u64().ok_or(ReceiptError::ModelEvidence)?;
    total.checked_add(count).ok_or(ReceiptError::ModelEvidence)
}

type SkillKey<'a> = (&'a str, &'a str, &'a str);

#[derive(Default)]
struct Skills<'a> {
    open: BTreeMap<SkillKey<'a>, usize>,
    pins: Vec<Value>,
}

impl<'a> Skills<'a> {
    fn load(&mut self, data: &'a Value, seq: u64) -> Result<(), ReceiptError> {
        let key = skill_key(data)?;
        if self.open.insert(key, self.pins.len()).is_some() {
            return Err(ReceiptError::SkillEvidence);
        }
        let (task, slug, sha) = key;
        self.pins
            .push(json!({"task_id":task,"slug":slug,"sha256":sha,"loaded_seq":seq}));
        Ok(())
    }

    fn drop_pin(&mut self, data: &'a Value, seq: u64) -> Result<(), ReceiptError> {
        let index = self
            .open
            .remove(&skill_key(data)?)
            .ok_or(ReceiptError::SkillEvidence)?;
        self.pins[index]["dropped_seq"] = json!(seq);
        Ok(())
    }

    fn finish(self) -> Result<Vec<Value>, ReceiptError> {
        if self.open.is_empty() {
            Ok(self.pins)
        } else {
            Err(ReceiptError::SkillEvidence)
        }
    }
}

fn skill_key(data: &Value) -> Result<SkillKey<'_>, ReceiptError> {
    let text = |key: &str| data[key].as_str().ok_or(ReceiptError::SkillEvidence);
    Ok((text("task_id")?, text("slug")?, text("sha256")?))
}
