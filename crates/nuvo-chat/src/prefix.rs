// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The part of each request a provider can reuse from the one before.

use serde_json::{Value, json};

use crate::{
    agent::Chat,
    config::{Config, Format, Provider},
    options::Accounts,
    store::{Call, Item, Reasoning, Store},
};

fn provider(form: &str) -> Provider {
    Provider::new(
        Some("https://example.invalid/v1".into()),
        None,
        Some(form.into()),
        Some("first-model".into()),
        Some("low".into()),
    )
    .unwrap()
}

fn config(home: &std::path::Path) -> Config {
    Config {
        accounts: Accounts::for_host(),
        home: home.join("state"),
        emx_file: None,
        cortex: None,
    }
}

fn call_answer(provider: &Provider) -> Item {
    let call = Call {
        id: "call1".into(),
        name: "read".into(),
        arguments: json!({"path":"sample.txt"}).to_string(),
    };
    let items = match provider.format {
        Format::ChatCompletions => vec![json!({"reasoning_content":"A thought."})],
        Format::Responses => vec![
            json!({"type":"reasoning","id":"thought","encrypted_content":"sealed"}),
            json!({"call":0}),
        ],
        Format::Messages => vec![
            json!({"type":"thinking","thinking":"A thought.","signature":"signed"}),
            json!({"type":"tool_use","id":"call1","name":"read","input":{"path":"sample.txt"}}),
        ],
    };
    Item::Assistant {
        text: String::new(),
        calls: vec![call],
        reasoning: Some(Reasoning {
            place: provider.place(),
            model: provider.model.clone(),
            items,
            messages_prefix: None,
            claude: false,
        }),
    }
}

fn answer(text: &str) -> Item {
    Item::Assistant {
        text: text.into(),
        calls: vec![],
        reasoning: None,
    }
}

// Cache marks may move. A provider also leaves its own thoughts out when the model changes;
// compare the remaining messages, including all words, calls and results, byte for byte.
fn clean(history: &mut Value, form: Format, switched: bool) {
    let items = history.as_array_mut().unwrap();
    if switched && form == Format::Responses {
        items.retain(|item| item["type"] != "reasoning");
    }
    for item in items {
        if let Some(object) = item.as_object_mut() {
            object.remove("cache_control");
            if switched
                && form == Format::ChatCompletions
                && object.get("role") == Some(&json!("assistant"))
            {
                for name in ["reasoning_content", "reasoning_details", "reasoning"] {
                    object.remove(name);
                }
            }
        }
        if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
            if switched {
                blocks.retain(|block| {
                    !matches!(
                        block["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    )
                });
            }
            for block in blocks {
                if let Some(object) = block.as_object_mut() {
                    object.remove("cache_control");
                }
            }
        }
    }
}

fn beginning(before: &Value, after: &Value, form: Format) {
    let (system, history) = match form {
        Format::ChatCompletions => (None, "messages"),
        Format::Responses => (Some("instructions"), "input"),
        Format::Messages => (Some("system"), "messages"),
    };
    assert_eq!(before["tools"].to_string(), after["tools"].to_string());
    assert!(
        before["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    );
    if let Some(system) = system {
        assert_eq!(before[system].to_string(), after[system].to_string());
    } else {
        assert_eq!(before[history][0]["role"], "system");
        assert_eq!(
            before[history][0].to_string(),
            after[history][0].to_string()
        );
    }
    history_prefix(before, after, form);
}

fn history_prefix(before: &Value, after: &Value, form: Format) {
    let history = if form == Format::Responses {
        "input"
    } else {
        "messages"
    };
    let mut old = before[history].clone();
    let mut new = after[history].clone();
    let switched = before["model"] != after["model"];
    clean(&mut old, form, switched);
    clean(&mut new, form, switched);
    let old = old.as_array().unwrap();
    let new = new.as_array().unwrap();
    // Completions puts the separately checked system text inside its messages.
    let skip = usize::from(form == Format::ChatCompletions);
    let old = &old[skip..];
    let new = &new[skip..];
    assert!(new.len() >= old.len());
    for (left, right) in old.iter().zip(new) {
        assert_eq!(left.to_string(), right.to_string());
    }
}

fn turns(chat: &mut Chat, provider: &mut Provider, switch_model: bool) -> Vec<Value> {
    chat.items.push(Item::user("Read the sample.".into()));
    let mut requests = vec![chat.prefix_request(provider)];
    chat.items.extend([
        call_answer(provider),
        Item::Result {
            id: "call1".into(),
            text: "Sample result.".into(),
            ok: true,
            picture: None,
        },
        Item::Note {
            text: "[From NUVO, not the user] Continue.".into(),
            declined: None,
        },
    ]);
    requests.push(chat.prefix_request(provider));
    provider.effort = Some("high".into());
    chat.items
        .extend([answer("Done."), Item::user("What next?".into())]);
    requests.push(chat.prefix_request(provider));
    chat.items
        .extend([answer("Nothing else."), Item::user("Check again.".into())]);
    requests.push(chat.prefix_request(provider));
    if switch_model {
        provider.model = "second-model".into();
    }
    chat.items
        .extend([answer("Checked."), Item::user("Finish.".into())]);
    requests.push(chat.prefix_request(provider));
    requests
}

fn exercise(form: &str, switch_model: bool) {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path());
    let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
    let mut provider = provider(form);
    let requests = turns(&mut chat, &mut provider, switch_model);
    if switch_model {
        assert_ne!(requests[0]["model"], requests[4]["model"]);
    }
    let effort = match provider.format {
        Format::ChatCompletions => "reasoning_effort",
        Format::Responses => "reasoning",
        Format::Messages => "output_config",
    };
    assert_ne!(requests[0][effort], requests[2][effort]);
    for pair in requests.windows(2) {
        beginning(&pair[0], &pair[1], provider.format);
    }
}

#[test]
fn the_beginning_stays_the_same_across_turns_and_effort_changes() {
    for form in ["chat_completions", "responses", "messages"] {
        exercise(form, false);
    }
}

#[test]
fn the_history_stays_the_same_when_the_model_changes_except_its_thoughts() {
    for form in ["chat_completions", "responses", "messages"] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        let mut provider = provider(form);
        let requests = turns(&mut chat, &mut provider, true);
        assert_ne!(requests[3]["model"], requests[4]["model"]);
        let thought = match provider.format {
            Format::ChatCompletions => "\"reasoning_content\":",
            Format::Responses => "\"type\":\"reasoning\"",
            Format::Messages => "\"type\":\"thinking\"",
        };
        assert!(requests[3].to_string().contains(thought));
        assert!(!requests[4].to_string().contains(thought));
        history_prefix(&requests[3], &requests[4], provider.format);
    }
}

#[test]
fn a_loaded_chat_goes_on_with_the_same_beginning() {
    for form in ["chat_completions", "responses", "messages"] {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let folder = dir.path().canonicalize().unwrap();
        let (mut chat, _) = Chat::open(&config, folder.clone(), None).unwrap();
        let mut provider = provider(form);
        let requests = turns(&mut chat, &mut provider, true);
        let id = chat.id.clone();
        Store::open(&config.home, &id)
            .unwrap()
            .append_all(&chat.items)
            .unwrap();
        drop(chat);
        let (mut loaded, _) = Chat::open(&config, folder, Some(&id)).unwrap();
        loaded
            .items
            .extend([answer("Finished."), Item::user("One more.".into())]);
        let next = loaded.prefix_request(&provider);
        beginning(requests.last().unwrap(), &next, provider.format);
    }
}
