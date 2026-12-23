// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Shared transport, retries and cancellation for streamed answers.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    client::{Client, POLL},
    completions,
    config::{Format, Provider},
    messages,
    options::{Accounts, Redactions, Registry, Selection},
    overflow, responses,
    store::{Call, Item, Reasoning},
    transport::{self, Event},
};

const TRIES: u32 = 3;
/// How long one request waits in all for a limit that passes by itself.
const PATIENCE: Duration = Duration::from_secs(210);
const WAITING: &str =
    "The provider's limit for this minute is used up. NUVO waits and then goes on by itself.\n";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached_read: u64,
}

impl Usage {
    pub fn add(&mut self, more: Self) {
        self.input = self.input.saturating_add(more.input);
        self.output = self.output.saturating_add(more.output);
        self.cached_read = self.cached_read.saturating_add(more.cached_read);
    }

    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
}

#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    pub calls: Vec<Call>,
    pub usage: Usage,
    pub provider_model: Option<String>,
    pub provider_stop: Option<messages::Stop>,
    pub cut_short: bool,
    /// The provider has said why the answer ends (Chat Completions).
    pub complete: bool,
    pub cancelled: bool,
    pub reasoning: Option<Reasoning>,
    pub pending_calls: std::collections::HashSet<u64>,
}

pub enum Step {
    More(bool),
    Done,
}

pub enum Piece<'a> {
    Text(&'a str),
    Thought(&'a str),
}

#[derive(Debug)]
pub(crate) struct RequestError {
    pub message: String,
    pub data: Option<Value>,
    pub overflow: bool,
    /// What the person already read of the answer.
    pub said: String,
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self {
            message,
            data: None,
            overflow: false,
            said: String::new(),
        }
    }
}

impl From<&str> for RequestError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl RequestError {
    pub(crate) fn connection(registry: &Registry, provider: &Provider) -> Self {
        Failure::new("NUVO could not start its connection.").into_error(registry, provider, false)
    }

    pub(crate) fn choose_model() -> Self {
        Self {
            message: "Choose a model before continuing this chat.".into(),
            data: Some(json!({"kind": "model_gone"})),
            overflow: false,
            said: String::new(),
        }
    }

    pub(crate) fn model_gone(model: &str, legacy: bool) -> Self {
        let (provider, _) = model.split_once('/').unwrap_or((model, ""));
        Self {
            message: if legacy {
                format!(
                    "This chat uses {model}, which is not connected here. Choose another model to continue."
                )
            } else {
                "The selected model is no longer available. Choose another model to continue."
                    .into()
            },
            data: Some(json!({"kind": "model_gone", "providerId": provider, "model": model})),
            overflow: false,
            said: String::new(),
        }
    }

    fn failure(
        registry: &Registry,
        provider: &Provider,
        status: Option<u16>,
        code: Option<&str>,
        text: &str,
        legacy_message: String,
        can_compact: bool,
    ) -> Self {
        let redactions = registry.redactions();
        let code = code.filter(|code| {
            plain_word(code)
                && !redactions
                    .secret_values()
                    .any(|secret| code.contains(secret))
        });
        let (kind, message) = match (status, code) {
            (Some(401 | 403), _) | (_, Some("authentication_error" | "permission_error")) => (
                "access_refused",
                "The provider refused access. Reconnect the account and try again.",
            ),
            (Some(402 | 429), _)
            | (
                _,
                Some(
                    "insufficient_quota"
                    | "billing_error"
                    | "rate_limit_error"
                    | "enforced_spend_limit_reached",
                ),
            ) => (
                "limit_reached",
                "The provider limit was reached. Check the account balance or quota and try again.",
            ),
            _ => (
                "provider_error",
                "The provider could not complete the request.",
            ),
        };
        let overflow = can_compact
            && kind == "provider_error"
            && overflow::refused(
                status,
                text,
                code,
                provider
                    .url
                    .domain()
                    .is_some_and(|host| host == "cerebras.ai" || host.ends_with(".cerebras.ai")),
            );
        let mut data = json!({"kind": kind, "providerId": provider.provider_id, "model": provider.selection_id});
        if let Some(status) = status {
            data["status"] = json!(status);
        }
        if let Some(code) = code {
            data["providerCode"] = json!(code);
        }
        let message = if provider.legacy {
            registry.redact(legacy_message).chars().take(540).collect()
        } else if overflow {
            "The provider says this chat is too long.".into()
        } else {
            message.into()
        };
        Self {
            message,
            data: Some(data),
            overflow,
            said: String::new(),
        }
    }
}

