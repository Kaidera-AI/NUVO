// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Agent Client Protocol, version 1.

use std::{
    collections::HashMap,
    io::{BufRead, Write},
    path::PathBuf,
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

use serde_json::{Value, json};

use crate::{
    agent::{Chat, Steering},
    client::{Client, lock},
    config::Config,
    model::Access,
    options::{Registry, Selection},
    store::{Item, Store},
    tools::describe,
};

struct Open {
    id: String,
    chat: Mutex<Chat>,
    selection: Mutex<Option<Selection>>,
    cancel: AtomicBool,
    steering: Steering,
}

impl Open {
    /// Change the model or effort for the next message, and remember it.
    fn choose(
        &self,
        config: &Config,
        catalog: &Registry,
        next: impl FnOnce(Option<&Selection>) -> Result<Selection, String>,
    ) -> Result<(String, Value), String> {
        let mut selection = lock(&self.selection);
        let next = next(selection.as_ref())?;
        Store::open(&config.home, &self.id)?.remember("model", &next)?;
        let result = (catalog.describe(&next), catalog.options(Some(&next)));
        *selection = Some(next);
        Ok(result)
    }
}

/// Serve one host until it closes the pipe, then stop every chat.
pub fn serve(config: Config, input: impl BufRead, output: Box<dyn Write + Send>) {
    let client = Arc::new(Client::new(output));
    let mut chats: HashMap<String, Arc<Open>> = HashMap::new();
    let mut turns: Vec<JoinHandle<()>> = Vec::new();
    for line in input.lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        turns.retain(|turn| !turn.is_finished());
        let params = &message["params"];
        let chat = || {
            let id = params["sessionId"].as_str()?;
            chats.get(id).cloned()
        };
        let (method, id) = (message["method"].as_str(), message.get("id"));
        let (method, id) = match (method, id) {
            (Some(method), Some(id)) => (method, id),
            (Some("session/cancel"), None) => {
                if let Some(open) = chat() {
                    open.cancel.store(true, Ordering::Relaxed);
                }
                continue;
            }
            (None, Some(id)) => {
                if let Some(id) = id.as_u64() {
                    client.answered(id, message);
                }
                continue;
            }
            _ => continue,
        };
        match method {
            "initialize" => client.reply(id, Ok(initialize())),
            "_kaidera/providers/set" | "_kaidera/providers/disable" => {
                let mut accounts = config.accounts.read();
                let result = if method == "_kaidera/providers/set" {
                    accounts.set(params)
                } else {
                    accounts.disable(params)
                };
                if result.is_ok() {
                    for open in chats.values() {
                        let selection = lock(&open.selection);
                        let options = accounts.options(selection.as_ref());
                        client.update(&open.id, json!({"sessionUpdate": "config_option_update", "configOptions": options}));
                    }
                }
                client.reply(id, result);
            }
            "_kaidera/providers/list" => client.reply(id, Ok(config.accounts.read().list())),
            "session/new" | "session/load" | "session/resume" => {
                let saved = (method != "session/new")
                    .then(|| params["sessionId"].as_str().unwrap_or_default());
                // The same chat opened twice would write two histories.
                if let Some(old) = saved.and_then(|id| chats.remove(id)) {
                    old.cancel.store(true, Ordering::Relaxed);
                    drop(lock(&old.chat));
                }
                let folder = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
                let result = Chat::open(&config, folder, saved).and_then(|(chat, worker)| {
                    let store = Store::open(&config.home, &chat.id)?;
                    let registry = config.accounts.read();
                    let choice = store
                        .remembered("model")
                        .map_or_else(|| initial_selection(&registry, chat.items.is_empty()), Some);
                    if let Some(selection) = &choice {
                        store.remember("model", selection)?;
                    }
                    let options = registry.options(choice.as_ref());
                    Ok((chat, worker, choice, options))
                });
                client.reply_open(id, method, result, &mut chats);
            }
            "session/set_config_option" => {
                let result = chat()
                    .ok_or_else(|| "NUVO has no open chat with that ID.".into())
                    .and_then(|open| {
                        let id = params["configId"].as_str().unwrap_or_default();
                        let value = params["value"].as_str().unwrap_or_default();
                        let catalog = config.accounts.read();
                        open.choose(&config, &catalog, |current| {
                            catalog.select(current, id, value)
                        })
                    });
                client.reply(
                    id,
                    result.map(|(_, options)| json!({"configOptions": options})),
                );
            }
            "session/prompt" => {
                let Some(open) = chat() else {
                    client.reply(id, Err("NUVO has no open chat with that ID.".into()));
                    continue;
                };
                let text = config.accounts.redact(prompt_text(&params["prompt"]));
                if let Some(words) = model_command(&text) {
                    let catalog = config.accounts.read();
                    let chosen = open.choose(&config, &catalog, |now| catalog.command(now, words));
                    let said = chosen.map(|(said, options)| {
                        let update = "config_option_update";
                        client.update(
                            &open.id,
                            json!({"sessionUpdate": update, "configOptions": options}),
                        );
                        said
                    });
                    let said = said.unwrap_or_else(|why| why);
                    client.text(&open.id, "agent_message_chunk", &said);
                    client.reply(id, Ok(json!({"stopReason": "end_turn"})));
                    continue;
                }
                // Only a free chat clears an earlier stop.
                let empty = match open.chat.try_lock() {
                    Ok(chat) => chat.items.is_empty(),
                    Err(TryLockError::Poisoned(error)) => error.into_inner().items.is_empty(),
                    Err(TryLockError::WouldBlock) => {
                        client.reply(id, Err("NUVO is still answering in this chat.".into()));
                        continue;
                    }
                };
                open.cancel.store(false, Ordering::Relaxed);
                let selection = {
                    let mut selection = lock(&open.selection);
                    if selection.is_none() {
                        *selection = initial_selection(&config.accounts.read(), empty);
                        if let Some(initial) = selection.as_ref()
                            && let Err(why) = Store::open(&config.home, &open.id)
                                .and_then(|store| store.remember("model", initial))
                        {
                            *selection = None;
                            client.reply(id, Err(why));
                            continue;
                        }
                    }
                    selection.clone()
                };
                let config = config.clone();
                let client = Arc::clone(&client);
                let id = id.clone();
                let (ready, started) = std::sync::mpsc::channel();
                turns.push(std::thread::spawn(move || {
                    let mut chat = lock(&open.chat);
                    let taken = chat.take(text, &open.steering);
                    let _ = ready.send(());
                    if let Err(why) = taken {
                        drop(chat);
                        client.reply(&id, Err(why));
                        return;
                    }
                    let access = Access {
                        accounts: &config.accounts,
                        selection: selection.as_ref(),
                        order: None,
                    };
                    let ended = chat.answer(
                        &config,
                        &client,
                        &open.cancel,
                        &open.steering,
                        &access,
                    );
                    drop(chat);
                    client.reply_prompt(
                        &id,
                        ended.map(|ended| {
                            let (input, output) = (ended.usage.input, ended.usage.output);
                            let mut result = json!({"stopReason": ended.reason, "usage": {
                                "totalTokens": ended.usage.total(),
                                "inputTokens": input,
                                "outputTokens": output,
                                "cachedReadTokens": ended.usage.cached_read,
                            }});
                            if let Some(model) = ended.model {
                                result["_meta"] = json!({"kaidera": model});
                            }
                            result
                        }),
                    );
                }));
                let _ = started.recv();
            }
            "_session/steering" => {
                let text = config.accounts.redact(prompt_text(&params["prompt"]));
                let outcome = if text.trim().is_empty() {
                    "failed"
                } else {
                    match chat().map(|open| open.steering.inject(text)) {
                        Some(Ok(true)) => "injected",
                        Some(Err(_)) => "failed",
                        Some(Ok(false)) | None => "promptRequired",
                    }
                };
                client.reply(id, Ok(json!({"outcome": outcome})));
            }
            "session/close" => {
                if let Some(open) = params["sessionId"].as_str().and_then(|id| chats.remove(id)) {
                    open.cancel.store(true, Ordering::Relaxed);
                }
                client.reply(id, Ok(json!({})));
            }
            _ => client.unknown_method(id),
        }
    }
    for open in chats.values() {
        open.cancel.store(true, Ordering::Relaxed);
    }
    for turn in turns {
        let _ = turn.join();
    }
}

