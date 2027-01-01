// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Anthropic Messages wire format.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    compaction::reserve,
    config::{Format, Provider},
    model::{Piece, Reply, plain_word, tokens, with_escaped_controls},
    pictures::Part,
    store::{Call, Item, Reasoning},
};

pub const VERSION_HEADER: &str = "anthropic-version";
pub const VERSION: &str = "2026-10-21";
const DEFAULT_MAX_OUTPUT: usize = 64_000;
const FULL_WINDOW: usize = 200_000;

pub fn request(
    provider: &Provider,
    system: &str,
    items: &[Item],
    tools: &Value,
    picture_text: Option<&str>,
) -> Value {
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
    body["messages"] = json!(history(provider, items, Prefix::new(&body), picture_text));
    body
}

fn history(
    provider: &Provider,
    items: &[Item],
    mut prefix: Prefix,
    picture_text: Option<&str>,
) -> Vec<Value> {
    let place = provider.place();
    // Claude refuses thinking whose earlier conversation has changed since.
    let claude = provider.model.contains("claude-");
    let mut messages = Vec::new();
    let mut hashed = 0;
    for item in items {
        match item {
            Item::User { parts, .. } if !parts.is_empty() => {
                append(
                    &mut messages,
                    "user",
                    parts.iter().filter_map(|part| match part {
                        Part::Text { text } => text_block(text),
                        Part::Image { picture } => {
                            Some(picture.block(Format::Messages, picture_text))
                        }
                    }),
                );
            }
            Item::User { text, .. } | Item::Note { text, .. } => {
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
                    let bound = !(claude || reasoning.claude)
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
                    append(
                        &mut messages,
                        "assistant",
                        text_block(text)
                            .into_iter()
                            .chain(calls.iter().map(tool_use)),
                    );
                }
            }
            Item::Result {
                id,
                text,
                ok,
                picture,
            } => {
                let mut result = json!({"type":"tool_result","tool_use_id":id,"is_error":!ok});
                if let Some(picture) = picture {
                    result["content"] = if let Some(replacement) = picture_text {
                        json!(format!("{text}\n{replacement}"))
                    } else {
                        let blocks: Vec<_> = text_block(text)
                            .into_iter()
                            .chain([picture.block(Format::Messages, None)])
                            .collect();
                        json!(blocks)
                    };
                } else if !text.trim().is_empty() {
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

pub(crate) fn tool_use(call: &Call) -> Value {
    let input = serde_json::from_str::<Value>(&call.arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    json!({"type":"tool_use","id":call.id,"name":call.name,"input":input})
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
                self.usage(reply, &event["message"]["usage"]);
            }
            Some("message_delta") => {
                if let Some(reason) = event["delta"]["stop_reason"].as_str() {
                    reply.provider_stop = Some(Stop::parse(reason));
                }
                let why = &event["delta"]["stop_details"]["explanation"];
                if let Some(words) = why.as_str().filter(|words| !words.is_empty()) {
                    reply.filter_words = Some(words.to_owned());
                }
                self.usage(reply, &event["usage"]);
            }
            Some("content_block_start") => {
                let index = index(event)?;
                if self.blocks.contains_key(&index) {
                    return Err("The provider repeated a content block.");
                }
                let value = &event["content_block"];
                reply.saw_call |= value["type"] == "tool_use";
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
                self.blocks.insert(index, block);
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
            tokens(saved, &usage[key]);
        }
        reply.usage.input = self.usage.into_iter().fold(0, u64::saturating_add);
        reply.usage.cached_write = self.usage[1];
        reply.usage.cached_read = self.usage[2];
        tokens(&mut reply.usage.output, &usage["output_tokens"]);
        reply.charge(&usage["cost"]);
    }

    fn finish(&mut self, provider: &Provider, reply: &mut Reply) -> Result<(), &'static str> {
        let reason = reply
            .provider_stop
            .as_ref()
            .ok_or("The provider omitted the stop reason.")?;
        if *reason == Stop::Refusal {
            reply.filtered = true;
        }
        reply.cut_short = matches!(reason, Stop::Limit | Stop::Context);
        let mut content = Vec::new();
        // Claude ties a thought to all that came before it in the same answer.
        let mut call_left_out = false;
        for block in std::mem::take(&mut self.blocks).into_values() {
            let mut value = block.value;
            match value["type"].as_str() {
                Some("thinking" | "redacted_thinking") if call_left_out => continue,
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
                    let arguments = if block.partial_input.is_empty() {
                        value["input"].to_string()
                    } else {
                        block.partial_input
                    };
                    // What goes back to the provider is what was carried out.
                    let arguments = with_escaped_controls(&arguments).unwrap_or(arguments);
                    let input = serde_json::from_str::<Value>(&arguments)
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    reply.calls.push(Call {
                        id: id.into(),
                        name: name.into(),
                        arguments,
                    });
                    value["input"] = input;
                }
                Some("tool_use") => {
                    call_left_out = true;
                    continue;
                }
                _ => continue,
            }
            content.push(value);
        }
        // An answer that was cut off after a thought. Claude takes none that ends with one.
        while content.last().is_some_and(is_thinking) {
            content.pop();
        }
        if *reason == Stop::Tool && reply.calls.is_empty() {
            return Err("The provider stopped for a tool without giving a tool call.");
        }
        // Preserve block boundaries even on turns without thinking. Later
        // thinking can be bound to these exact blocks.
        if !content.is_empty() {
            // Behind an address of its own Claude can have any name. Its answers say who it is.
            let answers = reply.provider_model.as_deref();
            reply.reasoning = Some(Reasoning {
                claude: answers.is_some_and(|name| name.contains("claude-")),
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
                request(&provider, "", &[], &json!([]), None)["max_tokens"],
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
            let body = request(&offered(model), "", &[], &json!([]), None);
            assert_eq!(body.get("thinking"), expected.as_ref());
        }
    }

    #[test]
    fn signed_thinking_replays_only_with_its_original_prefix() {
        for id in [
            "claude-opus-5-6",
            "global.anthropic.claude-opus-5-6",
            "work-model",
        ] {
            replays_only_with_its_original_prefix(id);
        }
    }

    fn replays_only_with_its_original_prefix(id: &str) {
        let provider = offered(json!({
            "id":id, "format":"anthropic-messages", "maxOutput":250000
        }));
        let tools = json!([]);
        let first = Item::user("Original question".into());
        let body = request(
            &provider,
            "Instructions",
            std::slice::from_ref(&first),
            &tools,
            None,
        );
        let most = if id.contains("claude-") {
            128_000
        } else {
            250_000
        };
        assert_eq!(body["max_tokens"], most);
        let mut stream = Stream {
            request_prefix: Some(request_prefix(&body)),
            ..Stream::default()
        };
        // The address may have a name of its own for Claude; the answer names the real one.
        let mut reply = Reply {
            provider_model: Some("claude-opus-5-6".into()),
            ..Reply::default()
        };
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
            Item::user("Follow-up".into()),
        ];
        // Simulate the on-disk round trip before sending the follow-up.
        history = serde_json::from_value(json!(history)).unwrap();
        let replay = request(&provider, "Instructions", &history, &tools, None);
        assert_eq!(replay["messages"][1]["content"][0], thought);
        assert_eq!(
            replay["messages"][1]["content"].as_array().unwrap().len(),
            3
        );

        for (system, first) in [
            ("Changed instructions", "Original question"),
            ("Instructions", "Earlier conversation summary"),
        ] {
            history[0] = Item::user(first.into());
            let edited = request(&provider, system, &history, &tools, None);
            assert_eq!(
                edited["messages"][1]["content"],
                json!([
                    {"type":"text","text":"One"}, {"type":"text","text":" two"}
                ])
            );
        }
    }

    #[test]
    fn broken_tool_arguments_can_be_sent_back_for_correction() {
        let provider = offered(json!({"id":"model","format":"anthropic-messages"}));
        let mut stream = Stream::default();
        let mut reply = Reply::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"one","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut |_| {})
                .unwrap();
        }
        assert_eq!(reply.calls[0].arguments, "{");
    }

    #[test]
    fn a_call_with_a_bare_tab_goes_back_as_it_was_carried_out() {
        let provider = offered(json!({"id":"model","format":"anthropic-messages"}));
        let mut stream = Stream::default();
        let mut reply = Reply::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":"s"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"one","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\tb\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut |_| {})
                .unwrap();
        }
        let carried_out: Value = serde_json::from_str(&reply.calls[0].arguments).unwrap();
        assert_eq!(carried_out, json!({"path":"a\tb"}));
        let kept = reply.reasoning.unwrap().items;
        assert_eq!(kept[1]["input"], carried_out);
    }

    #[test]
    fn a_block_that_a_provider_opens_twice_is_shown_once() {
        let provider = offered(json!({"id":"model","format":"anthropic-messages"}));
        let mut stream = Stream::default();
        let mut reply = Reply::default();
        let event = json!({"type":"content_block_start","index":0,
            "content_block":{"type":"text","text":"Fixture"}});
        stream
            .take(&provider, &mut reply, &event, &mut |_| {})
            .unwrap();
        assert!(
            stream
                .take(&provider, &mut reply, &event, &mut |_| {})
                .is_err()
        );
        assert_eq!(reply.text, "Fixture");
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
                json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_details":{"explanation":"Why."}}}),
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
            assert_eq!(reply.filter_words.as_deref(), Some("Why."));
            assert!(reply.calls.is_empty());
            assert!(!reply.cut_short);
            assert_eq!(reply.provider_stop.as_ref().unwrap().wire(), wire);
            let history = [
                Item::user("First".into()),
                Item::Assistant {
                    text: reply.text,
                    calls: reply.calls,
                    reasoning: reply.reasoning,
                },
                Item::user("Next".into()),
            ];
            assert_eq!(
                request(&provider, "", &history, &json!([]), None)["messages"],
                json!([
                    {"role":"user","content":[{"type":"text","text":"First"}]},
                    {"role":"assistant","content":[{"type":"text","text":"Kept"}]},
                    {"role":"user","content":[{"type":"text","text":"Next"}]},
                ])
            );
        }
    }

    #[test]
    fn a_thought_goes_back_only_with_all_that_came_before_it() {
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        let thought = |sign: &str| json!({"type":"thinking","thinking":"","signature":sign});
        let call = json!({"type":"tool_use","id":"c","name":"read","input":{"path":"a"}});
        let text = json!({"type":"text","text":"Then"});
        for (blocks, kept) in [
            (
                vec![thought("1"), call.clone(), thought("2"), text.clone()],
                json!([thought("1"), text]),
            ),
            (
                vec![text.clone(), thought("1"), call.clone()],
                json!([text]),
            ),
            (vec![thought("1"), call, thought("2")], json!(null)),
        ] {
            let mut stream = Stream::default();
            let mut reply = Reply::default();
            for (index, block) in blocks.iter().enumerate() {
                for event in [
                    json!({"type":"content_block_start","index":index,"content_block":block}),
                    json!({"type":"content_block_stop","index":index}),
                ] {
                    stream
                        .take(&provider, &mut reply, &event, &mut |_| {})
                        .unwrap();
                }
            }
            for event in [
                json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
                json!({"type":"message_stop"}),
            ] {
                stream
                    .take(&provider, &mut reply, &event, &mut |_| {})
                    .unwrap();
            }
            assert!(reply.calls.is_empty());
            assert_eq!(json!(reply.reasoning.map(|kept| kept.items)), kept);
        }
    }

    /// A block that opens empty says nothing. The screen gets a piece only for a real fragment,
    /// thoughts go out as thoughts, and only the answer's text becomes the reply's text.
    #[test]
    fn a_block_that_opens_empty_gives_the_screen_nothing() {
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        let mut stream = Stream::default();
        let mut reply = Reply::default();
        let mut seen = Vec::new();
        let mut watch = |piece: Piece<'_>| {
            seen.push(match piece {
                Piece::Text(words) => format!("text:{words}"),
                Piece::Thought(words) => format!("thought:{words}"),
                _ => "other".into(),
            });
        };
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":"","signature":"s"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"Hm"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut watch)
                .unwrap();
        }
        assert_eq!(
            seen,
            ["text:Hi", "thought:Hm"],
            "an empty opening is no piece, and a thought is not the answer"
        );
        assert_eq!(reply.text, "Hi", "only the answer's text is the answer");
    }

    #[test]
    fn the_tools_the_agent_offers_reach_the_model_and_none_go_without_tools() {
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        let schema = json!({"type":"object","properties":{"path":{"type":"string"}}});
        let tools = json!([{"type":"function","function":{
            "name":"read", "description":"Read a file", "parameters":schema}}]);
        assert_eq!(
            request(&provider, "Instructions", &[], &tools, None)["tools"],
            json!([{"name":"read","description":"Read a file","input_schema":schema}])
        );
        assert_eq!(
            request(&provider, "Instructions", &[], &json!([]), None).get("tools"),
            None
        );
    }

    #[test]
    fn a_thought_without_a_signature_is_never_replayed() {
        let provider = offered(json!({"id":"model","format":"anthropic-messages"}));
        let mut stream = Stream::default();
        let mut reply = Reply::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"Hidden"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"Answer"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut |_| {})
                .unwrap();
        }
        let history = [
            Item::user("Question".into()),
            Item::Assistant {
                text: reply.text,
                calls: reply.calls,
                reasoning: reply.reasoning,
            },
            Item::user("Follow-up".into()),
        ];
        let replay = request(&provider, "", &history, &json!([]), None);
        assert_eq!(
            replay["messages"][1]["content"],
            json!([{"type":"text","text":"Answer"}])
        );
    }

    #[test]
    fn only_a_refusal_is_marked_as_filtered() {
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        for (reason, filtered) in [("end_turn", false), ("refusal", true)] {
            let mut stream = Stream::default();
            let mut reply = Reply::default();
            for event in [
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Kept"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":reason}}),
                json!({"type":"message_stop"}),
            ] {
                stream
                    .take(&provider, &mut reply, &event, &mut |_| {})
                    .unwrap();
            }
            // A filtered reply is one the person is told was held back, so an answer
            // that simply ended must never look filtered, and a refusal must.
            assert_eq!(reply.filtered, filtered, "{reason}");
            assert_eq!(reply.text, "Kept", "{reason}");
        }
    }

    #[test]
    fn only_reasoning_from_this_model_is_replayed() {
        let provider = offered(json!({"id":"work-model","format":"anthropic-messages"}));
        let history = [
            Item::user("First".into()),
            Item::Assistant {
                text: "Shown".into(),
                calls: vec![],
                reasoning: Some(Reasoning {
                    place: provider.place(),
                    model: "another-model".into(),
                    items: vec![
                        json!({"type":"thinking","thinking":"Secret","signature":"foreign"}),
                        json!({"type":"text","text":"Stale"}),
                    ],
                    messages_prefix: None,
                    claude: false,
                }),
            },
            Item::user("Next".into()),
        ];
        let body = request(&provider, "", &history, &json!([]), None);
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type":"text","text":"Shown"}
            ])
        );
    }

    #[test]
    fn an_answer_says_it_sent_a_tool_call_only_when_one_arrived() {
        // A caller reads this flag as "the provider sent a call". A plain answer marked
        // with it is reported to the person as a refusal (council), and a call the model
        // wrote out in its text is no longer taken for one.
        let provider = offered(json!({"id":"claude","format":"anthropic-messages"}));
        let text = json!({"type":"text","text":"Plain words"});
        let call = json!({"type":"tool_use","id":"one","name":"read","input":{}});
        for (block, sent) in [(&text, false), (&call, true)] {
            let mut stream = Stream::default();
            let mut reply = Reply::default();
            for event in [
                json!({"type":"content_block_start","index":0,"content_block":block}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            ] {
                stream
                    .take(&provider, &mut reply, &event, &mut |_| {})
                    .unwrap();
            }
            assert_eq!(reply.saw_call, sent, "block {block}");
        }
    }

    #[test]
    fn a_tools_text_answer_is_sent_as_the_tool_result_content() {
        let provider = offered(json!({"id":"model","format":"anthropic-messages"}));
        let items = [Item::Result {
            id: "call-1".into(),
            text: "the file has three lines".into(),
            ok: true,
            picture: None,
        }];
        let body = request(&provider, "", &items, &json!([]), None);
        assert_eq!(
            body["messages"][0]["content"][0],
            json!({
                "type":"tool_result", "tool_use_id":"call-1", "is_error":false,
                "content":"the file has three lines"
            })
        );
    }
}
