// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Agent Client Protocol, version 1.

use std::{
    borrow::Cow,
    collections::HashMap,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, TryLockError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::JoinHandle,
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    agent::{Chat, Ended, NOTHING_TO_SHORTEN, Steering, filtered},
    app_words, auto,
    client::{Allowance, Client, lock, tool_content},
    config::{Config, fusion_way},
    council::wire,
    fault,
    fusion::{self, Pair, Way, partner::Partner, steps::Steps},
    host::Host,
    left::Background,
    model::{Access, Gate, RequestError},
    options::{Accounts, Registry, SAME_MODELS, Selection},
    pictures::{self, Part, Picture},
    review,
    sandbox::{LOOK, OrderSecrets, Unsaved},
    store::{Allowed, Item, Store},
    tools::{own_form, step},
};

type Chats = Mutex<HashMap<String, Arc<Open>>>;

struct Open {
    id: String,
    chat: Mutex<Chat>,
    selection: Mutex<Option<Selection>>,
    partner_model: Mutex<Option<String>>,
    partner: Mutex<Option<Partner>>,
    store: Store,
    private: Unsaved,
    cancel: AtomicBool,
    steering: Steering,
    background: Arc<Background>,
}

impl Open {
    fn stop(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Change the model or effort for the next message, and remember it.
    fn choose(
        &self,
        catalog: &Registry,
        next: impl FnOnce(Option<&Selection>) -> Result<Selection, String>,
    ) -> Result<String, String> {
        let mut selection = lock(&self.selection);
        let next = next(selection.as_ref())?;
        self.store.remember("model", &next)?;
        let result = catalog.describe(&next);
        *selection = Some(next);
        Ok(result)
    }

    fn choose_partner(&self, catalog: &Registry, value: &str) -> Result<(), String> {
        let model = match value {
            "none" => None,
            value => Some(
                catalog
                    .partner(value)
                    .ok_or("Choose a partner from the chat's model list.")?
                    .model,
            ),
        };
        if *lock(&self.partner_model) == model {
            return Ok(());
        }
        if model.is_some() && lock(&self.selection).is_none() {
            // An empty chat can be reopened once it has a model file.
            self.store.remember("model", &Option::<Selection>::None)?;
        }
        self.store.remember("partner", &model)?;
        *lock(&self.partner_model) = model;
        Ok(())
    }

    fn options(&self, catalog: &Registry, client: &Client) -> Value {
        let selection = lock(&self.selection);
        let partner = lock(&self.partner_model);
        chat_options(catalog, client, selection.as_ref(), partner.as_deref())
    }
}

fn chat_options(
    catalog: &Registry,
    client: &Client,
    selection: Option<&Selection>,
    partner: Option<&str>,
) -> Value {
    if client.shows_partner() {
        catalog.chat_options(selection, Some(partner.unwrap_or("none")))
    } else {
        catalog.options(selection)
    }
}

/// Serve one host until it closes the pipe, then stop every chat.
pub fn serve(config: Config, input: impl BufRead, output: Box<dyn Write + Send>) {
    let client = Arc::new(Client::new(output).in_host(Host::of_environment()));
    let chats = Chats::default();
    let councils = wire::Sessions::default();
    let (queue, messages) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| work(&config, &client, &chats, &councils, scope, messages));
        // A Stop and an answer of the person never wait for the work before them, such as the
        // opening of another chat.
        for line in input.lines() {
            let Ok(line) = line else { break };
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            match (message["method"].as_str(), message["id"].as_u64()) {
                (Some("session/cancel"), _) => {
                    councils.cancel(&message["params"]);
                    if let Some(open) = named(&chats, &message["params"]) {
                        open.stop();
                    }
                }
                (None, Some(id)) => {
                    client.answered(id, message);
                    continue;
                }
                _ => {}
            }
            if queue.send(message).is_err() {
                break;
            }
        }
        councils.shutdown();
        drop(queue);
        stop_all(&chats);
    });
    councils.join();
    crate::chatgpt::finish_renewals();
}

fn named(chats: &Chats, params: &Value) -> Option<Arc<Open>> {
    lock(chats).get(params["sessionId"].as_str()?).cloned()
}

fn stop_all(chats: &Chats) {
    for open in lock(chats).values() {
        open.stop();
    }
}