fn initial_selection(registry: &Registry, empty: bool) -> Option<Selection> {
    if empty || registry.legacy() {
        registry.initial()
    } else {
        None
    }
}

type Opened = (Chat, Option<String>, Option<Selection>, Value);

impl Client {
    fn reply_open(
        &self,
        id: &Value,
        method: &str,
        opened: Result<Opened, String>,
        chats: &mut HashMap<String, Arc<Open>>,
    ) {
        let (chat, worker, selection, options) = match opened {
            Ok(opened) => opened,
            Err(why) => return self.reply(id, Err(why)),
        };
        if method == "session/load" {
            self.replay(&chat);
        }
        let session = chat.id.clone();
        let meta = json!({"nuvo": {"cortexWorker": worker}});
        let result = if method == "session/new" {
            json!({"sessionId": session, "configOptions": options, "_meta": meta})
        } else {
            json!({"configOptions": options, "_meta": meta})
        };
        let open = Open {
            id: session.clone(),
            steering: chat.steering(),
            chat: Mutex::new(chat),
            selection: Mutex::new(selection),
            cancel: AtomicBool::new(false),
        };
        chats.insert(session, Arc::new(open));
        self.reply(id, Ok(result));
    }

    fn replay(&self, chat: &Chat) {
        for item in &chat.items {
            match item {
                Item::User { text } => self.text(&chat.id, "user_message_chunk", text),
                Item::Note { .. } | Item::Compaction { .. } => {}
                Item::Assistant { text, calls, .. } => {
                    if !text.is_empty() {
                        self.text(&chat.id, "agent_message_chunk", text);
                    }
                    for call in calls {
                        let input = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
                        let (kind, title) = describe(&call.name, &input);
                        self.update(
                            &chat.id,
                            json!({
                                "sessionUpdate": "tool_call",
                                "toolCallId": call.id,
                                "title": title,
                                "name": call.name,
                                "kind": kind,
                                "status": "pending",
                                "rawInput": input,
                            }),
                        );
                    }
                }
                Item::Result { id, text, ok } => self.update(
                    &chat.id,
                    json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": id,
                        "status": if *ok { "completed" } else { "failed" },
                        "content": [{"type": "content", "content": {"type": "text", "text": text}}],
                    }),
                ),
            }
        }
    }
}

