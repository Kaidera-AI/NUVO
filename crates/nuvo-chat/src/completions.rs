// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Chat Completions wire format.

use std::sync::Mutex;

use crate::{
    client::lock,
    compaction::reserve,
    config::{Format, Provider},
    model::{Piece, Reply, plain_word, tokens},
    pictures::{Part, Picture, text_block},
    store::{Call, Item, Reasoning},
};
use serde_json::{Value, json};

/// Providers that call this something else do not want it back.
const THOUGHT: &str = "reasoning_content";
/// Distinguishes streamed content blocks from other providers' reasoning items.
const CONTENT_THOUGHTS: &str = "content_thinking";
/// The other name of the same. vLLM and OpenRouter want it back while the tools of a turn run.
const REASONING: &str = "reasoning";
/// OpenRouter's name for the thoughts of every maker, some of them sealed.
const DETAILS: &str = "reasoning_details";
pub const THOUGHTS: [&str; 3] = [THOUGHT, REASONING, DETAILS];
/// Gemini seals its thoughts into the call. It refuses the next request without them.
const EXTRA: &str = "extra_content";
/// What no reader of a summary can use.
pub(crate) const SEALED: [&str; 2] = [DETAILS, EXTRA];

/// DeepSeek on Bedrock leaves the first words of its own tool call in the text before the call.
const CALL_HEAD: &str = "<｜DSML｜function_calls";

/// The words for the end of an answer that say nothing special, also those of other makers.
const KNOWN_ENDS: [&str; 12] = [
    "stop",
    "length",
    "tool_calls",
    "function_call",
    "content_filter",
    "end_turn",
    "stop_sequence",
    "eos",
    "eos_token",
    "complete",
    "completed",
    "max_tokens",
];

/// Some servers leave the thoughts of a model in its text, at the start and between these marks.
const THINK: &str = "<think>";
const THINK_END: &str = "</think>";

/// The accounts and models whose answer starts inside a thought, found while NUVO runs.
static STARTS_IN_THOUGHT: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// Whether the text starts inside a thought: the server opens it for the model, and does not say so.
/// One that hands over the thoughts by themselves is known by its first piece.
pub fn starts_in_thought(provider: &Provider) -> bool {
    let model = provider.model.to_lowercase();
    provider.format == Format::ChatCompletions
        && (["deepseek-r1", "qwq", "nemotron-nano-9b"]
            .iter()
            .any(|name| model.contains(name))
            || model.contains("qwen3") && model.contains("thinking")
            || lock(&STARTS_IN_THOUGHT).contains(&(provider.place(), provider.model.clone())))
}

/// An answer that held the end of a thought, but not its start: the chat keeps what follows, and
/// the next answers of this model show their thoughts as such.
pub fn drop_opened_thought(provider: &Provider, reply: &mut Reply) {
    if provider.format != Format::ChatCompletions {
        return;
    }
    let Some((thought, answer)) = reply.text.split_once("\n</think>") else {
        return;
    };
    // Otherwise the marks are what the model wants to say.
    let open = |fence| thought.matches(fence).count() % 2 == 1;
    if thought.contains(THINK) || open("```") || open("~~~") {
        return;
    }
    reply.text = answer.trim_start_matches(['\r', '\n']).to_owned();
    let this = (provider.place(), provider.model.clone());
    let mut known = lock(&STARTS_IN_THOUGHT);
    if !known.contains(&this) {
        known.push(this);
    }
}

/// Where a mark may begin that the end of the text holds only in part.
fn begun(text: &str, mark: &str) -> usize {
    let mut ends = mark.char_indices().rev();
    text.len()
        - ends
            .find(|(end, _)| text.ends_with(&mark[..*end]))
            .map_or(0, |(end, _)| end)
}