/// Everything the host asks for, one after the other. Each answer has a thread of its own.
fn work<'scope>(
    config: &'scope Config,
    client: &'scope Arc<Client>,
    chats: &Chats,
    councils: &'scope wire::Sessions,
    scope: &'scope std::thread::Scope<'scope, '_>,
    messages: Receiver<Value>,
) {
    let mut turns: Vec<JoinHandle<()>> = Vec::new();
    for message in messages {
        turns.retain(|turn| !turn.is_finished());
        if councils.dispatch(config, client, scope, &message) {
            continue;
        }
        let params = &message["params"];
        let chat = || named(chats, params);
        let (method, id) = match (message["method"].as_str(), message.get("id")) {
            (Some(method), Some(id)) => (method, id),
            // Once more in its place: a message before it may have started since.
            (Some("session/cancel"), None) => {
                if let Some(open) = chat() {
                    open.stop();
                }
                continue;
            }
            _ => continue,
        };
        match method {
            "initialize" => {
                client.meet(params);
                client.reply(id, Ok(wire::initialize(client, initialize())));
            }
            "_kaidera/providers/set" | "_kaidera/providers/disable" => {
                let mut accounts = config.accounts.read();
                let result = if method == "_kaidera/providers/set" {
                    accounts.set(params)
                } else {
                    accounts.disable(params)
                };
                if result.is_ok() {
                    let open: Vec<_> = lock(chats).values().cloned().collect();
                    for open in open {
                        let options = open.options(&accounts, client);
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
                let old = saved.and_then(|id| lock(chats).remove(id));
                if let Some(old) = old {
                    old.stop();
                    drop(lock(&old.chat));
                }
                let folder = PathBuf::from(params["cwd"].as_str().unwrap_or_default());
                client.opened(&folder);
                let result = Chat::open(config, folder, saved).and_then(|(mut chat, worker)| {
                    let mut instructions = params.clone();
                    if let Some(text) = params["_meta"][app_words::META].as_str() {
                        instructions["_meta"][app_words::META] =
                            json!(config.accounts.redact(text.to_owned()));
                    }
                    chat.app_words = config.accounts.redact(app_words::told(&instructions));
                    let store = Store::open(&config.home, &chat.id)?;
                    let registry = config.accounts.read();
                    let mut choice = store.remembered("model");
                    if choice.is_none() {
                        choice = initial_selection(&registry, chat.items.is_empty());
                        if let Some(selection) = &choice {
                            store.remember("model", selection)?;
                        }
                    }
                    let partner: Option<String> = if client.shows_partner() {
                        store.remembered("partner")
                    } else {
                        None
                    };
                    let options =
                        chat_options(&registry, client, choice.as_ref(), partner.as_deref());
                    drop(registry);
                    chat.tools.messages = client.takes_messages();
                    let skipped = chat.mcp_servers(config, &params["mcpServers"]);
                    Ok((chat, worker, choice, partner, options, store, skipped))
                });
                client.reply_open(id, method, result, chats, config);
            }
            "session/set_config_option" => {
                let result = chat()
                    .ok_or_else(|| "NUVO has no open chat with that ID.".into())
                    .and_then(|open| {
                        let id = params["configId"].as_str().unwrap_or_default();
                        let value = params["value"].as_str().unwrap_or_default();
                        let catalog = config.accounts.read();
                        if id == "partner" && client.shows_partner() {
                            open.choose_partner(&catalog, value)?;
                        } else {
                            open.choose(&catalog, |current| catalog.select(current, id, value))?;
                        }
                        Ok(json!({"configOptions": open.options(&catalog, client)}))
                    });
                client.reply(id, result);
            }
            "_kaidera/fusion/exchange" => {
                let result = match chat().as_ref().map(|open| open.chat.try_lock()) {
                    None => Err("NUVO has no open chat with that ID.".into()),
                    Some(Err(TryLockError::WouldBlock)) => {
                        Err("NUVO is still answering in this chat.".into())
                    }
                    Some(Ok(mut chat)) => fusion::partner::exchange(&mut chat, config),
                    Some(Err(TryLockError::Poisoned(error))) => {
                        fusion::partner::exchange(&mut error.into_inner(), config)
                    }
                };
                client.reply(id, result);
            }
            "session/prompt" => {
                let Some(open) = chat() else {
                    client.reply(id, Err("NUVO has no open chat with that ID.".into()));
                    continue;
                };
                let prompt = match prompt_item(config, &params["prompt"]) {
                    Ok(prompt) => prompt,
                    Err(why) => {
                        client.reply(id, Err(why));
                        continue;
                    }
                };
                if let Item::User { text, parts } = &prompt
                    && parts.is_empty()
                    && let Some(words) = slash_words(text, "/rename")
                {
                    // Only the line itself: an attached file stands below it.
                    let name = crate::client::chat_name(words.lines().next().unwrap_or_default());
                    let said = if client.name_chat(&open.id, &name) {
                        format!("This chat is now called \"{name}\".")
                    } else {
                        "Type /rename and the new name of this chat.".into()
                    };
                    client.notice(&open.id, &said);
                    client.reply(id, Ok(json!({"stopReason": "end_turn"})));
                    continue;
                }
                if let Item::User { text, parts } = &prompt
                    && parts.is_empty()
                    && let Some(words) = slash_words(text, "/model")
                {
                    if let Ok(chat) = open.chat.try_lock()
                        && chat.items.is_empty()
                    {
                        // Nobody waits long here. The first message looks again.
                        let _ = private_files(&open, &chat, true, Duration::from_secs(2));
                        review::starting_commit(&open.store, chat.folder(), true);
                    }
                    let catalog = config.accounts.read();
                    let chosen = open.choose(&catalog, |now| catalog.command(now, words));
                    let said = chosen.inspect(|_| {
                        let options = open.options(&catalog, client);
                        client.update(
                            &open.id,
                            json!({"sessionUpdate": "config_option_update", "configOptions": options}),
                        );
                    });
                    let said = said.unwrap_or_else(|why| why);
                    client.text(&open.id, "agent_message_chunk", &said);
                    client.reply(id, Ok(json!({"stopReason": "end_turn"})));
                    continue;
                }
                let chat = match open.chat.try_lock() {
                    Ok(chat) => chat,
                    Err(TryLockError::Poisoned(error)) => error.into_inner(),
                    Err(TryLockError::WouldBlock) => {
                        client.reply(id, Err("NUVO is still answering in this chat.".into()));
                        continue;
                    }
                };
                if let Item::User { text, parts } = &prompt
                    && parts.is_empty()
                    && let Some(words) = slash_words(text, "/allowed")
                {
                    let said = allowed_command(config, chat.folder(), words);
                    client.notice(&open.id, &said.unwrap_or_else(std::convert::identity));
                    client.reply(id, Ok(json!({"stopReason": "end_turn"})));
                    continue;
                }
                let empty = chat.items.is_empty();
                drop(chat);
                let review = match &prompt {
                    Item::User { text, parts } if parts.is_empty() => review::command(text),
                    _ => None,
                }
                .map(str::to_owned);
                let compact = match &prompt {
                    Item::User { text, parts } if parts.is_empty() => slash_words(text, "/compact"),
                    _ => None,
                }
                .map(|wish| wish.trim().to_owned());
                let alone = review.is_some() || compact.is_some();
                // Only a free chat clears an earlier stop.
                open.cancel.store(false, Ordering::Relaxed);
                let (selection, mut partner, partner_gone) = {
                    let catalog = config.accounts.read();
                    let mut current = lock(&open.selection);
                    let selection = current
                        .clone()
                        .or_else(|| initial_selection(&catalog, empty));
                    let partner_id = lock(&open.partner_model);
                    let partner_id = partner_id
                        .as_deref()
                        .filter(|_| !alone && client.shows_partner());
                    let partner = partner_id.and_then(|id| catalog.partner(id));
                    if let Some((leader, partner)) = selection.as_ref().zip(partner.as_ref())
                        && let Some(message) = catalog.pair_conflict(leader, partner)
                    {
                        drop(catalog);
                        end_with_notice(client, &open.id, id, message);
                        continue;
                    }
                    if current.is_none() {
                        if let Some(initial) = &selection
                            && let Err(why) = open.store.remember("model", initial)
                        {
                            client.reply(id, Err(why));
                            continue;
                        }
                        current.clone_from(&selection);
                    }
                    let partner_gone = partner_id.is_some() && partner.is_none();
                    (selection, partner, partner_gone)
                };
                // In an app that offers no partner, the environment can name one, as for an order.
                let named = if partner.is_some() {
                    fusion_way().map(Some)
                } else if !alone && !client.shows_partner() && config.accounts.are_from_env() {
                    named_pair(config, selection.as_ref()).map(|pair| {
                        let pair = pair?;
                        partner = Some(pair.partner);
                        Some(pair.way)
                    })
                } else {
                    Ok(None)
                };
                let way = match named {
                    Ok(way) => way.unwrap_or(Way::Check),
                    Err(why) => {
                        end_with_notice(client, &open.id, id, &why);
                        continue;
                    }
                };
                let config = config.clone();
                let client = Arc::clone(client);
                let id = id.clone();
                let (ready, started) = std::sync::mpsc::channel();
                turns.push(std::thread::spawn(move || {
                    let mut chat = lock(&open.chat);
                    let _faults = fault::Turn { client: &client, session: &open.id, home: &config.home };
                    // Before another model reads anything of the project.
                    if let Some(full) = client.full_access() {
                        let folder = chat.folder();
                        crate::hidden::refresh(&config.accounts, full, folder, folder, "", true);
                    }
                    if let Some(requested) = review.as_deref() {
                        let _ = ready.send(());
                        let private = private_files(&open, &chat, empty, LOOK);
                        review::starting_commit(&open.store, chat.folder(), empty);
                        let reason = review::run(
                            &config,
                            &client,
                            &mut chat,
                            selection.as_ref(),
                            requested,
                            private,
                            &open.cancel,
                        );
                        drop(chat);
                        client.reply(&id, Ok(json!({"stopReason": reason})));
                        return;
                    }
                    let access = Access {
                        accounts: &config.accounts,
                        selection: selection.as_ref(),
                        host: Some((&client, &open.id)),
                        role: crate::model::Role::Worker,
                        gate: None,
                        step: "",
                    };
                    if let Some(wish) = compact {
                        let _ = ready.send(());
                        if chat.items.is_empty() {
                            // The next message may come as soon as the app has the answer.
                            drop(chat);
                            end_with_notice(&client, &open.id, &id, NOTHING_TO_SHORTEN);
                            return;
                        }
                        let model = match compact_model(&chat, selection.as_ref()) {
                            Ok(model) => model,
                            Err(why) => {
                                drop(chat);
                                end_with_notice(&client, &open.id, &id, why);
                                return;
                            }
                        };
                        let access = Access { selection: model.as_ref(), ..access };
                        let ended = chat.shorten(&config, &client, &open.cancel, &access, &wish);
                        drop(chat);
                        client.reply_prompt(&id, Ok(told(ended)));
                        return;
                    }
                    let allowance = TurnAllowance {
                        host: Allowance {
                            client: &client,
                            session: &open.id,
                            cancel: &open.cancel,
                        },
                        accounts: &config.accounts,
                        budget: Mutex::default(),
                    };
                    let resolved = if (partner.is_some() || partner_gone)
                        && selection.as_ref().is_some_and(|selection| selection.auto.is_some())
                    {
                        // Closing the chat must still stop a classification waiting on the app.
                        let _ = ready.send(());
                        let model = auto::resolve(
                            &Access { gate: Some(&allowance), ..access },
                            &open.store,
                            &open.selection,
                            Some(&prompt),
                            &open.cancel,
                        );
                        if let Some(message) = lock(&allowance.budget).take() {
                            drop(chat);
                            end_with_notice(&client, &open.id, &id, &message);
                            return;
                        }
                        if let (Ok(Some(leader)), Some(partner)) = (&model, &partner)
                            && config.accounts.read().same_model(leader, partner)
                        {
                            drop(chat);
                            end_with_notice(&client, &open.id, &id, SAME_MODELS);
                            return;
                        }
                        Some(model)
                    } else {
                        None
                    };
                    chat.background.look(&client, &open.id);
                    // A pair hands the feed to the other model as text only, so a steering picture is
                    // refused before it is saved and the host keeps it as its own prompt.
                    open.steering.set_text_only(partner.is_some());
                    let taken = chat.take(prompt, &open.steering);
                    if resolved.is_none() {
                        let _ = ready.send(());
                    }
                    if let Err(why) = taken {
                        open.steering.set_text_only(false);
                        drop(chat);
                        client.reply(&id, Err(why));
                        return;
                    }
                    let private = private_files(&open, &chat, empty, LOOK);
                    if empty {
                        review::starting_commit(&open.store, chat.folder(), true);
                    }
                    let private = private.map_err(|why| {
                        if partner.take().is_some() && !open.cancel.load(Ordering::Relaxed) {
                            client.notice(&open.id, &format!("{why} The leading model answers alone.\n"));
                        }
                    });
                    chat.private = private.ok();
                    if partner_gone {
                        client.notice(&open.id, "The partner model is unavailable, so the leading model will answer alone.\n");
                    }
                    let model = resolved.unwrap_or_else(|| {
                        auto::resolve(
                            &access,
                            &open.store,
                            &open.selection,
                            chat.items.last(),
                            &open.cancel,
                        )
                    });
                    let mut ended = match model {
                        Ok(Some(leader)) if let Some(partner) = partner => {
                            let pair = Pair { leader, partner, way };
                            fusion::turn(
                                &config, &client, &mut chat, &open.partner, &pair, &open.cancel, &open.steering,
                            )
                        }
                        Ok(model) => chat.answer(
                            &config,
                            &client,
                            &open.cancel,
                            &open.steering,
                            &Access {
                                selection: model.as_ref(),
                                gate: partner_gone.then_some(&allowance),
                                ..access
                            },
                        ),
                        Err(why) => {
                            let why = chat.stopped_by_auto(&why).err().map_or(why, Into::into);
                            chat.finish_answer(&client, &open.steering, Err(why))
                        }
                    };
                    open.steering.set_text_only(false);
                    let budget = lock(&allowance.budget).take().or_else(|| {
                        let why = ended.as_ref().err()?;
                        (partner_gone && budget_reached(why))
                            .then(|| config.accounts.redact(why.message.clone()))
                    });
                    if let Some(message) = budget {
                        drop(chat);
                        end_with_notice(&client, &open.id, &id, &message);
                        return;
                    }
                    // They are for the app that gave the accounts. Others show them raw.
                    if let Err(why) = &mut ended
                        && config.accounts.are_from_env()
                    {
                        why.data = None;
                    }
                    drop(chat);
                    open.background.watch(&client, &open.id);
                    client.reply_prompt(
                        &id,
                        ended.map(told),
                    );
                }));
                let _ = started.recv();
            }
            "_session/steering" => {
                let text = config.accounts.redact(prompt_text(&params["prompt"]));
                let failed =
                    |why| json!({"outcome": "failed", "message": config.accounts.redact(why)});
                let mut blocks = params["prompt"].as_array().into_iter().flatten();
                let no_picture = blocks.all(|block| image(block).is_none());
                let prompt = prompt_item(config, &params["prompt"]);
                let result = match prompt {
                    Err(_) if no_picture && text.trim().is_empty() => {
                        failed("Write a message to send.".into())
                    }
                    Err(why) => failed(why),
                    Ok(_)
                        if review::command(&text).is_some()
                            || slash_words(&text, "/compact").is_some()
                            || slash_words(&text, "/rename").is_some() =>
                    {
                        // The host can send it as its own prompt.
                        json!({"outcome": "promptRequired"})
                    }
                    Ok(prompt) => match chat().map(|open| open.steering.inject_item(prompt)) {
                        Some(Ok(true)) => json!({"outcome": "injected"}),
                        Some(Err(why)) => failed(why),
                        Some(Ok(false)) | None => json!({"outcome": "promptRequired"}),
                    },
                };
                client.reply(id, Ok(result));
            }
            "_kaidera/task/kill" => {
                let Some(open) = chat() else {
                    client.reply(id, Err("NUVO has no open chat with that ID.".into()));
                    continue;
                };
                let program = params["taskId"].as_str().unwrap_or_default().to_owned();
                let (client, id) = (Arc::clone(client), id.clone());
                // A program may take a moment to end, and nobody waits for it here.
                turns.push(std::thread::spawn(move || {
                    let saved = open.background.stop(&client, &open.id, &program, Some(&open.store))
                        .map_err(|_| "NUVO could not save the program's state. Check the chat's storage and try again.".to_owned());
                    client.reply(&id, saved);
                }));
            }
            "session/close" => {
                if let Some(open) = chat() {
                    lock(chats).remove(&open.id);
                    open.stop();
                }
                client.reply(id, Ok(json!({})));
            }
            _ => client.unknown_method(id),
        }
    }
    stop_all(chats);
    for turn in turns {
        let _ = turn.join();
    }
}

/// Looks at the project for what the other models of this chat may not get. A chat whose changes
/// were remembered without this look is one from an older NUVO.
fn private_files(
    open: &Open,
    chat: &Chat,
    empty: bool,
    most: Duration,
) -> Result<Arc<OrderSecrets>, String> {
    let first = empty && !review::has_start(&open.store);
    let stop = || open.cancel.load(Ordering::Relaxed);
    OrderSecrets::of_chat(
        &open.store,
        chat.folder(),
        first,
        most,
        &stop,
        &open.private,
    )
}

fn initial_selection(registry: &Registry, empty: bool) -> Option<Selection> {
    if empty || registry.legacy() {
        registry.initial()
    } else {
        None
    }
}

fn compact_model(
    chat: &Chat,
    selection: Option<&Selection>,
) -> Result<Option<Selection>, &'static str> {
    match selection.and_then(|selection| selection.auto.as_deref()) {
        Some(auto::Choice::Chosen { model, .. }) => Ok(Some(Selection {
            model: model.clone(),
            effort: selection.and_then(|selection| selection.effort.clone()),
            auto: None,
        })),
        Some(auto::Choice::Pending) => chat
            .model_that_answered()
            .cloned()
            .map(Some)
            .ok_or("Choose a model before shortening this chat."),
        None => Ok(selection.cloned()),
    }
}

/// The two models that `NUVO_MODEL` and `NUVO_PARTNER` name, if they can work together.
fn named_pair(config: &Config, leader: Option<&Selection>) -> Result<Option<Pair>, String> {
    let pair = config.fusion(leader)?;
    if let Some(Pair {
        leader, partner, ..
    }) = &pair
        && let Some(why) = config.accounts.read().pair_conflict(leader, partner)
    {
        return Err(why.into());
    }
    Ok(pair)
}

/// What the app reads about the end of a turn.
fn told(ended: Ended) -> Value {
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
}

fn end_with_notice(client: &Client, session: &str, id: &Value, message: &str) {
    client.notice(session, message);
    client.reply(id, Ok(json!({"stopReason": "end_turn"})));
}

/// A budget refusal still holds if Auto or compaction tries to continue without an answer.
struct TurnAllowance<'a> {
    host: Allowance<'a>,
    accounts: &'a Accounts,
    budget: Mutex<Option<String>>,
}

