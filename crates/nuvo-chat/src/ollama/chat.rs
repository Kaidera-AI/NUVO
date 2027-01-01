// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Ollama's native chat wire format.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::{config::Provider, model};

pub(crate) const PATH: &str = "/api/chat";

/// The completions builder has already fitted the history and placed tool pictures.
pub(crate) fn prepare(provider: &Provider, confirmed: bool, body: &mut Value) -> bool {
    let Some(window) = provider.context_window.filter(|_| confirmed) else {
        return false;
    };
    let mut names = HashMap::new();
    let mut messages = body["messages"].take();
    for message in messages.as_array_mut().into_iter().flatten() {
        let mut native = json!({"role": message["role"], "content": ""});
        if let Some(content) = message["content"].as_array() {
            let text = content.iter().filter_map(|part| part["text"].as_str());
            native["content"] = json!(text.collect::<Vec<_>>().join("\n"));
            let images: Vec<_> = content
                .iter()
                .filter_map(|part| part["image_url"]["url"].as_str()?.split_once(','))
                .map(|(_, data)| data)
                .collect();
            if !images.is_empty() {
                native["images"] = json!(images);
            }
        } else if message["content"].is_string() {
            native["content"] = message["content"].take();
        }
        if let Some(thinking) = message["reasoning_content"]
            .as_str()
            .or(message["reasoning"].as_str())
        {
            native["thinking"] = json!(thinking);
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            native["tool_calls"] = Value::Array(
                calls
                    .iter()
                    .map(|call| {
                        let function = &call["function"];
                        if let (Some(id), Some(name)) =
                            (call["id"].as_str(), function["name"].as_str())
                        {
                            names.insert(id.to_owned(), name.to_owned());
                        }
                        let arguments = function["arguments"]
                            .as_str()
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                            .filter(Value::is_object)
                            .unwrap_or_else(|| json!({}));
                        json!({"function":{"name":function["name"],"arguments":arguments}})
                    })
                    .collect(),
            );
        }
        if let Some(name) = message["tool_call_id"]
            .as_str()
            .and_then(|id| names.get(id))
        {
            native["tool_name"] = json!(name);
        }
        *message = native;
    }
    let mut native = json!({
        "model": body["model"].take(),
        "messages": messages,
        "stream": true,
        "options": {"num_ctx": window},
    });
    if let Some(tools) = body.get_mut("tools") {
        native["tools"] = tools.take();
    }
    if let Some(maximum) = body["max_tokens"].as_u64() {
        native["options"]["num_predict"] = json!(maximum);
    }
    if let Some(effort) = provider.effort.as_deref() {
        native["think"] = match effort {
            "none" | "false" => json!(false),
            "minimal" | "low" => json!("low"),
            "medium" | "high" => json!(effort),
            "xhigh" | "max" => json!("max"),
            _ => json!(true),
        };
    }
    *body = native;
    true
}

pub(super) fn load(provider: &Provider) -> Value {
    let mut body = json!({"model": provider.model, "messages": []});
    if let Some(window) = provider.context_window {
        body["options"] = json!({"num_ctx": window});
    }
    body
}

/// Give the shared reply reader the delta, usage and finish reason it already understands.
pub(crate) fn decode(line: &str) -> Option<(Value, bool)> {
    let mut row: Value = serde_json::from_str(line).ok()?;
    if let Some(error) = row.get_mut("error").filter(|error| !error.is_null()) {
        return Some((json!({"error":error.take()}), false));
    }
    if !row.is_object() {
        return None;
    }
    let done = row["done"] == true;
    let mut message = row["message"].take();
    let reason = done.then(|| row["done_reason"].as_str().unwrap_or("stop"));
    if let Some(message) = message.as_object_mut() {
        if let Some(thinking) = message.remove("thinking") {
            message.insert("reasoning_content".into(), thinking);
        }
        for call in message
            .get_mut("tool_calls")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let mut function = call
                .get_mut("function")
                .map(Value::take)
                .unwrap_or_default();
            if function["arguments"].is_object() {
                function["arguments"] = json!(function["arguments"].to_string());
            }
            *call = json!({"id":model::unique(),"function":function});
        }
    }
    Some((
        json!({
            "model": row["model"],
            "choices": [{"delta": message, "finish_reason": reason}],
            "usage": {"prompt_tokens": row["prompt_eval_count"], "completion_tokens": row["eval_count"]},
        }),
        done,
    ))
}

