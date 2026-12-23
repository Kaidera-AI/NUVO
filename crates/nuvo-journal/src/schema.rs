// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::sync::LazyLock;

use jsonschema::{Registry, Validator};
use serde_json::{Value, json};

pub use nuvo_secrets::parse_unique_integers as parse_unique;

const EVENT_URI: &str = "https://schemas.kaidera.invalid/nuvo/v1/events.v1.json";
const RECEIPT_URI: &str = "https://schemas.kaidera.invalid/nuvo/v1/receipt.v1.json";
const EVENTS: &str = include_str!("../../../schemas/events.v1.json");
const RECEIPT: &str = include_str!("../../../schemas/receipt.v1.json");
const RPC: &str = include_str!("../../../schemas/rpc.v1.json");
const STATE: &str = include_str!("../../../schemas/run-state.v1.json");

struct Validators {
    event: Validator,
    identity: Validator,
    receipt: Validator,
    rpc: Validator,
}

static VALIDATORS: LazyLock<Option<Validators>> =
    LazyLock::new(|| validators(serde_json::from_str(EVENTS).ok()?));

fn validators(event: Value) -> Option<Validators> {
    let receipt: Value = serde_json::from_str(RECEIPT).ok()?;
    let rpc: Value = serde_json::from_str(RPC).ok()?;
    let state: Value = serde_json::from_str(STATE).ok()?;
    let registry = Registry::new()
        .add(EVENT_URI, event.clone())
        .ok()?
        .add(RECEIPT_URI, receipt.clone())
        .ok()?
        .add(state["$id"].as_str()?, state.clone())
        .ok()?
        .add(rpc["$id"].as_str()?, rpc.clone())
        .ok()?
        .prepare()
        .ok()?;
    let options = jsonschema::draft202012::options()
        .offline()
        .with_registry(&registry)
        .should_validate_formats(true);
    Some(Validators {
        event: options.build(&event).ok()?,
        identity: options
            .build(&json!({"$ref":format!("{EVENT_URI}#/$defs/identity")}))
            .ok()?,
        receipt: options.build(&receipt).ok()?,
        rpc: options.build(&rpc).ok()?,
    })
}

pub(super) fn valid_event(value: &Value) -> bool {
    VALIDATORS.as_ref().is_some_and(|v| v.event.is_valid(value))
}

pub(super) fn valid_identity(value: &Value) -> bool {
    VALIDATORS
        .as_ref()
        .is_some_and(|v| v.identity.is_valid(value))
}

pub fn valid_receipt(value: &Value) -> bool {
    VALIDATORS
        .as_ref()
        .is_some_and(|v| v.receipt.is_valid(value))
}

pub fn valid_rpc(value: &Value) -> bool {
    VALIDATORS.as_ref().is_some_and(|v| v.rpc.is_valid(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_bundle_refuses_slash_qualified_rpc_and_receipt() {
        // The chosen-model property is the only schema delta from NUVO 8d6d9a35.
        let mut event: Value = serde_json::from_str(EVENTS).unwrap();
        event["$defs"]["model"]["properties"]["model"] = json!({"$ref":"#/$defs/id"});
        let archived = validators(event).unwrap();
        let admission: Value = serde_json::from_str(include_str!(
            "../../nuvo-receipt/tests/fixtures/kos-admission-v1/admitted-turn.json"
        ))
        .unwrap();
        let mut frame = admission["requests"]["turn_start"].clone();
        let mut receipt: Value =
            serde_json::from_str(include_str!("../../nuvo-loop/tests/fixtures/receipt.json"))
                .unwrap();
        assert!(archived.rpc.is_valid(&frame) && valid_rpc(&frame));
        assert!(archived.receipt.is_valid(&receipt) && valid_receipt(&receipt));

        frame["params"]["chosen_model"]["model"] = json!("vendor/model");
        receipt["model_calls"][0]["chosen_model"]["model"] = json!("vendor/model");
        assert!(valid_rpc(&frame));
        assert!(valid_receipt(&receipt));
        assert!(!archived.rpc.is_valid(&frame));
        assert!(!archived.receipt.is_valid(&receipt));
    }
}