impl Gate for TurnAllowance<'_> {
    fn allow(&self, model: &str, purpose: &str) -> Result<Option<f64>, RequestError> {
        if let Some(message) = lock(&self.budget).as_ref() {
            let mut why = RequestError::from(message.clone());
            why.data = Some(json!({"reason": "budget"}).into());
            return Err(why);
        }
        let purpose = if purpose == "choose" {
            "answer"
        } else {
            purpose
        };
        self.host.allow(model, purpose).map_err(|mut why| {
            why.message = self.accounts.redact(why.message);
            if budget_reached(&why) {
                *lock(&self.budget) = Some(why.message.clone());
            }
            why
        })
    }

    fn money_used(&self, message: &str) {
        lock(&self.budget).get_or_insert_with(|| message.to_owned());
        self.host.cancel.store(true, Ordering::Relaxed);
    }
}

fn budget_reached(why: &RequestError) -> bool {
    why.data
        .as_ref()
        .is_some_and(|data| data["reason"] == "budget")
}

type Opened = (
    Chat,
    Option<String>,
    Option<Selection>,
    Option<String>,
    Value,
    Store,
    Vec<String>,
);

impl Client {
    fn reply_open(
        &self,
        id: &Value,
        method: &str,
        opened: Result<Opened, String>,
        chats: &Chats,
        config: &Config,
    ) {
        let (chat, worker, selection, partner_model, options, store, skipped) = match opened {
            Ok(opened) => opened,
            Err(why) => return self.reply(id, Err(why)),
        };
        if method == "session/load" {
            self.replay(&chat, &store, config);
        }
        let session = chat.id.clone();
        let commands = chat.commands();
        let meta = json!({"nuvo": {"cortexWorker": worker}});
        let result = if method == "session/new" {
            json!({"sessionId": session, "configOptions": options, "_meta": meta})
        } else {
            json!({"configOptions": options, "_meta": meta})
        };
        // NUVO may have been ended while it exchanged two results.
        let finished = fusion::keep::recover(chat.folder(), &config.home);
        let open = Open {
            id: session.clone(),
            steering: chat.steering(),
            background: Arc::clone(&chat.background),
            chat: Mutex::new(chat),
            selection: Mutex::new(selection),
            partner_model: Mutex::new(partner_model),
            partner: Mutex::default(),
            store,
            private: Unsaved::default(),
            cancel: AtomicBool::new(false),
        };
        lock(chats).insert(session.clone(), Arc::new(open));
        self.reply(id, Ok(result));
        for notice in skipped.into_iter().chain(finished) {
            self.notice(&session, &format!("{notice}\n"));
        }
        self.update(
            &session,
            json!({
                "sessionUpdate": "available_commands_update", "availableCommands": commands,
            }),
        );
    }