pub(crate) fn plain_word(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

pub(crate) struct Access<'a> {
    pub accounts: &'a Accounts,
    pub selection: Option<&'a Selection>,
    pub order: Option<&'a Client>,
}

impl Access<'_> {
    pub(crate) fn provider(&self) -> Result<Provider, RequestError> {
        self.accounts.read().provider(self.selection)
    }
}

pub fn request(
    provider: &Provider,
    system: &str,
    items: &[Item],
    tools: &Value,
    id: &str,
) -> Value {
    match provider.format {
        Format::ChatCompletions => completions::request(provider, system, items, tools),
        Format::Responses => responses::request(provider, system, items, tools, id),
        Format::Messages => messages::request(provider, system, items, tools),
    }
}

pub fn stream(
    access: &Access<'_>,
    request: impl Fn(&Provider) -> Value,
    cancel: &AtomicBool,
    mut on: impl FnMut(Piece<'_>),
) -> Result<(Provider, Reply), RequestError> {
    let report = |reply: &Reply| {
        if let Some(client) = access.order {
            client.answer_usage(reply.usage);
        }
    };
    let mut attempt = 1;
    let mut limited_since = None;
    'requests: loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("The model request was cancelled.".into());
        }
        let mut messages = messages::Stream::default();
        let (provider, inflight) = transport::start(access, |provider| {
            let body = request(provider);
            if provider.format == Format::Messages {
                messages.request_prefix = Some(messages::request_prefix(&body));
            }
            body
        })?;
        let mut reply = Reply::default();
        let mut started = false;
        // Once the provider accepted the request, only a transient provider refusal may retry.
        let mut taken = false;
        let mut text = Scrub::default();
        let mut thought = Scrub::default();
        let mut retry_after = None;
        let (failure, again) = loop {
            let mut emit = |piece: Piece<'_>| {
                let redactions = access.accounts.read().redactions();
                match piece {
                    Piece::Text(piece) => {
                        text.push(&redactions, piece, |safe| on(Piece::Text(safe)))
                    }
                    Piece::Thought(piece) => {
                        thought.push(&redactions, piece, |safe| on(Piece::Thought(safe)))
                    }
                }
            };
            let failure = match inflight.next(cancel) {
                None => {
                    reply.cancelled = true;
                    reply.calls.clear();
                    flush(access, text, thought, &mut on);
                    if reply.usage != Usage::default() {
                        report(&reply);
                    }
                    let reply = sanitized(access, &provider, reply);
                    return Ok((provider, reply));
                }
                Some(Event::Accepted) => {
                    taken = true;
                    continue;
                }
                Some(Event::Replaced) => continue 'requests,
                Some(Event::Line(line)) => {
                    let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                        continue;
                    };
                    if data == "[DONE]" {
                        if provider.format == Format::ChatCompletions {
                            flush(access, text, thought, &mut on);
                            report(&reply);
                            return finish(access, provider, reply);
                        }
                        continue;
                    }
                    let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                        break (
                            Failure::new("The provider sent an answer NUVO cannot read."),
                            false,
                        );
                    };
                    if let Some(name) = chunk["model"]
                        .as_str()
                        .or(chunk["response"]["model"].as_str())
                    {
                        reply.provider_model = Some(name.to_owned());
                    }
                    let error = chunk
                        .get("error")
                        .filter(|error| !error.is_null())
                        .or_else(|| {
                            chunk["response"]
                                .get("error")
                                .filter(|error| !error.is_null())
                        })
                        .or_else(|| (chunk["type"] == "error").then_some(&chunk));
                    if let Some(error) = error {
                        break (Failure::refused(None, error), !started && passing(error));
                    }
                    let step = match provider.format {
                        Format::ChatCompletions => Ok(Step::More(completions::take(
                            &provider, &mut reply, &chunk, &mut emit,
                        ))),
                        Format::Responses => {
                            responses::take(&provider, &mut reply, &chunk, &mut emit)
                        }
                        Format::Messages => messages
                            .take(&provider, &mut reply, &chunk, &mut emit)
                            .map_err(str::to_owned),
                    };
                    match step {
                        Ok(Step::Done) => {
                            if let Some(reason) = &reply.provider_stop
                                && (*reason == messages::Stop::Schema
                                    || (*reason == messages::Stop::Context && !started))
                            {
                                let error = json!({"code":reason.wire()});
                                break (Failure::refused(None, &error), false);
                            }
                            flush(access, text, thought, &mut on);
                            report(&reply);
                            return finish(access, provider, reply);
                        }
                        Ok(Step::More(any)) => started |= any,
                        Err(error) => break (Failure::new(error), false),
                    }
                    continue;
                }
                Some(Event::Refused {
                    status,
                    body,
                    retry,
                    retry_after: suggested_delay,
                }) => {
                    retry_after = suggested_delay;
                    let body: Value = serde_json::from_str(&body).unwrap_or(Value::String(body));
                    let error = body.get("error").unwrap_or(&body);
                    break (
                        Failure::refused(Some(status), error),
                        if provider.format == Format::Messages {
                            retry.unwrap_or(matches!(status, 408 | 409 | 429 | 500..=599))
                        } else {
                            matches!(status, 408 | 429 | 500..=599)
                        },
                    );
                }
                // Bedrock closes the connection without the last "[DONE]" line.
                Some(Event::Broken(_)) if reply.complete => {
                    flush(access, text, thought, &mut on);
                    report(&reply);
                    return finish(access, provider, reply);
                }
                Some(Event::Broken(why)) => Failure::new(why),
            };
            break (failure, !taken);
        };
        let limit = failure.limit();
        let mut why = failure.into_error(&access.accounts.read(), &provider, !started);
        if reply.usage != Usage::default() {
            report(&reply);
        }
        let now = Instant::now();
        let waited = match limit {
            Limit::Passes => now - *limited_since.get_or_insert(now),
            _ => Duration::ZERO,
        };
        let wait = next_wait(limit, attempt, retry_after, waited);
        if wait.is_none()
            && let Some(message) = retry_after.and_then(long_wait)
        {
            if let Some(data) = &mut why.data {
                data["kind"] = json!("limit_reached");
            }
            why.message = message;
            why.overflow = false;
            flush(access, text, thought, &mut on);
            why.said = sanitized(access, &provider, reply).text;
            return Err(why);
        }
        let Some(wait) = wait.filter(|_| again && !why.overflow) else {
            flush(access, text, thought, &mut on);
            why.said = sanitized(access, &provider, reply).text;
            return Err(why);
        };
        drop(inflight);
        if limit == Limit::Passes && waited.is_zero() {
            on(Piece::Thought(WAITING));
        }
        let until = now + wait;
        while Instant::now() < until {
            if cancel.load(Ordering::Relaxed) {
                return Ok((
                    provider,
                    Reply {
                        cancelled: true,
                        ..Reply::default()
                    },
                ));
            }
            std::thread::sleep(POLL);
        }
        attempt += 1;
    }
}