/// Shows thoughts at the start of the text as thoughts. False while what is held is one, or may
/// still become one.
fn past_thoughts(reply: &mut Reply, on: &mut impl FnMut(Piece<'_>)) -> bool {
    loop {
        if let Some(thinking) = &mut reply.thinking {
            if thinking.is_empty() {
                let start = reply.held.trim_start();
                if let Some(thought) = start.strip_prefix(THINK) {
                    reply.held = thought.to_owned();
                } else if THINK.starts_with(start) {
                    return false;
                }
            }
            let end = reply.held.find(THINK_END);
            let rest = match end {
                Some(end) => reply.held.split_off(end)[THINK_END.len()..].to_owned(),
                None => reply.held.split_off(begun(&reply.held, THINK_END)),
            };
            let thought = std::mem::replace(&mut reply.held, rest);
            if !thought.is_empty() {
                on(Piece::Thought(&thought));
            }
            if end.is_none() {
                thinking.push_str(&thought);
                return false;
            }
            reply.thinking = None;
        }
        if !reply.text.trim().is_empty() {
            return true;
        }
        let start = reply.held.trim_start();
        let Some(thought) = start.strip_prefix(THINK) else {
            return !THINK.starts_with(start);
        };
        reply.held = thought.to_owned();
        reply.thinking = Some(String::new());
    }
}

/// Lets out what is still held when no more text comes, or a call does. A thought without an end
/// was the answer, if the model came to its end.
pub fn end(reply: &mut Reply, finished: bool, on: &mut impl FnMut(Piece<'_>)) {
    let mut text = std::mem::take(&mut reply.held);
    if let Some(thought) = reply.thinking.take() {
        if !text.is_empty() {
            on(Piece::Thought(&text));
        }
        if !finished || reply.cut_short || reply.filtered || !reply.calls.is_empty() {
            return;
        }
        text.insert_str(0, &thought);
    } else if !finished && text.trim_end() == CALL_HEAD {
        return;
    }
    show(reply, &text, on);
}

/// Shows the text at once, except an end that may turn out to be the head of a tool call.
fn say(reply: &mut Reply, text: &str, on: &mut impl FnMut(Piece<'_>)) {
    reply.held.push_str(text);
    if !past_thoughts(reply, on) {
        return;
    }
    let held = &reply.held;
    let from = held
        .trim_end()
        .strip_suffix(CALL_HEAD)
        .map_or_else(|| begun(held, CALL_HEAD), str::len);
    let held = reply.held.split_off(from);
    let ready = std::mem::replace(&mut reply.held, held);
    show(reply, &ready, on);
}

fn show(reply: &mut Reply, text: &str, on: &mut impl FnMut(Piece<'_>)) {
    if !text.is_empty() {
        reply.text.push_str(text);
        on(Piece::Text(text));
    }
}

pub fn request(
    provider: &Provider,
    system: &str,
    items: &[Item],
    tools: &Value,
    picture_text: Option<&str>,
) -> Value {
    let mut messages = vec![json!({"role": "system", "content": system})];
    let mut pictures = Vec::new();
    let asked = items
        .iter()
        .rposition(|item| matches!(item, Item::User { .. }));
    for (at, item) in items.iter().enumerate() {
        if matches!(item, Item::Compaction { .. }) {
            continue;
        }
        if !matches!(item, Item::Result { .. }) {
            append_tool_pictures(&mut messages, &mut pictures, picture_text);
        }
        let mut message = match item {
            Item::User { parts, .. } if !parts.is_empty() => {
                let content = if let Some(replacement) = picture_text {
                    json!(Part::plain(parts, replacement))
                } else {
                    Value::Array(
                        parts
                            .iter()
                            .map(|part| part.block(Format::ChatCompletions, None))
                            .collect(),
                    )
                };
                json!({"role": "user", "content": content})
            }
            Item::User { text, .. } | Item::Note { text, .. } => {
                json!({"role": "user", "content": text})
            }
            Item::Assistant { text, calls, .. } if calls.is_empty() => {
                json!({"role": "assistant", "content": text})
            }
            Item::Assistant { text, calls, .. } => {
                let calls: Vec<Value> = calls
                    .iter()
                    .map(|call| {
                        // Some providers refuse a past call that is not JSON.
                        let valid = serde_json::from_str::<Value>(&call.arguments)
                            .is_ok_and(|value| value.is_object());
                        let arguments = if valid { &call.arguments } else { "{}" };
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {"name": call.name, "arguments": arguments},
                        })
                    })
                    .collect();
                json!({"role": "assistant", "content": text, "tool_calls": calls})
            }
            Item::Result {
                id, text, picture, ..
            } => {
                if let Some(picture) = picture {
                    pictures.push(picture);
                }
                json!({"role": "tool", "tool_call_id": id, "content": text})
            }
            Item::Compaction { .. } => unreachable!(),
        };
        // DeepSeek refuses a chat with tools when its reasoning does not come back.
        if let Item::Assistant {
            reasoning: Some(reasoning),
            ..
        } = item
            && reasoning.model == provider.model
            && reasoning.place == provider.place()
        {
            if let Some(thought) = reasoning.items.iter().find_map(|item| item.get(THOUGHT)) {
                message[THOUGHT] = thought.clone();
            }
            if let Some(thinking) = reasoning
                .items
                .iter()
                .find_map(|item| item.get(CONTENT_THOUGHTS).and_then(Value::as_array))
            {
                let mut content = thinking.clone();
                if let Item::Assistant { text, .. } = item
                    && !text.is_empty()
                {
                    content.push(json!({"type": "text", "text": text}));
                }
                message["content"] = Value::Array(content);
            }
            for item in &reasoning.items {
                if let Some(details) = item.get(DETAILS) {
                    message[DETAILS] = details.clone();
                }
                if let Some(thought) = item
                    .get(REASONING)
                    .filter(|_| Some(at) > asked && takes_reasoning(provider))
                {
                    message[REASONING] = thought.clone();
                }
                if let (Some(extra), Some(at)) = (item.get(EXTRA), item["call"].as_u64())
                    && let Some(call) = usize::try_from(at)
                        .ok()
                        .and_then(|at| message["tool_calls"].get_mut(at))
                {
                    call[EXTRA] = extra.clone();
                }
            }
        }
        // Some models want the user and the assistant in turn.
        if message["role"] == "user"
            && let Some(last) = messages.last_mut().filter(|last| last["role"] == "user")
        {
            let before = last["content"].take();
            let after = message["content"].take();
            last["content"] = match (before, after) {
                (Value::String(mut before), Value::String(after)) => {
                    before.push_str("\n\n");
                    before.push_str(&after);
                    Value::String(before)
                }
                (before, after) => {
                    let blocks = |content: Value| match content {
                        Value::Array(blocks) => blocks,
                        text => vec![text_block(
                            Format::ChatCompletions,
                            text.as_str().unwrap_or_default(),
                        )],
                    };
                    let mut content = blocks(before);
                    content.extend(blocks(after));
                    Value::Array(content)
                }
            };
        } else {
            messages.push(message);
        }
    }
    append_tool_pictures(&mut messages, &mut pictures, picture_text);
    let mut body = json!({
        "model": provider.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    // Some providers refuse an empty list.
    if tools.as_array().is_some_and(|tools| !tools.is_empty()) {
        body["tools"] = tools.clone();
    }
    if let Some(effort) = &provider.effort {
        body["reasoning_effort"] = json!(effort);
    }
    // An own server accepts this OpenAI limit. HTTPS services may require another field instead.
    if provider.url.scheme() == "http"
        && let Some(maximum) = provider.max_output
    {
        let maximum = provider
            .context_window
            .map_or(maximum, |window| maximum.min(reserve(window)));
        body["max_tokens"] = json!(maximum);
    }
    body
}

/// Completions can read pictures only from the user, after all the tool results.
fn append_tool_pictures(
    messages: &mut Vec<Value>,
    pictures: &mut Vec<&Picture>,
    picture_text: Option<&str>,
) {
    if pictures.is_empty() {
        return;
    }
    let content = if let Some(replacement) = picture_text {
        json!(vec![replacement; pictures.len()].join("\n"))
    } else {
        Value::Array(
            pictures
                .drain(..)
                .map(|picture| picture.block(Format::ChatCompletions, None))
                .collect(),
        )
    };
    messages.push(json!({"role": "user", "content": content}));
    pictures.clear();
}

/// What the provider says the call used and cost.
pub fn count(reply: &mut Reply, chunk: &Value) {
    let usage = &chunk["usage"];
    let details = &usage["prompt_tokens_details"];
    tokens(&mut reply.usage.input, &usage["prompt_tokens"]);
    tokens(&mut reply.usage.output, &usage["completion_tokens"]);
    tokens(&mut reply.usage.cached_read, &details["cached_tokens"]);
    tokens(
        &mut reply.usage.cached_write,
        &details["cache_write_tokens"],
    );
    reply.charge(&usage["cost"]);
}

pub fn take(
    provider: &Provider,
    reply: &mut Reply,
    chunk: &Value,
    on: &mut impl FnMut(Piece<'_>),
) -> bool {
    let choice = &chunk["choices"][0];
    if choice["finish_reason"] == "content_filter" {
        reply.mark_filtered(&choice["content_filter_results"]["error"]);
    }
    reply.cut_short |= choice["finish_reason"] == "length";
    let reason = choice["finish_reason"]
        .as_str()
        .filter(|reason| !reason.is_empty());
    if let Some(reason) = reason {
        reply.complete = true;
        let known = KNOWN_ENDS
            .iter()
            .any(|end| end.eq_ignore_ascii_case(reason));
        reply.odd_end = (!known && plain_word(reason)).then(|| reason.to_owned());
    }
    let delta = &choice["delta"];
    let mut any = false;
    for detail in delta[DETAILS].as_array().into_iter().flatten() {
        keep_detail(provider, reply, detail);
    }
    if THOUGHTS
        .iter()
        .any(|name| !delta[name].is_null() && delta[name] != "")
        && reply.thinking.as_deref() == Some("")
        && reply.held.trim().is_empty()
    {
        // The thoughts come by themselves, so the text holds none.
        reply.thinking = None;
    }
    let named = |name| {
        let thought = delta[name].as_str().filter(|text| !text.is_empty())?;
        Some((name, thought))
    };
    if let Some((name, thought)) = named(THOUGHT).or_else(|| named(REASONING)) {
        // The details hold the same thought.
        if name == THOUGHT || delta[DETAILS].is_null() {
            keep_thought(provider, reply, name, thought);
        }
        on(Piece::Thought(thought));
        any = true;
    }
    if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
        say(reply, text, on);
        any = true;
    }
    if let Some(text) = delta["refusal"].as_str().filter(|text| !text.is_empty()) {
        reply.provider_stop = Some(crate::messages::Stop::Refusal);
        say(reply, text, on);
        any = true;
    }
    for part in delta["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => {
                if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty()) {
                    say(reply, text, on);
                    any = true;
                }
            }
            Some("thinking") => {
                keep_content_thinking(provider, reply, part);
                for inner in part["thinking"].as_array().into_iter().flatten() {
                    if inner["type"] == "text"
                        && let Some(text) = inner["text"].as_str().filter(|text| !text.is_empty())
                    {
                        on(Piece::Thought(text));
                        any = true;
                    }
                }
            }
            _ => {}
        }
    }
    let calls = delta["tool_calls"].as_array();
    let called = calls.is_some_and(|calls| !calls.is_empty());
    reply.saw_call |= called || delta["function_call"].is_object();
    if called || reason.is_some() {
        end(reply, !called, on);
    }
    for part in calls.into_iter().flatten() {
        any = true;
        let id = part["id"].as_str().unwrap_or_default();
        let name = part["function"]["name"].as_str().unwrap_or_default();
        let known = || {
            let known = reply.calls.iter().position(|call| call.id == id);
            known.unwrap_or(reply.calls.len())
        };
        let index = match part["index"].as_u64() {
            Some(index) => {
                let index = usize::try_from(index).unwrap_or(usize::MAX);
                // Gemini gives every call of one answer the same index. Others give each piece
                // of one call an id of its own, but only the first of them has a name.
                let another = !id.is_empty()
                    && !name.is_empty()
                    && reply
                        .calls
                        .get(index)
                        .is_some_and(|call| !call.id.is_empty() && call.id != id);
                if another { known() } else { index }
            }
            // Some servers leave out the index.
            None if id.is_empty() => reply.calls.len().saturating_sub(1),
            None => known(),
        };
        if index >= 128 {
            continue;
        }
        while reply.calls.len() <= index {
            reply.calls.push(Call {
                id: String::new(),
                name: String::new(),
                arguments: String::new(),
            });
        }
        let call = &mut reply.calls[index];
        if call.id.is_empty() {
            call.id = id.to_owned();
        }
        if call.name.is_empty() {
            call.name = name.into();
        }
        match &part["function"]["arguments"] {
            Value::String(more) => call.arguments.push_str(more),
            whole @ Value::Object(_) => call.arguments = whole.to_string(),
            _ => {}
        }
        if let Some(extra) = part.get(EXTRA).filter(|extra| extra.is_object()) {
            let item = json!({"call": index, EXTRA: extra});
            kept(provider, reply).items.push(item);
        }
    }
    any
}

fn kept<'a>(provider: &Provider, reply: &'a mut Reply) -> &'a mut Reasoning {
    reply.reasoning.get_or_insert_with(|| Reasoning {
        messages_prefix: None,
        claude: false,
        place: provider.place(),
        model: provider.model.clone(),
        items: Vec::new(),
    })
}

