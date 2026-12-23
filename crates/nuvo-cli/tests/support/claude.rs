// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Scripted Claude API with the request rules from the supplied Claude facts.
//! This fixture assumes an account with retention and enforces Haiku 5.5's
//! optional prefix check and uses opaque fixture IDs as signatures.
//! The work order supplies the empty-text and tool-result-first checks.
//! The packet gives no numeric minimum for Haiku 4.5's manual thinking budget.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::mpsc::Receiver,
};

use serde_json::{Value, json};

use crate::scripted::{self, Say};

pub const MODELS: [&str; 5] = [
    "claude-opus-5-6",
    "claude-sonnet-5-6",
    "claude-fable-5-2",
    "claude-haiku-5-5",
    "claude-haiku-4-5",
];

pub fn model(script: Vec<Say>) -> (String, Receiver<(String, Value)>) {
    let mut oracle = Oracle::default();
    scripted::model_with(script, move |head, body, say| {
        // The same fixture can serve a scripted non-Claude leg of a switch.
        if body["model"] == "other" {
            return say;
        }
        let result = oracle.validate(head, body);
        if let Err(message) = result {
            return Say::Error(
                400,
                json!({"type":"error","error":{"type":"invalid_request_error","message":message}}),
            );
        }
        match say {
            Say::Events(events) => {
                oracle.record(body, &events);
                Say::MessageEvents(events)
            }
            other => other,
        }
    })
}

#[derive(Default)]
pub struct Oracle {
    signed: HashMap<String, Binding>,
}

#[derive(PartialEq, Eq)]
struct Prefix {
    system: Value,
    tools: Vec<Value>,
    messages: Vec<Value>,
    previous_thinking: Option<String>,
}

fn blocks(content: &Value) -> Vec<Value> {
    match content {
        Value::Array(blocks) => blocks.clone(),
        Value::String(text) => vec![json!({"type":"text","text":text})],
        _ => Vec::new(),
    }
}

fn without_cache(mut block: Value) -> Value {
    if let Some(fields) = block.as_object_mut() {
        fields.remove("cache_control");
    }
    block
}

fn signature(block: &Value) -> Option<&str> {
    match block["type"].as_str() {
        Some("thinking") => block["signature"].as_str(),
        Some("redacted_thinking") => block["data"].as_str(),
        _ => None,
    }
}

impl Prefix {
    fn new(body: &Value) -> Self {
        let system: Vec<_> = blocks(&body["system"])
            .into_iter()
            .map(without_cache)
            .collect();
        let mut tools: Vec<_> = blocks(&body["tools"])
            .into_iter()
            .map(without_cache)
            .collect();
        tools.sort_by_key(|tool| tool["name"].to_string());
        Self {
            system: json!(system),
            tools,
            messages: Vec::new(),
            previous_thinking: None,
        }
    }

    fn before(&self, role: &str, prior: &[Value]) -> Self {
        let mut messages = self.messages.clone();
        messages.push(json!({"role":role,"content":prior}));
        Self {
            system: self.system.clone(),
            tools: self.tools.clone(),
            messages,
            previous_thinking: self.previous_thinking.clone(),
        }
    }
}

struct Binding {
    model: String,
    block: Value,
    prefix: Prefix,
}

