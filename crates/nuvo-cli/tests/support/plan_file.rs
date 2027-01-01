// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The file of a ChatGPT sign-in at a stand-in, as an app hands over its folder.

use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

/// `address` is the one of the made-up models. `lives` in seconds.
pub fn sign_in(data_home: &Path, address: &str, lives: i64) {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let folder = data_home.join("nuvo");
    fs::create_dir_all(&folder).unwrap();
    let record = json!({
        "issuer": address.strip_suffix("/v1").unwrap(), "client_id": "oaiapp_invented",
        "subject": "user-invented", "email": "person@example.com",
        "scopes": ["openid", "chatgpt.tokens.use.direct"],
        "access_token": "first-access-of-the-plan", "refresh_token": "first-refresh-of-the-plan",
        "expires_at": now.as_secs().saturating_add_signed(lives),
    });
    let file = folder.join("credentials-chatgpt.json");
    fs::write(&file, record.to_string()).unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
}

/// Without this word of the environment only OpenAI itself gets a token.
pub fn stand_in(address: &str) -> (&'static str, &str) {
    let issuer = address.strip_suffix("/v1").unwrap_or(address);
    ("NUVO_PLAN_STAND_IN", issuer)
}

pub fn kept(data_home: &Path) -> Value {
    let text = fs::read(data_home.join("nuvo/credentials-chatgpt.json")).unwrap();
    serde_json::from_slice(&text).unwrap()
}

pub fn new_tokens() -> Value {
    json!({"access_token": "second-access-of-the-plan",
        "refresh_token": "second-refresh-of-the-plan", "expires_in": 3600})
}

/// This door names the group of a tool with every call.
pub fn call(name: &str, arguments: &Value) -> Vec<Value> {
    let call = json!({"type": "function_call", "call_id": "c1", "namespace": "nuvo",
        "name": name, "arguments": arguments.to_string()});
    vec![
        json!({"type": "response.output_item.added", "output_index": 0, "item": call}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": call}),
        completed(),
    ]
}

pub fn text(words: &str) -> Vec<Value> {
    vec![
        json!({"type": "response.output_text.delta", "delta": words}),
        completed(),
    ]
}

fn completed() -> Value {
    json!({"type": "response.completed", "response": {"model": "gpt-6.2-sol",
        "usage": {"input_tokens": 10, "output_tokens": 2}}})
}

/// What OpenAI takes at this door, whatever part of NUVO asks.
pub fn fits(body: &Value) {
    for name in [
        "max_output_tokens",
        "metadata",
        "previous_response_id",
        "prompt_cache_retention",
        "safety_identifier",
        "temperature",
        "truncation",
        "user",
    ] {
        assert!(body.get(name).is_none(), "{name}: {body}");
    }
    assert_eq!(
        (&body["store"], &body["stream"]),
        (&json!(false), &json!(true))
    );
    for item in body["input"].as_array().unwrap() {
        assert_ne!(item["role"], "system", "{item}");
        if item["type"] == "function_call" {
            assert_eq!(item["namespace"], "nuvo", "{item}");
        }
    }
    for group in body
        .get("tools")
        .map(|tools| tools.as_array().unwrap())
        .into_iter()
        .flatten()
    {
        assert_eq!(
            (&group["type"], &group["name"]),
            (&json!("namespace"), &json!("nuvo"))
        );
    }
}