/// The provider explicitly reported a transient failure after taking the request.
fn passing(error: &Value) -> bool {
    matches!(
        error["code"].as_str().or(error["type"].as_str()),
        Some(
            "server_error"
                | "rate_limit_exceeded"
                | "server_is_overloaded"
                | "slow_down"
                | "overloaded_error"
                | "rate_limit_error"
                | "api_error"
                | "timeout_error"
        )
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    No,
    /// Too many tokens or requests in this minute, or a provider that is overloaded.
    Passes,
    /// An empty balance, or a request that is larger than the limit itself.
    Stays,
}

/// The time before the next try. None when it is time to say that it did not work.
fn next_wait(
    limit: Limit,
    attempt: u32,
    asked: Option<Duration>,
    waited: Duration,
) -> Option<Duration> {
    match limit {
        Limit::Stays => None,
        Limit::No => (attempt < TRIES && asked.and_then(long_wait).is_none())
            .then(|| asked.unwrap_or(Duration::from_secs(1 << attempt))),
        Limit::Passes => {
            let own = Duration::from_secs(1 << attempt.min(5)).min(Duration::from_secs(30));
            let wait = match asked {
                Some(asked) if attempt < TRIES => asked,
                asked => asked.unwrap_or_default().max(own),
            };
            (waited.saturating_add(wait) <= PATIENCE).then_some(wait)
        }
    }
}

struct Failure {
    status: Option<u16>,
    code: Option<String>,
    text: String,
    legacy_message: String,
}

impl Failure {
    fn new(message: impl Into<String>) -> Self {
        Self {
            status: None,
            code: None,
            text: String::new(),
            legacy_message: message.into(),
        }
    }

    fn refused(status: Option<u16>, error: &Value) -> Self {
        let text = error["message"]
            .as_str()
            .or(error.as_str())
            .map_or_else(|| error.to_string(), str::to_owned);
        let code = error["details"]["error_code"]
            .as_str()
            .or(error["code"].as_str())
            .or(error["type"].as_str())
            .map(str::to_owned);
        let legacy_message = match status {
            Some(status) => format!("The provider refused ({status}): {text}"),
            None => format!("The provider stopped: {text}"),
        };
        Self {
            status,
            code,
            text,
            legacy_message,
        }
    }

    fn limit(&self) -> Limit {
        match (self.status, self.code.as_deref()) {
            (_, Some("insufficient_quota" | "billing_error" | "enforced_spend_limit_reached")) => {
                Limit::Stays
            }
            (Some(429), _) if self.text.starts_with("Request too large") => Limit::Stays,
            (Some(429 | 529), _)
            | (
                _,
                Some(
                    "rate_limit_exceeded"
                    | "rate_limit_error"
                    | "slow_down"
                    | "server_is_overloaded"
                    | "overloaded_error",
                ),
            ) => Limit::Passes,
            _ => Limit::No,
        }
    }

    fn into_error(
        self,
        registry: &Registry,
        provider: &Provider,
        can_compact: bool,
    ) -> RequestError {
        let legacy_message = registry
            .redact(self.legacy_message)
            .chars()
            .take(540)
            .collect();
        RequestError::failure(
            registry,
            provider,
            self.status,
            self.code.as_deref(),
            &self.text,
            legacy_message,
            can_compact,
        )
    }
}

/// Retain only a suffix that might be the start of a secret split over two deltas.
#[derive(Default)]
struct Scrub(String);

impl Scrub {
    fn push(&mut self, registry: &Redactions, piece: &str, on: impl FnOnce(&str)) {
        self.0.push_str(piece);
        let hold = registry
            .secret_values()
            .filter_map(|secret| {
                secret
                    .char_indices()
                    .rev()
                    .map(|(end, _)| end)
                    .find(|&end| end > 0 && self.0.ends_with(&secret[..end]))
            })
            .max()
            .unwrap_or_default();
        let mut split = self.0.len() - hold;
        // Redact any full match that begins before the held suffix, even if it
        // ends within that suffix.
        for secret in registry.secret_values() {
            for (start, _) in self.0.match_indices(secret) {
                if start < split {
                    split = split.max(start + secret.len());
                }
            }
        }
        let tail = self.0.split_off(split);
        let safe = registry.redact(std::mem::replace(&mut self.0, tail));
        if !safe.is_empty() {
            on(&safe);
        }
    }
}

fn flush(access: &Access<'_>, text: Scrub, thought: Scrub, on: &mut impl FnMut(Piece<'_>)) {
    if !text.0.is_empty() {
        on(Piece::Text(&access.accounts.redact(text.0)));
    }
    if !thought.0.is_empty() {
        on(Piece::Thought(&access.accounts.redact(thought.0)));
    }
}

