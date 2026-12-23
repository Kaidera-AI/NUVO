// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Anthropic Messages wire format.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    compaction::reserve,
    config::Provider,
    model::{Piece, Reply, plain_word},
    store::{Call, Item, Reasoning},
};

pub const VERSION_HEADER: &str = "anthropic-version";
pub const VERSION: &str = "2026-10-21";
const DEFAULT_MAX_OUTPUT: usize = 64_000;
const FULL_WINDOW: usize = 200_000;

pub fn request(provider: &Provider, system: &str, items: &[Item], tools: &Value) -> Value {
    // Bedrock and other platforms put their own words around Anthropic's names.
    let legacy_haiku = provider.model.contains("claude-haiku-4-5");
    let limit = match provider.model.contains("claude-") {
        true if legacy_haiku => 64_000,
        true => 128_000,
        false => usize::MAX,
    };
    let max_output = provider.max_output.unwrap_or(DEFAULT_MAX_OUTPUT).min(limit);
    let max_tokens = provider
        .context_window
        .filter(|&window| window < FULL_WINDOW)
        .map_or(max_output, |window| max_output.min(reserve(window)));
    let cache = json!({"type":"ephemeral"});
    let mut body = json!({"model":provider.model,"max_tokens":max_tokens,"stream":true,
        "cache_control":cache});
    if let Some(mut instructions) = text_block(system) {
        // Tools precede system in Anthropic's cache prefix.
        instructions["cache_control"] = cache;
        body["system"] = json!([instructions]);
    }
    let definitions: Vec<_> = tools.as_array().into_iter().flatten().map(|tool| {
        let function = &tool["function"];
        json!({"name":function["name"], "description":function["description"], "input_schema":function["parameters"]})
    }).collect();
    if !definitions.is_empty() {
        body["tools"] = json!(definitions);
    }
    if provider.adaptive_thinking && !legacy_haiku {
        body["thinking"] = json!({"type":"adaptive","display":"summarized"});
    }
    if let Some(effort @ ("low" | "medium" | "high" | "xhigh" | "max")) = provider.effort.as_deref()
        && !legacy_haiku
    {
        body["output_config"] = json!({"effort":effort});
    }
    body["messages"] = json!(history(provider, items, Prefix::new(&body)));
    body
}

fn history(provider: &Provider, items: &[Item], mut prefix: Prefix) -> Vec<Value> {
    let place = provider.place();
    // Claude refuses thinking whose earlier conversation has changed since.
    let requires_binding = provider.model.contains("claude-");
    let mut messages = Vec::new();
    let mut hashed = 0;
    for item in items {
        match item {
            Item::User { text } | Item::Note { text } => {
                if let Some(block) = text_block(text) {
                    append(&mut messages, "user", [block]);
                }
            }
            Item::Assistant {
                text,
                calls,
                reasoning,
            } => {
                // Only the last message can still grow when adjacent roles are joined.
                let settled = messages.len().saturating_sub(1);
                for message in &messages[hashed..settled] {
                    prefix.push(message);
                }
                hashed = settled;
                if let Some(reasoning) = reasoning
                    .as_ref()
                    .filter(|r| r.place == place && r.model == provider.model)
                {
                    let bound = !requires_binding
                        || reasoning.messages_prefix.as_ref().is_some_and(|saved| {
                            let mut before = prefix.clone();
                            if let Some(last) = messages.last() {
                                before.push(last);
                            }
                            *saved == before.finish()
                        });
                    append(
                        &mut messages,
                        "assistant",
                        reasoning
                            .items
                            .iter()
                            .filter(|block| bound || !is_thinking(block))
                            .cloned(),
                    );
                } else {
                    let calls = calls.iter().map(|call| {
                        let input = serde_json::from_str::<Value>(&call.arguments)
                            .ok()
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({}));
                        json!({"type":"tool_use","id":call.id,"name":call.name,"input":input})
                    });
                    append(
                        &mut messages,
                        "assistant",
                        text_block(text).into_iter().chain(calls),
                    );
                }
            }
            Item::Result { id, text, ok } => {
                let mut result = json!({"type":"tool_result","tool_use_id":id,"is_error":!ok});
                if !text.trim().is_empty() {
                    result["content"] = json!(text);
                }
                append(&mut messages, "user", [result]);
                // Steering can be saved before a tool's answer.
                if let Some(Value::Array(blocks)) =
                    messages.last_mut().map(|message| &mut message["content"])
                {
                    blocks.sort_by_key(|block| block["type"] != "tool_result");
                }
            }
            Item::Compaction { .. } => {}
        }
    }
    messages
}