/// `/model`, with or without words after it.
fn model_command(text: &str) -> Option<&str> {
    let words = text.trim().strip_prefix("/model")?;
    (words.is_empty() || words.starts_with(char::is_whitespace)).then_some(words)
}

fn initialize() -> Value {
    json!({
        "protocolVersion": 1,
        "_meta": {"steering": {"supported": true}},
        "agentCapabilities": {
            "_meta": {"kaidera": {"providers": {"version": 1}}},
            "loadSession": true,
            "promptCapabilities": {"embeddedContext": true},
            "sessionCapabilities": {"resume": {}, "close": {}},
        },
        "authMethods": [],
        "agentInfo": {"name": "nuvo", "title": "NUVO", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn prompt_text(blocks: &Value) -> String {
    let mut parts = Vec::new();
    for block in blocks.as_array().into_iter().flatten() {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        parts.push(match block["type"].as_str() {
            Some("text") => text(&block["text"]),
            Some("resource_link") => format!("[File: {}]", text(&block["uri"])),
            Some("resource") => {
                let resource = &block["resource"];
                let (uri, body) = (text(&resource["uri"]), text(&resource["text"]));
                format!("<file uri=\"{uri}\">\n{body}\n</file>")
            }
            Some(other) => format!("[NUVO cannot read {other} yet]"),
            None => continue,
        });
    }
    parts.join("\n")
}