/// The accounts and models whose server refused `reasoning`, as long as NUVO runs.
static WITHOUT_REASONING: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn takes_reasoning(provider: &Provider) -> bool {
    !lock(&WITHOUT_REASONING)
        .iter()
        .any(|(place, model)| *place == provider.place() && *model == provider.model)
}

pub(crate) fn has_reasoning(provider: &Provider, body: &Value) -> bool {
    provider.format == Format::ChatCompletions
        && body["messages"]
            .as_array()
            .is_some_and(|all| all.iter().any(|message| message.get(REASONING).is_some()))
}

/// This server took a request only without them, so later ones go without them too.
pub(crate) fn without_reasoning(provider: &Provider) {
    if takes_reasoning(provider) {
        lock(&WITHOUT_REASONING).push((provider.place(), provider.model.clone()));
    }
}

/// The same request without the thoughts.
pub(crate) fn leave_reasoning_out(body: &mut Value) {
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        if let Some(message) = message.as_object_mut() {
            message.remove(REASONING);
        }
    }
}

fn keep_thought(provider: &Provider, reply: &mut Reply, name: &str, thought: &str) {
    let items = &mut kept(provider, reply).items;
    match items.iter_mut().find_map(|item| item.get_mut(name)) {
        Some(Value::String(text)) => text.push_str(thought),
        _ => items.push(json!({name: thought})),
    }
}

/// Joins the pieces of one plain or shortened thought. A sealed one comes whole.
fn keep_detail(provider: &Provider, reply: &mut Reply, detail: &Value) {
    let items = &mut kept(provider, reply).items;
    let at = items.iter().position(|item| item.get(DETAILS).is_some());
    let at = at.unwrap_or_else(|| {
        items.push(json!({DETAILS: []}));
        items.len() - 1
    });
    let Some(details) = items[at][DETAILS].as_array_mut() else {
        return;
    };
    let field = match detail["type"].as_str() {
        Some("reasoning.text") => "text",
        Some("reasoning.summary") => "summary",
        _ => return details.push(detail.clone()),
    };
    let same = |last: &&mut Value| {
        last["type"] == detail["type"]
            && last["index"] == detail["index"]
            && last[field].is_string()
    };
    let (Some(last), Some(more)) = (details.last_mut().filter(same), detail.as_object()) else {
        details.push(detail.clone());
        return;
    };
    for (key, value) in more.iter().filter(|(_, value)| !value.is_null()) {
        match (&mut last[key], value) {
            (Value::String(old), Value::String(new)) if key == field => old.push_str(new),
            (old, new) => *old = new.clone(),
        }
    }
}