fn is_thinking(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

#[derive(Clone)]
struct Prefix(Sha256);

impl Prefix {
    fn new(body: &Value) -> Self {
        let mut prefix = Self(Sha256::new());
        prefix.push(&body["system"]);
        prefix.push(&body["tools"]);
        prefix
    }

    fn push(&mut self, value: &Value) {
        self.0.update(value.to_string());
        self.0.update(b"\0");
    }

    fn finish(self) -> String {
        format!("{:x}", self.0.finalize())
    }
}

pub(crate) fn request_prefix(body: &Value) -> String {
    let mut prefix = Prefix::new(body);
    if let Some(messages) = body["messages"].as_array() {
        for message in messages {
            prefix.push(message);
        }
    }
    prefix.finish()
}

fn text_block(text: &str) -> Option<Value> {
    (!text.trim().is_empty()).then(|| json!({"type":"text","text":text}))
}

fn append(messages: &mut Vec<Value>, role: &str, blocks: impl IntoIterator<Item = Value>) {
    let mut blocks = blocks.into_iter().peekable();
    if blocks.peek().is_none() {
        return;
    }
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(content) = last["content"].as_array_mut()
    {
        content.extend(blocks);
    } else {
        let content: Vec<_> = blocks.collect();
        messages.push(json!({"role":role,"content":content}));
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    End,
    Sequence,
    Tool,
    Limit,
    Refusal,
    Paused,
    Context,
    Schema,
    Other(Option<String>),
}

impl Stop {
    fn parse(reason: &str) -> Self {
        match reason {
            "end_turn" => Self::End,
            "stop_sequence" => Self::Sequence,
            "tool_use" => Self::Tool,
            "max_tokens" => Self::Limit,
            "refusal" => Self::Refusal,
            "pause_turn" => Self::Paused,
            "model_context_window_exceeded" => Self::Context,
            "schema_enforcement_failed" => Self::Schema,
            _ => Self::Other(plain_word(reason).then(|| reason.to_owned())),
        }
    }

    pub fn wire(&self) -> Option<&str> {
        Some(match self {
            Self::End => "end_turn",
            Self::Sequence => "stop_sequence",
            Self::Tool => "tool_use",
            Self::Limit => "max_tokens",
            Self::Refusal => "refusal",
            Self::Paused => "pause_turn",
            Self::Context => "model_context_window_exceeded",
            Self::Schema => "schema_enforcement_failed",
            Self::Other(value) => return value.as_deref(),
        })
    }
}

#[derive(Default)]
pub struct Stream {
    blocks: BTreeMap<u64, Block>,
    usage: [u64; 3],
    pub(crate) request_prefix: Option<String>,
}

struct Block {
    value: Value,
    partial_input: String,
    closed: bool,
}

impl Stream {
    pub fn take(
        &mut self,
        provider: &Provider,
        reply: &mut Reply,
        event: &Value,
        on: &mut impl FnMut(Piece<'_>),
    ) -> Result<super::model::Step, &'static str> {
        use super::model::Step;
        match event["type"].as_str() {
            Some("message_start") => {
                reply.provider_model = event["message"]["model"].as_str().map(str::to_owned);
                self.usage(reply, &event["message"]["usage"]);
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    reply.provider_stop = Some(Stop::parse(reason));
                }
                if let Some(model) = event["delta"]["model"].as_str() {
                    reply.provider_model = Some(model.into());
                }
                self.usage(reply, &event["usage"]);
            }
            Some("content_block_start") => {
                let index = index(event)?;
                let value = &event["content_block"];
                let emitted = match value["type"].as_str() {
                    Some("text") => emit(reply, on, value["text"].as_str(), true),
                    Some("thinking") => emit(reply, on, value["thinking"].as_str(), false),
                    _ => false,
                };
                let block = Block {
                    value: value.clone(),
                    partial_input: String::new(),
                    closed: false,
                };
                if self.blocks.insert(index, block).is_some() {
                    return Err("The provider repeated a content block.");
                }
                return Ok(Step::More(emitted));
            }
            Some("content_block_delta") => {
                let block = self
                    .blocks
                    .get_mut(&index(event)?)
                    .filter(|block| !block.closed)
                    .ok_or("The provider updated an unavailable content block.")?;
                let delta = &event["delta"];
                let emitted = match (block.value["type"].as_str(), delta["type"].as_str()) {
                    (Some("text"), Some("text_delta")) => {
                        emit(reply, on, extend(&mut block.value, delta, "text"), true)
                    }
                    (Some("thinking"), Some("thinking_delta")) => emit(
                        reply,
                        on,
                        extend(&mut block.value, delta, "thinking"),
                        false,
                    ),
                    (Some("thinking"), Some("signature_delta")) => {
                        extend(&mut block.value, delta, "signature");
                        false
                    }
                    (Some("tool_use"), Some("input_json_delta")) => {
                        block
                            .partial_input
                            .push_str(delta["partial_json"].as_str().unwrap_or_default());
                        false
                    }
                    _ => false,
                };
                return Ok(Step::More(emitted));
            }
            Some("content_block_stop") => {
                if let Some(block) = self.blocks.get_mut(&index(event)?) {
                    block.closed = true;
                }
            }
            Some("message_stop") => {
                self.finish(provider, reply)?;
                return Ok(Step::Done);
            }
            _ => {}
        }
        Ok(Step::More(false))
    }

    fn usage(&mut self, reply: &mut Reply, usage: &Value) {
        for (saved, key) in self.usage.iter_mut().zip([
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]) {
            if let Some(value) = usage[key].as_u64() {
                *saved = value;
            }
        }
        reply.usage.input = self.usage.into_iter().fold(0, u64::saturating_add);
        reply.usage.cached_read = self.usage[2];
        if let Some(output) = usage["output_tokens"].as_u64() {
            reply.usage.output = output;
        }
    }

    fn finish(&mut self, provider: &Provider, reply: &mut Reply) -> Result<(), &'static str> {
        let reason = reply
            .provider_stop
            .as_ref()
            .ok_or("The provider omitted the stop reason.")?;
        reply.cut_short = matches!(reason, Stop::Limit | Stop::Context);
        let mut content = Vec::new();
        for block in std::mem::take(&mut self.blocks).into_values() {
            let mut value = block.value;
            match value["type"].as_str() {
                Some("thinking")
                    if block.closed
                        && value["signature"].as_str().is_some_and(|s| !s.is_empty()) => {}
                Some("redacted_thinking") if block.closed && value["data"].is_string() => {}
                Some("text")
                    if text_block(value["text"].as_str().unwrap_or_default()).is_some() => {}
                Some("tool_use") if *reason == Stop::Tool => {
                    if !block.closed {
                        return Err("The provider sent an incomplete tool call.");
                    }
                    let (Some(id), Some(name)) = (
                        value["id"].as_str().filter(|s| !s.is_empty()),
                        value["name"].as_str().filter(|s| !s.is_empty()),
                    ) else {
                        return Err("The provider sent an incomplete tool call.");
                    };
                    let input = if block.partial_input.is_empty() {
                        value["input"].clone()
                    } else {
                        serde_json::from_str(&block.partial_input)
                            .map_err(|_| "The provider sent invalid tool arguments.")?
                    };
                    if !input.is_object() {
                        return Err("The provider sent invalid tool arguments.");
                    }
                    reply.calls.push(Call {
                        id: id.into(),
                        name: name.into(),
                        arguments: input.to_string(),
                    });
                    value["input"] = input;
                }
                _ => continue,
            }
            content.push(value);
        }
        if *reason == Stop::Tool && reply.calls.is_empty() {
            return Err("The provider stopped for a tool without giving a tool call.");
        }
        // Preserve block boundaries even on turns without thinking. Later
        // thinking can be bound to these exact blocks.
        if !content.is_empty() {
            reply.reasoning = Some(Reasoning {
                place: provider.place(),
                model: provider.model.clone(),
                items: content,
                messages_prefix: self.request_prefix.take(),
            });
        }
        Ok(())
    }
}