pub(crate) fn refuses_think(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("does not support thinking") || text.contains("thinking is not supported")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        completions,
        model::{Piece, Reply},
        pictures::{Part, Picture},
        store::{Call, Item, Reasoning},
    };

    fn provider(window: Option<usize>) -> Provider {
        let mut provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = window;
        provider
    }

    #[test]
    fn ollama_load_uses_the_configured_window() {
        assert_eq!(
            load(&provider(Some(32768))),
            json!({"model":"model","messages":[],"options":{"num_ctx":32768}})
        );
        assert_eq!(
            load(&provider(None)),
            json!({"model":"model","messages":[]})
        );
    }

    #[test]
    fn ollama_chat_sends_native_messages_and_options() {
        let mut provider = provider(Some(32768));
        provider.effort = Some("high".into());
        provider.max_output = Some(512);
        let data = "iVBORw0KGgo=";
        let picture = Picture::parse(&json!({"data":data})).unwrap();
        let mut user = Item::user("example".into());
        if let Item::User { parts, .. } = &mut user {
            *parts = vec![
                Part::Text {
                    text: "example".into(),
                },
                Part::Image { picture },
            ];
        }
        let items = [
            user,
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "a".into(),
                    name: "lookup".into(),
                    arguments: r#"{"index":1}"#.into(),
                }],
                reasoning: Some(Reasoning {
                    messages_prefix: None,
                    claude: false,
                    place: provider.place(),
                    model: provider.model.clone(),
                    items: vec![json!({"reasoning_content":"example"})],
                }),
            },
            Item::Result {
                id: "a".into(),
                text: "result".into(),
                ok: true,
                picture: None,
            },
        ];
        let tools = json!([{"type":"function","function":{"name":"lookup"}}]);
        let mut body = completions::request(&provider, "instructions", &items, &tools, None);
        assert!(prepare(&provider, true, &mut body));
        assert_eq!(
            body,
            json!({
                "model":"model","stream":true,"think":"high",
                "options":{"num_ctx":32768,"num_predict":512},"tools":tools,
                "messages":[
                    {"role":"system","content":"instructions"},
                    {"role":"user","content":"example","images":[data]},
                    {"role":"assistant","content":"","thinking":"example","tool_calls":[
                        {"function":{"name":"lookup","arguments":{"index":1}}}
                    ]},
                    {"role":"tool","content":"result","tool_name":"lookup"}
                ]
            })
        );
        provider.effort = None;
        let mut body = completions::request(&provider, "instructions", &items, &tools, None);
        assert!(prepare(&provider, true, &mut body));
        assert!(body.get("think").is_none());
    }

    #[test]
    fn ollama_configured_window_does_not_change_other_providers() {
        unchanged(&provider(Some(32768)), false);
    }

    #[test]
    fn ollama_without_a_configured_window_keeps_completions() {
        unchanged(&provider(None), true);
    }

    fn unchanged(provider: &Provider, confirmed: bool) {
        let mut body = completions::request(provider, "instructions", &[], &json!([]), None);
        let before = body.to_string();
        assert!(!prepare(provider, confirmed, &mut body));
        assert_eq!(body.to_string(), before);
    }

    #[test]
    fn ollama_stream_delivers_text_thoughts_and_usage() {
        let (reply, shown) = read([
            r#"{"message":{"thinking":"First"},"done":false}"#,
            r#"{"message":{"content":"One"},"done":false}"#,
            r#"{"message":{"content":" two"},"done":true,"done_reason":"stop","prompt_eval_count":169,"eval_count":15}"#,
        ]);
        assert_eq!(shown, ["First", "One", " two"]);
        assert_eq!(reply.text, "One two");
        assert_eq!(reply.usage.input, 169);
        assert_eq!(reply.usage.output, 15);
    }

    #[test]
    fn ollama_stream_keeps_two_complete_tool_calls() {
        let (reply, _) = read([
            r#"{"message":{"tool_calls":[{"function":{"name":"first","arguments":{"n":1}}},{"function":{"name":"second","arguments":{"n":2}}}]},"done":false}"#,
            r#"{"done":true,"done_reason":"stop"}"#,
        ]);
        assert_eq!(reply.calls.len(), 2);
        assert_ne!(reply.calls[0].id, reply.calls[1].id);
        assert!(!reply.calls[0].id.is_empty());
        assert_eq!(reply.calls[0].name, "first");
        assert_eq!(reply.calls[1].name, "second");
        assert_eq!(reply.calls[1].arguments, r#"{"n":2}"#);
    }

    #[test]
    fn ollama_length_marks_the_reply_cut_short() {
        let (reply, _) =
            read([r#"{"message":{"content":"partial"},"done":true,"done_reason":"length"}"#]);
        assert!(reply.cut_short);
    }

    #[test]
    fn ollama_error_line_stops_before_a_later_done() {
        let (chunk, done) =
            decode(r#"{"error":"example error","done":true,"message":{"content":"example"}}"#)
                .unwrap();
        assert!(!done);
        assert_eq!(chunk["error"], "example error");
        assert!(chunk["message"].is_null());
        assert!(decode(r#"{"message":"#).is_none());
    }

    #[test]
    fn ollama_thinking_retry_requires_an_unsupported_thinking_error() {
        assert!(refuses_think("model does not support thinking"));
        assert!(!refuses_think("model does not support pictures"));
    }

    fn read(lines: impl IntoIterator<Item = &'static str>) -> (Reply, Vec<String>) {
        let provider = provider(Some(32768));
        let mut reply = Reply::default();
        let mut shown = Vec::new();
        let mut ended = false;
        for line in lines {
            let (chunk, done) = decode(line).unwrap();
            completions::count(&mut reply, &chunk);
            completions::take(&provider, &mut reply, &chunk, &mut |piece| {
                if let Piece::Text(text) | Piece::Thought(text) = piece {
                    shown.push(text.to_owned());
                }
            });
            ended = done;
        }
        assert!(ended);
        (reply, shown)
    }
}
