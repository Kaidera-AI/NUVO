// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

use super::{
    Ack, Admission, Backend, Record, Refusal, StoreError, canonical, digest, journal_safe, sealed,
};

pub(super) fn sort_set(value: &mut Value) {
    if let Some(items) = value.as_array_mut() {
        items.sort_by_cached_key(Value::to_string);
    }
}

pub(super) fn normalized_scope(value: &Value, exclude_credential: bool) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        if exclude_credential {
            fields.remove("provider_credential_ref");
        }
        for name in ["read_set", "write_set"] {
            if let Some(items) = fields.get_mut(name) {
                sort_set(items);
            }
        }
    }
    value
}

pub(super) fn normalized_capabilities(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(fields) = value.as_object_mut() {
        for name in ["signals", "tool_schema_digests", "skill_digests"] {
            if let Some(items) = fields.get_mut(name) {
                sort_set(items);
            }
        }
    }
    value
}

fn indexed_pins<'a>(
    set: &'a Value,
    field: &str,
    identity: &str,
) -> Option<BTreeMap<&'a str, &'a str>> {
    let mut pins = BTreeMap::new();
    for value in set[field].as_array()? {
        if pins
            .insert(value[identity].as_str()?, value["sha256"].as_str()?)
            .is_some()
        {
            return None;
        }
    }
    Some(pins)
}

fn select_protocol(required: &Value, effective: &Value) -> Result<u64, Refusal> {
    let mismatch = || Refusal::new("capability_mismatch", "admission");
    let absent = || Refusal::new("capability_missing", "admission");
    let range = |set: &Value| {
        let min = set["protocol_range"]["min"].as_u64().ok_or_else(mismatch)?;
        let max = set["protocol_range"]["max"].as_u64().ok_or_else(mismatch)?;
        if min > max || min == 0 {
            return Err(mismatch());
        }
        Ok((min, max))
    };
    let (required_min, required_max) = range(required)?;
    let (effective_min, effective_max) = range(effective)?;
    let max = required_max.min(effective_max);
    if required_min.max(effective_min) > max {
        return Err(mismatch());
    }
    for field in ["profile_sha256", "scope_sha256", "sandbox_profile"] {
        if required[field] != effective[field] {
            return Err(mismatch());
        }
    }
    let required_signals = required["signals"].as_array().ok_or_else(mismatch)?;
    let effective_signals = effective["signals"].as_array().ok_or_else(mismatch)?;
    if required_signals
        .iter()
        .any(|signal| !effective_signals.contains(signal))
    {
        return Err(absent());
    }
    for (field, id) in [("tool_schema_digests", "tool"), ("skill_digests", "slug")] {
        let wanted = indexed_pins(required, field, id).ok_or_else(mismatch)?;
        let actual = indexed_pins(effective, field, id).ok_or_else(mismatch)?;
        if wanted
            .iter()
            .any(|(name, digest)| actual.get(name) != Some(digest))
        {
            return Err(absent());
        }
    }
    let supports = required["supports"].as_object().ok_or_else(mismatch)?;
    if supports
        .iter()
        .any(|(flag, value)| value == &json!(true) && effective["supports"][flag.as_str()] != true)
    {
        return Err(absent());
    }
    Ok(max)
}

fn negotiate(
    admission: &Admission,
    params: &Value,
    launch: Option<&str>,
) -> Result<(Value, Value), StoreError> {
    let input = &params["capabilities"];
    let required = &input["required"];
    let mut effective = normalized_capabilities(&admission.effective);
    effective["tool_schema_digests"]
        .as_array_mut()
        .ok_or(StoreError)?
        .retain(|entry| {
            entry["tool"]
                .as_str()
                .is_some_and(|id| nuvo_tools::TOOL_NAMES.contains(&id))
        });
    let supports = effective["supports"].as_object_mut().ok_or(StoreError)?;
    for feature in ["portable_import", "effort_changes", "provider_changes"] {
        supports.insert(feature.into(), json!(false));
    }
    let mut state = admission.state.clone();
    let compatibility = if input["expected_build"] != admission.build
        || effective["profile_sha256"] != admission.scope["profile_sha256"]
    {
        Err(Refusal::new("capability_mismatch", "admission"))
    } else {
        select_protocol(required, &effective)
    };
    let mut result = json!({"effective":effective,"build":admission.build});
    match compatibility {
        Ok(selected) => {
            result["status"] = json!("ready");
            result["selected_protocol"] = json!(selected);
        }
        Err(reason) => {
            result["status"] = json!("parked");
            result["refusal"] = reason.value();
            if !matches!(state["phase"].as_str(), Some("terminal" | "sealing")) {
                state["phase"] = json!("held");
                state["held_reason"] = reason.value();
            }
        }
    }
    // Hash only the normalized binding and the capability decision. The
    // challenge is echoed and recorded separately, outside this digest.
    let mut binding = json!({
        "identity":admission.identity, "scope":params["scope"], "expected_build":input["expected_build"],
        "required":required, "decision":result
    });
    if let Some(launch) = launch {
        binding["launch_id"] = json!(launch);
    }
    let hash = digest(&canonical(&binding)?);
    result["capabilities_sha256"] = json!(hash);
    result["bootstrap_nonce"] = input["bootstrap_nonce"].clone();
    Ok((state, result))
}

pub(super) fn read_terminal(
    admission: &Admission,
    params: &Value,
    launch: Option<&str>,
) -> Result<Ack, StoreError> {
    if params["operation"] != "resume" {
        return Ok(Ack::Refused(Refusal::new("not_eligible", "admission")));
    }
    let (mut state, capabilities) = negotiate(admission, params, launch)?;
    if capabilities["status"] != "ready" {
        return Ok(Ack::Refused(Refusal::new(
            "capability_mismatch",
            "admission",
        )));
    }
    state["capabilities"] = capabilities.clone();
    Ok(Ack::Accepted(json!({
        "method":"thread/start","state":state,"capabilities":capabilities,
        "receipt":sealed(admission)?
    })))
}

pub(super) fn finish(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    admission: &Admission,
    record: &Record,
    params: &Value,
) -> Result<Ack, StoreError> {
    let (mut state, result) = negotiate(admission, params, backend.capability_launch())?;
    if let Some(commands) = state["rpc_commands"].as_array_mut() {
        commands.retain(|entry| entry["command"]["command_id"] != record.command["command_id"]);
    }
    let input = &params["capabilities"];
    let required = &input["required"];
    let event = json!({"command":record.command,"required":required,"expected_build":input["expected_build"],"result":result});
    journal_safe(filter, &event)?;
    let observed_seq = state["last_seq"].as_u64().ok_or(StoreError)?;
    if let Some((sequence, saved)) = &record.negotiation {
        if saved != &result || *sequence > observed_seq {
            return Ok(Ack::Refused(Refusal::new(
                "capability_mismatch",
                "recovery",
            )));
        }
    } else {
        let sequence = backend.append("capabilities_negotiated", event)?;
        if sequence <= observed_seq {
            return Err(StoreError);
        }
        state["last_seq"] = json!(sequence);
    }
    state["capabilities"] = result.clone();
    Ok(Ack::Accepted(json!({
        "method":"thread/start","state":state,"capabilities":result
    })))
}