/// Join deltas of an open thinking block, retaining references and metadata.
fn keep_content_thinking(provider: &Provider, reply: &mut Reply, part: &Value) {
    let kept = kept(provider, reply);
    let index = kept
        .items
        .iter()
        .position(|item| item.get(CONTENT_THOUGHTS).is_some())
        .unwrap_or_else(|| {
            kept.items.push(json!({CONTENT_THOUGHTS: []}));
            kept.items.len() - 1
        });
    let blocks = kept.items[index][CONTENT_THOUGHTS].as_array_mut().unwrap();
    let Some(last) = blocks.last_mut().filter(|last| last["closed"] != true) else {
        blocks.push(part.clone());
        return;
    };
    if let Some(more) = part["thinking"].as_array() {
        if !last["thinking"].is_array() {
            last["thinking"] = json!([]);
        }
        let inner = last["thinking"].as_array_mut().unwrap();
        for piece in more {
            // Only ordinary text fragments can be joined without losing fields.
            if piece.as_object().is_some_and(|object| object.len() == 2)
                && piece["type"] == "text"
                && let Some(text) = piece["text"].as_str()
                && let Some(previous) = inner.last_mut().filter(|previous| {
                    previous.as_object().is_some_and(|object| object.len() == 2)
                        && previous["type"] == "text"
                })
                && let Some(Value::String(previous)) = previous.get_mut("text")
            {
                previous.push_str(text);
            } else {
                inner.push(piece.clone());
            }
        }
    }
    if let (Some(target), Some(source)) = (last.as_object_mut(), part.as_object()) {
        for (key, value) in source {
            if key != "thinking"
                && !(key == "signature"
                    && value.is_null()
                    && target.get(key).is_some_and(|old| !old.is_null()))
            {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn provider(address: &str, model: &str) -> Provider {
        let (address, model) = (Some(address.into()), Some(model.into()));
        Provider::new(address, None, None, model, None).unwrap()
    }

    fn feed(provider: &Provider, reply: &mut Reply, content: Value) -> Vec<String> {
        let chunk = json!({"choices": [{"delta": {"content": content}}]});
        let mut shown = Vec::new();
        take(provider, reply, &chunk, &mut |piece| match piece {
            Piece::Text(text) => shown.push(format!("text:{text}")),
            Piece::Thought(text) => shown.push(format!("thought:{text}")),
            Piece::Doing(_) | Piece::PicturesRefused(_) => unreachable!(),
        });
        shown
    }

    fn assistant(reply: Reply) -> Item {
        Item::Assistant {
            text: reply.text,
            calls: reply.calls,
            reasoning: reply.reasoning,
        }
    }

    #[test]
    fn empty_finish_reason_leaves_the_answer_open() {
        let provider = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        let mut shown = String::new();
        for (text, reason) in [("<think>Look", ""), ("</think>Answer", "")] {
            let chunk = json!({"choices":[{"delta":{"content":text},"finish_reason":reason}]});
            take(&provider, &mut reply, &chunk, &mut |piece| {
                if let Piece::Text(text) = piece {
                    shown.push_str(text);
                }
            });
            assert!(!reply.complete);
        }
        assert_eq!(shown, "Answer");
        take(
            &provider,
            &mut reply,
            &json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            &mut |_| {},
        );
        assert!(reply.complete);
    }

    #[test]
    fn the_head_of_a_tool_call_is_not_shown_as_text() {
        let provider = provider("http://localhost:9000/v1", "a");
        let run = |deltas: &[Value]| {
            let (mut reply, mut shown) = (Reply::default(), String::new());
            for choice in deltas {
                let chunk = json!({"choices": [choice]});
                take(&provider, &mut reply, &chunk, &mut |piece| {
                    if let Piece::Text(text) = piece {
                        shown.push_str(text);
                    }
                });
            }
            assert_eq!(shown, reply.text);
            (shown, reply.calls.len())
        };
        let say = |text: &str| json!({"delta": {"content": text}});
        let call = json!({"delta": {"tool_calls": [{"id": "1", "function": {"name": "read"}}]}});
        let stop = json!({"delta": {}, "finish_reason": "stop"});
        // As one piece, and cut into every possible pair of pieces.
        let head = "I read it.\n\n<｜DSML｜function_calls\n";
        for (cut, _) in head.char_indices() {
            let deltas = [say(&head[..cut]), say(&head[cut..]), call.clone()];
            assert_eq!(run(&deltas), ("I read it.\n\n".into(), 1), "{cut}");
        }
        // Without a call it is what the model wants to say, and so is a lone "<".
        assert_eq!(run(&[say(head), stop.clone()]).0, head);
        assert_eq!(run(&[say("a <"), say("b> <"), stop]).0, "a <b> <");
        assert_eq!(run(&[say("a <"), call]).0, "a <");
    }

    #[test]
    fn thoughts_in_the_text_are_shown_as_thoughts() {
        let provider = provider("http://localhost:1234/v1", "a");
        let run = |pieces: &[&str], end: Value| {
            let (mut reply, mut thought, mut shown) =
                (Reply::default(), String::new(), String::new());
            let said = pieces.iter().map(|text| json!({"delta":{"content":text}}));
            for choice in said.chain([end]) {
                let chunk = json!({"choices":[choice]});
                take(&provider, &mut reply, &chunk, &mut |piece| match piece {
                    Piece::Text(text) => shown.push_str(text),
                    Piece::Thought(text) => thought.push_str(text),
                    Piece::Doing(_) | Piece::PicturesRefused(_) => unreachable!(),
                });
            }
            assert_eq!(shown, reply.text);
            (thought, shown)
        };
        let two = |thought: &str, shown: &str| (thought.to_owned(), shown.to_owned());
        let stop = json!({"delta":{},"finish_reason":"stop"});
        let call = json!({"delta":{"tool_calls":[{"id":"1","function":{"name":"read"}}]}});
        // As one piece, and cut into every possible pair of pieces.
        let text = "\n<think>Is 1 < 2?</think><think> Yes.</think>It is.";
        for (cut, _) in text.char_indices() {
            let pieces = [&text[..cut], &text[cut..]];
            let expected = two("Is 1 < 2? Yes.", "It is.");
            assert_eq!(run(&pieces, stop.clone()), expected, "{cut}");
        }
        assert_eq!(
            run(&["<think>Look.</thi"], call.clone()),
            two("Look.</thi", "")
        );
        assert_eq!(
            run(&["<think>Look.</think>I look."], call),
            two("Look.", "I look.")
        );
        // A thought without an end was the answer, except when the answer was cut.
        let open = ["<think>One.</think> <think> heron"];
        assert_eq!(run(&open, stop.clone()), two("One. heron", " heron"));
        let cut = json!({"delta":{},"finish_reason":"length"});
        assert_eq!(run(&["<think>Long"], cut), two("Long", ""));
        // Later in the text the marks are what the model wants to say.
        for text in ["Write <think>a</think> here.", "<thing>", "  <th", " \n"] {
            assert_eq!(run(&[text], stop.clone()), two("", text));
        }
    }

    #[test]
    fn a_thought_that_the_server_opens_by_itself_is_not_the_answer() {
        let run = |provider: &Provider, deltas: &[Value]| {
            let mut reply = Reply {
                thinking: starts_in_thought(provider).then(String::new),
                ..Reply::default()
            };
            let (mut thought, mut shown) = (String::new(), String::new());
            let last = json!({"delta":{},"finish_reason":"stop"});
            let choices = deltas.iter().map(|delta| json!({"delta":delta}));
            for choice in choices.chain([last]) {
                let chunk = json!({"choices":[choice]});
                take(provider, &mut reply, &chunk, &mut |piece| match piece {
                    Piece::Text(text) => shown.push_str(text),
                    Piece::Thought(text) => thought.push_str(text),
                    Piece::Doing(_) | Piece::PicturesRefused(_) => unreachable!(),
                });
            }
            drop_opened_thought(provider, &mut reply);
            [thought, shown, reply.text]
        };
        let said = |text: &str| json!({"content":text});
        let place = "https://own.example.com/v1";
        let named = provider(place, "DeepSeek-R1-Distill");
        let right = ["Hm.\n", "\n\nheron", "\n\nheron"];
        for (first, second) in [
            ("Hm.\n</thi", "nk>\n\nheron"),
            ("<thi", "nk>Hm.\n</think>\n\nheron"),
        ] {
            assert_eq!(run(&named, &[said(first), said(second)]), right, "{first}");
        }
        assert_eq!(run(&named, &[said("Hello.")]), ["Hello."; 3]);
        // This server hands the thoughts over by themselves.
        let apart = [json!({"reasoning":"Hm."}), said("Hel"), said("lo.")];
        assert_eq!(run(&named, &apart), ["Hm.", "Hello.", "Hello."]);
        let sealed = json!({"reasoning_details":[{"type":"reasoning.encrypted","data":"x"}]});
        assert_eq!(run(&named, &[sealed, said("Hello.")])[1], "Hello.");
        // An unknown name: the first answer shows it, the chat keeps the answer, the next is right.
        let own = provider(place, "own");
        let text = "Hm.\n</think>\n\n    heron";
        assert_eq!(run(&own, &[said(text)]), ["", text, "    heron"]);
        assert_eq!(run(&own, &[said("Hm.\n</think>\n\nheron")]), right);
        // The mark as a word of the answer.
        let other = provider(place, "other");
        for text in [
            "It ends with </think>.",
            "Write:\n```\n</think>\n```",
            "Write:\n~~~\n</think>\n~~~",
        ] {
            assert_eq!(run(&other, &[said(text)]), ["", text, text]);
        }
        assert!(!starts_in_thought(&other));
    }

    /// The reply to these deltas, and what goes back to the same model after it.
    fn round(provider: &Provider, deltas: &[Value]) -> (Vec<(String, String)>, Value) {
        let mut reply = Reply::default();
        for delta in deltas {
            let chunk = json!({"choices": [{"delta": delta}]});
            take(provider, &mut reply, &chunk, &mut |_| {});
        }
        let calls = reply.calls.iter();
        let calls = calls
            .map(|call| (call.id.clone(), call.arguments.clone()))
            .collect();
        // As it is read again from the disk.
        let saved = json!([Item::user("Go".into()), assistant(reply)]);
        let items: Vec<Item> = serde_json::from_value(saved).unwrap();
        let body = request(provider, "", &items, &json!([]), None);
        (calls, body["messages"][2].clone())
    }

    #[test]
    fn calls_are_told_apart_in_every_way_a_server_sends_them() {
        let provider = provider("http://localhost/v1", "a");
        let part = |index: Option<u64>, id: &str, name: Option<&str>, arguments: &str| {
            let mut part = json!({"id": id, "function": {"arguments": arguments}});
            if let Some(index) = index {
                part["index"] = json!(index);
            }
            if let Some(name) = name {
                part["function"]["name"] = json!(name);
            }
            json!({"tool_calls": [part]})
        };
        let read = Some("read");
        let two = [("a", "{\"n\":1}"), ("b", "{\"n\":2}")];
        let two = two.map(|(id, arguments)| (id.to_owned(), arguments.to_owned()));
        for deltas in [
            // Each its own index, the same index for all, and none.
            [
                part(Some(0), "a", read, "{\"n\":1}"),
                part(Some(1), "b", read, "{\"n\":2}"),
            ]
            .to_vec(),
            [
                part(Some(0), "a", read, "{\"n\":1}"),
                part(Some(0), "b", read, "{\"n\":2}"),
            ]
            .to_vec(),
            [
                part(None, "a", read, "{\"n\":1}"),
                part(None, "b", read, "{\"n\":2}"),
            ]
            .to_vec(),
            // In pieces: found by the id, or with a new id for every piece.
            [
                part(None, "a", read, "{\"n\":"),
                part(None, "b", read, "{\"n\":"),
                part(None, "a", None, "1}"),
                part(None, "b", None, "2}"),
            ]
            .to_vec(),
            [
                part(Some(0), "a", read, "{\"n\":"),
                part(Some(0), "x", None, "1}"),
                part(Some(1), "b", read, "{\"n\":"),
                part(Some(1), "y", None, "2}"),
            ]
            .to_vec(),
        ] {
            assert_eq!(round(&provider, &deltas).0, two, "{deltas:?}");
        }
    }

    /// Pieces of a call that carry neither an index nor an id belong to the call that came last;
    /// the name of the first piece stays, also when later ones come without one.
    #[test]
    fn pieces_without_index_or_id_stay_with_their_call_and_its_name() {
        let provider = provider("http://localhost/v1", "a");
        let (calls, message) = round(
            &provider,
            &[
                json!({"tool_calls": [{"function": {"name": "read", "arguments": "{\"n\":"}}]}),
                json!({"tool_calls": [{"function": {"arguments": "1}"}}]}),
            ],
        );
        assert_eq!(calls, [(String::new(), "{\"n\":1}".to_owned())]);
        assert_eq!(message["tool_calls"][0]["function"]["name"], "read");

        // A server that gives every piece an id of its own, and only the first a name.
        let (_, message) = round(
            &provider,
            &[
                json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{"}}]}),
                json!({"tool_calls": [{"index": 0, "id": "x", "function": {"arguments": "}"}}]}),
            ],
        );
        let call = &message["tool_calls"][0];
        assert_eq!(
            (call["id"].as_str(), call["function"]["name"].as_str()),
            (Some("a"), Some("read"))
        );
    }

    #[test]
    fn sealed_thoughts_go_back_with_the_answer_they_came_with() {
        let gemini = provider("http://localhost/v1beta/openai", "gemini-3");
        let sealed = |sign: &str| json!({"google": {"thought_signature": sign}});
        let call = |id: &str, extra: Value| {
            let mut call = json!({"index": 0, "id": id, "type": "function", "function": {"name": "read", "arguments": "{}"}});
            if !extra.is_null() {
                call["extra_content"] = extra;
            }
            json!({"tool_calls": [call]})
        };
        let deltas = [
            call("a", sealed("one")),
            call("b", Value::Null),
            call("c", sealed("three")),
        ];
        let back = round(&gemini, &deltas).1;
        assert_eq!(back["tool_calls"][0]["extra_content"], sealed("one"));
        assert!(back["tool_calls"][1].get("extra_content").is_none());
        assert_eq!(back["tool_calls"][2]["extra_content"], sealed("three"));

        let router = provider("http://localhost/api/v1", "google/gemini-3");
        let details = |detail: Value| json!({"reasoning_details": [detail]});
        let deltas = [
            details(json!({"type":"reasoning.text","index":0,"text":"Let me ","signature":null})),
            details(json!({"type":"reasoning.text","index":0,"text":"look.","signature":"s"})),
            details(
                json!({"type":"reasoning.encrypted","index":1,"data":"AA","format":"google-gemini-v1"}),
            ),
            call("a", Value::Null),
        ];
        let back = round(&router, &deltas).1;
        assert_eq!(
            back["reasoning_details"],
            json!([
                {"type":"reasoning.text","index":0,"text":"Let me look.","signature":"s"},
                {"type":"reasoning.encrypted","index":1,"data":"AA","format":"google-gemini-v1"},
            ])
        );
    }

    #[test]
    fn a_plain_thought_goes_back_while_the_tools_of_its_turn_run() {
        let call = json!({"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "{}"}}]});
        let deltas = [
            json!({"reasoning": "I "}),
            json!({"reasoning": "look."}),
            call,
        ];
        for (address, back) in [
            ("http://localhost:8000/v1", json!("I look.")),
            ("https://openrouter.ai/api/v1", json!("I look.")),
            ("https://api.cerebras.ai/v1", json!("I look.")),
            ("https://api.groq.com/openai/v1", json!("I look.")),
            ("https://api.example.com/v1", json!("I look.")),
        ] {
            let provider = provider(address, "qwen");
            let mut reply = Reply::default();
            for delta in &deltas {
                take(
                    &provider,
                    &mut reply,
                    &json!({"choices": [{"delta": delta}]}),
                    &mut |_| {},
                );
            }
            let result = Item::Result {
                id: "a".into(),
                text: "x".into(),
                ok: true,
                picture: None,
            };
            let mut items = vec![Item::user("Go".into()), assistant(reply), result];
            let body = request(&provider, "", &items, &json!([]), None);
            assert_eq!(body["messages"][2]["reasoning"], back, "{address}");
            items.push(Item::user("Next".into()));
            let body = request(&provider, "", &items, &json!([]), None);
            assert!(body["messages"][2].get("reasoning").is_none(), "{address}");
        }
    }

    #[test]
    fn thoughts_are_left_out_for_one_server_and_model() {
        let place = "https://refuses.example.com/v1";
        let (own, other) = (provider(place, "qwen"), provider(place, "other"));
        // Two chats can meet the same refusal at the same time.
        without_reasoning(&own);
        without_reasoning(&own);
        assert!(!takes_reasoning(&own) && takes_reasoning(&other));
    }

    #[test]
    fn own_server_sends_an_output_limit_that_fits_the_window() {
        for (scheme, window, maximum, expected) in [
            ("http", None, Some(12_000), Some(12_000)),
            ("http", Some(32_768), Some(12_000), Some(8_192)),
            ("http", Some(32_768), Some(4_000), Some(4_000)),
            ("http", Some(32_768), None, None),
            ("https", Some(32_768), Some(12_000), None),
        ] {
            let address = format!("{scheme}://localhost/v1");
            let mut provider = provider(&address, "model");
            provider.context_window = window;
            provider.max_output = maximum;
            let body = request(&provider, "", &[], &json!([]), None);
            assert_eq!(
                body.get("max_tokens").and_then(Value::as_u64),
                expected.map(|limit| limit as u64),
                "scheme={scheme}, window={window:?}, maxOutput={maximum:?}"
            );
        }
    }

    #[test]
    fn only_object_arguments_go_back_in_completed_calls() {
        let provider = provider("http://localhost/v1", "a");
        for (arguments, expected) in [(r#"{"n":1}"#, r#"{"n":1}"#), ("[1]", "{}"), ("{", "{}")] {
            let deltas = [json!({"tool_calls": [{
                "id": "a", "function": {"name": "read", "arguments": arguments}
            }]})];
            let (_, message) = round(&provider, &deltas);
            assert_eq!(message["tool_calls"][0]["function"]["arguments"], expected);
        }
    }

    #[test]
    fn a_call_can_arrive_with_object_arguments() {
        let provider = provider("http://localhost/v1", "a");
        let deltas = [json!({"tool_calls": [{
            "id": "a", "function": {"name": "read", "arguments": {"n": 1}}
        }]})];
        let (calls, _) = round(&provider, &deltas);
        assert_eq!(calls, [("a".into(), r#"{"n":1}"#.into())]);
    }

    #[test]
    fn arguments_that_are_neither_text_nor_object_change_nothing() {
        let provider = provider("http://localhost/v1", "a");
        let part = |arguments: Value| {
            json!({"tool_calls": [{"index": 0, "id": "a",
                "function": {"name": "read", "arguments": arguments}}]})
        };
        let (calls, message) = round(
            &provider,
            &[
                part(json!("{\"n\":")),
                part(json!([1])),
                part(json!(42)),
                part(Value::Null),
                part(json!(true)),
                part(json!("1}")),
            ],
        );
        assert_eq!(
            calls,
            [("a".to_owned(), "{\"n\":1}".to_owned())],
            "only text appends and objects replace; other shapes must leave the arguments as they were"
        );
        assert_eq!(
            message["tool_calls"][0]["function"]["arguments"], "{\"n\":1}",
            "the assembled arguments must go back whole"
        );
    }

    #[test]
    fn user_and_assistant_take_turns() {
        let said = |text: &str| Item::user(text.into());
        let answer = Item::Assistant {
            text: "The".into(),
            calls: Vec::new(),
            reasoning: None,
        };
        let items = [
            said("a"),
            said("b"),
            answer,
            Item::Note {
                text: "broke off".into(),
                declined: None,
            },
            said("c"),
        ];
        let body = request(
            &provider("http://localhost:9000/v1", "a"),
            "s",
            &items,
            &json!([]),
            None,
        );
        assert_eq!(
            body["messages"],
            json!([
                {"role": "system", "content": "s"},
                {"role": "user", "content": "a\n\nb"},
                {"role": "assistant", "content": "The"},
                {"role": "user", "content": "broke off\n\nc"},
            ])
        );
    }

    #[test]
    fn content_filter_is_a_refusal_even_after_text() {
        let provider = provider("http://localhost/v1", "model");
        let mut reply = Reply::default();
        let mut on = |_: Piece<'_>| {};
        take(
            &provider,
            &mut reply,
            &json!({"choices":[{"delta":{"content":"ACCEPT"}}]}),
            &mut on,
        );
        take(
            &provider,
            &mut reply,
            &json!({"choices":[{"delta":{},"finish_reason":"content_filter"}]}),
            &mut on,
        );
        assert_eq!(reply.provider_stop, Some(crate::messages::Stop::Refusal));
        assert!(reply.filtered);
        let mut reply = Reply::default();
        take(
            &provider,
            &mut reply,
            &json!({"choices":[{"delta":{"refusal":"No."}}]}),
            &mut on,
        );
        take(
            &provider,
            &mut reply,
            &json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            &mut on,
        );
        assert_eq!(reply.provider_stop, Some(crate::messages::Stop::Refusal));
        assert!(!reply.filtered);
    }

    #[test]
    fn content_text_pieces_are_shown_and_kept() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        assert_eq!(
            feed(
                &first,
                &mut reply,
                json!([
                    {"type": "text", "text": "Hello "},
                    {"type": "text", "text": "world"}
                ])
            ),
            ["text:Hello ", "text:world"]
        );
        assert!(feed(&first, &mut reply, Value::Null).is_empty());
        assert_eq!(reply.text, "Hello world");
        assert!(reply.reasoning.is_none());
        assert_eq!(
            request(&first, "s", &[assistant(reply)], &json!([]), None)["messages"][1]["content"],
            "Hello world"
        );
    }

    #[test]
    fn streamed_thinking_and_answer_keep_order_and_replay_full_content() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        let mut shown = feed(
            &first,
            &mut reply,
            json!([
                {"type":"thinking", "thinking":[{"type":"text", "text":"Think "}], "closed":false, "signature":null}
            ]),
        );
        shown.extend(feed(&first, &mut reply, json!([
            {"type":"thinking", "thinking":[{"type":"text", "text":"more"}, {"type":"reference", "id":"r1"}, {"type":"text", "text":"!"}], "closed":true, "signature":"signed"},
            {"type":"text", "text":"The "}
        ])));
        shown.extend(feed(&first, &mut reply, json!("answer")));
        assert_eq!(
            shown,
            [
                "thought:Think ",
                "thought:more",
                "thought:!",
                "text:The ",
                "text:answer"
            ]
        );
        assert_eq!(reply.text, "The answer");
        let said = assistant(reply);
        let saved = serde_json::to_string(&said).unwrap();
        assert!(!saved.contains("localhost"));
        let loaded: Item = serde_json::from_str(&saved).unwrap();
        let content = &request(&first, "s", &[loaded], &json!([]), None)["messages"][1]["content"];
        assert_eq!(
            content,
            &json!([
                {"type":"thinking", "thinking":[{"type":"text", "text":"Think more"}, {"type":"reference", "id":"r1"}, {"type":"text", "text":"!"}], "closed":true, "signature":"signed"},
                {"type":"text", "text":"The answer"}
            ])
        );
    }

    #[test]
    fn unknown_pieces_are_ignored_without_interrupting_the_answer() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        let shown = feed(
            &first,
            &mut reply,
            json!([
                {"type":"text", "text":"one"},
                {"type":"future", "text":"hidden"},
                {"type":"thinking", "thinking":[{"type":"reference", "text":"not thought"}, {"type":"text", "text":"hmm"}], "closed":true, "signature":null},
                {"type":"text", "text":"two"}
            ]),
        );
        assert_eq!(shown, ["text:one", "thought:hmm", "text:two"]);
        assert_eq!(reply.text, "onetwo");
        let message =
            request(&first, "s", &[assistant(reply)], &json!([]), None)["messages"][1].clone();
        assert_eq!(
            message["content"],
            json!([
                {"type":"thinking", "thinking":[{"type":"reference", "text":"not thought"}, {"type":"text", "text":"hmm"}], "closed":true, "signature":null},
                {"type":"text", "text":"onetwo"}
            ])
        );
    }

    #[test]
    fn content_thinking_is_only_replayed_to_its_model_and_place_with_tool_calls() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        let chunk = json!({"choices":[{"delta":{
            "content":[{"type":"thinking", "thinking":[{"type":"text", "text":"use a tool"}], "closed":true, "signature":"sig"}],
            "tool_calls":[{"index":0, "id":"call1", "function":{"name":"read", "arguments":"{}"}}]
        }}]});
        assert!(take(&first, &mut reply, &chunk, &mut |_| {}));
        let said = assistant(reply);
        let message = |provider: &Provider| {
            request(provider, "s", std::slice::from_ref(&said), &json!([]), None)["messages"][1]
                .clone()
        };
        let back = message(&first);
        assert_eq!(
            back["content"],
            json!([{"type":"thinking", "thinking":[{"type":"text", "text":"use a tool"}], "closed":true, "signature":"sig"}])
        );
        assert_eq!(back["tool_calls"][0]["id"], "call1");
        for other in [
            provider("http://localhost:9000/v1", "b"),
            provider("http://localhost:9001/v1", "a"),
        ] {
            let back = message(&other);
            assert_eq!(back["content"], "");
            assert_eq!(back["tool_calls"][0]["id"], "call1");
            assert!(!back.to_string().contains("use a tool"));
            assert!(!back.to_string().contains("sig"));
        }
    }

    #[test]
    fn old_saved_chat_loads_and_replays_unchanged() {
        let first = provider("http://localhost:9000/v1", "a");
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "old").unwrap();
        let old = format!(
            "{{\"kind\":\"user\",\"text\":\"hi\"}}\n{{\"kind\":\"assistant\",\"text\":\"hello\"}}\n{{\"kind\":\"assistant\",\"text\":\"done\",\"calls\":[],\"reasoning\":{{\"address\":\"{}\",\"model\":\"a\",\"items\":[{{\"reasoning_content\":\"old thought\"}}]}}}}\n",
            first.place()
        );
        std::fs::write(home.path().join("chats/old.jsonl"), old).unwrap();
        let loaded = store.load().unwrap();
        let messages = &request(&first, "s", &loaded, &json!([]), None)["messages"];
        assert_eq!(messages[2], json!({"role":"assistant", "content":"hello"}));
        assert_eq!(
            messages[3],
            json!({"role":"assistant", "content":"done", "reasoning_content":"old thought"})
        );
    }

    #[test]
    fn reasoning_goes_back_only_to_where_it_came_from() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        for word in ["Look ", "first."] {
            let chunk = json!({"choices": [{"delta": {THOUGHT: word}}]});
            assert!(take(&first, &mut reply, &chunk, &mut |_| {}));
        }
        let said = Item::Assistant {
            text: "hi".into(),
            calls: vec![],
            reasoning: reply.reasoning,
        };
        let saved = serde_json::to_string(&said).unwrap();
        assert!(!saved.contains("localhost"), "{saved}");
        let back = |provider: &Provider| {
            let items = std::slice::from_ref(&said);
            request(provider, "s", items, &json!([]), None)["messages"][1][THOUGHT].clone()
        };
        assert_eq!(back(&first), "Look first.");
        assert_eq!(
            back(&provider("http://localhost:9000/v1", "b")),
            Value::Null
        );
        assert_eq!(
            back(&provider("http://localhost:9001/v1", "a")),
            Value::Null
        );
    }

    /// A thought that never closed becomes the answer only when the model came to its own end.
    /// Cut short, filtered, or stopped for a tool call, it stays a thought and the answer is empty.
    #[test]
    fn an_open_thought_is_not_the_answer_of_an_answer_that_was_cut_short() {
        let provider = provider("http://localhost:9000/v1", "a");
        let ends = |cut: bool, filtered: bool, call: bool| {
            let mut reply = Reply::default();
            let opened = feed(&provider, &mut reply, json!("<think>Look"));
            assert_eq!(
                opened,
                ["thought:Look"],
                "an open thought is one thought piece, and its words are exactly what came"
            );
            reply.cut_short = cut;
            reply.filtered = filtered;
            if call {
                reply.calls.push(Call {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                });
            }
            let mut shown = Vec::new();
            end(&mut reply, true, &mut |piece| match piece {
                Piece::Text(text) => shown.push(format!("text:{text}")),
                Piece::Thought(text) => shown.push(format!("thought:{text}")),
                _ => {}
            });
            (shown, reply.text)
        };
        for (cut, filtered, call) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let (shown, text) = ends(cut, filtered, call);
            assert!(
                shown.is_empty(),
                "cut: {cut}, filtered: {filtered}, call: {call}: the reasoning was shown again {shown:?}"
            );
            assert_eq!(
                text, "",
                "cut: {cut}, filtered: {filtered}, call: {call}: the reasoning became the answer"
            );
        }
        // The same words are the answer when the model ended by itself.
        let (shown, text) = ends(false, false, false);
        assert_eq!(
            (shown.join(" "), text.as_str()),
            ("text:Look".into(), "Look")
        );
    }

    /// Words that only look like the start of a thought are held back, not shown as half a word,
    /// and come out whole once they are known to be ordinary text.
    #[test]
    fn a_word_that_nearly_opens_a_thought_comes_out_whole() {
        let provider = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        assert_eq!(
            feed(&provider, &mut reply, json!("<thi")),
            Vec::<String>::new(),
            "half a thought marker reached the screen"
        );
        assert_eq!(
            feed(&provider, &mut reply, json!("s is a word.")),
            ["text:<this is a word."],
            "the held words did not come out whole"
        );
        assert_eq!(reply.text, "<this is a word.");
        assert!(reply.thinking.is_none(), "a thought was opened by a word");
    }

    #[test]
    fn non_empty_tools_are_sent_and_an_empty_list_is_left_out() {
        let provider = provider("http://localhost:9000/v1", "a");
        let tools = json!([{"type": "function", "function": {"name": "read"}}]);
        let body = request(&provider, "", &[], &tools, None);
        assert_eq!(body["tools"], tools);
        let body = request(&provider, "", &[], &json!([]), None);
        assert!(body.get("tools").is_none());
    }

    /// A server that names a call one piece before it gives the call its id: the piece with the
    /// id joins the call that is already there, so the tool runs once with all of its arguments.
    #[test]
    fn a_call_named_before_it_gets_its_id_stays_one_call() {
        let provider = provider("http://localhost/v1", "a");
        let named = json!(
            {"tool_calls": [{"index": 0, "function": {"name": "read", "arguments": "{\"n\":"}}]}
        );
        let with_id = json!(
            {"tool_calls": [{"index": 0, "id": "a", "function": {"name": "read", "arguments": "1}"}}]}
        );
        let (calls, message) = round(&provider, &[named, with_id]);
        assert_eq!(calls, [("a".to_owned(), "{\"n\":1}".to_owned())]);
        assert_eq!(message["tool_calls"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn a_function_call_is_a_native_call_even_without_tool_calls() {
        let provider = provider("http://localhost/v1", "a");
        let mut reply = Reply::default();
        let text = r#"{"name":"read","arguments":{"path":"notes.txt"}}"#;
        let chunk = json!({"choices":[{"delta":{
            "content": text,
            "function_call": {"name":"read","arguments":"{\"path\":\"notes.txt\"}"}
        }}]});
        take(&provider, &mut reply, &chunk, &mut |_| {});
        // The caller relies on this to leave the text alone instead of reading it as its own call.
        assert!(reply.saw_call);
        assert_eq!(reply.text, text);
    }

    #[test]
    fn a_thought_piece_with_extra_fields_is_not_joined_with_the_plain_one_after_it() {
        let first = provider("http://localhost:9000/v1", "a");
        let mut reply = Reply::default();
        feed(
            &first,
            &mut reply,
            json!([
                {"type":"thinking", "thinking":[{"type":"text", "text":"Look", "id":"t1"}], "closed":false, "signature":null}
            ]),
        );
        feed(
            &first,
            &mut reply,
            json!([
                {"type":"thinking", "thinking":[{"type":"text", "text":" closer"}], "closed":true, "signature":"signed"}
            ]),
        );
        assert_eq!(
            request(&first, "s", &[assistant(reply)], &json!([]), None)["messages"][1]["content"],
            json!([{"type":"thinking", "thinking":[
                {"type":"text", "text":"Look", "id":"t1"},
                {"type":"text", "text":" closer"}
            ], "closed":true, "signature":"signed"}])
        );
    }

    #[test]
    fn only_a_request_that_sent_thoughts_is_taken_as_having_them() {
        let provider = provider("http://localhost:9000/v1", "a");
        let plain = request(&provider, "s", &[Item::user("Go".into())], &json!([]), None);
        assert!(!has_reasoning(&provider, &plain));

        let mut reply = Reply::default();
        let delta = json!({"choices":[{"delta":{REASONING:"Look."}}]});
        take(&provider, &mut reply, &delta, &mut |_| {});
        let thought = request(
            &provider,
            "s",
            std::slice::from_ref(&assistant(reply)),
            &json!([]),
            None,
        );
        assert!(has_reasoning(&provider, &thought));
    }
}