/// What the user reads when a provider asks for more than a minute.
fn long_wait(delay: Duration) -> Option<String> {
    if delay <= Duration::from_secs(60) {
        return None;
    }
    let seconds = delay.as_secs();
    let parts: Vec<_> = [
        (seconds / 3600, "hour"),
        (seconds % 3600 / 60, "minute"),
        (seconds % 60, "second"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}{}", if count == 1 { "" } else { "s" }))
    .collect();
    Some(format!(
        "The provider asked to wait {} before retrying. Try again later.",
        parts.join(" and ")
    ))
}

fn sanitized(access: &Access<'_>, provider: &Provider, mut reply: Reply) -> Reply {
    let registry = access.accounts.read().redactions();
    let text_clean = !registry
        .secret_values()
        .any(|secret| reply.text.contains(secret));
    reply.text = registry.redact(reply.text);
    reply.provider_model = reply.provider_model.map(|name| registry.redact(name));
    if let Some(messages::Stop::Other(value)) = &mut reply.provider_stop
        && value.as_ref().is_some_and(|reason| {
            registry
                .secret_values()
                .any(|secret| reason.contains(secret))
        })
    {
        *value = None;
    }
    for call in &mut reply.calls {
        call.id = registry.redact(std::mem::take(&mut call.id));
        call.name = registry.redact(std::mem::take(&mut call.name));
        let mut clean = true;
        if let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments) {
            clean = registry.scrub_value(&mut value);
        }
        if !clean
            || registry
                .secret_values()
                .any(|secret| call.arguments.contains(secret))
        {
            // Skip execution and keep only a safe invalid-arguments marker.
            call.arguments.clear();
        }
    }
    if let Some(reasoning) = &mut reply.reasoning {
        let mut clean = true;
        for item in &mut reasoning.items {
            clean &= registry.scrub_value(item);
        }
        if (!clean || !text_clean) && provider.format == Format::Messages {
            reply.reasoning = None;
        }
    }
    reply
}