    fn replay(&self, chat: &Chat, store: &Store, config: &Config) {
        let mut rows = Steps::open(Some(store)).list;
        rows.sort_by_key(|row| row.at);
        let lines: Vec<_> = rows.iter().map(|row| row.head.clone()).collect();
        let mut rows = rows.into_iter().peekable();
        let mut hidden_until = 0;
        // What became of the partner: at the head of the answer that came after it, or without
        // one at the end of the message.
        let mut heads: Vec<(Option<usize>, String)> = Vec::new();
        let show = |heads: &mut Vec<(Option<usize>, String)>, at| {
            for (_, line) in heads.extract_if(.., |(answer, _)| *answer == at) {
                let line = config.accounts.redact(line);
                self.notice(&chat.id, &format!("{line}\n\n"));
            }
        };
        for at in 0..=chat.items.len() {
            while rows
                .peek()
                .is_some_and(|row| row.at.min(chat.items.len()) == at)
            {
                let Some(row) = rows.next() else { break };
                hidden_until = hidden_until.max(row.at.saturating_add(row.hides));
                if !row.head.is_empty() {
                    heads.push((row.answer, row.head.clone()));
                }
                if self.shows_partner() {
                    row.replay(self, &chat.id, &config.accounts);
                }
            }
            let Some(item) = chat.items.get(at).filter(|_| at >= hidden_until) else {
                continue;
            };
            match item {
                Item::User { text, parts } => {
                    show(&mut heads, None);
                    if parts.is_empty() {
                        self.text(&chat.id, "user_message_chunk", text);
                    }
                    for part in parts {
                        self.update(
                            &chat.id,
                            json!({
                                "sessionUpdate": "user_message_chunk", "content": part.acp(),
                            }),
                        );
                    }
                }
                // The row of the stopped partner has the same line, for the head of the answer.
                Item::Note {
                    declined: Some(declined),
                    ..
                } if declined
                    .notice
                    .as_ref()
                    .is_some_and(|line| lines.contains(line)) => {}
                Item::Note {
                    declined: Some(_), ..
                } => self.notice(&chat.id, &filtered(&chat.items[..=at])),
                Item::Note { text, .. } if item.is_unreadable() => {
                    self.notice(&chat.id, &format!("{text}\n\n"));
                }
                Item::Note { .. } | Item::Compaction { .. } => {}
                Item::Assistant { text, calls, .. } => {
                    show(&mut heads, Some(at));
                    if !text.is_empty() {
                        self.text(&chat.id, "agent_message_chunk", text);
                    }
                    for call in calls {
                        let input = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
                        let input = own_form(&call.name, input);
                        self.update(&chat.id, step(call, &input));
                    }
                }
                Item::Result {
                    id,
                    text,
                    ok,
                    picture,
                } => self.tool_result(
                    &chat.id,
                    id,
                    *ok,
                    false,
                    text,
                    tool_content(text, picture.as_ref()),
                ),
            }
        }
        show(&mut heads, None);
    }
}

fn slash_words<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let words = text.trim().strip_prefix(name)?;
    (words.is_empty() || words.starts_with(char::is_whitespace)).then_some(words)
}

fn allowed_command(config: &Config, folder: &Path, words: &str) -> Result<String, String> {
    let words = words.trim();
    if !matches!(words, "" | "clear") {
        return Err(
            "Type /allowed to see saved command approvals or /allowed clear to remove them.".into(),
        );
    }
    let project = folder
        .canonicalize()
        .map_err(|_| "The project folder is unavailable.")?;
    let allowed = Allowed::open(&config.home, project)?;
    if words == "clear" {
        allowed.clear()?;
        return Ok("Cleared saved command approvals for this project.".into());
    }
    let commands = allowed.commands()?;
    if commands.is_empty() {
        return Ok("This project has no saved command approvals.".into());
    }
    let redactions = config.accounts.read().redactions();
    let lines: Vec<_> = commands
        .into_iter()
        .map(|command| format!("{:?}", redactions.redact(command)))
        .collect();
    Ok(lines.join("\n"))
}

