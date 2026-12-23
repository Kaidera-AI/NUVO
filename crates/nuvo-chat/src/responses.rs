// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Responses wire format, adapted from pi's openai-responses-shared.js (MIT).

use crate::{
    config::Provider,
    model::{Piece, Reply, Step, Usage},
    store::{Call, Item, Reasoning},
};
use serde_json::{Value, json};

pub fn request(
    provider: &Provider,
    system: &str,
    items: &[Item],
    tools: &Value,
    id: &str,
) -> Value {
    let mut input = Vec::new();
    for item in items {
        match item {
            Item::User { text } | Item::Note { text } => {
                input.push(json!({"role":"user", "content":text}))
            }
            Item::Assistant {
                text,
                calls,
                reasoning,
            } => {
                if let Some(reasoning) = reasoning.as_ref().filter(|reasoning| {
                    reasoning.place == provider.place() && reasoning.model == provider.model
                }) {
                    input.extend(reasoning.items.iter().cloned());
                }
                if !text.is_empty() {
                    input.push(json!({"role":"assistant", "content":text}));
                }
                for call in calls {
                    let arguments = if serde_json::from_str::<Value>(&call.arguments)
                        .is_ok_and(|v| v.is_object())
                    {
                        &call.arguments
                    } else {
                        "{}"
                    };
                    input.push(json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":arguments}));
                }
            }
            Item::Result { id, text, .. } => {
                input.push(json!({"type":"function_call_output", "call_id":id, "output":text}))
            }
            Item::Compaction { .. } => {}
        }
    }
    let tools: Vec<Value> = tools
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            let mut tool = t["function"].clone();
            tool["type"] = json!("function");
            tool["strict"] = json!(false);
            tool
        })
        .collect();
    let mut body = json!({"model":provider.model, "instructions":system, "input":input, "tools":tools,
        "store":false, "stream":true, "include":["reasoning.encrypted_content"], "prompt_cache_key":id});
    if let Some(effort) = &provider.effort {
        body["reasoning"] = json!({"effort":effort, "summary":"auto"});
    }
    body
}

