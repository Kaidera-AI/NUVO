// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One read-only conversation for each member.

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    client::{Allowance, Client},
    compaction::window,
    config::{Format, Provider},
    messages::Stop,
    model::{self, Access, Gate, Reply, RequestError, Role},
    options::{Accounts, Selection},
    pictures::Part,
    store::Item,
};

use super::{
    text::SYSTEM,
    types::{Act, Failure, Key, Seat, Turn, letter},
};

// Councils opened with the earlier minimum can still use their saved models.
const MIN_WINDOW: usize = 64_000;
pub(super) const OUTPUT_TOKENS: usize = 4_000;
pub(super) const INPUT_OVERHEAD: usize = 2_000;
const PURPOSE: &str = "council";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Conversation {
    pub id: String,
    pub messages: Vec<Message>,
    /// The last user message is this job's already-saved prompt.
    pub pending: Option<Key>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Message {
    User(String),
    Assistant(String),
}

impl Message {
    fn item(&self, first: bool) -> Item {
        match self {
            Self::User(text) if first => Item::User {
                text: text.clone(),
                // Some formats merge consecutive user turns. Keep the evidence in its own block.
                parts: vec![Part::Text { text: text.clone() }],
            },
            Self::User(text) => Item::user(text.clone()),
            Self::Assistant(text) => Item::Assistant {
                text: text.clone(),
                calls: Vec::new(),
                reasoning: None,
            },
        }
    }

    pub(crate) fn text(&self) -> &str {
        match self {
            Self::User(text) | Self::Assistant(text) => text,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AskError {
    Failed(Failure),
    /// The provider's filter or the model itself refused: the words with which it did, if any,
    /// and what stands behind them. The whole council ends.
    Stopped(Failure, Option<String>, String),
    Money,
}

impl From<Failure> for AskError {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

/// A call must return when cancelled. The coordinator may discard an answer after its deadline.
pub(crate) trait Ask: Sync {
    fn ask(
        &self,
        seat: Seat,
        history: &Conversation,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<String, AskError>;

    /// Clean evidence and replies before they go into a record.
    fn clean(&self, words: String) -> String {
        words
    }
}

pub(crate) struct Models<'a> {
    pub accounts: &'a Accounts,
    pub client: &'a Client,
    pub session: &'a str,
    pub stop: &'a AtomicBool,
    pub selections: Vec<Option<Selection>>,
}

impl Ask for Models<'_> {
    fn ask(
        &self,
        seat: Seat,
        history: &Conversation,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<String, AskError> {
        let selection = self
            .selections
            .get(usize::from(seat))
            .and_then(Option::as_ref)
            .ok_or(Failure::Gone)?;
        if !self.client.shows_council() {
            return Err(Failure::Denied.into());
        }
        let (provider, redactions) = {
            let registry = self.accounts.read();
            // Keep the known headers alive if the account is changed while it answers.
            (
                registry.provider(Some(selection)).map_err(from_request)?,
                registry.redactions(),
            )
        };
        if history.messages.iter().any(|message| {
            redactions
                .secret_values()
                .any(|secret| message.text().contains(secret))
        }) {
            return Err(Failure::Denied.into());
        }
        let body = request(&provider, history)?;
        let gate = Call {
            allowance: Allowance {
                client: self.client,
                session: self.session,
                cancel,
            },
            stop: self.stop,
            end,
        };
        let access = Access {
            accounts: self.accounts,
            selection: Some(selection),
            host: Some((self.client, self.session)),
            role: Role::Worker,
            gate: Some(&gate),
            step: PURPOSE,
        };
        let answer = model::stream(
            &access,
            |current| {
                if gate.stopped() {
                    return Err(tagged("council_cancelled"));
                }
                if !same_provider(&provider, current) {
                    return Err(tagged("model_gone"));
                }
                // The same question goes out again when the connection broke.
                Ok((body.clone(), false))
            },
            cancel,
            PURPOSE,
            |_| {},
        );

        let details = |reply: &Reply| {
            let stopped = reply.stopped.as_ref();
            stopped.map_or_else(String::new, |stopped| stopped.behind_words())
        };
        match answer {
            // A no that has begun counts also when the time or a Stop cut it off.
            Ok((_, reply)) if reply.filtered => Err(AskError::Stopped(
                Failure::Filtered,
                reply.filter_words.clone(),
                details(&reply),
            )),
            Ok((_, reply)) if reply.refused() => {
                let details = reply.stopped.as_ref().map(|stopped| stopped.details());
                Err(AskError::Stopped(
                    Failure::Refused,
                    Some(redactions.redact(reply.text)).filter(|words| !words.is_empty()),
                    details.unwrap_or_default(),
                ))
            }
            Err(error) if error.is_final() => {
                let stopped = error.stopped().map(|(_, stopped)| stopped.details());
                let details = stopped.unwrap_or_default();
                Err(AskError::Stopped(Failure::Unexplained, None, details))
            }
            _ if Instant::now() >= end => Err(Failure::Timeout.into()),
            Ok((_, reply)) if reply.cancelled && cancel.load(Ordering::Acquire) => {
                Err(Failure::Interrupted.into())
            }
            Ok((_, reply)) if reply.cancelled => Err(Failure::Timeout.into()),
            Ok((_, reply)) if reply.saw_call || !reply.calls.is_empty() => {
                Err(Failure::Refused.into())
            }
            Ok((_, reply)) if reply.provider_stop == Some(Stop::Context) => {
                Err(Failure::TooLarge.into())
            }
            Ok((_, reply)) if reply.cut_short => Ok(String::new()),
            Ok((provider, reply))
                if (provider.format == Format::ChatCompletions && !reply.complete)
                    || !matches!(reply.provider_stop, None | Some(Stop::End | Stop::Sequence)) =>
            {
                Err(Failure::Refused.into())
            }
            Ok((_, reply)) => Ok(redactions.redact(reply.text)),
            Err(error)
                if error.message == model::EMPTY
                    && error
                        .data
                        .as_ref()
                        .is_none_or(|data| data["reason"].is_null()) =>
            {
                Ok(String::new())
            }
            Err(_) if gate.cancelled() => Err(Failure::Interrupted.into()),
            Err(error) => Err(from_request(error)),
        }
    }

    fn clean(&self, words: String) -> String {
        self.accounts.redact(words)
    }
}

pub(super) fn request(provider: &Provider, history: &Conversation) -> Result<Value, Failure> {
    let window = window(provider)
        .filter(|&window| window >= MIN_WINDOW)
        .ok_or(Failure::TooLarge)?;
    let output = provider
        .max_output
        .unwrap_or(OUTPUT_TOKENS)
        .min(OUTPUT_TOKENS);
    let mut limited = provider.clone();
    limited.max_output = Some(output);
    let items = history
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| message.item(index == 0))
        .collect::<Vec<_>>();
    let mut body = model::request(&limited, SYSTEM, &items, &json!([]), &history.id, None);
    // Some APIs reject even an empty schema.
    if let Value::Object(fields) = &mut body {
        fields.remove("tools");
        // OpenAI refuses every request on a ChatGPT plan that names a limit.
        if provider.format == Format::Responses && provider.plan.is_none() {
            fields.insert("max_output_tokens".into(), json!(output));
        }
    }
    // Count the escaped request and leave room for provider framing and the answer.
    if input_tokens(&body) + output + INPUT_OVERHEAD > window {
        return Err(Failure::TooLarge);
    }
    Ok(body)
}

pub(super) fn input_tokens(body: &Value) -> usize {
    let mut chars = 0;
    let mut ascii = 0usize;
    for ch in body.to_string().chars() {
        chars += 1;
        ascii += usize::from(ch.is_ascii());
    }
    ascii.div_ceil(3) + (chars - ascii)
}

fn same_provider(first: &Provider, second: &Provider) -> bool {
    first.selection_id == second.selection_id
        && first.url == second.url
        && first.model == second.model
        && first.format == second.format
        && first.effort == second.effort
        && first.context_window == second.context_window
        && first.max_output == second.max_output
        && first.adaptive_thinking == second.adaptive_thinking
}

struct Call<'a> {
    allowance: Allowance<'a>,
    stop: &'a AtomicBool,
    end: Instant,
}

impl Call<'_> {
    fn cancelled(&self) -> bool {
        // Stop can arrive while the app is answering an allowance.
        self.stop.load(Ordering::Acquire) || self.allowance.cancel.load(Ordering::Acquire)
    }

    fn stopped(&self) -> bool {
        self.cancelled() || Instant::now() >= self.end
    }
}

impl Gate for Call<'_> {
    fn allow(&self, model: &str, purpose: &str) -> Result<Option<f64>, RequestError> {
        if self.stopped() {
            return Err(tagged("council_cancelled"));
        }
        self.allowance.allow(model, purpose)
    }
}

fn tagged(kind: &str) -> RequestError {
    let mut error = RequestError::from("NUVO could not ask this member.");
    error.data = Some(json!({"kind": kind}).into());
    error
}

fn from_request(error: RequestError) -> AskError {
    let data = error.data.map_or(Value::Null, |data| *data);
    if data["reason"] == "budget" {
        return AskError::Money;
    }
    let failure = match (data["reason"].as_str(), data["kind"].as_str()) {
        (Some(_), _) => Failure::Denied,
        (_, Some("model_gone" | "budget_reached")) => Failure::Gone,
        (_, Some("access_refused")) => Failure::Refused,
        (_, _) if data["status"] == 408 || data["providerCode"] == "timeout_error" => {
            Failure::Timeout
        }
        (_, _) if error.overflow => Failure::TooLarge,
        _ => Failure::Transport,
    };
    failure.into()
}

pub(crate) struct Names {
    ascii: Vec<(String, Option<Seat>)>,
    other: Vec<(String, Option<Seat>)>,
}

impl Names {
    pub(crate) fn new(members: &[(String, String)]) -> Self {
        let mut names = BTreeMap::new();
        for (seat, (selected, shown)) in members.iter().enumerate() {
            let Some(seat) = Seat::try_from(seat).ok() else {
                continue;
            };
            let mut labels = vec![selected.clone(), shown.clone()];
            if let Some((account, model)) = selected.split_once('/') {
                labels.extend([account.into(), model.into()]);
                if model.contains('-') {
                    labels.push(model.replace('-', " "));
                }
            }
            for mut name in labels.into_iter().filter(|name| !name.is_empty()) {
                name.make_ascii_lowercase();
                names
                    .entry(name)
                    .and_modify(|previous| {
                        if *previous != Some(seat) {
                            *previous = None;
                        }
                    })
                    .or_insert(Some(seat));
            }
        }
        let (ascii, other) = names.into_iter().partition(|(name, _)| name.is_ascii());
        Self { ascii, other }
    }

    pub(crate) fn mask(&self, words: &str) -> String {
        self.mask_with(words, false)
    }

    pub(crate) fn mask_seats(&self, words: &str) -> String {
        self.mask_with(words, true)
    }

    fn mask_with(&self, words: &str, seats: bool) -> String {
        let folded = words.to_ascii_lowercase();
        let mut result = String::new();
        let mut end = 0;
        let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
        for (start, ch) in words.char_indices() {
            if start < end {
                continue;
            }
            let found = self
                .ascii
                .iter()
                .filter(|(name, _)| folded[start..].starts_with(name.as_str()))
                .map(|(name, seat)| (name.len(), *seat))
                .chain(self.other.iter().filter_map(|(name, seat)| {
                    name_prefix(&words[start..], name).map(|len| (len, *seat))
                }))
                .filter_map(|(length, seat)| {
                    let finish = start + length;
                    // An account called "oak" is a name in "ask oak", but not in "oaks".
                    let before = words[..start].chars().next_back();
                    let after = words[finish..].chars().next();
                    (!(is_word(ch) && before.is_some_and(is_word))
                        && !(words[start..finish]
                            .chars()
                            .next_back()
                            .is_some_and(is_word)
                            && after.is_some_and(is_word)))
                    .then_some((finish, seat))
                })
                .reduce(|left, right| match left.0.cmp(&right.0) {
                    std::cmp::Ordering::Less => right,
                    std::cmp::Ordering::Greater => left,
                    std::cmp::Ordering::Equal => {
                        (left.0, if left.1 == right.1 { left.1 } else { None })
                    }
                });
            if let Some((finish, seat)) = found {
                result.push_str(&words[end..start]);
                if let Some(seat) = seat.filter(|_| seats) {
                    result.push_str(&letter(seat));
                } else {
                    result.push_str("a member");
                }
                end = finish;
            }
        }
        result.push_str(&words[end..]);
        result
    }

    pub(crate) fn mask_turn(&self, turn: &mut Turn) {
        let mask = |words: &mut String| *words = self.mask(words);
        mask(&mut turn.line);
        mask(&mut turn.full);
        for act in &mut turn.acts {
            match act {
                Act::Point(words)
                | Act::Raise(_, words)
                | Act::Defend(_, words)
                | Act::Close(_, words)
                | Act::Keep(_, words)
                | Act::Sentence(_, words)
                | Act::Object(_, words) => mask(words),
                Act::Holds(_, words, why)
                | Act::Change(_, words, why)
                | Act::Replace(_, words, why) => {
                    mask(words);
                    mask(why);
                }
                Act::Sign => {}
            }
        }
    }
}

fn name_prefix(words: &str, name: &str) -> Option<usize> {
    let mut rest = words.chars();
    for expected in name.chars() {
        if !rest.next()?.to_lowercase().eq(expected.to_lowercase()) {
            return None;
        }
    }
    Some(words.len() - rest.as_str().len())
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::{Arc, Mutex},
        thread,
        time::Duration,
    };

    use super::{super::wire::WINDOW, *};
    use crate::client::lock;

    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);

    impl Write for Wire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn request_formats_keep_the_first_evidence_block() {
        let mut history = Conversation {
            id: "kept-seat".into(),
            pending: None,
            messages: vec![
                Message::User("Which queue?".into()),
                Message::User("Answer.".into()),
            ],
        };
        for (format, field, index, output) in [
            ("chat_completions", "messages", 1, "max_tokens"),
            ("responses", "input", 0, "max_output_tokens"),
            ("messages", "messages", 0, "max_tokens"),
        ] {
            let mut provider = Provider::new(
                Some("http://127.0.0.1".into()),
                None,
                Some(format.into()),
                Some("oak-model".into()),
                None,
            )
            .unwrap();
            provider.context_window = Some(MIN_WINDOW);
            let body = request(&provider, &history).unwrap();
            assert_eq!(body[field][index]["content"][0]["text"], "Which queue?");
            assert!(body.get("tools").is_none());
            assert_eq!(body[output], OUTPUT_TOKENS);
            history
                .messages
                .push(Message::User("\\".repeat(MIN_WINDOW / 2)));
            assert!(request(&provider, &history).is_ok());
            history.messages.pop();
            history.messages.push(Message::User("é".repeat(MIN_WINDOW)));
            assert_eq!(request(&provider, &history), Err(Failure::TooLarge));
            history.messages.pop();
            provider.plan = Some("chatgpt");
            if format == "responses" {
                let body = request(&provider, &history).unwrap();
                assert!(body.get(output).is_none(), "{body}");
            }
        }
    }

    #[test]
    fn a_window_that_nobody_listed_is_the_least_a_council_takes() {
        let provider = |url: &str| {
            let format = Some("chat_completions".into());
            Provider::new(Some(url.into()), None, format, Some("oak".into()), None).unwrap()
        };
        let mut far = provider("https://models.example");
        assert_eq!(window(&far), Some(WINDOW));
        let history = |length: usize| Conversation {
            id: "one".into(),
            messages: vec![Message::User("é".repeat(length))],
            pending: None,
        };
        assert!(request(&far, &history(1000)).is_ok());
        assert_eq!(request(&far, &history(WINDOW)), Err(Failure::TooLarge));
        far.context_window = Some(200_000);
        assert_eq!(window(&far), Some(200_000));
        // It may leave out the oldest words without a word.
        assert_eq!(window(&provider("http://127.0.0.1")), None);
    }

    #[test]
    fn only_the_card_budget_stops_all_members() {
        for (data, expected) in [
            (json!({"reason":"budget"}), AskError::Money),
            (json!({"reason":"refused"}), Failure::Denied.into()),
            (json!({"kind":"budget_reached"}), Failure::Gone.into()),
            (json!({"status":408}), Failure::Timeout.into()),
        ] {
            let mut error = RequestError::from("The request ended.");
            error.data = Some(data.into());
            assert_eq!(from_request(error), expected);
        }
    }

    #[test]
    fn a_history_with_a_secret_is_denied_before_anything_is_sent() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let key = "fake-key-0123456789";
        let accounts = Accounts::for_host();
        accounts
            .read()
            .set(&json!({
                "providerId": "oak-account",
                "label": "Oak Account",
                "baseUrl": address,
                "headers": {"Authorization": format!("Bearer {key}")},
                "models": [{
                    "id": "oak-model", "format": "openai-chat-completions",
                    "contextWindow": 200_000
                }],
            }))
            .unwrap();
        let selection = accounts
            .read()
            .select(None, "model", "oak-account/oak-model")
            .unwrap();
        let wire = Wire::default();
        let client = Client::new(Box::new(wire.clone()));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/council":true}}}));
        let stop = AtomicBool::new(false);
        let models = Models {
            accounts: &accounts,
            client: &client,
            session: "council-test",
            stop: &stop,
            selections: vec![Some(selection)],
        };
        let history = Conversation {
            id: "secret-seat".into(),
            pending: None,
            messages: vec![Message::User(format!("Use {key} for the queue."))],
        };
        let answer = models.ask(0, &history, Instant::now() + Duration::from_secs(3), &stop);
        assert_eq!(
            answer,
            Err(AskError::Failed(Failure::Denied)),
            "history carrying a known secret must be denied, got {answer:?}"
        );
        assert!(
            lock(&wire.0).is_empty(),
            "the host must not even be asked for an allowance"
        );
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "the provider must not receive a connection"
        );
    }

    fn read_request(listener: &TcpListener) -> (TcpStream, Value) {
        let end = Instant::now() + Duration::from_secs(3);
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => {
                    // On the Mac it takes over that the listener does not wait.
                    socket.set_nonblocking(false).unwrap();
                    break socket;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < end);
                    thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("{error}"),
            }
        };
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut length = None;
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; length.unwrap()];
        reader.read_exact(&mut body).unwrap();
        (socket, serde_json::from_slice(&body).unwrap())
    }

    #[test]
    fn a_real_request_has_no_tools_or_names_and_reports_cancelled_usage() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let accounts = Accounts::for_host();
        accounts
            .read()
            .set(&json!({
                "providerId": "oak-account",
                "label": "Oak Account",
                "baseUrl": address,
                "headers": {},
                "models": [{
                    "id": "oak-model", "label": "Oak Model",
                    "format": "openai-chat-completions", "contextWindow": 200_000
                }],
            }))
            .unwrap();
        let selection = accounts
            .read()
            .select(None, "model", "oak-account/oak-model")
            .unwrap();
        let wire = Wire::default();
        let client = Client::new(Box::new(wire.clone()));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/council":true}}}));
        let stop = AtomicBool::new(false);
        let models = Models {
            accounts: &accounts,
            client: &client,
            session: "council-test",
            stop: &stop,
            selections: vec![Some(selection)],
        };
        let names = Names::new(&[
            ("oak-account/oak-model".into(), "Oak Model".into()),
            ("elm-account/elm-model".into(), "Elm Model".into()),
        ]);
        let history = Conversation {
            id: "kept-seat".into(),
            pending: None,
            messages: vec![
                Message::User("Which queue?".into()),
                Message::Assistant("A bounded queue.".into()),
                Message::User(names.mask("elm-account/elm-model suggested backpressure.")),
            ],
        };
        let end = Instant::now() + Duration::from_secs(3);
        thread::scope(|scope| {
            let grant = scope.spawn(|| {
                loop {
                    let ask = serde_json::from_slice::<Value>(&lock(&wire.0)).ok();
                    if let Some(ask) = ask {
                        assert_eq!(ask["method"], "_kaidera/allow");
                        assert_eq!(ask["params"]["purpose"], "council");
                        client.answered(
                            ask["id"].as_u64().unwrap(),
                            json!({"result":{"allow":true}}),
                        );
                        return;
                    }
                    assert!(Instant::now() < end);
                    thread::sleep(Duration::from_millis(1));
                }
            });
            let request = scope.spawn(|| {
                let (mut socket, body) = read_request(&listener);
                let answer = json!({"choices":[{"delta":{"content":"Queue it."},"finish_reason":"stop"}]});
                write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {answer}\n\ndata: [DONE]\n\n").unwrap();
                body
            });
            assert_eq!(models.ask(0, &history, end, &stop).unwrap(), "Queue it.");
            grant.join().unwrap();
            let body = request.join().unwrap();
            assert_eq!(body["model"], "oak-model");
            assert!(body.get("tools").is_none());
            assert_eq!(body["messages"][1]["content"][0]["text"], "Which queue?");
            let messages = body["messages"].to_string();
            for name in [
                "oak-model",
                "elm-model",
                "oak-account",
                "elm-account",
                "Oak Model",
                "Elm Model",
            ] {
                assert!(!messages.contains(name));
            }
            assert!(messages.contains("a member suggested backpressure"));
        });

        let access = Access {
            accounts: &accounts,
            selection: models.selections[0].as_ref(),
            host: Some((&client, models.session)),
            role: Role::Worker,
            gate: None,
            step: PURPOSE,
        };
        for (complete, counted) in [(false, false), (false, true), (true, false)] {
            let start = lock(&wire.0).len();
            let (done, wait) = std::sync::mpsc::channel();
            stop.store(false, Ordering::Release);
            thread::scope(|scope| {
                let listener = &listener;
                scope.spawn(move || {
                    let (mut socket, _) = read_request(listener);
                    let reason = complete.then_some("stop");
                    let mut chunk = json!({"choices":[{"delta":{"content":"Queue it."},"finish_reason":reason}]});
                    if counted {
                        chunk["usage"] = json!({"prompt_tokens":10,"completion_tokens":3});
                    }
                    write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {chunk}\n\n").unwrap();
                    let _ = wait.recv_timeout(Duration::from_secs(3));
                });
                let (_, reply) = model::stream(
                    &access,
                    |provider| Ok((request(provider, &history).unwrap(), false)),
                    &stop,
                    PURPOSE,
                    |piece| {
                        if matches!(piece, model::Piece::Text(_)) {
                            stop.store(true, Ordering::Release);
                        }
                    },
                )
                .unwrap();
                done.send(()).unwrap();
                assert_eq!(reply.cancelled, !complete);
                let bytes = lock(&wire.0);
                let usage: Value = serde_json::from_slice(&bytes[start..]).unwrap();
                assert_eq!(usage["method"], "_kaidera/usage");
                assert_eq!(usage["params"]["call"]["purpose"], PURPOSE);
                let call = &usage["params"]["call"];
                if counted {
                    assert_eq!(call["inputTokens"], 10);
                    assert!(call.get("estimated").is_none());
                } else {
                    assert!(call["inputTokens"].as_u64().unwrap() > 0);
                    assert_eq!(call["estimated"], true);
                }
                assert_eq!(call["outputTokens"], 3);
            });
        }
    }
}