fn initialize() -> Value {
    json!({
        "protocolVersion": 1,
        // Picture steering is not advertised: an older NUVO cannot replay a saved picture after a
        // rollback, so the host keeps pictures for its own prompt until there is a safe path.
        "_meta": {"steering": {"supported": true}},
        "agentCapabilities": {
            "_meta": {"kaidera": {"providers": {"version": 1}, "instructions": {"version": 1}}},
            "loadSession": true,
            "mcpCapabilities": {"http": true, "sse": false},
            "promptCapabilities": {"embeddedContext": true, "image": true},
            "sessionCapabilities": {"resume": {}, "close": {}},
        },
        "authMethods": [],
        "agentInfo": {"name": "nuvo", "title": "NUVO", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn prompt_item(config: &Config, blocks: &Value) -> Result<Item, String> {
    let Some(blocks_with_images) = blocks
        .as_array()
        .filter(|blocks| blocks.iter().any(|block| image(block).is_some()))
    else {
        let text = prompt_text(blocks);
        if text.trim().is_empty() {
            return Err("The message is empty.".into());
        }
        return Ok(Item::user(config.accounts.redact(text)));
    };
    let mut parts = Vec::new();
    for block in blocks_with_images {
        if let Some(image) = image(block) {
            parts.push(Part::Image {
                picture: Picture::parse(&image)?,
            });
        } else if let Some(text) = block_text(block) {
            parts.push(Part::Text {
                text: config.accounts.redact(text),
            });
        }
    }
    // Older NUVOs can still read this turn and see where the pictures were.
    let text = Part::plain(&parts, pictures::SUMMARY);
    Ok(Item::User { text, parts })
}

/// A picture, sent as one or as a file that holds one.
fn image(block: &Value) -> Option<Cow<'_, Value>> {
    let resource = &block["resource"];
    match block["type"].as_str()? {
        "image" => Some(Cow::Borrowed(block)),
        "resource" if resource["mimeType"].as_str()?.starts_with("image/") => {
            let data = resource["blob"].as_str()?;
            Some(Cow::Owned(json!({"data": data})))
        }
        _ => None,
    }
}

fn prompt_text(blocks: &Value) -> String {
    blocks
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(block_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn block_text(block: &Value) -> Option<String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Some(match block["type"].as_str()? {
        "text" => text(&block["text"]),
        "resource_link" => format!("[File: {}]", text(&block["uri"])),
        "resource" if block["resource"]["text"].is_null() => {
            let uri = text(&block["resource"]["uri"]);
            format!("[File: {uri}, not text, its content was not read]")
        }
        "resource" => {
            let resource = &block["resource"];
            let (uri, body) = (text(&resource["uri"]), text(&resource["text"]));
            format!("<file uri=\"{uri}\">\n{body}\n</file>")
        }
        other => format!("[NUVO cannot read {other} yet]"),
    })
}

#[cfg(test)]
mod tests {
    use std::io::{BufReader, Seek};

    use super::*;
    use crate::{config::Provider, model, pictures::MAX_BYTES};

    fn run_messages(config: &Config, client: &Arc<Client>, chats: &Chats, messages: Vec<Value>) {
        let (send, receive) = mpsc::channel();
        for message in messages {
            send.send(message).unwrap();
        }
        drop(send);
        let councils = wire::Sessions::default();
        std::thread::scope(|scope| work(config, client, chats, &councils, scope, receive));
    }

    #[test]
    fn rename_works_without_a_model_or_chat_lock() {
        use std::io::Write;
        #[derive(Clone)]
        struct Output(Arc<Mutex<Vec<u8>>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let output = Output(Arc::new(Mutex::new(Vec::new())));
        let client = Arc::new(Client::new(Box::new(output.clone())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new",
            "params":{"cwd":dir.path()}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let _held = lock(&open.chat);
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":2,"method":"session/prompt",
            "params":{"sessionId":open.id,"prompt":[{"type":"text","text":"/rename  two   words \n\nA file below it."}]}})],
        );
        run_messages(
            &config,
            &client,
            &chats,
            vec![
                json!({"id":3,"method":"session/prompt", "params":{"sessionId":open.id,"prompt":[{"type":"text","text":"/rename\n\nA file below it."}]}}),
                json!({"id":4,"method":"_session/steering", "params":{"sessionId":open.id,"prompt":[{"type":"text","text":"/rename Next"}]}}),
            ],
        );
        let bytes = lock(&output.0);
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            messages
                .iter()
                .any(|m| m["params"]["update"]["title"] == "two words")
        );
        assert!(
            messages
                .iter()
                .any(|m| m["id"] == 2 && m["result"]["stopReason"] == "end_turn")
        );
        assert_eq!(
            messages
                .iter()
                .filter(|m| m["params"]["update"]["title"].is_string())
                .count(),
            1
        );
        assert!(
            messages
                .iter()
                .any(|m| m["params"]["update"]["content"]["text"]
                    == "Type /rename and the new name of this chat.")
        );
        assert!(
            messages
                .iter()
                .any(|m| m["id"] == 4 && m["result"]["outcome"] == "promptRequired")
        );
    }

    #[test]
    fn steering_reply_keeps_the_reason_when_admission_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let mut output = tempfile::tempfile().unwrap();
        let client = Arc::new(Client::new(Box::new(output.try_clone().unwrap())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new","params":{"cwd":dir.path()}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        lock(&open.chat)
            .take(Item::user("First".into()), &open.steering)
            .unwrap();
        let steering = |id, prompt| {
            json!({"id":id,"method":"_session/steering",
            "params":{"sessionId":open.id,"prompt":prompt}})
        };
        let words = || json!([{"type":"text","text":"Continue"}]);
        let inbox = open.store.beside("inbox.jsonl");
        std::fs::create_dir(&inbox).unwrap();
        run_messages(
            &config,
            &client,
            &chats,
            vec![steering(2, words()), steering(3, json!([]))],
        );
        #[cfg(target_os = "linux")]
        {
            std::fs::remove_dir(&inbox).unwrap();
            std::os::unix::fs::symlink("/dev/full", &inbox).unwrap();
            run_messages(&config, &client, &chats, vec![steering(4, words())]);
        }
        output.rewind().unwrap();
        let replies: Vec<Value> = BufReader::new(output)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        let result = |id| &replies.iter().find(|m| m["id"] == id).unwrap()["result"];
        assert_eq!(result(2)["outcome"], "failed");
        assert!(
            result(2)["message"]
                .as_str()
                .unwrap()
                .starts_with("NUVO cannot save this chat")
        );
        assert_eq!(
            result(3),
            &json!({"outcome":"failed", "message":"Write a message to send."})
        );
        #[cfg(target_os = "linux")]
        assert_eq!(
            result(4),
            &json!({"outcome":"failed",
                "message":"NUVO cannot save this chat: the disk is full. Make room, then go on."})
        );
    }

    #[test]
    fn reopening_a_chat_does_not_rewrite_its_saved_model() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        let selection = Selection {
            model: "fixture/model".into(),
            effort: None,
            auto: None,
        };
        store.remember("model", &selection).unwrap();
        std::fs::create_dir(store.beside("model.new")).unwrap();
        let client = Arc::new(Client::new(Box::new(std::io::sink())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/load",
                "params":{"sessionId":"saved","cwd":dir.path()}})],
        );
        let chats = lock(&chats);
        let opened = chats.get("saved").expect("the saved chat can be opened");
        assert!(lock(&opened.selection).as_ref() == Some(&selection));
    }

    #[test]
    fn app_instructions_are_cleaned_before_a_model_reads_them() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let fixture = model::unique();
        config
            .accounts
            .read()
            .set(&json!({"providerId":"fixture", "label":"Fixture",
            "baseUrl":"https://example.test", "headers":{"authorization":fixture},
            "models":[{"id":"one","format":"openai-chat-completions"}]}))
            .unwrap();
        let client = Arc::new(Client::new(Box::new(std::io::sink())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new",
            "params":{"cwd":dir.path(),"_meta":{"kaidera/instructions":fixture}}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let chat = lock(&open.chat);
        assert!(!chat.app_words.contains(&fixture));
        assert!(!chat.app_words.is_empty());
    }

    #[test]
    fn app_instructions_are_cleaned_before_they_are_shortened() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let part = model::unique();
        let fixture = part.repeat(2000);
        config
            .accounts
            .read()
            .set(&json!({"providerId":"fixture", "label":"Fixture",
            "baseUrl":"https://example.test", "headers":{"authorization":fixture},
            "models":[{"id":"one","format":"openai-chat-completions"}]}))
            .unwrap();
        let client = Arc::new(Client::new(Box::new(std::io::sink())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new",
            "params":{"cwd":dir.path(),"_meta":{"kaidera/instructions":fixture}}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        assert!(!lock(&open.chat).app_words.contains(&part));
    }

    #[test]
    fn stopping_a_background_program_while_idle_is_saved_before_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let client = Arc::new(Client::new(Box::new(std::io::sink())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new",
            "params":{"cwd":dir.path()}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let mut process = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = crate::shell::Left::of(&process, "fixture program");
        let id = left.id();
        open.background.add(&client, &open.id, vec![left]);
        open.background
            .save(&client, &open.id, Some(&open.store))
            .unwrap();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":2,"method":"_kaidera/task/kill",
            "params":{"sessionId":open.id,"taskId":id}})],
        );
        let _ = process.wait();
        let reopened = Background::of(Some(&open.store));
        assert!(reopened.ended().unwrap().contains("the user stopped it"));
    }

    #[test]
    fn stopping_a_background_program_reports_a_save_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let mut output = tempfile::tempfile().unwrap();
        let client = Arc::new(Client::new(Box::new(output.try_clone().unwrap())));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new","params":{"cwd":dir.path()}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let mut process = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = crate::shell::Left::of(&process, "fixture program");
        let id = left.id();
        open.background.add(&client, &open.id, vec![left]);
        let blocked = config
            .home
            .join("chats")
            .join(format!("{}.left.json", open.id));
        std::fs::create_dir(&blocked).unwrap();
        run_messages(
            &config,
            &client,
            &chats,
            vec![
                json!({"id":2,"method":"_kaidera/task/kill", "params":{"sessionId":open.id,"taskId":id}}),
            ],
        );
        let _ = process.wait();
        output.rewind().unwrap();
        let replies: Vec<Value> = BufReader::new(output)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        let reply = replies.iter().find(|reply| reply["id"] == 2).unwrap();
        assert!(reply["error"]["message"].as_str().is_some());
        std::fs::rename(&blocked, blocked.with_extension("moved")).unwrap();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":3,"method":"_kaidera/task/kill",
            "params":{"sessionId":open.id,"taskId":id}})],
        );
        assert!(
            Background::of(Some(&open.store))
                .ended()
                .unwrap()
                .contains("the user stopped it")
        );
    }

    #[test]
    fn stopping_a_program_does_not_report_completion_before_saving() {
        let dir = tempfile::tempdir().unwrap();
        let (config, _) = fusion_chat(dir.path());
        let mut output = tempfile::tempfile().unwrap();
        let client = Arc::new(Client::new(Box::new(output.try_clone().unwrap())));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/background":true}}}));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![json!({"id":1,"method":"session/new","params":{"cwd":dir.path()}})],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let mut process = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = crate::shell::Left::of(&process, "fixture program");
        let id = left.id();
        open.background.add(&client, &open.id, vec![left]);
        let blocked = config
            .home
            .join("chats")
            .join(format!("{}.left.json", open.id));
        std::fs::create_dir(&blocked).unwrap();
        run_messages(
            &config,
            &client,
            &chats,
            vec![
                json!({"id":2,"method":"_kaidera/task/kill","params":{"sessionId":open.id,"taskId":id}}),
            ],
        );
        let _ = process.wait();
        output.rewind().unwrap();
        let events: Vec<Value> = BufReader::new(output)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert!(
            !events
                .iter()
                .any(|event| event["params"]["update"]["sessionUpdate"] == "task_completed")
        );
        assert!(
            events
                .iter()
                .any(|event| event["id"] == 2 && event["error"]["message"].is_string())
        );
    }

    #[test]
    fn compact_does_not_choose_auto_for_a_short_chat() {
        struct Replies(mpsc::Sender<Value>, Vec<u8>);
        impl std::io::Write for Replies {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.1.extend_from_slice(bytes);
                while let Some(end) = self.1.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<_> = self.1.drain(..=end).collect();
                    if let Ok(value) = serde_json::from_slice(&line) {
                        let _ = self.0.send(value);
                    }
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        let price = json!({"currency":"USD","perTokens":1000,"input":1,"output":1});
        config.accounts.read().set(&json!({"providerId":"fixture","label":"Fixture",
            "baseUrl":"https://example.test","headers":{},"models":[
                {"id":"one","format":"openai-chat-completions","strength":"easy","price":price},
                {"id":"two","format":"openai-chat-completions","strength":"normal","price":price}]})).unwrap();
        let last = config
            .accounts
            .read()
            .select(None, "model", "fixture/one")
            .unwrap();
        store.remember("last-worker-model", &last).unwrap();
        store
            .append(&Item::Assistant {
                text: "fixture".into(),
                calls: vec![],
                reasoning: None,
            })
            .unwrap();
        let (sent, replies) = mpsc::channel();
        let client = Arc::new(Client::new(Box::new(Replies(sent, Vec::new()))));
        let chats = Chats::default();
        run_messages(
            &config,
            &client,
            &chats,
            vec![
                json!({"id":1,"method":"session/load","params":{"sessionId":"saved","cwd":dir.path()}}),
            ],
        );
        let open = lock(&chats).values().next().unwrap().clone();
        let automatic = config
            .accounts
            .read()
            .select(None, "model", "fixture/auto")
            .unwrap();
        *lock(&open.selection) = Some(automatic);
        let (send, receive) = mpsc::channel();
        let councils = wire::Sessions::default();
        std::thread::scope(|scope| {
            scope.spawn(|| work(&config, &client, &chats, &councils, scope, receive));
            send.send(
                json!({"id":2,"method":"session/prompt","params":{"sessionId":open.id,
                "prompt":[{"type":"text","text":"/compact"}]}}),
            )
            .unwrap();
            let mut notice = false;
            loop {
                let reply = replies
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
                notice |= reply.to_string().contains(NOTHING_TO_SHORTEN);
                if reply["id"] == 2 {
                    break;
                }
            }
            drop(send);
            assert!(notice);
            assert!(matches!(
                lock(&open.selection).as_ref().unwrap().auto.as_deref(),
                Some(auto::Choice::Pending)
            ));
        });
    }

    #[test]
    fn compact_uses_the_last_answering_model_when_auto_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        let last = Selection {
            model: "fixture/last".into(),
            effort: None,
            auto: None,
        };
        store.remember("last-worker-model", &last).unwrap();
        let (chat, _) =
            Chat::open(&config, dir.path().canonicalize().unwrap(), Some("saved")).unwrap();
        let automatic = Selection {
            model: "fixture/auto".into(),
            effort: None,
            auto: Some(Arc::new(auto::Choice::Pending)),
        };
        assert!(compact_model(&chat, Some(&automatic)).unwrap() == Some(last));
        assert!(matches!(
            automatic.auto.as_deref(),
            Some(auto::Choice::Pending)
        ));
    }

    #[test]
    fn compact_sends_a_long_chat_to_the_last_answering_model() {
        use std::{io::Read, net::TcpListener, time::Duration};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/fixture", listener.local_addr().unwrap());
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            send.send(serde_json::from_slice::<Value>(&body).unwrap())
                .unwrap();
            let chunk = json!({"choices":[{"delta":{"content":"Summary fixture."}}]});
            let end = json!({"choices":[{"delta":{},"finish_reason":"stop"}]});
            write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {chunk}\n\ndata: {end}\n\ndata: [DONE]\n\n").unwrap();
        });
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        config.accounts.read().set(&json!({"providerId":"fixture", "label":"Fixture", "baseUrl":address, "headers":{}, "models":[
            {"id":"one","format":"openai-chat-completions"}, {"id":"two","format":"openai-chat-completions"}]})).unwrap();
        let last = config
            .accounts
            .read()
            .select(None, "model", "fixture/two")
            .unwrap();
        store.remember("last-worker-model", &last).unwrap();
        for _ in 0..4 {
            store.append(&Item::user("a".repeat(4000))).unwrap();
            store
                .append(&Item::Assistant {
                    text: "b".repeat(4000),
                    calls: vec![],
                    reasoning: None,
                })
                .unwrap();
        }
        let (mut chat, _) =
            Chat::open(&config, dir.path().canonicalize().unwrap(), Some("saved")).unwrap();
        let automatic = Selection {
            model: "fixture/auto".into(),
            effort: None,
            auto: Some(Arc::new(auto::Choice::Pending)),
        };
        let chosen = compact_model(&chat, Some(&automatic)).unwrap();
        let access = Access {
            accounts: &config.accounts,
            selection: chosen.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let client = Client::new(Box::new(std::io::sink()));
        chat.shorten(&config, &client, &AtomicBool::new(false), &access, "");
        let request = receive.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(request["model"], "two");
        assert!(
            chat.items
                .iter()
                .any(|item| matches!(item, Item::Compaction { .. }))
        );
        assert!(matches!(
            automatic.auto.as_deref(),
            Some(auto::Choice::Pending)
        ));
    }

    fn exchange(config: &Config, messages: &[Value]) -> Vec<Value> {
        let input: String = messages
            .iter()
            .map(|message| format!("{message}\n"))
            .collect();
        let mut output = tempfile::tempfile().unwrap();
        serve(
            config.clone(),
            input.as_bytes(),
            Box::new(output.try_clone().unwrap()),
        );
        output.rewind().unwrap();
        BufReader::new(output)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect()
    }

    fn fusion_chat(dir: &Path) -> (Config, Store) {
        let config = Config {
            home: dir.join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let store = Store::open(&config.home, "saved").unwrap();
        store.append(&Item::user("Before".into())).unwrap();
        (config, store)
    }

    fn meet_partner() -> Value {
        json!({"id":1,"method":"initialize","params":{"clientCapabilities":{"_meta":{"kaidera/partner":true}}}})
    }

    #[test]
    fn partner_is_saved_on_set_and_returns_on_load_and_resume() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        config
            .accounts
            .read()
            .set(&json!({
                "providerId":"a","label":"A","baseUrl":"https://example.test","headers":{},
                "models":[{"id":"one","format":"openai-chat-completions"}]
            }))
            .unwrap();
        let params = json!({"sessionId":"saved","cwd":dir.path()});
        let messages = exchange(
            &config,
            &[
                meet_partner(),
                json!({"id":2,"method":"session/load","params":params}),
                json!({"id":3,"method":"session/set_config_option","params":{"sessionId":"saved","configId":"partner","value":"a/one"}}),
            ],
        );
        let reply = |id| messages.iter().find(|message| message["id"] == id).unwrap();
        assert_eq!(
            reply(2)["result"]["configOptions"][1]["currentValue"],
            "none"
        );
        assert_eq!(
            reply(3)["result"]["configOptions"][1]["currentValue"],
            "a/one"
        );
        assert_eq!(
            store.remembered::<String>("partner").as_deref(),
            Some("a/one")
        );
        for method in ["session/load", "session/resume"] {
            let messages = exchange(
                &config,
                &[
                    meet_partner(),
                    json!({"id":2,"method":method,"params":params}),
                ],
            );
            let opened = messages.iter().find(|message| message["id"] == 2).unwrap();
            assert_eq!(
                opened["result"]["configOptions"][1]["currentValue"],
                "a/one"
            );
        }
    }

    #[test]
    fn replay_inserts_step_rows_and_hides_their_items() {
        let dir = tempfile::tempdir().unwrap();
        let (config, store) = fusion_chat(dir.path());
        for text in ["Hidden first", "Hidden second", "After"] {
            store.append(&Item::user(text.into())).unwrap();
        }
        let row = |id, at, hides, status, text| {
            json!({
                "id":id,"at":at,"hides":hides,"status":status,"text":text,
                "turn":"turn","step":"look","model":"a/one","title":"Look by One","attempt":1
            })
        };
        store
            .remember(
                "steps",
                &[
                    row("tail", 4, 0, "", ""),
                    row("first", 1, 2, "completed", "A finding."),
                    row("second", 2, 1, "failed", "A failure."),
                ],
            )
            .unwrap();
        let load =
            json!({"id":2,"method":"session/load","params":{"sessionId":"saved","cwd":dir.path()}});
        let messages = exchange(&config, &[meet_partner(), load.clone()]);
        assert!(
            messages
                .iter()
                .any(|message| message["id"] == 2 && message["result"].is_object())
        );
        let replay: Vec<_> = messages
            .into_iter()
            .take_while(|message| message["id"] != 2)
            .filter_map(|mut message| message["params"].as_object_mut()?.remove("update"))
            .collect();
        assert_eq!(replay.len(), 8);
        assert_eq!(replay[0]["content"]["text"], "Before");
        assert_eq!(replay[1]["toolCallId"], "first");
        assert_eq!(replay[2]["content"][0]["content"]["text"], "A finding.");
        assert_eq!(replay[3]["toolCallId"], "second");
        assert_eq!(replay[4]["status"], "failed");
        assert_eq!(replay[5]["content"]["text"], "After");
        assert_eq!(replay[6]["toolCallId"], "tail");
        assert_eq!(replay[7]["status"], "failed");
        assert_eq!(
            replay[7]["content"][0]["content"]["text"],
            "NUVO was ended before this step was done."
        );

        store.remember("steps", &json!([{"id":"bad row"}])).unwrap();
        let messages = exchange(&config, &[meet_partner(), load]);
        assert!(
            messages
                .iter()
                .any(|message| message["id"] == 2 && message["result"].is_object())
        );
        assert!(
            messages
                .iter()
                .any(|message| message["params"]["update"]["content"]["text"] == "Hidden first")
        );
        assert!(
            messages
                .iter()
                .all(|message| message["params"]["update"]["toolCallId"].is_null())
        );
    }

    #[test]
    fn opening_a_chat_takes_no_starting_point() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let input = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":1,"method":"session/new",
            "params":{"cwd": dir.path()}})
        );
        serve(config.clone(), input.as_bytes(), Box::new(std::io::sink()));
        assert!(
            std::fs::read_dir(config.home.join("chats"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains(".review."))
        );
    }

    #[test]
    fn mcp_capabilities_and_skipped_transports() {
        let capabilities = &initialize()["agentCapabilities"]["mcpCapabilities"];
        assert_eq!(capabilities, &json!({"http":true,"sse":false}));
        let (servers, skipped) = crate::mcp::Servers::from_host(
            &json!([
                {"name":"one","type":"http"},
                {"name":"two","type":"sse"},
                {"name":"three","command":"fixture"},
                {"name":"four","type":"http","url":"https://example.com/mcp"}
            ]),
            &crate::options::Accounts::for_host(),
            std::path::Path::new("."),
        );
        assert_eq!(skipped.len(), 2);
        assert!(skipped[0].contains("one") && skipped[1].contains("two"));
        assert!(servers.contains("three") && servers.contains("four"));
    }

    #[test]
    fn skill_commands_follow_the_open_reply() {
        #[derive(Clone, Default)]
        struct Output(Arc<Mutex<Vec<u8>>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                lock(&self.0).write(bytes)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let saved = Store::open(&config.home, "saved").unwrap();
        saved
            .append(&Item::user("/fixture-review this change".into()))
            .unwrap();
        let project = dir.path().join("project");
        for (name, head) in [
            ("fixture-review", "disable-model-invocation: true\n"),
            ("internal", "user-invocable: false\n"),
            ("review", ""),
            ("rename", ""),
        ] {
            let skill = project.join(".agents/skills").join(name);
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::write(
                skill.join("SKILL.md"),
                format!("---\ndescription: Review a change\n{head}---\n"),
            )
            .unwrap();
        }
        for method in ["session/new", "session/load", "session/resume"] {
            let output = Output::default();
            let request = json!({"jsonrpc":"2.0","id":1,"method":method,
                "params":{"cwd":project,"sessionId":"saved"}});
            let input = format!("{request}\n");
            serve(config.clone(), input.as_bytes(), Box::new(output.clone()));
            let bytes = lock(&output.0);
            let messages: Vec<Value> = std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            if method == "session/load" {
                assert_eq!(
                    messages[0]["params"]["update"]["content"]["text"],
                    "/fixture-review this change"
                );
            }
            let reply = messages
                .iter()
                .position(|message| message["id"] == 1)
                .unwrap();
            assert!(messages[reply]["result"].is_object());
            let update = &messages[reply + 1];
            let session = if method == "session/new" {
                messages[reply]["result"]["sessionId"].as_str().unwrap()
            } else {
                "saved"
            };
            assert_eq!(update["method"], "session/update");
            assert_eq!(update["params"]["sessionId"], session);
            let update = &update["params"]["update"];
            assert_eq!(update["sessionUpdate"], "available_commands_update");
            let commands = update["availableCommands"].as_array().unwrap();
            // Whoever runs the test may have skills too.
            assert!(commands.contains(&json!({"name":"fixture-review","description":"Review a change","input":{"hint":"what to do"}})));
            assert!(commands.iter().all(|command| command["name"] != "internal"));
            let mut review = commands
                .iter()
                .filter(|command| command["name"] == "review");
            assert_eq!(
                review.next().unwrap()["description"],
                "Ask another model to review the changes in this chat."
            );
            assert!(review.next().is_none());
            let rename: Vec<_> = commands
                .iter()
                .filter(|command| command["name"] == "rename")
                .collect();
            assert_eq!(
                rename,
                [
                    &json!({"name":"rename", "description":"Give this chat another name.", "input":{"hint":"the new name"}})
                ]
            );
        }
    }

    #[test]
    fn pictures_are_validated_and_sent_between_the_surrounding_text_in_each_format() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        assert_eq!(
            initialize()["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        let config = Config {
            home: PathBuf::new(),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let image = |mime: &str, data: &str| json!({"type":"image", "mimeType":mime, "data":data});
        let before = json!({"type":"text", "text":"before"});
        let after = json!({"type":"text", "text":"after"});
        for (mime, start) in [
            ("image/png", "\u{89}PNG\r\n\u{1a}\n"),
            ("image/jpeg", "\u{ff}\u{d8}\u{ff}"),
            ("image/gif", "GIF89a"),
            ("image/webp", "RIFF1234WEBP"),
        ] {
            let data = &STANDARD.encode(start.chars().map(|c| c as u8).collect::<Vec<_>>());
            // A picture is what its bytes say, also when it was saved under a wrong name.
            let prompt = json!([before, image("image/png", data), after]);
            let item = prompt_item(&config, &prompt).unwrap();
            let url = format!("data:{mime};base64,{data}");
            for (format, path, at, text_type, picture) in [
                (
                    "chat_completions",
                    "messages",
                    1,
                    "text",
                    json!({"type":"image_url","image_url":{"url":url}}),
                ),
                (
                    "responses",
                    "input",
                    0,
                    "input_text",
                    json!({"type":"input_image","image_url":url,"detail":"auto"}),
                ),
                (
                    "messages",
                    "messages",
                    0,
                    "text",
                    json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}),
                ),
            ] {
                let provider = Provider::new(
                    Some("https://example.com".into()),
                    None,
                    Some(format.into()),
                    Some("test".into()),
                    None,
                )
                .unwrap();
                let body = model::request(
                    &provider,
                    "",
                    std::slice::from_ref(&item),
                    &json!([]),
                    "chat",
                    None,
                );
                assert_eq!(
                    body[path][at]["content"],
                    json!([
                        {"type":text_type, "text":"before"}, picture, {"type":text_type, "text":"after"},
                    ])
                );
            }
        }
        // A file that holds a picture is one, and any other file without text is only named.
        let file = |mime: &str, data: &str| json!({"type":"resource", "resource":{"uri":"file:///a","mimeType":mime,"blob":data}});
        let gif = STANDARD.encode(b"GIF89a");
        let sent = prompt_item(&config, &json!([before, file("image/gif", &gif)])).unwrap();
        let same = prompt_item(&config, &json!([before, image("image/gif", &gif)])).unwrap();
        assert_eq!(sent, same);
        assert_eq!(
            prompt_item(&config, &json!([file("application/zip", "UEs=")])).unwrap(),
            Item::user("[File: file:///a, not text, its content was not read]".into())
        );
        for blank in [json!([]), json!([{"type":"text","text":" \n"}])] {
            assert_eq!(
                prompt_item(&config, &blank).unwrap_err(),
                "The message is empty."
            );
        }
        let mut largest = b"GIF89a".to_vec();
        largest.resize(MAX_BYTES, 0);
        let at_limit = STANDARD.encode(largest);
        assert!(prompt_item(&config, &json!([image("image/gif", &at_limit)])).is_ok());
        let too_big = STANDARD.encode(vec![0; MAX_BYTES + 1]);
        for (block, message) in [
            (
                image("image/svg+xml", "YQ=="),
                "Pictures must be PNG, JPEG, GIF or WebP.",
            ),
            (
                image("image/png", "broken%%%"),
                "The picture data is not valid base64.",
            ),
            (
                image("image/png", &too_big),
                "A picture can be at most 5 MB.",
            ),
        ] {
            assert_eq!(
                prompt_item(&config, &json!([before, block, after])).unwrap_err(),
                message
            );
        }
    }

    /// A word that only begins like a command is a message: `/renamed later` does not rename
    /// the chat to "d later".
    #[test]
    fn a_word_that_only_begins_like_a_command_is_not_the_command() {
        assert_eq!(slash_words("/rename", "/rename"), Some(""));
        assert_eq!(slash_words("  /rename Next  ", "/rename"), Some(" Next"));
        assert_eq!(
            slash_words("/rename\nA file below it.", "/rename"),
            Some("\nA file below it.")
        );
        for other in [
            "/renamed later",
            "/renaming",
            "/compact/again",
            "rename me",
            "",
        ] {
            assert_eq!(slash_words(other, "/rename"), None, "{other:?}");
            assert_eq!(slash_words(other, "/compact"), None, "{other:?}");
        }
    }

    /// A message the app sends in several text blocks, with a file between them, reaches the
    /// model as one text with a line between the parts, in their order.
    #[test]
    fn a_message_in_several_text_blocks_keeps_them_all_in_order() {
        let config = Config {
            home: PathBuf::new(),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let blocks = json!([
            {"type":"text", "text":"First."},
            {"type":"resource_link", "uri":"file:///a/report.md"},
            {"type":"text", "text":"Second."},
            {"type":"resource", "resource":{"uri":"file:///a/data.zip", "mimeType":"application/zip", "blob":"UEs="}},
        ]);
        assert_eq!(
            prompt_item(&config, &blocks).unwrap(),
            Item::user(
                "First.\n[File: file:///a/report.md]\nSecond.\n\
                 [File: file:///a/data.zip, not text, its content was not read]"
                    .into()
            )
        );
    }
}
