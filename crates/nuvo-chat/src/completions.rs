// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Chat Completions wire format.

use crate::{
    config::Provider,
    model::{Piece, Reply, Usage},
    store::{Call, Item, Reasoning},
};
use serde_json::{Value, json};

/// Providers that call this something else do not want it back.
const THOUGHT: &str = "reasoning_content";
/// Distinguishes streamed content blocks from other providers' reasoning items.
const CONTENT_THOUGHTS: &str = "content_thinking";

pub fn request(provider: &Provider, system: &str, items: &[Item], tools: &Value) -> Value {
    let mut messages = vec![json!({"role": "system", "content": system})];
    for item in items {
        if matches!(item, Item::Compaction { .. }) {
            continue;
        }
        let mut message = match item {
            Item::User { text } | Item::Note { text } => json!({"role": "user", "content": text}),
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
            Item::Result { id, text, .. } => {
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
        }
        // Some models want the user and the assistant in turn.
        if let (Item::User { text } | Item::Note { text }, Some(last)) = (item, messages.last_mut())
            && last["role"] == "user"
            && let Value::String(said) = &mut last["content"]
        {
            said.push_str("\n\n");
            said.push_str(text);
            continue;
        }
        messages.push(message);
    }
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
    body
}

pub fn take(
    provider: &Provider,
    reply: &mut Reply,
    chunk: &Value,
    on: &mut impl FnMut(Piece<'_>),
) -> bool {
    if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
        let count = |name: &str| usage[name].as_u64().unwrap_or_default();
        reply.usage = Usage {
            input: count("prompt_tokens"),
            output: count("completion_tokens"),
            cached_read: usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or_default(),
        };
    }
    let choice = &chunk["choices"][0];
    reply.cut_short |= choice["finish_reason"] == "length";
    reply.complete |= choice["finish_reason"].is_string();
    let delta = &choice["delta"];
    let mut any = false;
    let own = delta[THOUGHT].as_str().filter(|own| !own.is_empty());
    if let Some(own) = own {
        let kept = reply.reasoning.get_or_insert_with(|| Reasoning {
            messages_prefix: None,
            place: provider.place(),
            model: provider.model.clone(),
            items: Vec::new(),
        });
        let index = kept
            .items
            .iter()
            .position(|item| item.get(THOUGHT).is_some());
        let index = index.unwrap_or_else(|| {
            kept.items.push(json!({THOUGHT: ""}));
            kept.items.len() - 1
        });
        if let Some(Value::String(text)) = kept.items[index].get_mut(THOUGHT) {
            text.push_str(own);
        }
    }
    let thought = own.or(delta["reasoning"].as_str());
    if let Some(thought) = thought.filter(|thought| !thought.is_empty()) {
        on(Piece::Thought(thought));
        any = true;
    }
    if let Some(text) = delta["content"].as_str().filter(|text| !text.is_empty()) {
        reply.text.push_str(text);
        on(Piece::Text(text));
        any = true;
    }
    for part in delta["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => {
                if let Some(text) = part["text"].as_str().filter(|text| !text.is_empty()) {
                    reply.text.push_str(text);
                    on(Piece::Text(text));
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
    for part in delta["tool_calls"].as_array().into_iter().flatten() {
        any = true;
        let id = part["id"].as_str().unwrap_or_default();
        // Some servers leave out the index and send each call whole.
        let index = part["index"].as_u64().map_or_else(
            || {
                let last = reply.calls.len();
                if id.is_empty() {
                    last.saturating_sub(1)
                } else {
                    last
                }
            },
            |index| usize::try_from(index).unwrap_or(usize::MAX),
        );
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
            call.name = part["function"]["name"].as_str().unwrap_or_default().into();
        }
        match &part["function"]["arguments"] {
            Value::String(more) => call.arguments.push_str(more),
            whole @ Value::Object(_) => call.arguments = whole.to_string(),
            _ => {}
        }
    }
    any
}

/// Join deltas of an open thinking block, retaining references and metadata.
fn keep_content_thinking(provider: &Provider, reply: &mut Reply, part: &Value) {
    let kept = reply.reasoning.get_or_insert_with(|| Reasoning {
        messages_prefix: None,
        place: provider.place(),
        model: provider.model.clone(),
        items: Vec::new(),
    });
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
    fn user_and_assistant_take_turns() {
        let said = |text: &str| Item::User { text: text.into() };
        let answer = Item::Assistant { text: "The".into(), calls: Vec::new(), reasoning: None };
        let items = [said("a"), said("b"), answer, Item::Note { text: "broke off".into() }, said("c")];
        let body = request(&provider("http://localhost:9000/v1", "a"), "s", &items, &json!([]));
        assert_eq!(body["messages"], json!([
            {"role": "system", "content": "s"},
            {"role": "user", "content": "a\n\nb"},
            {"role": "assistant", "content": "The"},
            {"role": "user", "content": "broke off\n\nc"},
        ]));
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
            request(&first, "s", &[assistant(reply)], &json!([]))["messages"][1]["content"],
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
        let content = &request(&first, "s", &[loaded], &json!([]))["messages"][1]["content"];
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
        let message = request(&first, "s", &[assistant(reply)], &json!([]))["messages"][1].clone();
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
            request(provider, "s", std::slice::from_ref(&said), &json!([]))["messages"][1].clone()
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
        let messages = &request(&first, "s", &loaded, &json!([]))["messages"];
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
            request(provider, "s", items, &json!([]))["messages"][1][THOUGHT].clone()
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
}