impl Oracle {
    pub fn validate(&self, head: &str, body: &Value) -> Result<(), String> {
        if !head.starts_with("POST /v1/messages ") || body["stream"] != true {
            return Err("Expected POST /v1/messages with stream: true".into());
        }
        let model = body["model"].as_str().unwrap_or_default();
        if !MODELS.contains(&model) {
            return Err(format!("Unknown model: {model}"));
        }
        let old_haiku = model == MODELS[4];
        let haiku = model == MODELS[3];
        let limit = if old_haiku { 64_000 } else { 128_000 };
        let max = body["max_tokens"].as_u64().unwrap_or_default();
        if !(1..=limit).contains(&max) {
            return Err(format!(
                "max_tokens must be positive for streaming and at most {limit}"
            ));
        }
        let effort = body["output_config"]["effort"].as_str();
        if body["output_config"].get("effort").is_some()
            && (old_haiku || !matches!(effort, Some("low" | "medium" | "high" | "xhigh" | "max")))
        {
            return Err("output_config.effort is unsupported".into());
        }
        let thinking = &body["thinking"];
        let kind = thinking["type"].as_str();
        match kind {
            None if body.get("thinking").is_none() => {}
            None => return Err("thinking.type is required".into()),
            Some("adaptive") if !old_haiku => {}
            Some("disabled") if old_haiku || haiku => {
                if matches!(effort, Some("xhigh" | "max")) {
                    return Err("output_config.effort is unsupported with disabled thinking".into());
                }
            }
            Some("enabled") if old_haiku => {
                if !thinking["budget_tokens"]
                    .as_u64()
                    .is_some_and(|budget| budget < max)
                {
                    return Err("thinking.budget_tokens must be less than max_tokens".into());
                }
            }
            Some(kind) => return Err(format!("thinking.type.{kind} is unsupported for {model}")),
        }
        if thinking.get("budget_tokens").is_some() && kind != Some("enabled") {
            return Err("thinking.budget_tokens is only for manual extended thinking".into());
        }
        let old_api = head.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("anthropic-version") && value.trim() == "2023-06-01"
            })
        });
        if !old_api {
            for field in ["temperature", "top_p", "top_k"] {
                if body.get(field).is_some() {
                    return Err(format!("{field} is unsupported on API version 2026-10-21"));
                }
            }
        } else if body.get("temperature").is_some() && body.get("top_p").is_some() {
            return Err("temperature and top_p cannot be sent together".into());
        } else if old_haiku {
            if body.get("temperature").is_some()
                && !body["temperature"]
                    .as_f64()
                    .is_some_and(|value| (0.0..=1.0).contains(&value))
            {
                return Err("temperature must be between 0 and 1".into());
            }
        } else if haiku {
            if body.get("top_k").is_some()
                || body
                    .get("temperature")
                    .is_some_and(|value| value.as_f64() != Some(1.0))
                || body
                    .get("top_p")
                    .is_some_and(|value| value.as_f64() != Some(0.99))
            {
                return Err("only default temperature and top_p are accepted on Haiku 5.5".into());
            }
        } else if model != MODELS[1]
            && ["temperature", "top_p", "top_k"]
                .iter()
                .any(|field| body.get(field).is_some())
        {
            // The packet gives no exact old-version Sonnet 5.6 sampling defaults.
            return Err("sampling parameters are unsupported for this model".into());
        }
        if !old_haiku
            && !haiku
            && matches!(body["tool_choice"]["type"].as_str(), Some("any" | "tool"))
        {
            return Err(
                "tool_choice: type \"tool\" and \"any\" are not supported for this model".into(),
            );
        }
        let messages = body["messages"]
            .as_array()
            .filter(|items| !items.is_empty())
            .ok_or("messages must be non-empty")?;
        if messages.last().is_some_and(|last| {
            last["role"] == "assistant"
                && blocks(&last["content"])
                    .iter()
                    .any(|block| block["type"] == "text")
        }) && (!old_haiku || kind == Some("enabled"))
        {
            return Err(
                "assistant prefill is unsupported with this model or thinking setting".into(),
            );
        }
        let all_blocks: Vec<_> = blocks(&body["tools"])
            .into_iter()
            .chain(blocks(&body["system"]))
            .chain(
                messages
                    .iter()
                    .flat_map(|message| blocks(&message["content"])),
            )
            .collect();
        let marks = all_blocks
            .iter()
            .filter(|block| block.get("cache_control").is_some())
            .count();
        if marks + usize::from(body.get("cache_control").is_some()) > 4 {
            return Err("at most four cache_control breakpoints are allowed".into());
        }
        if let Some(automatic) = body.get("cache_control")
            && let Some(explicit) = all_blocks
                .iter()
                .rev()
                .find(|block| {
                    !matches!(
                        block["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    )
                })
                .and_then(|block| block.get("cache_control"))
        {
            let ttl = |cache: &Value| cache["ttl"].as_str().unwrap_or("5m").to_owned();
            if ttl(automatic) != ttl(explicit) {
                return Err(
                    "automatic and explicit cache_control TTLs differ on the last block".into(),
                );
            }
        }
        self.validate_history(body, messages, model, old_haiku)
    }

    fn validate_history(
        &self,
        body: &Value,
        messages: &[Value],
        model: &str,
        old_haiku: bool,
    ) -> Result<(), String> {
        let mut prefix = Prefix::new(body);
        let mut calls = HashSet::new();
        for (index, message) in messages.iter().enumerate() {
            let role = message["role"].as_str().unwrap_or_default();
            if !calls.is_empty() && role != "user" {
                return Err(format!("messages.{index}: tool_use has no tool_result"));
            }
            let mut prior = Vec::new();
            let mut saw_other = false;
            for (at, block) in blocks(&message["content"]).into_iter().enumerate() {
                let path = format!("messages.{index}.content.{at}");
                match block["type"].as_str() {
                    // The work order specifies empty text and tool-result ordering.
                    Some("text") if block["text"] == "" => {
                        return Err(format!("{path}: empty text block"));
                    }
                    Some("tool_use") if role == "assistant" => {
                        calls.insert(block["id"].to_string());
                    }
                    Some("tool_result") => {
                        if saw_other {
                            return Err(format!("{path}: put tool_result blocks first"));
                        }
                        if role != "user" || !calls.remove(&block["tool_use_id"].to_string()) {
                            return Err(format!("{path}: tool_result has no matching tool_use"));
                        }
                    }
                    _ => {}
                }
                saw_other |= block["type"] != "tool_result";
                if matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                ) {
                    let Some((signature, binding)) = signature(&block)
                        .and_then(|key| self.signed.get(key).map(|bound| (key, bound)))
                    else {
                        return Err(format!("{path}: Invalid signature in thinking block"));
                    };
                    if without_cache(block.clone()) != binding.block {
                        return Err(format!("{path}: Invalid signature in thinking block"));
                    }
                    // Valid blocks from an unreadable model are dropped by the API.
                    if reads(model, &binding.model) {
                        let before = prefix.before(role, &prior);
                        let changed_chain = before.previous_thinking.is_some()
                            && before.previous_thinking != binding.prefix.previous_thinking;
                        if !old_haiku
                            && (changed_chain
                                || before.system != binding.prefix.system
                                || before.tools != binding.prefix.tools
                                || before.messages != binding.prefix.messages)
                            && body["thinking"]["block_binding"]["prefix_mismatch_behavior"]
                                != "drop_block"
                        {
                            return Err(format!(
                                "{path}: Invalid signature in thinking block. The block is bound to a different conversation."
                            ));
                        }
                        prefix.previous_thinking = Some(signature.into());
                    }
                } else {
                    prior.push(without_cache(block));
                }
            }
            if role == "user" && !calls.is_empty() {
                return Err(format!("messages.{index}: tool_use has no tool_result"));
            }
            prefix.messages.push(json!({"role":role,"content":prior}));
        }
        if !calls.is_empty() {
            return Err("tool_use has no tool_result".into());
        }
        Ok(())
    }

    pub fn record(&mut self, body: &Value, events: &[Value]) {
        if !events.iter().any(|event| event["type"] == "message_stop") {
            return;
        }
        let mut assembled = BTreeMap::<u64, Value>::new();
        let mut partial = BTreeMap::<u64, String>::new();
        for event in events {
            let index = event["index"].as_u64().unwrap_or_default();
            match event["type"].as_str() {
                Some("content_block_start") => {
                    assembled.insert(index, event["content_block"].clone());
                }
                Some("content_block_delta") => {
                    let delta = &event["delta"];
                    let field = match delta["type"].as_str() {
                        Some("thinking_delta") => "thinking",
                        Some("signature_delta") => "signature",
                        Some("text_delta") => "text",
                        Some("input_json_delta") => {
                            partial
                                .entry(index)
                                .or_default()
                                .push_str(delta["partial_json"].as_str().unwrap());
                            continue;
                        }
                        _ => continue,
                    };
                    let block = assembled.get_mut(&index).unwrap();
                    block[field] = json!(format!(
                        "{}{}",
                        block[field].as_str().unwrap_or_default(),
                        delta[field].as_str().unwrap()
                    ));
                }
                _ => {}
            }
        }
        let mut prefix = Prefix::new(body);
        for message in body["messages"].as_array().unwrap() {
            let mut prior = Vec::new();
            for block in blocks(&message["content"]) {
                if let Some(signature) = signature(&block) {
                    if self.signed.get(signature).is_some_and(|binding| {
                        reads(body["model"].as_str().unwrap(), &binding.model)
                    }) {
                        prefix.previous_thinking = Some(signature.into());
                    }
                } else {
                    prior.push(without_cache(block));
                }
            }
            prefix
                .messages
                .push(json!({"role":message["role"],"content":prior}));
        }
        let mut prior = Vec::new();
        for (index, mut block) in assembled {
            if let Some(signature) = signature(&block) {
                self.signed.insert(
                    signature.into(),
                    Binding {
                        block: without_cache(block.clone()),
                        model: body["model"].as_str().unwrap().into(),
                        prefix: prefix.before("assistant", &prior),
                    },
                );
                prefix.previous_thinking = Some(signature.into());
            } else {
                if let Some(input) = partial.get(&index) {
                    block["input"] = serde_json::from_str(input).unwrap();
                }
                prior.push(block);
            }
        }
    }
}