pub fn take(
    provider: &Provider,
    reply: &mut Reply,
    event: &Value,
    on: &mut impl FnMut(Piece<'_>),
) -> Result<Step, String> {
    let kind = event["type"].as_str().unwrap_or_default();
    match kind {
        "response.output_text.delta" | "response.refusal.delta" => {
            if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                reply.text.push_str(text);
                on(Piece::Text(text));
                return Ok(Step::More(true));
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                on(Piece::Thought(text));
                return Ok(Step::More(true));
            }
        }
        "response.output_item.added" => {
            if event["item"]["type"] == "function_call" {
                let index = event["output_index"]
                    .as_u64()
                    .ok_or("The provider omitted a tool call index.")?;
                reply.pending_calls.insert(index);
            }
        }
        "response.output_item.done" => {
            let item = &event["item"];
            if item["type"] == "function_call" {
                let index = event["output_index"]
                    .as_u64()
                    .ok_or("The provider omitted a tool call index.")?;
                if !reply.pending_calls.remove(&index) {
                    return Err("The provider sent an unexpected tool call.".into());
                }
                let (Some(id), Some(name), Some(arguments)) = (
                    item["call_id"].as_str(),
                    item["name"].as_str(),
                    item["arguments"].as_str(),
                ) else {
                    return Err("The provider sent an incomplete tool call.".into());
                };
                if id.is_empty() || name.is_empty() {
                    return Err("The provider sent an incomplete tool call.".into());
                }
                reply.calls.push(Call {
                    id: id.into(),
                    name: name.into(),
                    arguments: arguments.into(),
                });
                return Ok(Step::More(true));
            }
            if item["type"] == "reasoning" && item["encrypted_content"].is_string() {
                let reasoning = reply.reasoning.get_or_insert_with(|| Reasoning {
                    messages_prefix: None,
                    place: provider.place(),
                    model: provider.model.clone(),
                    items: Vec::new(),
                });
                reasoning.items.push(item.clone());
            }
        }
        "response.completed" | "response.incomplete" => {
            let response = &event["response"];
            let length = kind == "response.incomplete"
                && response["incomplete_details"]["reason"] == "max_output_tokens";
            if !reply.pending_calls.is_empty() && !length {
                return Err("The provider ended with an unfinished tool call.".into());
            }
            let usage = &response["usage"];
            reply.usage = Usage {
                input: usage["input_tokens"].as_u64().unwrap_or_default(),
                output: usage["output_tokens"].as_u64().unwrap_or_default(),
                cached_read: usage["input_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or_default(),
            };
            // Azure sometimes supplies encrypted content only in the final response.
            for item in response["output"].as_array().into_iter().flatten() {
                if item["type"] == "reasoning" && item["encrypted_content"].is_string() {
                    let reasoning = reply.reasoning.get_or_insert_with(|| Reasoning {
                        messages_prefix: None,
                        place: provider.place(),
                        model: provider.model.clone(),
                        items: Vec::new(),
                    });
                    if let Some(old) = reasoning
                        .items
                        .iter_mut()
                        .find(|old| old["id"] == item["id"])
                    {
                        *old = item.clone();
                    } else {
                        reasoning.items.push(item.clone());
                    }
                }
            }
            if kind == "response.incomplete" {
                if length {
                    reply.cut_short = true;
                    reply.calls.clear();
                } else {
                    return Err(format!(
                        "Response incomplete: {}",
                        response["incomplete_details"]["reason"]
                            .as_str()
                            .unwrap_or("unknown")
                    ));
                }
            }
            return Ok(Step::Done);
        }
        "response.failed" => {
            return Err(format!(
                "The provider stopped: {}",
                event["response"]["error"]["message"]
                    .as_str()
                    .unwrap_or("unknown error")
            ));
        }
        "error" => {
            return Err(format!(
                "The provider stopped: {}",
                event["message"]
                    .as_str()
                    .or(event["error"]["message"].as_str())
                    .unwrap_or("unknown error")
            ));
        }
        _ => {}
    }
    Ok(Step::More(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(address: &str, model: &str) -> Provider {
        Provider::new(
            Some(address.into()),
            None,
            Some("responses".into()),
            Some(model.into()),
            None,
        )
        .unwrap()
    }

    #[test]
    fn reasoning_follows_only_the_same_address_model_and_account() {
        let first = provider("http://localhost:9000/v1", "a");
        let saved = Item::Assistant {
            text: "hi".into(),
            calls: vec![],
            reasoning: Some(Reasoning {
                messages_prefix: None,
                place: first.place(),
                model: "a".into(),
                items: vec![json!({"type":"reasoning","id":"r","encrypted_content":"e"})],
            }),
        };
        let mut managed = first.clone();
        managed.legacy = false;
        managed.provider_id = "other-account".into();
        for (p, expected) in [
            (first, true),
            (managed, false),
            (provider("http://localhost:9001/v1", "a"), false),
            (provider("http://localhost:9000/v1", "b"), false),
        ] {
            let body = request(
                &p,
                "system",
                std::slice::from_ref(&saved),
                &json!([]),
                "chat",
            );
            assert_eq!(
                body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["id"] == "r"),
                expected
            );
        }
    }

    #[test]
    fn errors_and_unfinished_calls_fail_closed() {
        let p = provider("http://localhost/v1", "a");
        let mut r = Reply::default();
        let mut on = |_: Piece<'_>| {};
        assert!(take(&p, &mut r, &json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call"}}), &mut on).is_ok());
        assert!(take(&p, &mut r, &json!({"type":"response.completed"}), &mut on).is_err());
        assert!(matches!(
            take(
                &p,
                &mut r,
                &json!({"type":"response.incomplete", "response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
                &mut on
            ),
            Ok(Step::Done)
        ));
        assert!(r.cut_short && r.calls.is_empty());
        assert_eq!(
            take(
                &p,
                &mut r,
                &json!({"type":"response.failed","response":{"error":{"message":"quota reached"}}}),
                &mut on
            )
            .err()
            .unwrap(),
            "The provider stopped: quota reached"
        );
        assert_eq!(
            take(
                &p,
                &mut r,
                &json!({"type":"error","message":"bad request"}),
                &mut on
            )
            .err()
            .unwrap(),
            "The provider stopped: bad request"
        );
    }
}
