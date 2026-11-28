// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use nuvo_journal::parse_unique;
use nuvo_provider::{ResponseDisposition, WireFormat};
use nuvo_tools::Tool;
use serde_json::{Value, json};

const MAX_CALLS_PER_REPLY: usize = 16;
const MAX_TOOL_ID: usize = 128;

pub(super) struct Call {
    pub id: String,
    pub path: String,
    pub tool: Tool,
}

pub(super) struct Conversation {
    wire: WireFormat,
    messages: Vec<Value>,
    pending: Vec<Value>,
    seen_ids: BTreeSet<String>,
}

impl Conversation {
    pub fn new(wire: WireFormat, task: &str, skill: Option<String>) -> Self {
        let mut messages = Vec::new();
        if let Some(body) = skill {
            messages.push(json!({"role":"user","content":body}));
        }
        messages.push(json!({"role":"user","content":task}));
        Self {
            wire,
            messages,
            pending: Vec::new(),
            seen_ids: BTreeSet::new(),
        }
    }

    pub fn request(&mut self) -> Value {
        if !self.pending.is_empty() {
            self.messages
                .push(json!({"role":"user","content":std::mem::take(&mut self.pending)}));
        }
        let tools = definitions(self.wire);
        match self.wire {
            WireFormat::OpenAiResponses => {
                json!({"input":self.messages,"tools":tools,"max_output_tokens":4096})
            }
            WireFormat::OpenAiChatCompletions => {
                json!({"messages":self.messages,"tools":tools,"max_completion_tokens":4096})
            }
            WireFormat::AnthropicMessages => {
                json!({"messages":self.messages,"tools":tools,"max_tokens":4096})
            }
        }
    }

    /// An empty valid call list denotes a wire-confirmed final text response.
    /// Decode all calls before dispatch, so a malformed item cannot authorize a partial batch.
    pub fn observe(
        &mut self,
        disposition: ResponseDisposition,
        output: Value,
    ) -> Result<Vec<Call>, &'static str> {
        let items = output.as_array().ok_or("provider_protocol")?;
        let mut calls = Vec::new();
        let final_text;
        match self.wire {
            WireFormat::OpenAiResponses => {
                if items.iter().any(|item| {
                    !matches!(
                        item["type"].as_str(),
                        Some("message" | "function_call" | "reasoning")
                    )
                }) {
                    return Err("provider_protocol");
                }
                final_text = items.iter().any(|item| {
                    item["type"] == "message"
                        && item["content"].as_array().is_some_and(|parts| {
                            parts.iter().any(|part| {
                                part["type"] == "output_text" && text_present(&part["text"])
                            })
                        })
                });
                for item in items.iter().filter(|item| item["type"] == "function_call") {
                    calls.push(call_from(
                        item,
                        "call_id",
                        encoded_arguments(&item["arguments"])?,
                    )?);
                }
                self.messages.extend(items.iter().cloned());
            }
            WireFormat::OpenAiChatCompletions => {
                let message = items
                    .first()
                    .and_then(|item| item.get("message"))
                    .ok_or("provider_protocol")?;
                if message["role"] != "assistant"
                    || message
                        .get("function_call")
                        .is_some_and(|old| !old.is_null())
                {
                    return Err("provider_protocol");
                }
                final_text = text_present(&message["content"]);
                if let Some(items) = message.get("tool_calls").filter(|value| !value.is_null()) {
                    for item in items.as_array().ok_or("provider_protocol")? {
                        if item["type"] != "function" {
                            return Err("provider_protocol");
                        }
                        let spec = &item["function"];
                        calls.push(build_call(
                            &item["id"],
                            &spec["name"],
                            encoded_arguments(&spec["arguments"])?,
                        )?);
                    }
                }
                self.messages.push(message.clone());
            }
            WireFormat::AnthropicMessages => {
                if items.iter().any(|item| {
                    !matches!(
                        item["type"].as_str(),
                        Some("text" | "tool_use" | "thinking" | "redacted_thinking")
                    )
                }) {
                    return Err("provider_protocol");
                }
                final_text = items
                    .iter()
                    .any(|item| item["type"] == "text" && text_present(&item["text"]));
                for item in items.iter().filter(|item| item["type"] == "tool_use") {
                    calls.push(call_from(item, "id", item["input"].clone())?);
                }
                self.messages
                    .push(json!({"role":"assistant","content":items}));
            }
        }
        let consistent = match disposition {
            ResponseDisposition::Final => calls.is_empty() && final_text,
            ResponseDisposition::Continue => !calls.is_empty(),
        };
        if calls.len() > MAX_CALLS_PER_REPLY
            || !consistent
            || calls
                .iter()
                .any(|call| !self.seen_ids.insert(call.id.clone()))
        {
            return Err("provider_protocol");
        }
        Ok(calls)
    }

    pub fn tool_result(&mut self, id: &str, content: String, refused: bool) {
        match self.wire {
            WireFormat::OpenAiResponses => self
                .messages
                .push(json!({"type":"function_call_output","call_id":id,"output":content})),
            WireFormat::OpenAiChatCompletions => self
                .messages
                .push(json!({"role":"tool","tool_call_id":id,"content":content})),
            WireFormat::AnthropicMessages => self.pending.push(
                json!({"type":"tool_result","tool_use_id":id,"content":content,"is_error":refused}),
            ),
        }
    }
}

fn text_present(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.trim().is_empty())
}

fn encoded_arguments(value: &Value) -> Result<Value, &'static str> {
    parse_unique(value.as_str().ok_or("provider_protocol")?.as_bytes()).ok_or("invalid_input")
}

