// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use serde_json::{Value, json};

use crate::{
    HttpResponse, MAX_BODY_BYTES, ModelRequest, ModelResponse, Refusal, ResponseDisposition, Usage,
    WireFormat, catalogue::Slot, is_model_id,
};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub(crate) fn encode(request: ModelRequest<'_>) -> Result<Vec<u8>, Refusal> {
    if request.input.len() > MAX_BODY_BYTES {
        return Err(Refusal::InvalidInput);
    }
    let mut body: serde_json::Map<String, Value> =
        serde_json::from_slice(request.input).map_err(|_| Refusal::InvalidInput)?;
    let allowed: &[&str] = match request.wire {
        WireFormat::OpenAiResponses => &["input", "instructions", "max_output_tokens", "tools"],
        WireFormat::OpenAiChatCompletions => {
            &["messages", "max_completion_tokens", "max_tokens", "tools"]
        }
        WireFormat::AnthropicMessages => &["messages", "system", "max_tokens", "tools"],
    };
    if body.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(Refusal::InvalidInput);
    }

    let valid_input = match request.wire {
        WireFormat::OpenAiResponses => body.get("input").is_some_and(|input| {
            input.as_str().is_some_and(|text| !text.is_empty())
                || nonempty_array(Some(input)).is_some()
        }),
        _ => nonempty_array(body.get("messages")).is_some(),
    };
    if !valid_input {
        return Err(Refusal::InvalidInput);
    }
    if let Some(tools) = body.get("tools") {
        let tools = tools.as_array().ok_or(Refusal::InvalidInput)?;
        if tools.iter().any(|tool| !local_tool(request.wire, tool)) {
            return Err(Refusal::InvalidInput);
        }
    }

    body.insert("model".into(), json!(request.model));
    body.insert("stream".into(), json!(false));
    match request.wire {
        WireFormat::OpenAiResponses => {
            body.insert("store".into(), json!(false));
        }
        WireFormat::AnthropicMessages => {
            let max = body
                .get("max_tokens")
                .and_then(Value::as_u64)
                .filter(|limit| *limit != 0 && u32::try_from(*limit).is_ok())
                .ok_or(Refusal::InvalidInput)?;
            body.insert("max_tokens".into(), json!(max));
        }
        WireFormat::OpenAiChatCompletions => {}
    }
    let encoded = serde_json::to_vec(&body).map_err(|_| Refusal::InvalidInput)?;
    if encoded.len() > MAX_BODY_BYTES {
        return Err(Refusal::InvalidInput);
    }
    Ok(encoded)
}

fn local_tool(wire: WireFormat, tool: &Value) -> bool {
    let Some(object) = tool.as_object() else {
        return false;
    };
    let kind = object.get("type").and_then(Value::as_str);
    match wire {
        WireFormat::OpenAiResponses => {
            kind == Some("function") && object.get("name").is_some_and(Value::is_string)
        }
        WireFormat::OpenAiChatCompletions => {
            kind == Some("function") && tool.pointer("/function/name").is_some_and(Value::is_string)
        }
        WireFormat::AnthropicMessages => {
            (object.get("type").is_none() || kind == Some("custom"))
                && object.get("name").is_some_and(Value::is_string)
                && object.get("input_schema").is_some_and(Value::is_object)
        }
    }
}

