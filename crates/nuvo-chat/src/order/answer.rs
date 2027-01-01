// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One question and one answer, for a short text such as a commit message. The model gets no
//! tools, no notes of a project and no rules.

use std::{
    io::{self, Read},
    slice,
    sync::atomic::AtomicBool,
};

use serde_json::{Value, json};

use super::{BAD_ACCOUNT, account};
use crate::{
    client::{Client, log},
    config::{Config, protect_provider_key},
    fault,
    model::{self, Access, RequestError, Role, unique},
    options::Selection,
    second::FILTERED,
    store::Item,
};

const SYSTEM: &str = "Write the text that the message asks for, and nothing else: no introduction, no remark about it. All you can know stands in the message. You have no tools, and nobody reads a question from you.";
const MAX_INPUT: u64 = 8 * 1024 * 1024;

pub struct Question {
    text: String,
    config: Config,
    selection: Option<Selection>,
    /// An app asks and reads the lines of a chat.
    app: bool,
}

/// Nobody was asked.
pub fn refused(app: bool, why: String) -> bool {
    reply(app, &Client::new(Box::new(io::stdout())), Err(why.into()))
}

/// The last line for an app is a reply with the number 1, as to a message in a chat.
fn reply(app: bool, client: &Client, said: Result<String, RequestError>) -> bool {
    let done = said.is_ok();
    match said {
        _ if app => client.reply_prompt(&json!(1), said.map(|text| json!({"text": text}))),
        Ok(text) => println!("{text}"),
        Err(error) => log(&error.message),
    }
    done
}

impl Question {
    /// From an app standard input is one JSON object with `question`, `account`, `model` and
    /// perhaps `effort`. From a person it is the question, and the variables name the model.
    pub fn read(app: bool) -> Result<Self, String> {
        protect_provider_key()?;
        let mut input = String::new();
        io::stdin()
            .take(MAX_INPUT + 1)
            .read_to_string(&mut input)
            .map_err(|_| "Standard input is not text.")?;
        if input.len() as u64 > MAX_INPUT {
            return Err("Standard input is longer than 8 MiB.".into());
        }
        let (text, (config, selection)) = if app {
            let input: Value = serde_json::from_str(&input).map_err(|_| BAD_ACCOUNT)?;
            let text = input["question"].as_str().unwrap_or_default().to_owned();
            (text, account(&input)?)
        } else {
            let config = Config::from_env()?;
            let selection = config.accounts.read().initial();
            (input, (config, selection))
        };
        if text.trim().is_empty() {
            return Err("There is no question on standard input.".into());
        }
        Ok(Self {
            text,
            config,
            selection,
            app,
        })
    }

    pub fn answer(&self, stop: &AtomicBool) -> bool {
        let client = Client::new(Box::new(io::stdout()));
        let said = self.ask(&client, stop);
        crate::chatgpt::finish_renewals();
        reply(self.app, &client, said)
    }

    fn ask(&self, client: &Client, stop: &AtomicBool) -> Result<String, RequestError> {
        // A person at a terminal reads only the answer.
        let quiet = Client::new(Box::new(io::sink()));
        let client = if self.app { client } else { &quiet };
        let _faults = fault::Turn {
            client,
            session: "",
            home: &self.config.home,
        };
        let access = Access {
            accounts: &self.config.accounts,
            selection: self.selection.as_ref(),
            host: Some((client, "")),
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let question = Item::user(self.text.clone());
        let id = unique();
        let (provider, reply) = model::stream(
            &access,
            |provider| {
                let items = slice::from_ref(&question);
                let mut body = model::request(provider, SYSTEM, items, &json!([]), &id, None);
                // Some providers refuse even an empty list.
                if let Value::Object(fields) = &mut body {
                    fields.remove("tools");
                }
                Ok((body, false))
            },
            stop,
            "text",
            |_| {},
        )
        .map_err(|error| match error.overflow {
            true => "The text is too long for this model. Choose one that reads more.".into(),
            false => error,
        })?;
        if reply.refused() && !reply.cancelled {
            let stopped = reply.stopped.map(|stopped| *stopped).unwrap_or_default();
            let who = if stopped.refused {
                "The model refused to write this text."
            } else {
                "The provider's filter stopped this text."
            };
            let filter = if stopped.safety_stop { FILTERED } else { "" };
            let says = self.config.accounts.redact(stopped.short_sentence());
            return Err(RequestError::halted(
                format!("{who}{filter}{says}"),
                &provider.selection_id,
                &stopped,
            ));
        }
        if reply.cancelled {
            return Err("Stopped before the text was complete.".into());
        }
        if reply.cut_short {
            return Err("The model stopped in the middle of the text: it was too long.".into());
        }
        if reply.text.trim().is_empty() {
            return Err("The model wrote no text.".into());
        }
        Ok(self.config.accounts.redact(reply.text))
    }
}
