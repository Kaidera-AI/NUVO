// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::ReceiptError;

fn call(data: &Value) -> Result<(&str, &str), ReceiptError> {
    let turn = data["turn_id"]
        .as_str()
        .ok_or(ReceiptError::InputEvidence)?;
    let call_id = data["call_id"]
        .as_str()
        .ok_or(ReceiptError::InputEvidence)?;
    Ok((turn, call_id))
}

pub fn complete_inputs(events: &[Value]) -> Result<Vec<Value>, ReceiptError> {
    let mut facts = BTreeMap::<&str, (&Value, u64)>::new();
    let mut admitted = BTreeSet::new();
    let mut pending = BTreeMap::<(&str, &str), Vec<Value>>::new();
    let mut finished = BTreeSet::new();

    for event in events {
        let data = &event["data"];
        let seq = event["seq"].as_u64().ok_or(ReceiptError::InputEvidence)?;
        match event["event"].as_str() {
            Some("input_recorded") => {
                let id = data["input_id"]
                    .as_str()
                    .ok_or(ReceiptError::InputEvidence)?;
                if facts.insert(id, (data, seq)).is_some() {
                    return Err(ReceiptError::InputEvidence);
                }
            }
            Some("file_input_admitted") => {
                let id = data["input_id"]
                    .as_str()
                    .ok_or(ReceiptError::InputEvidence)?;
                let (fact, recorded_seq) = facts.get(id).ok_or(ReceiptError::InputEvidence)?;
                let consumer = call(data)?;
                if fact["kind"] != "file"
                    || data["recorded_seq"].as_u64() != Some(*recorded_seq)
                    || call(fact)? != consumer
                    || finished.contains(&consumer)
                    || !admitted.insert(id)
                {
                    return Err(ReceiptError::InputEvidence);
                }
                pending
                    .entry(consumer)
                    .or_default()
                    .push(json!({"input_id":id,"admitted_seq":seq}));
            }
            Some("tool_result") => {
                let consumer = call(data)?;
                let linked = data["file_inputs"]
                    .as_array()
                    .ok_or(ReceiptError::InputEvidence)?;
                let expected = pending.remove(&consumer).unwrap_or_default();
                if !finished.insert(consumer)
                    || *linked != expected
                    || (data["outcome"] == "succeeded"
                        && matches!(data["tool"].as_str(), Some("read" | "edit"))
                        && linked.is_empty())
                {
                    return Err(ReceiptError::InputEvidence);
                }
            }
            _ => {}
        }
    }
    if !pending.is_empty() {
        return Err(ReceiptError::InputEvidence);
    }
    let mut inputs = facts
        .into_iter()
        .filter_map(|(id, (data, seq))| {
            (data["kind"] != "file" || admitted.contains(id)).then(|| {
                (
                    seq,
                    json!({
                        "kind":data["kind"],"input_id":id,"sha256":data["sha256"],
                    }),
                )
            })
        })
        .collect::<Vec<_>>();
    inputs.sort_unstable_by_key(|(seq, _)| *seq);
    Ok(inputs.into_iter().map(|(_, value)| value).collect())
}