pub(crate) fn decode(
    response: HttpResponse,
    slot: &Slot,
    credential: Option<&str>,
) -> Result<ModelResponse, Refusal> {
    match response.status {
        200..=299 => {}
        401 | 403 => return Err(Refusal::ProviderAuth),
        429 => return Err(Refusal::RateLimited),
        402 => return Err(Refusal::Exhausted),
        // A server error status alone cannot verify the outcome of the POST.
        500..=599 => return Err(Refusal::TransportUncertain),
        404 => return Err(Refusal::Unavailable),
        _ => return Err(Refusal::Protocol),
    }
    if response.body.len() > MAX_BODY_BYTES {
        return Err(Refusal::Protocol);
    }
    let mut body = nuvo_secrets::parse_unique_json(&response.body).ok_or(Refusal::Protocol)?;
    if body.get("error").is_some_and(|error| !error.is_null()) {
        return Err(Refusal::Protocol);
    }
    let served_model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| is_model_id(model))
        .filter(|model| credential.is_none_or(|value| !model.contains(value)))
        .ok_or(Refusal::UnrecordableServedModel)?
        .to_owned();

    use ResponseDisposition::{Continue, Final};
    let (output_key, input_key, count_key, disposition) = match slot.wire {
        WireFormat::OpenAiResponses => {
            match body.get("status").and_then(Value::as_str) {
                Some("completed") => {}
                Some("incomplete") => {
                    return Err(
                        match body
                            .pointer("/incomplete_details/reason")
                            .and_then(Value::as_str)
                        {
                            Some("max_output_tokens") => Refusal::Exhausted,
                            _ => Refusal::Protocol,
                        },
                    );
                }
                _ => return Err(Refusal::Protocol),
            }
            let output = nonempty_array(body.get("output")).ok_or(Refusal::Protocol)?;
            let disposition = if output.iter().any(|item| item["type"] == "function_call") {
                Continue
            } else {
                Final
            };
            ("output", "input_tokens", "output_tokens", disposition)
        }
        WireFormat::OpenAiChatCompletions => {
            let choices = nonempty_array(body.get("choices")).ok_or(Refusal::Protocol)?;
            if choices.len() != 1 || !choices[0].get("message").is_some_and(Value::is_object) {
                return Err(Refusal::Protocol);
            }
            let disposition = match choices[0].get("finish_reason").and_then(Value::as_str) {
                Some("stop") => Final,
                Some("tool_calls") => Continue,
                Some("length") => return Err(Refusal::Exhausted),
                _ => return Err(Refusal::Protocol),
            };
            ("choices", "prompt_tokens", "completion_tokens", disposition)
        }
        WireFormat::AnthropicMessages => {
            let disposition = match body.get("stop_reason").and_then(Value::as_str) {
                Some("end_turn" | "stop_sequence") => Final,
                Some("tool_use") => Continue,
                Some("max_tokens" | "model_context_window_exceeded") => {
                    return Err(Refusal::Exhausted);
                }
                _ => return Err(Refusal::Protocol),
            };
            ("content", "input_tokens", "output_tokens", disposition)
        }
    };
    nonempty_array(body.get(output_key)).ok_or(Refusal::Protocol)?;
    let usage = body.get("usage").ok_or(Refusal::Protocol)?;
    let mut input_tokens = count(usage, input_key)?;
    if slot.wire == WireFormat::AnthropicMessages {
        for key in ["cache_read_input_tokens", "cache_creation_input_tokens"] {
            if usage.get(key).is_some_and(|value| !value.is_null()) {
                input_tokens = input_tokens
                    .checked_add(count(usage, key)?)
                    .filter(|total| *total <= MAX_SAFE_INTEGER)
                    .ok_or(Refusal::Protocol)?;
            }
        }
    }
    let usage = Usage {
        input_tokens,
        output_tokens: count(usage, count_key)?,
    };
    Ok(ModelResponse {
        wire: slot.wire,
        provider: slot.provider.clone(),
        served_model,
        usage,
        disposition,
        output: body[output_key].take(),
    })
}

fn nonempty_array(value: Option<&Value>) -> Option<&Vec<Value>> {
    value?.as_array().filter(|items| !items.is_empty())
}

fn count(usage: &Value, key: &str) -> Result<u64, Refusal> {
    usage
        .get(key)
        .and_then(Value::as_u64)
        .filter(|value| *value <= MAX_SAFE_INTEGER)
        .ok_or(Refusal::Protocol)
}