fn call_from(item: &Value, id_key: &str, arguments: Value) -> Result<Call, &'static str> {
    build_call(&item[id_key], &item["name"], arguments)
}

fn build_call(id: &Value, name: &Value, arguments: Value) -> Result<Call, &'static str> {
    let id = id
        .as_str()
        .filter(|id| {
            !id.is_empty()
                && id.len() <= MAX_TOOL_ID
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
        })
        .ok_or("provider_protocol")?;
    let name = name.as_str().ok_or("provider_protocol")?;
    let object = arguments.as_object().ok_or("invalid_input")?;
    let text = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_str)
            .ok_or("invalid_input")
    };
    let path = text("path")?.to_owned();
    let (tool, fields) = match name {
        "read" => (Tool::Read, 1),
        "list" => (Tool::List, 1),
        "grep" => (
            Tool::Grep {
                needle: text("needle")?.to_owned(),
            },
            2,
        ),
        "write" => (
            Tool::Write {
                bytes: text("text")?.as_bytes().to_vec(),
            },
            2,
        ),
        "edit" => (
            Tool::Edit {
                old: text("old")?.to_owned(),
                new: text("new")?.to_owned(),
            },
            3,
        ),
        _ => return Err("missing_tool"),
    };
    if object.len() != fields {
        return Err("invalid_input");
    }
    Ok(Call {
        id: id.into(),
        path,
        tool,
    })
}

fn definitions(wire: WireFormat) -> Vec<Value> {
    [
        ("read", &["path"][..]), ("list", &["path"][..]),
        ("grep", &["path","needle"][..]), ("write", &["path","text"][..]),
        ("edit", &["path","old","new"][..]),
    ].into_iter().map(|(name,keys)| {
        let properties: serde_json::Map<String,Value> = keys.iter()
            .map(|key| (key.to_string(),json!({"type":"string"}))).collect();
        let schema = json!({"type":"object","properties":properties,"required":keys,"additionalProperties":false});
        match wire {
            WireFormat::OpenAiResponses => json!({"type":"function","name":name,"parameters":schema,"strict":true}),
            WireFormat::OpenAiChatCompletions => json!({"type":"function","function":{"name":name,"parameters":schema}}),
            WireFormat::AnthropicMessages => json!({"name":name,"input_schema":schema}),
        }
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_preserves_the_tool_id_for_the_continuation() {
        let mut chat = Conversation::new(WireFormat::OpenAiChatCompletions, "fixture", None);
        let calls = chat.observe(ResponseDisposition::Continue, json!([{"message":{
            "role":"assistant","content":null,"tool_calls":[{
                "id":"fixture-id","type":"function","function":{"name":"read","arguments":"{\"path\":\"ok.txt\"}"}
            }]
        }}])).unwrap();
        assert_eq!(calls[0].path, "ok.txt");
        chat.tool_result(&calls[0].id, "synthetic".into(), false);
        let request = chat.request();
        assert_eq!(request["messages"][2]["role"], "tool");
        assert_eq!(request["messages"][2]["tool_call_id"], "fixture-id");
    }

    #[test]
    fn messages_groups_tool_results_in_a_user_message() {
        let mut chat = Conversation::new(WireFormat::AnthropicMessages, "fixture", None);
        let calls = chat
            .observe(
                ResponseDisposition::Continue,
                json!([{
                    "type":"tool_use","id":"fixture-id","name":"read","input":{"path":"ok.txt"}
                }]),
            )
            .unwrap();
        chat.tool_result(&calls[0].id, "safe refusal".into(), true);
        let request = chat.request();
        assert_eq!(request["messages"][2]["role"], "user");
        assert_eq!(
            request["messages"][2]["content"][0]["tool_use_id"],
            "fixture-id"
        );
        assert_eq!(request["messages"][2]["content"][0]["is_error"], true);
    }

    #[test]
    fn responses_refuses_duplicate_or_unknown_tool_calls_before_dispatch() {
        let item = json!({"type":"function_call","call_id":"fixture","name":"read","arguments":"{\"path\":\"ok.txt\"}"});
        let mut first = Conversation::new(WireFormat::OpenAiResponses, "fixture", None);
        assert!(
            first
                .observe(ResponseDisposition::Continue, json!([item, item]))
                .is_err()
        );
        let mut second = Conversation::new(WireFormat::OpenAiResponses, "fixture", None);
        assert!(
            second
                .observe(
                    ResponseDisposition::Final,
                    json!([{"type":"unsupported_provider_tool"}])
                )
                .is_err()
        );
    }
}

#[cfg(test)]
mod disposition_controls {
    use super::*;

    #[test]
    fn continuation_requires_calls_even_when_the_provider_supplies_text() {
        for (wire, output) in [
            (
                WireFormat::OpenAiResponses,
                json!([{"type":"message","content":[{"type":"output_text","text":"working"}]}]),
            ),
            (
                WireFormat::OpenAiChatCompletions,
                json!([{"message":{"role":"assistant","content":"working"}}]),
            ),
            (
                WireFormat::AnthropicMessages,
                json!([{"type":"text","text":"working"}]),
            ),
        ] {
            let mut terminal = Conversation::new(wire, "fixture", None);
            assert!(
                terminal
                    .observe(ResponseDisposition::Final, output.clone())
                    .unwrap()
                    .is_empty()
            );
            let mut continuation = Conversation::new(wire, "fixture", None);
            assert!(matches!(
                continuation.observe(ResponseDisposition::Continue, output),
                Err("provider_protocol")
            ));
        }
    }
}
