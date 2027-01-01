// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Find the window of a model before sending it a chat.

pub(crate) mod chat;

use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    config::{Format, Provider},
    model::Access,
    transport::{self, Event, Request},
};

/// How long a server on the person's own network may take to say what it is.
const SHORT: Duration = Duration::from_secs(3);

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Window {
    pub confirmed: bool,
    pub read: Option<usize>,
}

/// How much of a chat this model reads at once, if its server is Ollama. Only Ollama is asked to
/// load the model: another server could take that for a question and charge for it. `waits` is
/// called when loading takes long.
pub(crate) fn window(
    access: &Access<'_>,
    provider: &Provider,
    cancel: &AtomicBool,
    waits: &dyn Fn(),
) -> Window {
    if provider.url.scheme() != "http"
        || provider.format != Format::ChatCompletions
        || !provider.url.path().ends_with("/v1/chat/completions")
    {
        return Window::default();
    }
    let ask = |path, body, patience| ask(access, provider, cancel, (path, body), patience, waits);
    let about = ask("/api/version", None, SHORT);
    let version = about.and_then(|body| serde_json::from_str::<Value>(&body).ok());
    if !version.is_some_and(|body| {
        body["version"]
            .as_str()
            .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    }) {
        return Window::default();
    }
    // Another server may have the first address too. Only one that has this one is Ollama.
    let loaded = ask(
        chat::PATH,
        Some(chat::load(provider)),
        transport::FIRST_WORD,
    );
    if loaded.is_none() {
        return Window::default();
    }
    Window {
        confirmed: true,
        read: ask("/api/ps", None, SHORT).and_then(|body| read_window(&body, &provider.model)),
    }
}

/// Every native request must still be for the account and model that were probed.
fn same_model(first: &Provider, second: &Provider) -> bool {
    first.url == second.url
        && first.format == second.format
        && first.provider_id == second.provider_id
        && first.model == second.model
        && first.context_window == second.context_window
}

/// The whole answer, if the server gives one in time.
fn ask(
    access: &Access<'_>,
    provider: &Provider,
    cancel: &AtomicBool,
    (path, request): (&'static str, Option<Value>),
    patience: Duration,
    waits: &dyn Fn(),
) -> Option<String> {
    let end = Instant::now() + patience;
    let mut quiet = Some(Instant::now() + transport::QUIET).filter(|quiet| *quiet < end);
    let (_, answer) = transport::start(access, |actual| {
        if !same_model(provider, actual) {
            return Err("The account changed during the request.".into());
        }
        Ok(Request::Ollama(path, request))
    })
    .ok()?;
    let mut body: Option<String> = None;
    loop {
        let now = Instant::now();
        if now >= end {
            return None;
        }
        if quiet.is_some_and(|quiet| now >= quiet) {
            quiet = None;
            waits();
        }
        let left = quiet.unwrap_or(end).saturating_duration_since(now);
        match answer.next(cancel, left) {
            Some(Event::Silent) => {}
            Some(Event::Accepted(_)) => body = Some(String::new()),
            Some(Event::Line(line)) => {
                if let Some(body) = &mut body {
                    body.push_str(&line);
                }
            }
            Some(Event::Broken(_)) => return body,
            _ => return None,
        }
    }
}

fn read_window(body: &str, model: &str) -> Option<usize> {
    let value: Value = serde_json::from_str(body).ok()?;
    let name = tagged(model);
    value["models"].as_array()?.iter().find_map(|entry| {
        let matches = ["name", "model"].iter().any(|field| {
            entry[*field]
                .as_str()
                .is_some_and(|value| tagged(value) == name)
        });
        matches
            .then(|| {
                entry["context_length"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n > 0)
            })
            .flatten()
    })
}

fn tagged(name: &str) -> String {
    if name
        .rsplit('/')
        .next()
        .is_some_and(|part| part.contains(':'))
    {
        name.to_owned()
    } else {
        format!("{name}:latest")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_running_model_must_match_and_have_a_positive_window() {
        let body = r#"{"models":[{"name":"other:latest","context_length":2048},{"name":"model:latest","context_length":4096}]}"#;
        assert_eq!(read_window(body, "model"), Some(4096));
        assert_eq!(read_window(body, "model:latest"), Some(4096));
        assert_eq!(read_window(body, "model:other"), None);
        assert_eq!(
            read_window(
                r#"{"models":[{"model":"model","context_length":32768}]}"#,
                "model:latest"
            ),
            Some(32768)
        );
        assert_eq!(
            read_window(
                r#"{"models":[{"name":"model","context_length":0}]}"#,
                "model"
            ),
            None
        );
        assert_eq!(
            read_window(r#"{"models":[{"name":"model"}]}"#, "model"),
            None
        );
        assert_eq!(read_window("not json", "model"), None);
    }

    #[test]
    fn https_never_starts_a_probe() {
        let provider = Provider::new(
            Some("https://localhost/v1".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let accounts = crate::options::Accounts::from_start(Ok(provider.clone()), "");
        let selection = accounts.read().initial();
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let cancel = AtomicBool::new(false);
        assert_eq!(
            window(&access, &provider, &cancel, &|| {}),
            Window::default()
        );
    }
}