fn index(event: &Value) -> Result<u64, &'static str> {
    event["index"]
        .as_u64()
        .ok_or("The provider omitted a content block index.")
}

fn extend<'a>(block: &mut Value, delta: &'a Value, field: &str) -> Option<&'a str> {
    let fragment = delta[field].as_str()?;
    if let Value::String(value) = &mut block[field] {
        value.push_str(fragment);
    } else {
        block[field] = Value::String(fragment.into());
    }
    Some(fragment)
}

fn emit(
    reply: &mut Reply,
    on: &mut impl FnMut(Piece<'_>),
    value: Option<&str>,
    text: bool,
) -> bool {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return false;
    };
    if text {
        reply.text.push_str(value);
        on(Piece::Text(value));
    } else {
        on(Piece::Thought(value));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Format, model::Step, options::Accounts};

    fn offered(model: Value) -> Provider {
        let accounts = Accounts::from_start(Err("no legacy provider".into()), "");
        let mut registry = accounts.read();
        let selection_id = format!("anthropic/{}", model["id"].as_str().unwrap());
        registry
            .set(&json!({
                "providerId":"anthropic", "label":"Anthropic",
                "baseUrl":"https://example.invalid/v1", "headers":{}, "models":[model]
            }))
            .unwrap();
        let selection = registry.select(None, "model", &selection_id).unwrap();
        registry.provider(Some(&selection)).unwrap()
    }

    #[test]
    fn output_limit_uses_model_maximum_and_small_window_reserve() {
        for (window, maximum, expected) in [
            (None, None, 64_000),
            (None, Some(128_000), 128_000),
            (Some(200_000), None, 64_000),
            (Some(200_000), Some(128_000), 128_000),
            (Some(1_000_000), Some(128_000), 128_000),
            (Some(199_999), None, 16_384),
            (Some(199_999), Some(128_000), 16_384),
            (Some(32_000), None, 8_000),
            (Some(32_000), Some(4_000), 4_000),
        ] {
            let mut model = json!({"id":"claude","format":"anthropic-messages"});
            if let Some(window) = window {
                model["contextWindow"] = json!(window);
            }
            if let Some(maximum) = maximum {
                model["maxOutput"] = json!(maximum);
            }
            let provider = offered(model);
            assert!(provider.format == Format::Messages);
            assert_eq!(
                request(&provider, "", &[], &json!([]))["max_tokens"],
                expected,
                "window={window:?}, maxOutput={maximum:?}"
            );
        }
    }

    #[test]
    fn adaptive_thinking_is_sent_only_when_advertised() {
        for (advertised, expected) in [
            (None, None),
            (Some(false), None),
            (
                Some(true),
                Some(json!({"type":"adaptive","display":"summarized"})),
            ),
        ] {
            let mut model = json!({"id":"claude","format":"anthropic-messages"});
            if let Some(value) = advertised {
                model["adaptiveThinking"] = json!(value);
            }
            let body = request(&offered(model), "", &[], &json!([]));
            assert_eq!(body.get("thinking"), expected.as_ref());
        }
    }

    #[test]
    fn signed_thinking_replays_only_with_its_original_prefix() {
        for id in ["claude-opus-5-6", "global.anthropic.claude-opus-5-6"] {
            replays_only_with_its_original_prefix(id);
        }
    }

    fn replays_only_with_its_original_prefix(id: &str) {
        let provider = offered(json!({
            "id":id, "format":"anthropic-messages", "maxOutput":250000
        }));
        let tools = json!([]);
        let first = Item::User {
            text: "Original question".into(),
        };
        let body = request(
            &provider,
            "Instructions",
            std::slice::from_ref(&first),
            &tools,
        );
        assert_eq!(body["max_tokens"], 128_000);
        let mut stream = Stream {
            request_prefix: Some(request_prefix(&body)),
            ..Stream::default()
        };
        let mut reply = Reply::default();
        let thought = json!({"type":"thinking","thinking":"","signature":"fixture"});
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":thought}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"One"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":" two"}}),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut |_| {})
                .unwrap();
        }
        let mut history = vec![
            first,
            Item::Assistant {
                text: reply.text,
                calls: reply.calls,
                reasoning: reply.reasoning,
            },
            Item::User {
                text: "Follow-up".into(),
            },
        ];
        // Simulate the on-disk round trip before sending the follow-up.
        history = serde_json::from_value(json!(history)).unwrap();
        let replay = request(&provider, "Instructions", &history, &tools);
        assert_eq!(replay["messages"][1]["content"][0], thought);
        assert_eq!(
            replay["messages"][1]["content"].as_array().unwrap().len(),
            3
        );

        for (system, first) in [
            ("Changed instructions", "Original question"),
            ("Instructions", "Earlier conversation summary"),
        ] {
            history[0] = Item::User { text: first.into() };
            let edited = request(&provider, system, &history, &tools);
            assert_eq!(
                edited["messages"][1]["content"],
                json!([
                    {"type":"text","text":"One"}, {"type":"text","text":" two"}
                ])
            );
        }
    }

    #[test]
    fn unknown_stop_keeps_text_discards_tools_and_allows_the_next_message() {
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        for (reason, wire) in [
            ("future_stop", Some("future_stop")),
            ("future stop", None),
            ("", None),
            ("a_secret\n", None),
            (
                "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789___",
                None,
            ),
        ] {
            let mut stream = Stream::default();
            let mut reply = Reply::default();
            let events = [
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Kept"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"never","name":"write","input":{"path":"never"}}}),
                json!({"type":"content_block_stop","index":1}),
                json!({"type":"content_block_start","index":2,"content_block":{"type":"thinking","thinking":"Thought","signature":"signed"}}),
                json!({"type":"content_block_stop","index":2}),
                json!({"type":"message_delta","delta":{"stop_reason":reason}}),
                json!({"type":"message_stop"}),
            ];
            for event in &events[..events.len() - 1] {
                assert!(matches!(
                    stream.take(&provider, &mut reply, event, &mut |_| {}),
                    Ok(Step::More(_))
                ));
            }
            assert!(matches!(
                stream.take(&provider, &mut reply, events.last().unwrap(), &mut |_| {}),
                Ok(Step::Done)
            ));
            assert_eq!(reply.text, "Kept");
            assert!(reply.calls.is_empty());
            assert!(!reply.cut_short);
            assert_eq!(reply.provider_stop.as_ref().unwrap().wire(), wire);
            let history = [
                Item::User {
                    text: "First".into(),
                },
                Item::Assistant {
                    text: reply.text,
                    calls: reply.calls,
                    reasoning: reply.reasoning,
                },
                Item::User {
                    text: "Next".into(),
                },
            ];
            assert_eq!(
                request(&provider, "", &history, &json!([]))["messages"],
                json!([
                    {"role":"user","content":[{"type":"text","text":"First"}]},
                    {"role":"assistant","content":[{"type":"text","text":"Kept"},{"type":"thinking","thinking":"Thought","signature":"signed"}]},
                    {"role":"user","content":[{"type":"text","text":"Next"}]},
                ])
            );
        }
    }
}
