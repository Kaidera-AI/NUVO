// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Responses wire format, adapted from pi's openai-responses-shared.js (MIT).

use crate::{
    config::{Format, Provider},
    model::{Piece, Reply, Step, tokens},
    pictures::{Part, text_block},
    stopped,
    store::{Call, Item, Reasoning},
};
use serde_json::{Value, json};

/// The place of a call between the thoughts and words of its answer.
const CALL: &str = "call";

pub fn request(
    provider: &Provider,
    system: &str,
    items: &[Item],
    tools: &Value,
    id: &str,
    picture_text: Option<&str>,
) -> Value {
    let mut input = Vec::new();
    for item in items {
        match item {
            Item::User { parts, .. } if !parts.is_empty() => {
                let content = if let Some(replacement) = picture_text {
                    json!(Part::plain(parts, replacement))
                } else {
                    let blocks: Vec<_> = parts
                        .iter()
                        .map(|part| part.block(Format::Responses, None))
                        .collect();
                    Value::Array(blocks)
                };
                input.push(json!({"role":"user", "content":content}));
            }
            Item::User { text, .. } | Item::Note { text, .. } => {
                input.push(json!({"role":"user", "content":text}))
            }
            Item::Assistant {
                text,
                calls,
                reasoning,
            } => {
                let mut calls: Vec<Option<Value>> = calls.iter().map(|call| {
                    let arguments = if serde_json::from_str::<Value>(&call.arguments)
                        .is_ok_and(|v| v.is_object())
                    {
                        &call.arguments
                    } else {
                        "{}"
                    };
                    Some(json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":arguments}))
                }).collect();
                let own = reasoning.as_ref().filter(|reasoning| {
                    reasoning.place == provider.place() && reasoning.model == provider.model
                });
                let mut told = text.is_empty();
                for item in own.into_iter().flat_map(|reasoning| &reasoning.items) {
                    if let Some(at) = item[CALL].as_u64() {
                        let call = usize::try_from(at).ok().and_then(|at| calls.get_mut(at));
                        input.extend(call.and_then(Option::take));
                    } else {
                        told |= item["type"] == "message";
                        input.push(item.clone());
                    }
                }
                if !told {
                    input.push(json!({"role":"assistant", "content":text}));
                }
                input.extend(calls.into_iter().flatten());
            }
            Item::Result {
                id, text, picture, ..
            } => {
                let output = match (picture, picture_text) {
                    (Some(picture), None) => json!([
                        text_block(Format::Responses, text),
                        picture.block(Format::Responses, None),
                    ]),
                    (Some(_), Some(replacement)) => json!(format!("{text}\n{replacement}")),
                    (None, _) => json!(text),
                };
                input.push(json!({"type":"function_call_output", "call_id":id, "output":output}));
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

/// What the provider says the call used; a failed answer may say it too.
pub fn count(reply: &mut Reply, event: &Value) {
    let usage = &event["response"]["usage"];
    let details = &usage["input_tokens_details"];
    tokens(&mut reply.usage.input, &usage["input_tokens"]);
    tokens(&mut reply.usage.output, &usage["output_tokens"]);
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
    event: &Value,
    on: &mut impl FnMut(Piece<'_>),
) -> Result<Step, String> {
    let kind = event["type"].as_str().unwrap_or_default();
    match kind {
        "response.output_text.delta" | "response.refusal.delta" => {
            if kind == "response.refusal.delta" {
                reply.provider_stop = Some(crate::messages::Stop::Refusal);
                let words = event["delta"].as_str().unwrap_or_default();
                reply.refusal.push_str(words);
            }
            if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                reply.text.push_str(text);
                on(Piece::Text(text));
                return Ok(Step::More(true));
            }
        }
        "response.refusal.done" => reply.provider_stop = Some(crate::messages::Stop::Refusal),
        // It is a no from here on, also when the line breaks before its first word.
        "response.content_part.added" if event["part"]["type"] == "refusal" => {
            reply.provider_stop = Some(crate::messages::Stop::Refusal);
        }
        "response.output_text.done" => {
            return Ok(Step::More(whole(reply, event["text"].as_str(), on)));
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(text) = event["delta"].as_str().filter(|s| !s.is_empty()) {
                on(Piece::Thought(text));
                return Ok(Step::More(true));
            }
        }
        "response.output_item.added" => {
            if event["item"]["type"] == "function_call" {
                reply.saw_call = true;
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
            if goes_back(item) {
                let reasoning = reply.reasoning.get_or_insert_with(|| Reasoning {
                    messages_prefix: None,
                    claude: false,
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
            let output = || response["output"].as_array().into_iter().flatten();
            reply.saw_call |= output().any(|item| item["type"] == "function_call");
            let filtered = stopped::by_safety(event, &response["error"]);
            if filtered {
                reply.mark_filtered(&response["error"]);
            } else if output()
                .flat_map(|item| item["content"].as_array().into_iter().flatten())
                .any(|part| part["type"] == "refusal")
            {
                reply.provider_stop = Some(crate::messages::Stop::Refusal);
            }
            if !reply.pending_calls.is_empty() && !length && !filtered {
                return Err("The provider ended with an unfinished tool call.".into());
            }
            if reply.text.is_empty() {
                let text: String = output()
                    .flat_map(|item| item["content"].as_array().into_iter().flatten())
                    .filter_map(|part| match part["type"].as_str()? {
                        "output_text" => part["text"].as_str(),
                        "refusal" => part["refusal"].as_str(),
                        _ => None,
                    })
                    .collect();
                whole(reply, Some(&text), on);
            } else {
                // The words of a refusal may come only here, behind an answer that had begun.
                let parts =
                    || output().flat_map(|item| item["content"].as_array().into_iter().flatten());
                let words: String = parts()
                    .filter_map(|part| part["refusal"].as_str())
                    .collect();
                if !words.is_empty() && !reply.text.contains(&words) {
                    // Only its beginning may have come in pieces, also as an ordinary answer.
                    let begun = if !reply.refusal.is_empty() {
                        Some(reply.refusal.as_str())
                    } else if parts().all(|part| part["type"] != "output_text") {
                        Some(reply.text.as_str())
                    } else {
                        None
                    };
                    let words = match begun.and_then(|begun| words.strip_prefix(begun)) {
                        Some(rest) => rest.to_owned(),
                        None => format!("\n\n{words}"),
                    };
                    reply.text.push_str(&words);
                    on(Piece::Text(&words));
                }
            }
            // Azure sometimes supplies encrypted content only in the final response.
            for item in output() {
                if goes_back(item) {
                    let reasoning = reply.reasoning.get_or_insert_with(|| Reasoning {
                        messages_prefix: None,
                        claude: false,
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
            if let Some(items) = in_order(reply, output()) {
                reply.reasoning = Some(Reasoning {
                    messages_prefix: None,
                    claude: false,
                    place: provider.place(),
                    model: provider.model.clone(),
                    items,
                });
            }
            if kind == "response.incomplete" {
                if length {
                    reply.cut_short = true;
                    reply.calls.clear();
                } else if filtered {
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

/// OpenAI seals its thoughts; an own server with an open model sends them as plain text.
fn goes_back(item: &Value) -> bool {
    item["type"] == "reasoning"
        && (item["encrypted_content"].is_string()
            || item["content"]
                .as_array()
                .is_some_and(|text| !text.is_empty()))
}

/// Thoughts, words and calls as they came, when that says more than thoughts first, then words,
/// then calls. OpenAI marks words before a call as `commentary`: without the mark its model takes
/// them for the final answer.
fn in_order<'a>(reply: &Reply, output: impl Iterator<Item = &'a Value>) -> Option<Vec<Value>> {
    let (mut items, mut said, mut calls) = (Vec::new(), String::new(), 0);
    let (mut last, mut mixed) = (0, false);
    for item in output {
        let (place, item) = match item["type"].as_str()? {
            "reasoning" if goes_back(item) => (0, item.clone()),
            "message" => {
                let parts = item["content"].as_array().into_iter().flatten();
                let text: String = parts.filter_map(|part| part["text"].as_str()).collect();
                if text.is_empty() {
                    continue;
                }
                said.push_str(&text);
                let mut words = json!({"type":"message", "role":"assistant", "content":text});
                if let Some(phase) = item["phase"].as_str() {
                    words["phase"] = json!(phase);
                    mixed = true;
                }
                (1, words)
            }
            "function_call" => {
                calls += 1;
                if reply.calls.get(calls - 1)?.id != item["call_id"].as_str()? {
                    return None;
                }
                (2, json!({CALL: calls - 1}))
            }
            _ => continue,
        };
        mixed |= place < last;
        last = place;
        items.push(item);
    }
    (mixed && said == reply.text && calls == reply.calls.len()).then_some(items)
}

/// Some servers send no pieces, only the whole text at the end.
fn whole(reply: &mut Reply, text: Option<&str>, on: &mut impl FnMut(Piece<'_>)) -> bool {
    let Some(text) = text.filter(|text| !text.is_empty() && reply.text.is_empty()) else {
        return false;
    };
    reply.text.push_str(text);
    on(Piece::Text(text));
    true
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
                claude: false,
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
                None,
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
    fn a_refusal_behind_an_answer_that_had_begun_is_shown_once() {
        let p = provider("http://localhost/v1", "a");
        for (streamed, begun) in [
            ("response.output_text.delta", "Here is"),
            ("response.output_text.delta", "I cannot"),
            ("response.refusal.delta", "I cannot"),
            ("response.refusal.delta", "I cannot help."),
        ] {
            let (mut r, mut shown) = (Reply::default(), String::new());
            for event in [
                json!({"type":streamed,"delta":begun}),
                json!({"type":"response.completed","response":{"output":[{"type":"message",
                    "content":[{"type":"refusal","refusal":"I cannot help."}]}]}}),
            ] {
                take(&p, &mut r, &event, &mut |piece| {
                    if let Piece::Text(text) = piece {
                        shown.push_str(text);
                    }
                })
                .unwrap();
            }
            assert_eq!(r.text.matches("I cannot").count(), 1);
            assert!(r.text.ends_with("I cannot help."));
            assert_eq!(shown, r.text);
        }
    }

    #[test]
    fn a_refusal_behind_a_whole_answer_goes_on_where_it_stopped_and_stays_apart() {
        let p = provider("http://localhost/v1", "a");
        for (answer, begun, refusal, whole) in [
            (
                "Here is the summary. ",
                "I cannot",
                "I cannot help.",
                "Here is the summary. I cannot help.",
            ),
            (
                "No.",
                "",
                "No. I cannot help with the other request.",
                "No.\n\nNo. I cannot help with the other request.",
            ),
        ] {
            let (mut r, mut shown) = (Reply::default(), String::new());
            for event in [
                json!({"type":"response.output_text.delta","delta":answer}),
                json!({"type":"response.refusal.delta","delta":begun}),
                json!({"type":"response.completed","response":{"output":[{"type":"message",
                    "content":[{"type":"output_text","text":answer},
                        {"type":"refusal","refusal":refusal}]}]}}),
            ] {
                take(&p, &mut r, &event, &mut |piece| {
                    if let Piece::Text(text) = piece {
                        shown.push_str(text);
                    }
                })
                .unwrap();
            }
            assert_eq!((r.text.as_str(), shown.as_str()), (whole, whole));
        }
    }

    #[test]
    fn refusal_text_is_never_an_ordinary_answer() {
        let p = provider("http://localhost/v1", "a");
        let mut on = |_: Piece<'_>| {};
        for event in [
            json!({"type":"response.refusal.delta","delta":"ACCEPT"}),
            json!({"type":"response.refusal.done","refusal":"No."}),
            json!({"type":"response.completed","response":{"output":[
                {"type":"message","content":[{"type":"refusal","refusal":"I cannot help."}]}]}}),
            json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}),
        ] {
            let mut r = Reply::default();
            r.pending_calls
                .extend((event["type"] == "response.incomplete").then_some(0));
            take(&p, &mut r, &event, &mut on).unwrap();
            assert_eq!(
                r.provider_stop,
                Some(crate::messages::Stop::Refusal),
                "{event}"
            );
            assert_eq!(
                r.filtered,
                event["type"] == "response.incomplete",
                "{event}"
            );
            if event["type"] == "response.completed" {
                assert_eq!(r.text, "I cannot help.");
            }
        }
    }

    #[test]
    fn a_final_response_can_supply_the_reasoning_for_replay() {
        let p = provider("http://localhost/v1", "a");
        let thought = json!({"type":"reasoning","id":"r","encrypted_content":"sealed"});
        let event = json!({"type":"response.completed","response":{"output":[thought]}});
        let mut reply = Reply::default();
        take(&p, &mut reply, &event, &mut |_| {}).unwrap();
        let item = Item::Assistant {
            text: reply.text,
            calls: reply.calls,
            reasoning: reply.reasoning,
        };
        assert_eq!(
            request(&p, "", &[item], &json!([]), "chat", None)["input"],
            json!([thought])
        );
    }

    #[test]
    fn a_text_that_comes_only_whole_is_shown_once() {
        let p = provider("http://localhost/v1", "a");
        let text = json!({"type":"output_text","text":"Done."});
        let done = json!({"type":"response.output_text.done","text":"Done."});
        let piece = json!({"type":"response.output_text.delta","delta":"Done."});
        let completed = json!({"type":"response.completed","response":{"output":[{"type":"message","content":[text]}]}});
        for events in [
            vec![&done, &completed],
            vec![&completed],
            vec![&piece, &done, &completed],
        ] {
            let (mut reply, mut shown) = (Reply::default(), String::new());
            for event in events {
                take(&p, &mut reply, event, &mut |piece| {
                    if let Piece::Text(text) = piece {
                        shown.push_str(text);
                    }
                })
                .unwrap();
            }
            assert_eq!((reply.text.as_str(), shown.as_str()), ("Done.", "Done."));
        }
    }

    #[test]
    fn thoughts_words_and_calls_go_back_as_they_came() {
        let p = provider("http://localhost/v1", "a");
        let thought = |id: &str| json!({"type":"reasoning","id":id,"encrypted_content":"sealed","summary":[]});
        let words = |text: &str, phase: Value| json!({"type":"message","id":"m","role":"assistant","phase":phase,"content":[{"type":"output_text","text":text}]});
        let call =
            json!({"type":"function_call","id":"f","call_id":"c1","name":"read","arguments":"{}"});
        let plain = json!({"type":"reasoning","id":"r","summary":[],"content":[{"type":"reasoning_text","text":"I look."}]});
        let back = |output: Vec<Value>| {
            let mut reply = Reply::default();
            let mut events = Vec::new();
            for (index, item) in output.iter().enumerate() {
                if item["type"] == "message" {
                    events.push(json!({"type":"response.output_text.delta","delta":item["content"][0]["text"]}));
                }
                events.push(json!({"type":"response.output_item.added","output_index":index,"item":{"type":item["type"]}}));
                events.push(
                    json!({"type":"response.output_item.done","output_index":index,"item":item}),
                );
            }
            events.push(json!({"type":"response.completed","response":{"output":output}}));
            for event in &events {
                take(&p, &mut reply, event, &mut |_| {}).unwrap();
            }
            let answer = Item::Assistant {
                text: reply.text,
                calls: reply.calls,
                reasoning: reply.reasoning,
            };
            // As it is read again from the disk, for this model and for another one.
            let items: Vec<Item> = serde_json::from_value(json!([answer])).unwrap();
            let own = request(&p, "", &items, &json!([]), "x", None)["input"].clone();
            let other = provider("http://localhost/v1", "b");
            (
                own,
                request(&other, "", &items, &json!([]), "x", None)["input"].clone(),
            )
        };
        let sent = json!({"type":"function_call","call_id":"c1","name":"read","arguments":"{}"});
        let (own, other) = back(vec![
            thought("1"),
            words("I look.", json!("commentary")),
            thought("2"),
            call.clone(),
        ]);
        assert_eq!(
            own,
            json!([thought("1"), {"type":"message","role":"assistant","phase":"commentary","content":"I look."}, thought("2"), sent])
        );
        assert_eq!(
            other,
            json!([{"role":"assistant","content":"I look."}, sent])
        );
        // Without a mark and in the usual order nothing is written twice.
        let (own, _) = back(vec![thought("1"), words("Now.", Value::Null), call.clone()]);
        assert_eq!(
            own,
            json!([thought("1"), {"role":"assistant","content":"Now."}, sent])
        );
        assert_eq!(back(vec![plain.clone(), call]).0, json!([plain, sent]));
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

    /// A person's own turns and the tools' answers reach the model: a user text as a user
    /// message, and every answer as a `function_call_output` with its call's id and its text.
    #[test]
    fn a_user_turn_and_a_tools_answer_reach_the_model() {
        let p = provider("http://localhost/v1", "a");
        let history = [
            Item::user("Read the file.".into()),
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "one".into(),
                    name: "read".into(),
                    arguments: "{\"path\":\"a\"}".into(),
                }],
                reasoning: None,
            },
            Item::Result {
                id: "one".into(),
                text: "first line".into(),
                ok: true,
                picture: None,
            },
        ];
        assert_eq!(
            request(&p, "", &history, &json!([]), "chat", None)["input"],
            json!([
                {"role":"user","content":"Read the file."},
                {"type":"function_call","call_id":"one","name":"read",
                 "arguments":"{\"path\":\"a\"}"},
                {"type":"function_call_output","call_id":"one","output":"first line"},
            ])
        );
    }
}