fn reads(target: &str, source: &str) -> bool {
    target == source
        || match target {
            "claude-opus-5-6" => true,
            "claude-sonnet-5-6" => matches!(source, "claude-haiku-5-5" | "claude-haiku-4-5"),
            "claude-fable-5-2" => matches!(source, "claude-haiku-5-5" | "claude-haiku-4-5"),
            "claude-haiku-5-5" => source == "claude-haiku-4-5",
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "POST /v1/messages HTTP/1.1\r\nanthropic-version: 2026-10-21\r\n";

    fn request(model: &str) -> Value {
        json!({"model":model,"stream":true,"max_tokens":4096,
            "messages":[{"role":"user","content":[{"type":"text","text":"Question"}]}]})
    }

    #[test]
    fn validates_model_and_version_parameters() {
        let oracle = Oracle::default();
        for (model, setting, error) in [
            (
                MODELS[0],
                json!({"thinking":{"type":"disabled"}}),
                "thinking.type.disabled",
            ),
            (
                MODELS[1],
                json!({"thinking":{"type":"between_tools"}}),
                "thinking.type.between_tools",
            ),
            (
                MODELS[2],
                json!({"thinking":{"type":"enabled","budget_tokens":1024}}),
                "thinking.type.enabled",
            ),
            (
                MODELS[2],
                json!({"thinking":{"type":"adaptive","budget_tokens":1024}}),
                "budget_tokens",
            ),
            (
                MODELS[3],
                json!({"thinking":{"type":"disabled"},"output_config":{"effort":"max"}}),
                "disabled thinking",
            ),
            (
                MODELS[3],
                json!({"output_config":{"effort":"unknown"}}),
                "effort",
            ),
            (
                MODELS[4],
                json!({"output_config":{"effort":"low"}}),
                "effort",
            ),
            (
                MODELS[4],
                json!({"thinking":{"type":"adaptive"}}),
                "thinking.type.adaptive",
            ),
            (
                MODELS[4],
                json!({"thinking":{"type":"enabled","budget_tokens":4096}}),
                "budget_tokens",
            ),
            (MODELS[4], json!({"max_tokens":64001}), "max_tokens"),
            (MODELS[0], json!({"max_tokens":128001}), "max_tokens"),
            (
                MODELS[0],
                json!({"tool_choice":{"type":"any"}}),
                "tool_choice",
            ),
            (
                MODELS[1],
                json!({"tool_choice":{"type":"tool","name":"read"}}),
                "tool_choice",
            ),
            (MODELS[4], json!({"temperature":1}), "temperature"),
            (MODELS[3], json!({"top_p":0.99}), "top_p"),
            (MODELS[2], json!({"top_k":1}), "top_k"),
        ] {
            let mut body = request(model);
            body.as_object_mut()
                .unwrap()
                .extend(setting.as_object().unwrap().clone());
            assert!(
                oracle.validate(HEAD, &body).unwrap_err().contains(error),
                "{body}"
            );
        }
        let mut haiku = request(MODELS[3]);
        haiku["tool_choice"] = json!({"type":"tool","name":"read"});
        haiku["thinking"] = json!({"type":"adaptive"});
        assert!(oracle.validate(HEAD, &haiku).is_ok());
        haiku["thinking"] = json!({"type":"disabled"});
        haiku["output_config"]["effort"] = json!("high");
        assert!(oracle.validate(HEAD, &haiku).is_ok());

        let mut legacy = request(MODELS[4]);
        legacy["thinking"] = json!({"type":"enabled","budget_tokens":1024});
        assert!(oracle.validate(HEAD, &legacy).is_ok());
        legacy["temperature"] = json!(0.5);
        assert!(
            oracle
                .validate(&HEAD.replace("2026-10-21", "2023-06-01"), &legacy)
                .is_ok()
        );
    }

    #[test]
    fn validates_text_tool_pairs_and_cache_limit() {
        let oracle = Oracle::default();
        let mut body = request(MODELS[0]);
        let initial = body["messages"][0].clone();
        let call = json!({"role":"assistant","content":[{"type":"tool_use","id":"call","name":"read","input":{}}]});
        let result = json!({"type":"tool_result","tool_use_id":"call","is_error":true});
        for (messages, error) in [
            (
                json!([initial, {"role":"assistant","content":"Prefill"}]),
                "prefill",
            ),
            (
                json!([{"role":"user","content":[{"type":"text","text":""}]}]),
                "empty text",
            ),
            (
                json!([initial, call, {"role":"user","content":"Missing result"}]),
                "no tool_result",
            ),
            (
                json!([initial, {"role":"user","content":[result]}]),
                "no matching tool_use",
            ),
            (
                json!([initial, call, {"role":"user","content":[{"type":"text","text":"Too early"},result]}]),
                "blocks first",
            ),
        ] {
            body["messages"] = messages;
            assert!(oracle.validate(HEAD, &body).unwrap_err().contains(error));
        }
        body["messages"] = json!([initial, call, {"role":"user","content":[result]}]);
        assert!(oracle.validate(HEAD, &body).is_ok());

        body = request(MODELS[0]);
        let mark = json!({"type":"text","text":"Marked","cache_control":{"type":"ephemeral"}});
        body["system"] = json!(vec![mark; 4]);
        assert!(oracle.validate(HEAD, &body).is_ok());
        body["cache_control"] = json!({"type":"ephemeral"});
        assert!(oracle.validate(HEAD, &body).unwrap_err().contains("four"));
    }

    #[test]
    fn validates_signature_content_position_and_conversation() {
        let mut oracle = Oracle::default();
        let mut body = request(MODELS[0]);
        let text = json!({"type":"text","text":"Answer"});
        let thought = json!({"type":"thinking","thinking":"","signature":"known"});
        oracle.record(
            &body,
            &[
                json!({"type":"content_block_start","index":0,"content_block":thought}),
                json!({"type":"content_block_start","index":1,"content_block":text}),
                json!({"type":"message_stop"}),
            ],
        );
        body["messages"] = json!([
            body["messages"][0], {"role":"assistant","content":[thought,text]},
            {"role":"user","content":"Follow-up"},
        ]);
        assert!(oracle.validate(HEAD, &body).is_ok());
        let mut edited = body.clone();
        edited["messages"][1]["content"][0]["thinking"] = json!("Changed");
        assert!(
            oracle
                .validate(HEAD, &edited)
                .unwrap_err()
                .contains("Invalid signature")
        );
        edited = body.clone();
        edited["messages"][1]["content"]
            .as_array_mut()
            .unwrap()
            .swap(0, 1);
        assert!(
            oracle
                .validate(HEAD, &edited)
                .unwrap_err()
                .contains("different conversation")
        );
        edited = body.clone();
        edited["messages"][0]["content"][0]["text"] = json!("Edited earlier question");
        assert!(
            oracle
                .validate(HEAD, &edited)
                .unwrap_err()
                .contains("different conversation")
        );
        edited = body.clone();
        edited["system"] = json!("Changed instructions");
        assert!(
            oracle
                .validate(HEAD, &edited)
                .unwrap_err()
                .contains("different conversation")
        );

        edited = body;
        edited["model"] = json!(MODELS[1]);
        assert!(
            oracle.validate(HEAD, &edited).is_ok(),
            "the unreadable block is dropped"
        );
    }
}