fn finish(
    access: &Access<'_>,
    provider: Provider,
    mut reply: Reply,
) -> Result<(Provider, Reply), RequestError> {
    reply = sanitized(access, &provider, reply);
    reply.calls.retain(|call| !call.name.is_empty());
    for (index, call) in reply.calls.iter_mut().enumerate() {
        if call.id.is_empty() {
            call.id = format!("call_{index}_{}", unique());
        }
    }
    if reply.text.is_empty()
        && reply.calls.is_empty()
        && !reply.cut_short
        && reply.provider_stop.is_none()
    {
        return Err(Failure::new("The model sent an empty answer.").into_error(
            &access.accounts.read(),
            &provider,
            false,
        ));
    }
    Ok((provider, reply))
}

pub fn unique() -> String {
    use std::{collections::hash_map::RandomState, hash::BuildHasher, time::SystemTime};
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_millis());
    format!("{now:x}-{:016x}", RandomState::new().hash_one(now))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_of_one_minute_is_waited_out_and_an_empty_balance_is_not() {
        let seconds = Duration::from_secs;
        let mut waited = Duration::ZERO;
        let mut tries = 1;
        while let Some(wait) = next_wait(Limit::Passes, tries, Some(seconds(0)), waited) {
            // A provider that says "at once" is still not asked without a pause.
            assert!(tries < TRIES || wait >= seconds(8));
            waited += wait;
            tries += 1;
        }
        assert!(waited > seconds(120) && waited <= PATIENCE && tries < 12);
        assert_eq!(
            next_wait(Limit::Passes, 1, Some(seconds(59)), Duration::ZERO),
            Some(seconds(59))
        );
        assert_eq!(
            next_wait(Limit::Passes, 1, Some(seconds(3600)), Duration::ZERO),
            None
        );
        assert_eq!(next_wait(Limit::Stays, 1, None, Duration::ZERO), None);
        assert_eq!(
            next_wait(Limit::No, 1, None, Duration::ZERO),
            Some(seconds(2))
        );
        assert_eq!(next_wait(Limit::No, TRIES, None, Duration::ZERO), None);

        let refused = |status, code: &str, message: &str| {
            Failure::refused(Some(status), &json!({"code":code,"message":message})).limit()
        };
        assert!(refused(429, "rate_limit_exceeded", "Slow down") == Limit::Passes);
        assert!(refused(429, "insufficient_quota", "Add credit") == Limit::Stays);
        assert!(refused(429, "rate_limit_exceeded", "Request too large for m") == Limit::Stays);
        assert!(refused(500, "server_error", "Oops") == Limit::No);
    }

    #[test]
    fn only_a_wait_of_more_than_a_minute_is_too_long() {
        for seconds in [0, 1, 60] {
            assert_eq!(long_wait(Duration::from_secs(seconds)), None);
        }
        for (seconds, words) in [
            (61, "1 minute and 1 second"),
            (3600, "1 hour"),
            (7201, "2 hours and 1 second"),
        ] {
            let message = long_wait(Duration::from_secs(seconds)).unwrap();
            assert!(
                message.contains(&format!("wait {words} before")),
                "{message}"
            );
        }
    }
}
