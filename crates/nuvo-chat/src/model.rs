// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Shared transport, retries and cancellation for streamed answers.

use std::{
    cell::Cell,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    calls, chatgpt,
    client::{Client, Doing, POLL},
    compaction::Tracker,
    completions,
    config::{Format, Provider},
    fault::{self, Ended, Fault, Kind},
    google, messages, ollama,
    options::{Accounts, Redactions, Registry, Selection},
    overflow, pictures, responses,
    stopped::{self, Stopped},
    store::{Call, Item, Reasoning},
    transport::{self, Event},
    written::Written,
};

/// What a provider may say about one call. Anything above is no count, and no bill.
const MOST_TOKENS: u64 = 1_000_000_000;
const MOST_COST: f64 = 10_000.0;
const MAX_NAME: usize = 200;
/// So many letters of a key in a row give it away.
const KEY_PART: usize = 8;
const TRIES: u32 = 3;
const COUNCIL_TRIES: u32 = 5;
/// How long one request waits in all for a provider that is full.
const PATIENCE: Duration = Duration::from_secs(600);
/// A member of a council has five minutes for its whole answer.
const COUNCIL_PATIENCE: Duration = Duration::from_secs(210);
const NO_CAPACITY: [&str; 2] = [
    "Waiting: the provider has no capacity just now",
    "The provider has no capacity just now. NUVO waits, up to 10 minutes, and goes on by itself; Stop ends it.\n",
];
const TOO_MANY: [&str; 2] = [
    "Waiting: the provider gets too many requests just now",
    "The provider gets too many requests just now. NUVO waits, up to 10 minutes, and goes on by itself; Stop ends it.\n",
];
/// So a provider without capacity speaks when its code does not say it.
const FULL_WORDS: [&str; 6] = [
    "high demand",
    "peak load",
    "no capacity",
    "at capacity",
    "insufficient capacity",
    "overloaded",
];
const QUIET: [&str; 2] = [
    "Waiting for the model: no word for more than 45 seconds",
    "The model has sent no word for 45 seconds. NUVO goes on waiting; Stop ends it.\n",
];
const SILENT: &str =
    "The provider did not answer for 5 minutes. Send the message again or choose another model.";
const FIRST_SILENT: &str =
    "The provider did not answer for 30 minutes. Send the message again or choose another model.";
const ENDLESS: &str = "The provider kept the connection open for 30 minutes without a word. Send the message again or choose another model.";
pub(crate) const UNREADABLE: &str =
    "The provider sent an answer NUVO cannot read. Try again, or choose another model.";
pub(crate) const EMPTY: &str =
    "The model sent an empty answer. Try again, or choose another model.";
const BUSY: &str = "The provider is busy just now. Try again in a few minutes.";
const MONEY_USED: &str = "The money for this message is used up.";
const UNEXPLAINED: &str = "The provider ended the answer and gave no reason. It may have been a filter, so NUVO does not send the message again by itself.";
const UNFINISHED: &str = "The answer broke off before its end, and the provider gave no reason. It may have been a filter, so NUVO does not send the message again by itself.";
const BROKEN_OFF: &str =
    "The provider ended the answer before it was whole. Try again, or choose another model.";

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cached_read: u64,
    /// The part of the input that was written to the cache.
    pub cached_write: u64,
}

impl Usage {
    pub fn add(&mut self, more: Self) {
        self.input = self.input.saturating_add(more.input);
        self.output = self.output.saturating_add(more.output);
        self.cached_read = self.cached_read.saturating_add(more.cached_read);
        self.cached_write = self.cached_write.saturating_add(more.cached_write);
    }

    pub fn total(self) -> u64 {
        self.input.saturating_add(self.output)
    }
}

#[derive(Debug, Default)]
pub struct Reply {
    pub text: String,
    /// Text not shown yet: it may be the head of a tool call (Chat Completions).
    pub held: String,
    /// The thought at the start of the text whose end has not come yet (Chat Completions).
    pub thinking: Option<String>,
    pub calls: Vec<Call>,
    pub usage: Usage,
    /// What the provider itself says the call cost, in US$.
    pub cost: Option<f64>,
    pub provider_model: Option<String>,
    pub provider_stop: Option<messages::Stop>,
    pub filtered: bool,
    /// The provider's own words about it, for the person.
    pub filter_words: Option<String>,
    /// All that is known when its filter or the model itself refused.
    pub stopped: Option<Box<Stopped>>,
    /// So much of a refusal has come in pieces (Responses).
    pub refusal: String,
    pub cut_short: bool,
    /// The provider has said why the answer ends (Chat Completions).
    pub complete: bool,
    /// The provider's word for the end, if NUVO does not know it.
    pub odd_end: Option<String>,
    pub request_id: Option<String>,
    pub cancelled: bool,
    pub reasoning: Option<Reasoning>,
    pub pending_calls: std::collections::HashSet<u64>,
    /// A native call was sent, even if the provider's stop reason keeps it from running.
    pub saw_call: bool,
}

impl Reply {
    fn interrupt(&mut self) {
        self.cancelled = !self.filtered;
        self.calls.clear();
    }
    /// The provider's filter ended the answer. Its error may say why.
    pub fn mark_filtered(&mut self, error: &Value) {
        self.filtered = true;
        self.provider_stop = Some(messages::Stop::Refusal);
        if let Some(words) = error["message"].as_str().filter(|words| !words.is_empty()) {
            self.filter_words = Some(words.to_owned());
        }
    }

    /// A filter ended the answer, or the model itself refused.
    pub fn refused(&self) -> bool {
        self.filtered || self.provider_stop == Some(messages::Stop::Refusal)
    }

    fn may_have_written_calls(&self) -> bool {
        !self.saw_call
            && self.calls.is_empty()
            && !self.cancelled
            && !self.cut_short
            && !self.filtered
            && matches!(
                self.provider_stop,
                None | Some(messages::Stop::End | messages::Stop::Sequence)
            )
    }

    /// The provider said what the call used.
    fn counted(&self) -> bool {
        self.usage != Usage::default() || self.cost.is_some()
    }

    /// What the call cost, if the provider says it (OpenRouter). It may say it more than once:
    /// zero or nothing later on takes nothing back.
    pub fn charge(&mut self, cost: &Value) {
        let cost = cost
            .as_f64()
            .filter(|cost| (0.0..=MOST_COST).contains(cost));
        if cost.is_some_and(|cost| cost > 0.0) || self.cost.is_none() {
            self.cost = cost;
        }
    }
}

/// A number of tokens, in the place of the one before. Zero, nothing or nonsense later in the
/// answer takes nothing back.
pub fn tokens(saved: &mut u64, count: &Value) {
    if let Some(count) = count
        .as_u64()
        .filter(|count| (1..=MOST_TOKENS).contains(count))
    {
        *saved = count;
    }
}

pub enum Step {
    More(bool),
    Done,
}

pub enum Piece<'a> {
    Text(&'a str),
    Thought(&'a str),
    /// NUVO's own word about what goes on just now.
    Doing(&'a Doing),
    /// The provider refused the pictures. The next request must be without them.
    PicturesRefused(&'a Provider),
}

#[derive(Debug)]
pub(crate) struct RequestError {
    pub message: String,
    pub data: Option<Box<Value>>,
    pub overflow: bool,
    /// What the person already read of the answer.
    pub said: String,
    /// What the provider counted for an answer that was empty.
    pub usage: Usage,
}

impl From<String> for RequestError {
    fn from(message: String) -> Self {
        Self {
            message,
            data: None,
            overflow: false,
            said: String::new(),
            usage: Usage::default(),
        }
    }
}

impl From<&str> for RequestError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl RequestError {
    pub(crate) fn money_used() -> Self {
        let mut error = Self::from(MONEY_USED);
        error.data = Some(json!({"reason": "budget"}).into());
        error
    }
    /// What the provider said about the end of an answer that it had begun, and the model's name.
    pub(crate) fn stopped(&self) -> Option<(&str, Stopped)> {
        let data = self.data.as_deref()?;
        Some((data["model"].as_str()?, Stopped::from_fields(data)?))
    }

    /// A filter or a refusal stopped it, or the provider gave no reason: NUVO sends it nowhere
    /// again by itself.
    pub(crate) fn is_final(&self) -> bool {
        self.stopped().is_some_and(|(_, why)| why.is_final())
    }

    /// An answer that a filter or a refusal of `model` stopped, as an error with all that is
    /// known about it.
    pub(crate) fn halted(message: String, model: &str, stopped: &Stopped) -> Self {
        let mut data = stopped.fields();
        data.insert("kind".into(), "provider_error".into());
        data.insert("model".into(), model.into());
        let mut error = Self::from(message);
        error.data = Some(Value::Object(data).into());
        error
    }

    /// A review error stays safe to show even if the provider quoted the prompt.
    pub(crate) fn review_message(&self) -> &str {
        // These are NUVO's own words. What the provider said in them does not repeat the request.
        if self.is_final() {
            return &self.message;
        }
        self.data
            .as_ref()
            .and_then(|data| data["kind"].as_str())
            .and_then(|kind| provider_failure_message(kind, self.overflow))
            .unwrap_or(&self.message)
    }

    pub(crate) fn connection(registry: &Registry, provider: &Provider) -> Self {
        Failure::new("NUVO could not start its connection.").into_error(registry, provider, false)
    }

    pub(crate) fn choose_model() -> Self {
        Self {
            message: "Choose a model before continuing this chat.".into(),
            data: Some(json!({"kind": "model_gone"}).into()),
            overflow: false,
            said: String::new(),
            usage: Usage::default(),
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
            data: Some(
                json!({"kind": "model_gone", "providerId": provider, "model": model}).into(),
            ),
            overflow: false,
            said: String::new(),
            usage: Usage::default(),
        }
    }

    pub(crate) fn budget_reached(model: &str) -> Self {
        let (provider, _) = model.split_once('/').unwrap_or((model, ""));
        Self {
            message:
                "The budget for this provider is used up. Raise it in KOS or choose another model."
                    .into(),
            data: Some(
                json!({"kind": "budget_reached", "providerId": provider, "model": model}).into(),
            ),
            overflow: false,
            said: String::new(),
            usage: Usage::default(),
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
        let code = code.filter(|code| plain_word(code) && !part_of_a_key(&redactions, code));
        let on_plan = provider.plan.and_then(|_| chatgpt::sentence(status, code));
        let (kind, message) = match (status, code) {
            _ if let Some(of_plan) = on_plan => of_plan,
            (_, Some(google::REFUSED)) => ("access_refused", google::NOT_ACCEPTED),
            (Some(403), _) if google::is_cloud(&provider.url) => {
                ("access_refused", google::NO_RIGHT)
            }
            (Some(401 | 403), _) | (_, Some("authentication_error" | "permission_error")) => (
                "access_refused",
                "The provider refused access. Reconnect the account and try again.",
            ),
            (_, Some("no_capacity" | "engine_overloaded_error")) => ("provider_error", BUSY),
            (Some(402 | 429), _)
            | (
                _,
                Some(
                    "insufficient_quota"
                    | "exceeded_current_quota_error"
                    | "billing_error"
                    | "rate_limit_error"
                    | "enforced_spend_limit_reached",
                ),
            ) => (
                "limit_reached",
                "The provider limit was reached. Check the account balance or quota and try again.",
            ),
            (Some(529), _)
            | (_, Some("overloaded_error" | "server_is_overloaded" | "slow_down")) => {
                ("provider_error", BUSY)
            }
            (Some(404), _) | (_, Some("model_not_found" | "not_found_error")) => (
                "provider_error",
                "The provider does not know this model, or this account may not use it. Choose another model.",
            ),
            (Some(500..=599), _) | (_, Some("server_error" | "api_error" | "timeout_error")) => (
                "provider_error",
                "The provider has a fault of its own just now. Try again in a few minutes, or choose another model.",
            ),
            _ => (
                "provider_error",
                "The provider could not complete the request. Try again, or choose another model.",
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
        if let Some(plan) = provider.plan {
            data["plan"] = json!(plan);
        }
        let message = if let Some(words) = on_plan.and(chatgpt::wrong_with_file(code, text)) {
            words.into()
        } else if on_plan.is_some() {
            message.into()
        } else if provider.legacy {
            registry.redact(legacy_message).chars().take(540).collect()
        } else if overflow {
            "This chat is too long for this model. Open a new chat, or choose a model that reads more.".into()
        } else {
            message.into()
        };
        Self {
            message,
            data: Some(data.into()),
            overflow,
            said: String::new(),
            usage: Usage::default(),
        }
    }
}

fn provider_failure_message(kind: &str, overflow: bool) -> Option<&'static str> {
    Some(match kind {
        "access_refused" => "The provider refused access. Reconnect the account and try again.",
        "limit_reached" => {
            "The provider limit was reached. Check the account balance or quota and try again."
        }
        "provider_error" if overflow => {
            "This chat is too long for this model. Open a new chat, or choose a model that reads more."
        }
        "provider_error" => "The provider could not complete the request.",
        _ => return None,
    })
}

/// A provider may name a part of the key, or a masked one.
pub(crate) fn part_of_a_key(keys: &Redactions, word: &str) -> bool {
    let part = |part: &[u8]| std::str::from_utf8(part).is_ok_and(|part| word.contains(part));
    word.contains("..")
        || keys
            .secret_values()
            .any(|secret| word.contains(secret) || secret.as_bytes().windows(KEY_PART).any(part))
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
    /// Where each call is reported, and the chat it belongs to (an order has none).
    pub host: Option<(&'a Client, &'a str)>,
    pub role: Role,
    /// Asked before every single request, also before a retry (Fusion and council).
    pub gate: Option<&'a dyn Gate>,
    /// What this call is for when two models work on a message: "look", "check", ... or nothing.
    pub step: &'static str,
}

/// Somebody who says whether a request may go out, because it costs money.
pub(crate) trait Gate: Sync {
    /// `model` is `<account>/<model>`. A yes can include the dollars left for the turn.
    fn allow(&self, model: &str, purpose: &str) -> Result<Option<f64>, RequestError>;

    /// Stop the turn when one of its requests spends the remaining money.
    fn money_used(&self, _message: &str) {}
}

/// Whose call it is: the worker's, or one of a second model before or after the work of an order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
    Worker,
    Planner,
    Reviewer,
}

impl Role {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Planner => "planner",
            Self::Reviewer => "reviewer",
        }
    }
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
    picture_text: Option<&str>,
) -> Value {
    let items = &calls::fitting(provider, items);
    match provider.format {
        Format::ChatCompletions => {
            completions::request(provider, system, items, tools, picture_text)
        }
        Format::Responses => responses::request(provider, system, items, tools, id, picture_text),
        Format::Messages => messages::request(provider, system, items, tools, picture_text),
    }
}

pub fn stream(
    access: &Access<'_>,
    request: impl FnMut(&Provider) -> Result<(Value, bool), RequestError>,
    cancel: &AtomicBool,
    purpose: &str,
    on: impl FnMut(Piece<'_>),
) -> Result<(Provider, Reply), RequestError> {
    stream_for_chat(access, request, cancel, purpose, None, on)
}

pub(crate) fn stream_for_chat(
    access: &Access<'_>,
    // What the provider is asked, and whether a picture goes with it.
    request: impl FnMut(&Provider) -> Result<(Value, bool), RequestError>,
    cancel: &AtomicBool,
    // Why it is asked: "answer", "shorten" or "choose".
    purpose: &str,
    tracker: Option<&Tracker>,
    on: impl FnMut(Piece<'_>),
) -> Result<(Provider, Reply), RequestError> {
    stream_with(
        access,
        request,
        cancel,
        purpose,
        on,
        transport::private_provider,
        StreamOptions {
            tracker,
            ..StreamOptions::default()
        },
    )
}

pub(crate) fn stream_once(
    access: &Access<'_>,
    mut request: impl FnMut(&Provider) -> Value,
    cancel: &AtomicBool,
    purpose: &str,
    deadline: Instant,
) -> Result<(Provider, Reply), RequestError> {
    stream_with(
        access,
        |provider| Ok((request(provider), false)),
        cancel,
        purpose,
        |_| {},
        transport::private_provider,
        StreamOptions {
            deadline: Some(deadline),
            ..StreamOptions::default()
        },
    )
}

fn over_budget((left, price): (f64, crate::auto::UsdPrice), usage: Usage, reported: Usage) -> bool {
    // New input that the provider has reported has its full price. The rest may be remembered:
    // the lower price there, so that it does not end the answer too soon.
    let remembered = price.cached_input.unwrap_or(price.input).min(price.input);
    let new = reported.input.saturating_sub(reported.cached_read);
    new as f64 * price.input
        + usage.input.saturating_sub(new) as f64 * remembered
        + usage.output as f64 * price.output
        > left
}

fn stream_over_budget(
    budget: Option<(f64, crate::auto::UsdPrice)>,
    usage: Usage,
    reply: &Reply,
) -> bool {
    // Once the provider has said how the answer ended, there is nothing left to end.
    !reply.complete
        && reply.provider_stop.is_none()
        && budget.is_some_and(|budget| {
            // The provider's own price counts too, when it names one on the way.
            over_budget(budget, usage, reply.usage)
                || reply.cost.is_some_and(|cost| cost > budget.0)
        })
}

fn body_bytes(value: &Value) -> usize {
    match value {
        Value::String(text) => text.len(),
        Value::Array(items) => items.iter().map(body_bytes).sum(),
        Value::Object(fields) => {
            let kind = value["type"].as_str();
            if matches!(kind, Some("input_image" | "image_url" | "image")) {
                return 4 * pictures::TOKENS;
            }
            fields
                .iter()
                .map(|(key, child)| key.len() + body_bytes(child))
                .sum()
        }
        _ => 0,
    }
}

fn written(event: &Value) -> usize {
    let len = |value: &Value| value.as_str().map_or(0, str::len);
    if let Some(delta) = event["choices"][0].get("delta") {
        let arguments: usize = delta["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|call| len(&call["function"]["arguments"]))
            .sum();
        let parts: usize = delta["content"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|part| {
                let thought = part["thinking"].as_array().into_iter().flatten();
                let text = if part["type"] == "text" {
                    len(&part["text"])
                } else {
                    0
                };
                let thought = thought.filter(|part| part["type"] == "text");
                text + thought.map(|part| len(&part["text"])).sum::<usize>()
            })
            .sum();
        return len(&delta["content"])
            + parts
            + len(&delta["refusal"])
            + len(&delta["reasoning_content"]).max(len(&delta["reasoning"]))
            + arguments;
    }
    let delta = &event["delta"];
    len(delta) + len(&delta["text"]) + len(&delta["thinking"]) + len(&delta["partial_json"])
}

fn stop_for_money(gate: Option<&dyn Gate>) -> RequestError {
    let error = RequestError::money_used();
    if let Some(gate) = gate {
        gate.money_used(&error.message);
    }
    error
}

/// Of a call that broke off: what the provider did not say, by NUVO's own count. True if there is
/// any of it. Anthropic says at the start what it was asked, and what it wrote only with the end.
fn fill(reply: &mut Reply, format: Format, estimate: Usage) -> bool {
    if reply.usage == Usage::default() {
        reply.usage = estimate;
        return true;
    }
    let more = format == Format::Messages
        && reply.provider_stop.is_none()
        && estimate.output > reply.usage.output;
    if more {
        reply.usage.output = estimate.output;
    }
    more
}

fn council_usage(reply: &mut Reply, format: Format, taken: bool, estimate: Usage) -> Option<bool> {
    taken.then(|| fill(reply, format, estimate))
}

#[derive(Default)]
struct StreamOptions<'a> {
    tracker: Option<&'a Tracker>,
    deadline: Option<Instant>,
    /// For a test that does not wait for minutes.
    patience: Option<Duration>,
    /// What came of the requests, for the line about a provider that failed.
    met: Met,
}

#[derive(Default)]
struct Met {
    /// The last fault: its kind, status and known code.
    fault: Option<(Kind, Option<u16>, Option<&'static str>)>,
    /// The size of the last request, in tokens as NUVO estimates them.
    size: usize,
    tries: u32,
    waited: Duration,
}

fn stream_with(
    access: &Access<'_>,
    request: impl FnMut(&Provider) -> Result<(Value, bool), RequestError>,
    cancel: &AtomicBool,
    purpose: &str,
    on: impl FnMut(Piece<'_>),
    private_provider: impl Fn(&Provider) -> bool,
    mut options: StreamOptions<'_>,
) -> Result<(Provider, Reply), RequestError> {
    let answer = send(
        access,
        request,
        cancel,
        purpose,
        on,
        private_provider,
        &mut options,
    );
    if let Some((client, session)) = access.host {
        let mut met = options.met;
        let ended = match &answer {
            Ok((_, reply)) if reply.filtered => {
                met.fault = Some((Kind::ContentFilter, None, None));
                Ended::GivenUp
            }
            Ok((_, reply)) if reply.cancelled => Ended::Stopped,
            Ok(_) => Ended::WentOn,
            Err(why) => {
                if met.fault.is_none()
                    && [BROKEN_OFF, UNEXPLAINED]
                        .iter()
                        .any(|end| why.message.starts_with(end))
                {
                    met.fault = Some((Kind::AnswerBrokenOff, None, None));
                }
                Ended::GivenUp
            }
        };
        let model = access.selection.map(|model| model.model.clone());
        let fault = met.fault.map(|(kind, status, code)| Fault {
            model: fault::model(&access.accounts.redact(model.unwrap_or_default())),
            kind,
            status,
            code,
            size: fault::size(met.size),
            tries: met.tries,
            waited: met.waited,
            ended,
        });
        fault::met(client, session, fault, ended == Ended::WentOn);
    }
    answer
}

fn send(
    access: &Access<'_>,
    mut request: impl FnMut(&Provider) -> Result<(Value, bool), RequestError>,
    cancel: &AtomicBool,
    purpose: &str,
    mut on: impl FnMut(Piece<'_>),
    private_provider: impl Fn(&Provider) -> bool,
    options: &mut StreamOptions<'_>,
) -> Result<(Provider, Reply), RequestError> {
    let (tracker, deadline, met) = (options.tracker, options.deadline, &mut options.met);
    // Whether the person has read a word of the answer, or of the thoughts before it.
    let read = Cell::new(false);
    let mut on = |piece: Piece<'_>| {
        read.set(read.get() || matches!(piece, Piece::Text(_) | Piece::Thought(_)));
        on(piece);
    };
    let recover_written = purpose == "answer";
    let purpose = match access.role {
        Role::Planner if purpose == "answer" => "plan",
        Role::Reviewer if purpose == "answer" => "review",
        _ if purpose == "answer" && !access.step.is_empty() => access.step,
        _ => purpose,
    };
    let council = purpose == "council";
    // Nobody reads along in an order, and a run of hours is lost with its last request. So an
    // answer may also begin again after its first words: when the line broke, or the provider fell
    // silent or named a fault that passes. An end without a reason may have been a filter.
    let unread = access.host.is_some_and(|(client, _)| client.is_order());
    let report_usage = |reply: &Reply, provider: &Provider, estimated: bool| {
        if let Some((client, session)) = access.host {
            let registry = access.accounts.read();
            client.call_usage(
                session,
                purpose,
                &registry.redact(provider.selection_id.clone()),
                reply
                    .provider_model
                    .clone()
                    .map(|name| registry.redact(name)),
                (reply.usage, estimated),
                reply.cost,
            );
        }
    };
    let report = |reply: &Reply, provider: &Provider| report_usage(reply, provider, false);
    // For the app only: how full the chat is, is measured with what the provider counted.
    let report_estimate = |reply: &mut Reply, provider: &Provider, estimate: Usage| {
        let counted = std::mem::replace(&mut reply.usage, estimate);
        report_usage(reply, provider, true);
        reply.usage = counted;
    };
    let mut attempt = 1;
    // A provider that is full has tries of its own, so other faults are counted by themselves.
    let mut others = 0;
    let mut limited_since = None;
    let mut told_kind = None;
    // Whether the provider has just named how much it takes in a minute, and whether one wait was left
    // out for it. Only one: a provider may name another number each time.
    let (mut new_limit, mut hurried) = (false, false);
    let patience = match options.patience {
        Some(patience) => patience,
        None if council => COUNCIL_PATIENCE,
        None => PATIENCE,
    };
    // Whether this request goes once more without the thoughts, to see if the server refused them.
    let mut left_out = false;
    let mut without_think = false;
    'requests: loop {
        if cancel.load(Ordering::Relaxed) {
            let stopped = Reply {
                cancelled: true,
                ..Reply::default()
            };
            return Ok((access.provider()?, stopped));
        }
        let left = if let Some(gate) = access.gate {
            let model = access.provider()?.selection_id;
            gate.allow(&model, purpose)?
        } else {
            None
        };
        met.tries = attempt;
        let mut messages = messages::Stream::default();
        let (mut with_pictures, mut with_reasoning) = (false, false);
        let (mut native, mut with_think) = (false, false);
        let mut output = Output::default();
        let mut budget = None;
        let mut estimate = Usage::default();
        let mut asked = Vec::new();
        let mut too_dear = false;
        let begun = transport::start(access, |provider| {
            let mut body;
            (body, with_pictures) = request(provider)?;
            asked = stopped::asked(&body);
            with_reasoning = completions::has_reasoning(provider, &body);
            if left_out {
                completions::leave_reasoning_out(&mut body);
            }
            if recover_written {
                output.written = Written::for_request(provider, &body);
            }
            if provider.format == Format::Messages {
                messages.request_prefix = Some(messages::request_prefix(&body));
            }
            budget = left.zip(provider.price);
            met.size = body_bytes(&body).div_ceil(4);
            // Somebody may stop the answer before the provider has said a number.
            estimate.input = met.size as u64;
            // What is not sent costs nothing.
            too_dear = budget.is_some_and(|budget| over_budget(budget, estimate, Usage::default()));
            if too_dear {
                return Err(RequestError::money_used());
            }
            native = ollama::chat::prepare(
                provider,
                tracker.is_some_and(|tracker| tracker.native_ollama(provider)),
                &mut body,
            );
            if native {
                if without_think && let Some(fields) = body.as_object_mut() {
                    fields.remove("think");
                }
                with_think = body.get("think").is_some();
                Ok(transport::Request::Ollama(ollama::chat::PATH, Some(body)))
            } else {
                Ok(transport::Request::Stream(body))
            }
        });
        if too_dear {
            return Err(stop_for_money(access.gate));
        }
        let (provider, inflight) = begun?;
        let mut reply = Reply::default();
        // Ollama's own form names the thoughts.
        if !native && completions::starts_in_thought(&provider) {
            reply.thinking = Some(String::new());
        }
        let mut started = false;
        // Once the provider accepted the request, only a transient provider refusal may retry.
        let mut taken = false;
        let mut retry_after = None;
        // The last sign of life, and the last word. A model that thinks for long sends only signs.
        let (mut alive, mut said) = (Instant::now(), Instant::now());
        let first_deadline = said + transport::FIRST_WORD;
        let private = private_provider(&provider);
        let mut first_word = false;
        // Whether the person has a reason to wait: a first word, or the line that names the wait.
        let mut told = false;
        // A tool call is shown when it is whole. How much of it came, and the last sign of that.
        let (mut writes, mut shown, mut live) = (0, Instant::now(), Instant::now());
        // What came of an event that some proxies spread over several lines.
        let mut open = String::new();
        let mut output_bytes = 0;
        let mut usage_named = false;
        let mut broken = false;
        // Both are for the person who asks the provider why an answer ended.
        let (mut request_id, mut last_event) = (None::<String>, String::new());
        let stop = |event: &str, body: &Value, error: &Value, request_id: &Option<String>| {
            let mut stopped = Stopped::of(event, body, error, request_id.clone());
            stopped.clean(&access.accounts.read().redactions(), &asked);
            if !error.is_null() {
                stopped.omit_repeated(&stopped::error_words(error), &asked);
            }
            stopped
        };
        let report_council = |reply: &mut Reply, taken: bool, estimate: Usage| {
            if let Some(estimated) = council_usage(reply, provider.format, taken, estimate) {
                report_usage(reply, &provider, estimated);
            }
        };
        let (failure, again) = loop {
            if stream_over_budget(budget, estimate, &reply) {
                drop(inflight);
                let mut error = stop_for_money(access.gate);
                let estimated = fill(&mut reply, provider.format, estimate);
                if !council || taken {
                    report_usage(&reply, &provider, estimated);
                }
                output.flush(access, &mut reply, &mut on);
                error.usage = reply.usage;
                error.said = access.accounts.redact(reply.text);
                return Err(error);
            }
            let mut emit = |piece: Piece<'_>| output.emit(access, piece, &mut on);
            let end = if told {
                if private && !first_word {
                    first_deadline
                } else {
                    (alive + transport::SILENCE).min(said + transport::THINKING)
                }
            } else {
                said + transport::QUIET
            };
            let now = Instant::now();
            let left = deadline.unwrap_or(end).saturating_duration_since(now);
            let event = if deadline.is_some() && left.is_zero() {
                None
            } else {
                inflight
                    .next(cancel, left)
                    .or_else(|| {
                        if council && cancel.load(Ordering::Acquire) {
                            inflight.queued_on_stop()
                        } else {
                            None
                        }
                    })
                    .filter(|_| deadline.is_none_or(|at| Instant::now() < at))
            };
            if let (Some(tracker), Some(Event::Accepted(_) | Event::Refused { .. })) =
                (tracker, &event)
            {
                new_limit = tracker.named(&provider, inflight.minute.load(Ordering::Acquire));
            }
            let failure = match event {
                None if council && reply.complete => {
                    output.complete(access, &mut reply, &mut on);
                    report_council(&mut reply, taken, estimate);
                    return finish(access, provider, reply);
                }
                None => {
                    reply.interrupt();
                    output.flush(access, &mut reply, &mut on);
                    if council {
                        // The question has gone out whole, so its maker may charge for it, also
                        // when the person stops before the first word comes back.
                        report_council(&mut reply, true, estimate);
                    } else if taken || reply.counted() {
                        // Only told: how long the chat is goes by what the provider says.
                        let said = reply.usage;
                        let estimated = fill(&mut reply, provider.format, estimate);
                        report_usage(&reply, &provider, estimated);
                        reply.usage = said;
                    }
                    let reply = sanitized(access, &provider, reply);
                    return Ok((provider, reply));
                }
                Some(Event::Accepted(id)) => {
                    reply.request_id.clone_from(&id);
                    (taken, request_id) = (true, id);
                    alive = Instant::now();
                    continue;
                }
                Some(Event::Replaced) if deadline.is_none() && !council => {
                    without_think = false;
                    continue 'requests;
                }
                Some(Event::Replaced) => Failure::new("The account changed during the request."),
                Some(Event::Silent) if !told => {
                    told = true;
                    emit(Piece::Doing(&doing(QUIET)));
                    continue;
                }
                Some(Event::Silent) if private && !first_word => Failure::own(FIRST_SILENT),
                Some(Event::Silent)
                    if !(private && !first_word) && said.elapsed() >= transport::THINKING =>
                {
                    Failure::own(ENDLESS)
                }
                Some(Event::Silent) => break (Failure::own(SILENT), !taken || unread),
                Some(Event::Line(line)) => {
                    alive = Instant::now();
                    let (chunk, done) = if native {
                        let Some(row) = ollama::chat::decode(&line) else {
                            break (Failure::own(UNREADABLE), false);
                        };
                        row
                    } else {
                        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                            continue;
                        };
                        open.push_str(data);
                        let data = std::mem::take(&mut open);
                        if data == "[DONE]" {
                            if provider.format == Format::ChatCompletions {
                                output.complete(access, &mut reply, &mut on);
                                if council {
                                    report_council(&mut reply, true, estimate);
                                } else if !usage_named && (reply.complete || budget.is_some()) {
                                    report_estimate(&mut reply, &provider, estimate);
                                } else {
                                    report(&reply, &provider);
                                }
                                return finish(access, provider, reply);
                            }
                            continue;
                        }
                        match serde_json::from_str::<Value>(&data) {
                            Ok(chunk) => (chunk, false),
                            Err(error) if error.is_eof() => {
                                open = data;
                                continue;
                            }
                            Err(_) => break (Failure::own(UNREADABLE), false),
                        }
                    };
                    if let Some(name) = chunk["model"]
                        .as_str()
                        .or(chunk["response"]["model"].as_str())
                        .or(chunk["message"]["model"].as_str())
                        .or(chunk["delta"]["model"].as_str())
                    {
                        // A key goes out before the cut: half a key is not known as one.
                        let name = access.accounts.read().redact(name.to_owned());
                        reply.provider_model = Some(name.chars().take(MAX_NAME).collect());
                    }
                    if chunk["type"] != "ping" && (!private || first_word) {
                        said = alive;
                    }
                    if chunk["type"] != "ping" && stopped::event(&chunk) != last_event {
                        last_event = stopped::event(&chunk).to_owned();
                    }
                    // Before the errors: a refusal may come with what was used.
                    match provider.format {
                        Format::ChatCompletions => {
                            usage_named |= chunk["usage"]["prompt_tokens"].as_u64().is_some()
                                || chunk["usage"]["completion_tokens"].as_u64().is_some();
                            completions::count(&mut reply, &chunk);
                        }
                        Format::Responses => responses::count(&mut reply, &chunk),
                        Format::Messages => {}
                    }
                    let error = chunk
                        .get("error")
                        .filter(|error| !error.is_null())
                        .or_else(|| {
                            chunk["response"]
                                .get("error")
                                .filter(|error| !error.is_null())
                        })
                        .or_else(|| (chunk["type"] == "error").then_some(&chunk))
                        // Azure also ends like this when its filter stopped the answer.
                        .or_else(|| broken_off(&chunk).then_some(&Value::Null));
                    if let Some(error) = error {
                        let mut stopped = stop(&last_event, &chunk, error, &request_id);
                        if stopped::by_safety(&chunk, error) || reply.filtered {
                            reply.mark_filtered(error);
                            reply.stopped = Some(stopped.into());
                            output.complete(access, &mut reply, &mut on);
                            report(&reply, &provider);
                            return finish(access, provider, reply);
                        }
                        let status = status_in(error);
                        let failure = if status.is_none() && stopped.says_nothing() {
                            stopped.unexplained = true;
                            Failure::own(UNEXPLAINED)
                        } else if error.is_null() {
                            Failure::own(BROKEN_OFF)
                        } else {
                            Failure::refused(status, error)
                        };
                        // Nobody has read or run anything of it yet, so a full provider is asked
                        // again also when a tool call had begun.
                        let again = (!started || unread) && passing(error)
                            || (!read.get() || unread) && failure.limit() == Limit::Passes;
                        break (failure.with(stopped), again);
                    }
                    let filtered = reply.filtered;
                    let step = match provider.format {
                        Format::ChatCompletions => {
                            let any = completions::take(&provider, &mut reply, &chunk, &mut emit);
                            Ok(if done && !cancel.load(Ordering::Relaxed) {
                                Step::Done
                            } else {
                                Step::More(any)
                            })
                        }
                        Format::Responses => {
                            responses::take(&provider, &mut reply, &chunk, &mut emit)
                        }
                        Format::Messages => messages
                            .take(&provider, &mut reply, &chunk, &mut emit)
                            .map_err(str::to_owned),
                    };
                    let why = &chunk["choices"][0]["content_filter_results"]["error"];
                    // Azure names a filter without an error too, with an answer that is whole.
                    let by_safety = !filtered && stopped::by_safety(&chunk, why);
                    if by_safety && !reply.filtered {
                        reply.mark_filtered(why);
                    }
                    // The filter may stop an answer in which the model had begun to refuse.
                    if by_safety || reply.stopped.is_none() && reply.refused() {
                        let stopped = stop(&last_event, &chunk, why, &request_id);
                        reply.stopped = Some(stopped.into());
                    }
                    output_bytes += written(&chunk);
                    estimate.input = estimate.input.max(reply.usage.input);
                    estimate.output = (output_bytes.div_ceil(4) as u64).max(reply.usage.output);
                    if stream_over_budget(budget, estimate, &reply)
                        && !matches!(step, Ok(Step::Done))
                    {
                        continue;
                    }
                    match step {
                        Ok(Step::Done) => {
                            if let Some(reason) = &reply.provider_stop
                                && (*reason == messages::Stop::Schema
                                    || (*reason == messages::Stop::Context && !started))
                            {
                                let error = json!({"code":reason.wire()});
                                let stopped = stop(&last_event, &chunk, &error, &request_id);
                                break (Failure::refused(None, &error).with(stopped), false);
                            }
                            output.complete(access, &mut reply, &mut on);
                            report(&reply, &provider);
                            return finish(access, provider, reply);
                        }
                        Ok(Step::More(any)) => {
                            if !reply.may_have_written_calls() {
                                output.release(access, &mut on);
                            }
                            started |= any;
                            told |= any;
                            if any && private && !first_word {
                                first_word = true;
                                said = alive;
                            }
                            if any && std::mem::take(&mut left_out) {
                                completions::without_reasoning(&provider);
                            }
                            match call_piece(provider.format, &chunk) {
                                0 if any => shown = Instant::now(),
                                0 => {}
                                piece => {
                                    if writes == 0 {
                                        live = Instant::now();
                                    }
                                    writes += piece;
                                    let long = shown.elapsed() >= transport::QUIET;
                                    if long || live.elapsed() >= transport::LIVE {
                                        live = Instant::now();
                                        let mut doing = writing(writes);
                                        if long {
                                            (told, shown) = (true, live);
                                        } else {
                                            // Words that stay in the chat come only now and then.
                                            doing.said.clear();
                                        }
                                        // Past the thoughts: they may hold back half of a key.
                                        on(Piece::Doing(&doing));
                                    }
                                }
                            }
                        }
                        Err(error) => {
                            let mut stopped = stop(&last_event, &chunk, &Value::Null, &request_id);
                            let failure = if chunk["type"] == "message_stop"
                                && reply.provider_stop.is_none()
                            {
                                stopped.unexplained = true;
                                Failure::own(UNEXPLAINED)
                            } else {
                                Failure::new(error)
                            };
                            break (failure.with(stopped), false);
                        }
                    }
                    continue;
                }
                Some(Event::Refused {
                    status,
                    body,
                    retry,
                    retry_after: suggested_delay,
                    request_id,
                }) => {
                    retry_after = suggested_delay;
                    let event = format!("HTTP {status}");
                    let failure = match Failure::http(status, &body) {
                        Ok((mut failure, error)) => {
                            failure.guard(&stop(&event, &Value::Null, &error, &request_id));
                            failure
                        }
                        Err(filtered) => {
                            let (body, error) = *filtered;
                            let stopped = stop(&event, &body, &error, &request_id);
                            reply.mark_filtered(&error);
                            reply.stopped = Some(stopped.into());
                            if !council {
                                report(&reply, &provider);
                            }
                            return finish(access, provider, reply);
                        }
                    };
                    break (
                        failure,
                        if provider.format == Format::Messages {
                            retry.unwrap_or(matches!(status, 408 | 409 | 429 | 500..=599))
                        } else {
                            matches!(status, 408 | 429 | 500..=599)
                        },
                    );
                }
                // Bedrock closes the connection without the last "[DONE]" line.
                Some(Event::Broken(_)) if reply.complete => {
                    output.complete(access, &mut reply, &mut on);
                    if council {
                        report_council(&mut reply, taken, estimate);
                    } else if provider.format == Format::ChatCompletions && !usage_named && taken {
                        report_estimate(&mut reply, &provider, estimate);
                    } else if reply.counted() {
                        report(&reply, &provider);
                    }
                    return finish(access, provider, reply);
                }
                Some(Event::Broken(why)) if taken => {
                    broken = true;
                    let mut stopped = Stopped::broken(&last_event, request_id.clone());
                    stopped.unexplained = started
                        && why == transport::BROKE_OFF
                        && reply
                            .provider_stop
                            .as_ref()
                            .and_then(messages::Stop::wire)
                            .is_none();
                    stopped.clean(&access.accounts.read().redactions(), &[]);
                    let again = unread && why == transport::LINE_BROKE;
                    let why = if stopped.unexplained { UNFINISHED } else { why };
                    break (Failure::own(why).with(stopped), again);
                }
                Some(Event::Broken(why)) => Failure::own(why),
            };
            break (failure, !taken);
        };
        // A no stays a no, also when the answer then breaks off or ends with a fault.
        if reply.refused() {
            reply.filtered |= provider.format == Format::Messages;
            let first = reply.stopped.as_ref();
            if first.is_none_or(|stopped| stopped.says_nothing())
                && let Some(mut stopped) = failure.stopped
            {
                // The refusal is the reason.
                stopped.unexplained = false;
                reply.stopped = Some(stopped.into());
            }
            output.complete(access, &mut reply, &mut on);
            // The rest of a call may be missing.
            reply.calls.clear();
            if council {
                report_council(&mut reply, taken, estimate);
            } else if broken && provider.format == Format::ChatCompletions && !usage_named {
                report_estimate(&mut reply, &provider, estimate);
            } else if reply.counted() {
                report(&reply, &provider);
            }
            return finish(access, provider, reply);
        }
        if council {
            report_council(&mut reply, taken, estimate);
        }
        if !council && !started && with_think && ollama::chat::refuses_think(&failure.text) {
            without_think = true;
            drop(inflight);
            continue;
        }
        if with_pictures && !started && pictures::refused(failure.status, &failure.text) {
            drop(inflight);
            output.release(access, &mut on);
            on(Piece::PicturesRefused(&provider));
            continue;
        }
        if !native
            && !council
            && !started
            && matches!(failure.status, Some(400 | 422))
            && with_reasoning
            && !left_out
            && !overflow::refused(
                failure.status,
                &failure.text,
                failure.code.as_deref(),
                false,
            )
        {
            left_out = true;
            drop(inflight);
            output.release(access, &mut on);
            continue;
        }
        let limit = failure.limit();
        let code = failure
            .code
            .as_deref()
            .map(|code| fault::known(code).map_or("other", |(code, _)| code));
        let (kind, status) = (failure.kind(), failure.status);
        // A council shows nothing of an answer before it is whole, so it asks again also when the
        // connection broke in the middle.
        let again = again || (council && (failure.own || limit == Limit::Passes));
        let mut why = failure.into_error(
            &access.accounts.read(),
            &provider,
            !started && kind != Kind::NoCapacity,
        );
        let kind = if why.overflow {
            Kind::RequestTooLarge
        } else {
            kind
        };
        met.fault = Some((kind, status, code));
        if !council {
            // Anthropic counts what it was asked before the first word, and the words at the end.
            let more = unread
                && reply.counted()
                && reply.provider_stop.is_none()
                && estimate.output > reply.usage.output;
            if more {
                reply.usage.output = estimate.output;
            }
            if broken && provider.format == Format::ChatCompletions && !usage_named {
                report_estimate(&mut reply, &provider, estimate);
            } else if reply.counted() {
                report_usage(&reply, &provider, more);
            } else if unread && output_bytes > 0 {
                // The order goes on, and who set it a limit has to know of this answer too.
                report_estimate(&mut reply, &provider, estimate);
            }
        }
        if deadline.is_some() || (council && why.is_final()) {
            return Err(why);
        }
        let now = Instant::now();
        let waited = match limit {
            Limit::Passes => now - *limited_since.get_or_insert(now),
            _ => Duration::ZERO,
        };
        // A member that is out stays out, and with it what the others paid for. It gets half a
        // minute, for a network that is away for a moment.
        let tries = if council { COUNCIL_TRIES } else { TRIES };
        others += u32::from(limit == Limit::No);
        let tried = if limit == Limit::No { others } else { attempt };
        let wait = next_wait(limit, tried, tries, retry_after, waited, patience);
        // A single wait that is too long has words of its own.
        let spent = limit == Limit::Passes
            && wait.is_none()
            && again
            && !council
            && retry_after.is_none_or(|asked| asked <= patience);
        if spent {
            why.message = gave_up(kind, waited);
        }
        if wait.is_none()
            && !spent
            && let Some(message) = retry_after.and_then(long_wait)
        {
            let told = why
                .data
                .as_ref()
                .is_some_and(|data| data["kind"] == "limit_reached");
            if let Some(data) = &mut why.data {
                data["kind"] = json!("limit_reached");
            }
            why.message = if told || provider.legacy {
                // Which limit it is, and where the person sees it, stays the first thing.
                let first = why.message.trim_end();
                let dot = if first.ends_with(['.', '!', '?']) {
                    ""
                } else {
                    "."
                };
                format!("{first}{dot} {message}")
            } else {
                message
            };
            why.overflow = false;
            output.flush(access, &mut reply, &mut on);
            why.said = sanitized(access, &provider, reply).text;
            return Err(why);
        }
        let Some(wait) = wait.filter(|_| again && !why.overflow) else {
            output.flush(access, &mut reply, &mut on);
            why.said = sanitized(access, &provider, reply).text;
            return Err(why);
        };
        drop(inflight);
        let before = met.waited;
        let wait = if new_limit && !std::mem::replace(&mut hurried, true) {
            // The chat may be larger than that. Then it gets shorter first, and no wait helps.
            Duration::ZERO
        } else if limit == Limit::Passes {
            if told_kind.replace(kind) != Some(kind) {
                on(Piece::Doing(&doing(match kind {
                    Kind::NoCapacity => NO_CAPACITY,
                    _ => TOO_MANY,
                })));
            }
            spread(wait).min(patience - waited)
        } else {
            wait
        };
        let until = now + wait;
        while Instant::now() < until {
            met.waited = before + now.elapsed();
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

/// The Responses form ends an answer that is not whole without an error. A length limit is known.
fn broken_off(event: &Value) -> bool {
    let reason = &event["response"]["incomplete_details"]["reason"];
    event["type"] == "response.failed"
        || event["type"] == "response.incomplete"
            && reason != "max_output_tokens"
            && !stopped::by_safety(event, &Value::Null)
}

fn doing([short, said]: [&str; 2]) -> Doing {
    Doing {
        short: short.into(),
        said: said.into(),
    }
}

fn writing(bytes: usize) -> Doing {
    let size = bytes.div_ceil(1024);
    Doing {
        short: format!("Writing a command or a file: {size} KB so far"),
        said: format!(
            "The model is writing a long command or file, {size} KB so far. NUVO goes on waiting; Stop ends it.\n"
        ),
    }
}

/// How much of its tool calls this piece of the answer brings.
fn call_piece(format: Format, chunk: &Value) -> usize {
    let length = |piece: &Value| piece.as_str().map_or(0, str::len);
    match format {
        // One piece may bring a part of several calls.
        Format::ChatCompletions => chunk["choices"][0]["delta"]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|call| length(&call["function"]["arguments"]))
            .sum(),
        Format::Responses if chunk["type"] == "response.function_call_arguments.delta" => {
            length(&chunk["delta"])
        }
        Format::Responses => 0,
        Format::Messages => length(&chunk["delta"]["partial_json"]),
    }
}

/// The status that a server names only inside an answer it had already begun: the word of Bedrock,
/// or a number, also one written as a text. 501 is no fault that passes: the server cannot do it.
fn status_in(error: &Value) -> Option<u16> {
    match &error["code"] {
        Value::Number(code) => code
            .as_u64()
            .and_then(|code| u16::try_from(code).ok())
            .filter(|code| *code != 501),
        Value::String(code) if matches!(&**code, "429" | "500" | "503" | "529") => {
            code.parse().ok()
        }
        code if code == "internal_server_error" => Some(500),
        code if code == "service_unavailable" => Some(503),
        _ => None,
    }
}

/// The provider explicitly reported a transient failure after taking the request.
fn passing(error: &Value) -> bool {
    if let Some(status) = status_in(error) {
        return matches!(status, 408 | 429 | 500..=599);
    }
    let code = error["code"].as_str().or(error["type"].as_str());
    code.is_some_and(chatgpt::passes)
        || matches!(
            code,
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

/// Longer by chance, so that many chats do not come back in the same second.
fn spread(wait: Duration) -> Duration {
    use std::{collections::hash_map::RandomState, hash::BuildHasher};
    let chance = (RandomState::new().hash_one(0) % 1000) as f64 / 1000.0;
    wait + wait.mul_f64(chance / 4.0).min(Duration::from_secs(15))
}

/// What the person reads when a provider stayed full for as long as NUVO waits.
fn gave_up(kind: Kind, waited: Duration) -> String {
    let why = match kind {
        Kind::NoCapacity => "had no capacity",
        _ => "got too many requests",
    };
    let (count, unit) = match waited.as_secs() {
        seconds @ 0..60 => (seconds, "second"),
        seconds => ((seconds + 30) / 60, "minute"),
    };
    let more = if count == 1 { "" } else { "s" };
    format!(
        "The provider {why}, and NUVO tried for {count} {unit}{more}. Send the message again later, or choose another model with /model."
    )
}

/// The time before the next try. None when it is time to say that it did not work.
fn next_wait(
    limit: Limit,
    attempt: u32,
    tries: u32,
    asked: Option<Duration>,
    waited: Duration,
    patience: Duration,
) -> Option<Duration> {
    match limit {
        Limit::Stays => None,
        Limit::No => (attempt < tries && asked.and_then(long_wait).is_none())
            .then(|| asked.unwrap_or(Duration::from_secs(1 << attempt))),
        Limit::Passes => {
            let own = Duration::from_secs(1 << attempt.min(6)).min(Duration::from_secs(60));
            let wait = match asked {
                Some(asked) if attempt < tries => asked,
                asked => asked.unwrap_or_default().max(own),
            };
            (waited.saturating_add(wait) <= patience).then_some(wait)
        }
    }
}

struct Failure {
    status: Option<u16>,
    code: Option<String>,
    text: String,
    legacy_message: String,
    /// NUVO's own sentence, with no word of the provider in it. Every app may show it.
    own: bool,
    words_left_out: bool,
    /// What the provider said about the end of an answer that it had begun.
    stopped: Option<Stopped>,
    request_id: Option<String>,
}

impl Failure {
    fn with(mut self, stopped: Stopped) -> Self {
        if stopped.provider_words_left_out {
            self.legacy_message = "The provider stopped.".into();
            self.words_left_out = true;
        }
        self.stopped = Some(stopped);
        self
    }

    /// A refused request has a sentence of its own. It must not repeat the request either.
    fn guard(&mut self, stopped: &Stopped) {
        if stopped.provider_words_left_out {
            let status = self.status.unwrap_or_default();
            let left_out = stopped.sentence();
            self.legacy_message = format!("The provider refused ({status}).{left_out}");
            self.words_left_out = true;
        }
        self.request_id.clone_from(&stopped.request_id);
    }

    fn own(message: &'static str) -> Self {
        Self {
            own: true,
            ..Self::new(message)
        }
    }

    fn new(message: impl Into<String>) -> Self {
        Self {
            status: None,
            code: None,
            text: String::new(),
            legacy_message: message.into(),
            own: false,
            words_left_out: false,
            stopped: None,
            request_id: None,
        }
    }

    fn refused(status: Option<u16>, error: &Value) -> Self {
        let text = stopped::error_words(error);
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
            ..Self::new(legacy_message)
        }
    }

    /// Both ways with the error in it. A content filter ends the answer without a request error:
    /// then the whole body and its error come back.
    fn http(status: u16, body: &str) -> Result<(Self, Value), Box<(Value, Value)>> {
        let body = body
            .lines()
            .find_map(|line| line.strip_prefix("data:"))
            .map_or(body, str::trim);
        let body =
            serde_json::from_str::<Value>(body).unwrap_or_else(|_| Value::String(body.to_owned()));
        // Google puts its error into a list of one.
        let body = match body {
            Value::Array(mut list) if list.len() == 1 => list.remove(0),
            body => body,
        };
        let choice = &body["choices"][0];
        let error = body
            .get("error")
            .filter(|error| !error.is_null())
            .or_else(|| {
                body["response"]
                    .get("error")
                    .filter(|error| !error.is_null())
            })
            .or_else(|| choice["content_filter_results"].get("error"))
            .unwrap_or(&body)
            .clone();
        if stopped::by_safety(&body, &error) {
            return Err((body, error).into());
        }
        Ok((Self::refused(Some(status), &error), error))
    }

    fn limit(&self) -> Limit {
        match self.kind() {
            Kind::NoCapacity | Kind::TooManyRequests => Limit::Passes,
            Kind::QuotaUsedUp | Kind::RequestTooLarge => Limit::Stays,
            _ => Limit::No,
        }
    }

    fn kind(&self) -> Kind {
        if self.own {
            return match &*self.legacy_message {
                SILENT | FIRST_SILENT | ENDLESS => Kind::TimeOut,
                UNEXPLAINED | UNFINISHED | BROKEN_OFF | transport::BROKE_OFF => {
                    Kind::AnswerBrokenOff
                }
                UNREADABLE => Kind::Unknown,
                why if why.starts_with("The connection") => Kind::LineCut,
                _ => Kind::NotAvailable,
            };
        }
        let named = self.code.as_deref().and_then(fault::known);
        let named = named.map(|(_, kind)| kind);
        // Its words count only beside a status or a code that fits them, or none at all.
        let full = || {
            let words = self.text.to_lowercase();
            FULL_WORDS.into_iter().any(|full| words.contains(full))
        };
        match (self.status, named) {
            (_, Some(kind @ (Kind::QuotaUsedUp | Kind::NoCapacity))) => kind,
            (Some(402), _) => Kind::QuotaUsedUp,
            (Some(429), _) if self.text.starts_with("Request too large") => Kind::RequestTooLarge,
            (Some(429 | 500..=599), _) | (None, Some(Kind::NotAvailable)) if full() => {
                Kind::NoCapacity
            }
            // "error" is only the name of the event.
            (None, None) if matches!(self.code.as_deref(), None | Some("error")) && full() => {
                Kind::NoCapacity
            }
            (Some(529), _) => Kind::NoCapacity,
            (Some(429), _) => Kind::TooManyRequests,
            (_, Some(kind)) => kind,
            (Some(401 | 403), _) => Kind::SignInRefused,
            (Some(404), _) => Kind::ModelNotFound,
            (Some(413), _) => Kind::RequestTooLarge,
            (Some(408 | 504), _) => Kind::TimeOut,
            (Some(500..=599), _) => Kind::NotAvailable,
            _ => Kind::Unknown,
        }
    }

    fn into_error(
        self,
        registry: &Registry,
        provider: &Provider,
        can_compact: bool,
    ) -> RequestError {
        let own = self.own.then(|| self.legacy_message.clone());
        let legacy_message = registry
            .redact(self.legacy_message)
            .chars()
            .take(540)
            .collect();
        let text = if self.words_left_out
            && provider.plan.is_some()
            && chatgpt::wrong_with_file(self.code.as_deref(), &self.text).is_some()
        {
            ""
        } else {
            &self.text
        };
        let mut error = RequestError::failure(
            registry,
            provider,
            self.status,
            self.code.as_deref(),
            text,
            legacy_message,
            can_compact,
        );
        if let Some(own) = &own {
            error.message.clone_from(own);
        }
        if let Some(stopped) = &self.stopped
            && !error.overflow
        {
            // The words of a provider set by variables stand in the sentence already.
            let known = own.is_some() || provider.legacy && !stopped.provider_words_left_out;
            error.message.push_str(&if known {
                stopped.details()
            } else {
                stopped.short_sentence()
            });
        }
        if let Some(data) = &mut error.data {
            let fields = self.stopped.map(|stopped| stopped.fields());
            for (name, value) in fields.into_iter().flatten() {
                data[&name] = value;
            }
            if let Some(id) = self.request_id {
                data["requestId"] = json!(id);
            }
        }
        error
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

#[derive(Default)]
struct Output {
    text: Scrub,
    thought: Scrub,
    written: Option<Written>,
}

impl Output {
    fn emit(&mut self, access: &Access<'_>, piece: Piece<'_>, on: &mut impl FnMut(Piece<'_>)) {
        let redactions = access.accounts.read().redactions();
        match piece {
            Piece::Text(piece) => {
                let mut show = |part: &str| {
                    self.text
                        .push(&redactions, part, |safe| on(Piece::Text(safe)))
                };
                if let Some(written) = &mut self.written {
                    written.push(piece, show);
                } else {
                    show(piece);
                }
            }
            Piece::Thought(piece) => self
                .thought
                .push(&redactions, piece, |safe| on(Piece::Thought(safe))),
            Piece::Doing(_) | Piece::PicturesRefused(_) => on(piece),
        }
    }

    fn release(&mut self, access: &Access<'_>, on: &mut impl FnMut(Piece<'_>)) {
        if let Some(written) = &mut self.written {
            written.release(|part| {
                let redactions = access.accounts.read().redactions();
                self.text
                    .push(&redactions, part, |safe| on(Piece::Text(safe)));
            });
        }
    }

    fn show_tail(
        &mut self,
        access: &Access<'_>,
        reply: &mut Reply,
        finished: bool,
        on: &mut impl FnMut(Piece<'_>),
    ) {
        completions::end(reply, finished, &mut |piece| self.emit(access, piece, on));
    }

    fn flush(mut self, access: &Access<'_>, reply: &mut Reply, on: &mut impl FnMut(Piece<'_>)) {
        self.show_tail(access, reply, false, on);
        self.release(access, on);
        if !self.text.0.is_empty() {
            on(Piece::Text(&access.accounts.redact(self.text.0)));
        }
        if !self.thought.0.is_empty() {
            on(Piece::Thought(&access.accounts.redact(self.thought.0)));
        }
    }

    fn complete(mut self, access: &Access<'_>, reply: &mut Reply, on: &mut impl FnMut(Piece<'_>)) {
        self.show_tail(access, reply, true, on);
        if reply.may_have_written_calls()
            && let Some(calls) = self.written.as_mut().and_then(Written::take_calls)
        {
            reply.text.clear();
            reply.calls = calls;
        }
        self.flush(access, reply, on);
    }
}

/// What the user reads when a provider asks for more than a minute.
fn long_wait(delay: Duration) -> Option<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    wait_words(delay.as_secs(), now)
}

/// From an hour on with the time of day, because nobody counts hours from a message they read
/// later.
fn wait_words(seconds: u64, now: u64) -> Option<String> {
    if seconds <= 60 {
        return None;
    }
    let long = seconds >= 3600;
    // The seconds of a long wait only say how late the answer came.
    let shown = if long {
        (seconds + 30) / 60 * 60
    } else {
        seconds
    };
    let parts: Vec<_> = [
        (shown / 86_400, "day"),
        (shown % 86_400 / 3600, "hour"),
        (shown % 3600 / 60, "minute"),
        (shown % 60, "second"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, unit)| format!("{count} {unit}{}", if count == 1 { "" } else { "s" }))
    .take(2)
    .collect();
    let wait = parts.join(" and ");
    if !long {
        return Some(format!(
            "The provider asked to wait {wait} before retrying. Try again later."
        ));
    }
    let at = crate::client::utc((now + seconds + 30) / 60 * 60);
    let month = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ][at[5..7].parse::<usize>().unwrap_or(1) - 1];
    Some(format!(
        "The provider asked to wait until {} {month}, {} UTC, that is {wait} from now. \
         Try again then, or go on with another model.",
        at[8..10].trim_start_matches('0'),
        &at[11..16],
    ))
}

/// Some models write a tab or a line break as it is inside a text of their call. JSON wants it
/// escaped; what is meant is clear. None if there is nothing to repair or it still is no JSON.
pub(crate) fn with_escaped_controls(arguments: &str) -> Option<String> {
    if !arguments.contains(|c: char| c.is_ascii_control())
        || serde_json::from_str::<serde::de::IgnoredAny>(arguments).is_ok()
    {
        return None;
    }
    let mut repaired = String::with_capacity(arguments.len() + 16);
    let (mut in_text, mut escaped) = (false, false);
    for c in arguments.chars() {
        if in_text && c.is_ascii_control() {
            // Behind a backslash nobody can say what was meant.
            if escaped {
                return None;
            }
            repaired.push_str(&format!("\\u{:04x}", u32::from(c)));
            continue;
        }
        if c == '"' && !escaped {
            in_text = !in_text;
        }
        escaped = in_text && c == '\\' && !escaped;
        repaired.push(c);
    }
    serde_json::from_str::<serde::de::IgnoredAny>(&repaired)
        .is_ok()
        .then_some(repaired)
}

fn sanitized(access: &Access<'_>, provider: &Provider, mut reply: Reply) -> Reply {
    let registry = access.accounts.read().redactions();
    // A call keeps the words of private files: what the model writes, it knows already, and a
    // cleaned call cannot be carried out.
    let keys = access.accounts.read().account_redactions();
    let text_clean = !registry
        .secret_values()
        .any(|secret| reply.text.contains(secret));
    reply.text = registry.redact(reply.text);
    reply.filter_words = match &mut reply.stopped {
        Some(stopped) => {
            stopped.safety_stop = reply.filtered;
            stopped.refused = !reply.filtered;
            // These are clean, and left out when they repeat the request.
            stopped.provider_words.clone()
        }
        None => reply.filter_words.map(|words| registry.redact(words)),
    };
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
        call.id = keys.redact(std::mem::take(&mut call.id));
        call.name = keys.redact(std::mem::take(&mut call.name));
        if let Some(repaired) = with_escaped_controls(&call.arguments) {
            call.arguments = repaired;
        }
        let mut clean = true;
        if let Ok(mut value) = serde_json::from_str::<Value>(&call.arguments) {
            clean = keys.scrub_value(&mut value);
        }
        if !clean
            || keys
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
    completions::drop_opened_thought(&provider, &mut reply);
    reply = sanitized(access, &provider, reply);
    reply.calls.retain(|call| !call.name.is_empty());
    let mut seen = std::collections::HashSet::new();
    for (index, call) in reply.calls.iter_mut().enumerate() {
        if call.id.is_empty() || !seen.insert(call.id.clone()) {
            call.id = format!("call_{index}_{}", unique());
            if provider.format == Format::Messages {
                // These blocks would go back with the id from before.
                reply.reasoning = None;
            }
        }
    }
    if provider.format == Format::Messages
        && !reply.saw_call
        && !reply.calls.is_empty()
        && let Some(reasoning) = &mut reply.reasoning
    {
        // Keep the thinking and replay the checked calls in place of the written text.
        reasoning.items.retain(|block| block["type"] != "text");
        reasoning
            .items
            .extend(reply.calls.iter().map(messages::tool_use));
    }
    let ended = matches!(
        reply.provider_stop,
        None | Some(messages::Stop::End | messages::Stop::Sequence | messages::Stop::Other(_))
    );
    // The other two forms do not get this far without one.
    let without_reason = provider.format == Format::ChatCompletions && !reply.complete;
    if reply.text.trim().is_empty()
        && reply.calls.is_empty()
        && !reply.cut_short
        && ended
        && (access.role == Role::Worker || without_reason)
    {
        if let Some(messages::Stop::Other(Some(word))) = &reply.provider_stop {
            reply.odd_end = Some(word.clone());
        }
        // An empty answer is asked for once more, but not behind a reason nobody knows, and not
        // when the provider gave none.
        let why = if reply.odd_end.is_some() {
            BROKEN_OFF
        } else {
            UNEXPLAINED
        };
        let failure = if reply.odd_end.is_some() || without_reason {
            let mut stopped = Stopped::empty(reply.odd_end, reply.request_id);
            stopped.clean(&access.accounts.read().redactions(), &[]);
            Failure::own(why).with(stopped)
        } else {
            Failure::own(EMPTY)
        };
        return Err(RequestError {
            usage: reply.usage,
            ..failure.into_error(&access.accounts.read(), &provider, false)
        });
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
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
    };

    use super::*;

    #[test]
    fn a_filter_already_read_wins_over_stop() {
        let mut reply = Reply::default();
        reply.mark_filtered(&Value::Null);
        reply.interrupt();
        assert!(reply.filtered);
        assert!(!reply.cancelled);
    }

    #[derive(Clone, Default)]
    struct MoneyWire(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for MoneyWire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            crate::client::lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct MoneyGate(Option<f64>, AtomicBool);

    impl MoneyGate {
        fn new(left: Option<f64>) -> Self {
            Self(left, AtomicBool::new(false))
        }
    }

    impl Gate for MoneyGate {
        fn allow(&self, _: &str, _: &str) -> Result<Option<f64>, RequestError> {
            if self.1.load(Ordering::Relaxed) {
                Err(RequestError::money_used())
            } else {
                Ok(self.0)
            }
        }

        fn money_used(&self, _: &str) {
            self.1.store(true, Ordering::Relaxed);
        }
    }

    fn money_accounts(address: &str, format: &str, price: Option<Value>) -> Accounts {
        let accounts = Accounts::for_host();
        accounts
            .read()
            .set(&json!({"providerId":"a", "label":"A", "baseUrl":address,
                "headers":{}, "models":[{"id":"one", "format":format, "price":price}]}))
            .unwrap();
        accounts
    }

    fn money_request(
        format: &str,
        price: Option<Value>,
        left: Option<f64>,
        events: Vec<Value>,
    ) -> (Result<Reply, RequestError>, Vec<Value>, String) {
        money_request_with_end(format, price, left, events, true)
    }

    fn money_request_with_end(
        format: &str,
        price: Option<Value>,
        left: Option<f64>,
        events: Vec<Value>,
        done: bool,
    ) -> (Result<Reply, RequestError>, Vec<Value>, String) {
        let body = json!({"text":"abcd"});
        let address = serve_sse(&body, move |mut socket| {
            for event in events {
                let _ = write!(socket, "data: {event}\n\n");
            }
            if done {
                let _ = write!(socket, "data: [DONE]\n\n");
            }
        });
        let accounts = money_accounts(&address, format, price);
        let selection = accounts.read().initial();
        let wire = MoneyWire::default();
        let client = Client::new(Box::new(wire.clone()));
        let gate = MoneyGate::new(left);
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: Some((&client, "s")),
            role: Role::Worker,
            gate: Some(&gate),
            step: "",
        };
        let mut shown = String::new();
        let result = stream_with(
            &access,
            |_| Ok((body.clone(), false)),
            &AtomicBool::new(false),
            "answer",
            |piece| {
                if let Piece::Text(text) = piece {
                    shown.push_str(text);
                }
            },
            |_| false,
            StreamOptions::default(),
        )
        .map(|(_, reply)| reply);
        let messages = String::from_utf8(crate::client::lock(&wire.0).clone()).unwrap();
        let messages = messages
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (result, messages, shown)
    }

    fn money_price() -> Value {
        json!({"currency":"USD", "perTokens":4, "input":0, "output":1})
    }

    #[test]
    fn text_parts_count_towards_the_output_estimate() {
        let chunk = json!({"choices":[{"delta":{"content":[
            {"type":"text","text":"abcd"}, {"type":"text","text":"ef"},
            {"type":"image","text":"ignored"}]}}]});
        assert_eq!(written(&chunk), 6);
    }

    #[test]
    fn usage_estimate_includes_thinking_inside_content_parts() {
        let separate = json!({"choices":[{"delta":{"reasoning_content":"abcdefgh"}}]});
        let inside = json!({"choices":[{"delta":{"content":[
            {"type":"thinking","thinking":[{"type":"text","text":"abcdefgh"}]}
        ]}}]});
        let text = json!({"choices":[{"delta":{"content":"abcd"}}]});
        let source = json!({"choices":[{"delta":{"content":[
            {"type":"thinking","thinking":[{"type":"reference","text":"abcdefgh"}]}
        ]}}]});
        assert_eq!(written(&source), 0, "a source is no thought");
        for thought in [separate, inside] {
            assert_eq!((written(&thought) + written(&text)).div_ceil(4), 3);
        }
    }

    #[test]
    fn text_parts_stop_a_stream_over_budget() {
        let events = vec![json!({"choices":[{"delta":{"content":[
            {"type":"text","text":"abcdefghijklmnopqrst"}]}}]})];
        let (result, _, _) = money_request(
            "openai-chat-completions",
            Some(money_price()),
            Some(1.0),
            events,
        );
        assert_eq!(result.unwrap_err().message, MONEY_USED);
    }

    #[test]
    fn the_money_limit_only_stops_an_unfinished_chat() {
        let accounts = money_accounts(
            "https://example.invalid/v1",
            "openai-chat-completions",
            Some(money_price()),
        );
        let registry = accounts.read();
        let provider = registry.provider(registry.initial().as_ref()).unwrap();
        let budget = Some((1.0, provider.price.unwrap()));
        for reason in ["", "stop", "content_filter"] {
            let chunk = json!({"choices":[{"finish_reason":reason}],
                "usage":{"completion_tokens":20}});
            let mut reply = Reply::default();
            completions::count(&mut reply, &chunk);
            completions::take(&provider, &mut reply, &chunk, &mut |_| {});
            assert_eq!(
                stream_over_budget(budget, reply.usage, &reply),
                reason.is_empty()
            );
        }
    }

    #[test]
    fn usage_cost_from_the_provider_can_exhaust_the_budget() {
        let mut reply = Reply::default();
        completions::count(
            &mut reply,
            &json!({"usage":{"completion_tokens":1,"cost":0.75}}),
        );
        let price = crate::auto::UsdPrice {
            input: 0.0,
            cached_input: None,
            output: 0.25,
        };
        assert!(stream_over_budget(Some((0.5, price)), reply.usage, &reply));
    }

    #[test]
    fn finished_chat_survives_a_final_usage_over_budget() {
        for reason in ["stop", "content_filter"] {
            let end = json!({"choices":[{"delta":{"content":"abcd"},"finish_reason":reason}]});
            for events in [
                vec![json!({"choices":end["choices"],"usage":{"completion_tokens":20}})],
                vec![end.clone(), json!({"usage":{"completion_tokens":20}})],
            ] {
                let (result, _, _) = money_request(
                    "openai-chat-completions",
                    Some(money_price()),
                    Some(1.0),
                    events,
                );
                let reply = result.unwrap();
                assert!(reply.complete);
                assert_eq!(reply.filtered, reason == "content_filter");
                assert_eq!(reply.usage.output, 20);
            }
        }
    }

    fn money_events(format: &str, tool: bool) -> Vec<Value> {
        let long = "abcdefghijklmnop";
        match (format, tool) {
            ("openai-chat-completions", false) => vec![
                json!({"choices":[{"delta":{"content":"abcd"}}]}),
                json!({"choices":[{"delta":{"content":long}}]}),
            ],
            ("openai-chat-completions", true) => vec![
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read","arguments":"abcd"}}]}}]}),
                json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":long}}]}}]}),
            ],
            ("openai-responses", false) => vec![
                json!({"type":"response.output_text.delta","output_index":0,"delta":"abcd"}),
                json!({"type":"response.output_text.done","output_index":0,"text":"abcd"}),
                json!({"type":"response.output_text.delta","output_index":0,"content_index":1,"delta":long}),
            ],
            ("openai-responses", true) => vec![
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"read","arguments":""}}),
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"abcd"}),
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":long}),
            ],
            ("anthropic-messages", false) => vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"abcd"}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":long}}),
            ],
            ("anthropic-messages", true) => vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c","name":"read","input":{}}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"abcd"}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":long}}),
            ],
            _ => unreachable!(),
        }
    }

    #[test]
    fn reported_messages_input_stops_a_request_over_budget() {
        let price = json!({"currency":"USD", "perTokens":1, "input":1, "output":0});
        for (events, expected) in [
            (
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Too late."}}),
                ],
                "",
            ),
            (
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"First."}}),
                    json!({"type":"message_delta","delta":{},"usage":{"input_tokens":10}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" Too late."}}),
                ],
                "First.",
            ),
        ] {
            let (result, calls, shown) =
                money_request("anthropic-messages", Some(price.clone()), Some(5.0), events);
            let error = result.unwrap_err();
            assert_eq!(error.message, MONEY_USED);
            assert_eq!(error.usage.input, 10);
            assert_eq!(error.said, expected);
            assert_eq!(shown, expected);
            assert_eq!(calls[0]["params"]["call"]["inputTokens"], 10);
        }
    }

    #[test]
    fn completed_chat_without_usage_reports_an_estimate() {
        let events = vec![json!({"choices":[{"delta":{"content":"abcd"},"finish_reason":"stop"}]})];
        let (result, calls, _) = money_request("openai-chat-completions", None, None, events);
        assert_eq!(result.unwrap().text, "abcd");
        let call = &calls[0]["params"]["call"];
        assert_eq!(call["estimated"], true);
        assert_eq!(call["inputTokens"], 2);
        assert_eq!(call["outputTokens"], 1);
    }

    #[test]
    fn broken_chat_without_usage_reports_an_estimate() {
        let events = vec![json!({"choices":[{"delta":{"content":"abcd"}}]})];
        let (result, calls, _) =
            money_request_with_end("openai-chat-completions", None, None, events, false);
        assert!(result.is_err());
        let call = &calls[0]["params"]["call"];
        assert_eq!(call["estimated"], true);
        assert_eq!(call["inputTokens"], 2);
        assert_eq!(call["outputTokens"], 1);
    }

    #[test]
    fn a_request_stops_when_the_money_is_used_up() {
        for format in [
            "openai-chat-completions",
            "openai-responses",
            "anthropic-messages",
        ] {
            for tool in [false, true] {
                let (reply, messages, shown) = money_request(
                    format,
                    Some(money_price()),
                    Some(1.0),
                    money_events(format, tool),
                );
                let error = reply.unwrap_err();
                assert_eq!(error.message, MONEY_USED);
                assert_eq!(error.data.unwrap()["reason"], "budget");
                assert_eq!(messages.len(), 1);
                assert_eq!(error.usage.output, 5, "{format}, tool: {tool}");
                if !tool {
                    assert!(shown.starts_with("abcd"));
                }
            }
        }
    }

    #[test]
    fn the_call_that_was_broken_off_is_counted_as_estimated() {
        let format = "openai-chat-completions";
        let events = money_events(format, false);
        let (_, messages, _) =
            money_request(format, Some(money_price()), Some(1.0), events.clone());
        let call = &messages[0]["params"]["call"];
        assert_eq!(call["estimated"], true);
        assert_eq!(call["inputTokens"], 2);
        assert_eq!(call["outputTokens"], 5);
        let mut with_usage = events;
        with_usage.insert(
            0,
            json!({"usage":{"prompt_tokens":9,"completion_tokens":2}}),
        );
        let (_, messages, _) = money_request(format, Some(money_price()), Some(1.0), with_usage);
        let call = &messages[0]["params"]["call"];
        assert!(call.get("estimated").is_none());
        assert_eq!(call["inputTokens"], 9);
        assert_eq!(call["outputTokens"], 2);
    }

    #[test]
    fn usage_estimates_missing_messages_output_at_a_budget_stop() {
        let format = "anthropic-messages";
        let mut events = money_events(format, false);
        events.insert(
            0,
            json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}),
        );
        let (result, messages, _) = money_request(format, Some(money_price()), Some(1.0), events);
        assert_eq!(result.unwrap_err().message, MONEY_USED);
        assert_eq!(messages.len(), 1);
        let call = &messages[0]["params"]["call"];
        assert_eq!(call["inputTokens"], 10);
        assert_eq!(call["outputTokens"], 5);
        assert_eq!(call["estimated"], true);
    }

    /// The person stops as soon as the first words are there.
    fn stop_after_text(format: &str, purpose: &str, order: bool) -> Vec<Value> {
        let events = match format {
            "openai-chat-completions" => {
                vec![json!({"choices":[{"delta":{"content":"abcdefgh"}}]})]
            }
            "openai-responses" => vec![
                json!({"type":"response.output_text.delta","output_index":0,"delta":"abcdefgh"}),
            ],
            _ => vec![
                json!({"type":"message_start","message":{"usage":{"input_tokens":10,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"abcdefgh"}}),
            ],
        };
        let body = json!({"text":"abcd"});
        let (done, wait) = std::sync::mpsc::channel();
        let address = serve_sse(&body, move |mut socket| {
            for event in events {
                let _ = write!(socket, "data: {event}\n\n");
            }
            let _ = wait.recv();
        });
        let accounts = money_accounts(&address, format, None);
        let selection = accounts.read().initial();
        let wire = MoneyWire::default();
        let client = if order {
            Client::for_order(Box::new(wire.clone()))
        } else {
            Client::new(Box::new(wire.clone()))
        };
        let cancel = AtomicBool::new(false);
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: Some((&client, "s")),
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let (_, reply) = stream_with(
            &access,
            |_| Ok((body.clone(), false)),
            &cancel,
            purpose,
            |piece| {
                if matches!(piece, Piece::Text(_)) {
                    cancel.store(true, Ordering::Release);
                }
            },
            |_| false,
            StreamOptions::default(),
        )
        .unwrap();
        done.send(()).unwrap();
        assert!(reply.cancelled);
        let messages = String::from_utf8(crate::client::lock(&wire.0).clone()).unwrap();
        messages
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_stopped_council_call_reports_estimated_usage() {
        let messages = stop_after_text("openai-chat-completions", "council", false);
        assert_eq!(messages.len(), 1);
        let call = &messages[0]["params"]["call"];
        assert_eq!(call["estimated"], true);
        assert_eq!(call["inputTokens"], 2);
        assert_eq!(call["outputTokens"], 2);
    }

    /// In a chat without a limit of money, in every form a provider has.
    #[test]
    fn usage_of_a_stopped_chat_has_what_the_provider_did_not_say() {
        for (format, input) in [
            ("openai-chat-completions", 2),
            ("openai-responses", 2),
            ("anthropic-messages", 10),
        ] {
            for purpose in ["answer", "council"] {
                let messages = stop_after_text(format, purpose, false);
                assert_eq!(messages.len(), 1, "{format} {purpose}");
                let call = &messages[0]["params"]["call"];
                assert_eq!(call["inputTokens"], input, "{format} {purpose}");
                assert_eq!(call["outputTokens"], 2, "{format} {purpose}");
                assert_eq!(call["estimated"], true, "{format} {purpose}");
            }
        }
    }

    /// The last word of the provider has the end of the answer in it: its number of tokens
    /// stands, and its price ends nothing any more.
    #[test]
    fn usage_named_with_the_end_of_an_answer_stands() {
        let mut reply = Reply {
            usage: Usage {
                input: 10,
                output: 4,
                ..Usage::default()
            },
            cost: Some(0.75),
            provider_stop: Some(messages::Stop::Refusal),
            ..Reply::default()
        };
        let price = crate::auto::UsdPrice {
            input: 0.0,
            cached_input: None,
            output: 0.0,
        };
        assert!(!stream_over_budget(Some((0.5, price)), reply.usage, &reply));
        let dear = crate::auto::UsdPrice {
            output: 0.25,
            ..price
        };
        assert!(!stream_over_budget(Some((0.5, dear)), reply.usage, &reply));
        let estimate = Usage {
            input: 12,
            output: 9,
            ..Usage::default()
        };
        assert!(!fill(&mut reply, Format::Messages, estimate));
        assert_eq!(reply.usage.output, 4);
        reply.provider_stop = None;
        assert!(stream_over_budget(Some((0.5, price)), reply.usage, &reply));
        assert!(fill(&mut reply, Format::Messages, estimate));
        assert_eq!((reply.usage.input, reply.usage.output), (10, 9));
    }

    #[test]
    fn usage_of_a_cancelled_order_includes_work_already_done() {
        let messages = stop_after_text("openai-chat-completions", "answer", true);
        let usage: Vec<_> = messages
            .iter()
            .filter(|line| line["type"] == "usage")
            .collect();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["estimated"], true);
        assert_eq!(usage[0]["usage"]["input_tokens"], 2);
        assert_eq!(usage[0]["usage"]["output_tokens"], 2);
    }

    #[test]
    fn council_usage_requires_acceptance_and_keeps_provider_counts() {
        let estimate = Usage {
            input: 12,
            output: 3,
            ..Usage::default()
        };
        let mut reply = Reply::default();
        assert_eq!(
            council_usage(&mut reply, Format::ChatCompletions, false, estimate),
            None
        );
        assert_eq!(reply.usage, Usage::default());
        assert_eq!(
            council_usage(&mut reply, Format::ChatCompletions, true, estimate),
            Some(true)
        );
        assert_eq!(reply.usage, estimate);
        reply.usage.input = 9;
        assert_eq!(
            council_usage(&mut reply, Format::ChatCompletions, true, estimate),
            Some(false)
        );
        assert_eq!(reply.usage.input, 9);
    }

    #[test]
    fn a_council_call_stopped_before_the_first_word_counts_its_question() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let stop = std::sync::Arc::clone(&cancel);
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request);
            stop.store(true, Ordering::Release);
            // It says nothing more until the other side hangs up.
            while socket.read(&mut request).is_ok_and(|read| read > 0) {}
        });
        let accounts = money_accounts(&address, "openai-chat-completions", None);
        let selection = accounts.read().initial();
        let wire = MoneyWire::default();
        let client = Client::new(Box::new(wire.clone()));
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: Some((&client, "s")),
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let (_, reply) = stream_with(
            &access,
            |_| Ok((json!({"text":"abcdefgh"}), false)),
            &cancel,
            "council",
            |_| {},
            |_| false,
            StreamOptions::default(),
        )
        .unwrap();
        server.join().unwrap();
        assert!(reply.cancelled);
        let messages = String::from_utf8(crate::client::lock(&wire.0).clone()).unwrap();
        let call: Value =
            serde_json::from_str(messages.lines().next().expect("no call was counted")).unwrap();
        let call = &call["params"]["call"];
        assert_eq!(call["estimated"], true);
        assert!(call["inputTokens"].as_u64().unwrap() > 0);
        assert_eq!(call["outputTokens"], 0);
    }

    #[test]
    fn a_council_request_refused_before_acceptance_is_not_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0; 4096];
            let _ = socket.read(&mut request);
            let _ = write!(
                socket,
                "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\r\n"
            );
        });
        let accounts = money_accounts(&address, "openai-chat-completions", None);
        let selection = accounts.read().initial();
        let wire = MoneyWire::default();
        let client = Client::new(Box::new(wire.clone()));
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: Some((&client, "s")),
            role: Role::Worker,
            gate: None,
            step: "",
        };
        assert!(
            stream_with(
                &access,
                |_| Ok((json!({"text":"abcd"}), false)),
                &AtomicBool::new(false),
                "council",
                |_| {},
                |_| false,
                StreamOptions::default()
            )
            .is_err()
        );
        server.join().unwrap();
        assert!(crate::client::lock(&wire.0).is_empty());
    }

    #[test]
    fn without_a_price_or_a_limit_nothing_is_counted() {
        let format = "openai-chat-completions";
        for (price, left) in [(None, Some(0.1)), (Some(money_price()), None)] {
            let (reply, messages, _) =
                money_request(format, price, left, money_events(format, false));
            assert!(reply.is_ok());
            let call = &messages[0]["params"]["call"];
            assert!(call.get("estimated").is_none());
            assert_eq!(call["inputTokens"], 0);
            assert_eq!(call["outputTokens"], 0);
        }
    }

    #[test]
    fn a_price_in_another_currency_is_not_used() {
        let mut price = money_price();
        price["currency"] = json!("EUR");
        let format = "openai-chat-completions";
        let (reply, messages, _) =
            money_request(format, Some(price), Some(0.1), money_events(format, false));
        assert!(reply.is_ok());
        assert!(messages[0]["params"]["call"].get("estimated").is_none());
    }

    #[test]
    fn pictures_are_counted_without_their_encoded_bytes() {
        let body = |data: &str| {
            json!({"content":[
                {"type":"input_image","image_url":format!("data:image/png;base64,{data}")},
                {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{data}")}},
                {"type":"image","source":{"type":"base64","data":data}}
            ]})
        };
        for data in ["x".into(), "x".repeat(10_000)] {
            assert_eq!(
                body_bytes(&body(&data)),
                "content".len() + 4 * 3 * pictures::TOKENS
            );
        }
    }

    #[test]
    fn a_budget_stop_is_remembered_before_the_next_request() {
        let accounts = money_accounts(
            "https://example.invalid/v1",
            "openai-chat-completions",
            Some(money_price()),
        );
        let selection = accounts.read().initial();
        let gate = MoneyGate::new(Some(0.1));
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: None,
            role: Role::Worker,
            gate: Some(&gate),
            step: "",
        };
        let error = stop_for_money(access.gate);
        let next = stream_with(
            &access,
            |_| panic!("The stopped turn must not build another request."),
            &AtomicBool::new(false),
            "answer",
            |_| {},
            |_| false,
            StreamOptions::default(),
        )
        .err()
        .unwrap();
        assert_eq!(next.data, error.data);
        assert_eq!(next.message, error.message);
    }

    #[test]
    fn an_answer_that_ends_itself_keeps_the_providers_usage() {
        let event = json!({"type":"response.completed","response":{
            "output":[{"type":"message","content":[{"type":"output_text","text":"abcdefghijklmnop"}]}],
            "usage":{"input_tokens":3,"output_tokens":4}}});
        let (reply, messages, _) = money_request(
            "openai-responses",
            Some(money_price()),
            Some(0.1),
            vec![event],
        );
        assert_eq!(reply.unwrap().text, "abcdefghijklmnop");
        let call = &messages[0]["params"]["call"];
        assert!(call.get("estimated").is_none());
        assert_eq!(call["inputTokens"], 3);
        assert_eq!(call["outputTokens"], 4);
    }

    /// Nothing went out, so nothing is counted: the person would read a cost that nobody has.
    #[test]
    fn an_input_that_is_dearer_than_the_rest_of_the_money_is_not_sent() {
        let mut price = money_price();
        price["input"] = json!(4);
        for purpose in ["answer", "council"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            let accounts = money_accounts(&address, "openai-chat-completions", Some(price.clone()));
            let selection = accounts.read().initial();
            let wire = MoneyWire::default();
            let client = Client::new(Box::new(wire.clone()));
            let gate = MoneyGate::new(Some(0.1));
            let access = Access {
                accounts: &accounts,
                selection: selection.as_ref(),
                host: Some((&client, "s")),
                role: Role::Worker,
                gate: Some(&gate),
                step: "",
            };
            let error = stream_with(
                &access,
                |_| Ok((json!({"text":"abcd"}), false)),
                &AtomicBool::new(false),
                purpose,
                |_| {},
                |_| false,
                StreamOptions::default(),
            )
            .err()
            .unwrap();
            assert_eq!(error.message, MONEY_USED);
            assert_eq!(error.data.unwrap()["reason"], "budget");
            assert_eq!(error.usage, Usage::default());
            assert!(gate.1.load(Ordering::Relaxed), "no later call begins");
            assert!(crate::client::lock(&wire.0).is_empty());
            std::thread::sleep(Duration::from_millis(50));
            let kind = listener.accept().unwrap_err().kind();
            assert_eq!(kind, std::io::ErrorKind::WouldBlock);
        }
    }

    #[test]
    fn a_remembered_input_does_not_stop_too_early() {
        let body = json!({"text": "abcd".repeat(100)});
        let usage = Usage {
            input: body_bytes(&body).div_ceil(4) as u64,
            ..Usage::default()
        };
        let price = crate::auto::UsdPrice {
            input: 1.0,
            cached_input: Some(0.1),
            output: 0.0,
        };
        assert!(!over_budget((20.0, price), usage, Usage::default()));
        // Once the provider says that nothing was remembered, it is too dear.
        assert!(over_budget((20.0, price), usage, usage));
        let remembered = Usage {
            cached_read: usage.input,
            ..usage
        };
        assert!(!over_budget((20.0, price), usage, remembered));
        let full_price = crate::auto::UsdPrice {
            cached_input: None,
            ..price
        };
        assert!(over_budget((20.0, full_price), usage, Usage::default()));
    }

    #[test]
    fn usage_at_the_exact_budget_counts_cached_input_once() {
        let usage = Usage {
            input: 8,
            cached_read: 4,
            output: 2,
            ..Usage::default()
        };
        let price = crate::auto::UsdPrice {
            input: 0.25,
            cached_input: Some(0.125),
            output: 0.5,
        };
        assert!(!over_budget((2.5, price), usage, usage));
        assert!(over_budget((2.25, price), usage, usage));
        assert_eq!(usage.total(), 10);
    }

    #[test]
    fn a_written_call_of_a_big_provider_stays_text() {
        let provider = Provider::new(
            Some("https://example.invalid/v1".into()),
            None,
            None,
            Some("m".into()),
            None,
        )
        .unwrap();
        let accounts = Accounts::from_start(Ok(provider.clone()), "");
        let access = Access {
            accounts: &accounts,
            selection: None,
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let body = json!({"tools":[{"type":"function","function":{"name":"read"}}]});
        let mut output = Output {
            written: Written::for_request(&provider, &body),
            ..Output::default()
        };
        let chunks = [r#"{"name":"read","#, r#""arguments":{"path":"notes.txt"}}"#];
        let mut reply = Reply {
            text: chunks.concat(),
            ..Reply::default()
        };
        let shown = std::cell::RefCell::new(Vec::new());
        let mut on = |piece: Piece<'_>| {
            if let Piece::Text(text) = piece {
                shown.borrow_mut().push(text.to_owned());
            }
        };
        for chunk in chunks {
            output.emit(&access, Piece::Text(chunk), &mut on);
        }
        assert_eq!(*shown.borrow(), chunks);
        output.complete(&access, &mut reply, &mut on);
        assert_eq!(*shown.borrow(), chunks);
        assert!(reply.calls.is_empty());
        assert_eq!(reply.text, chunks.concat());
    }

    #[test]
    fn a_bare_tab_in_a_call_is_read_as_a_tab() {
        let call = "{\"path\":\"a.go\",\n\"edits\":[{\"oldText\":\"\tfor \\\"x\\\"\n\",\"newText\":\"\\\\\"}]}";
        let read: Value = serde_json::from_str(&with_escaped_controls(call).unwrap()).unwrap();
        assert_eq!(read["edits"][0]["oldText"], "\tfor \"x\"\n");
        assert_eq!(read["edits"][0]["newText"], "\\");
        for other in ["{\"a\":\n1}", "{\"a\":\"\t", "{\"a\":\"\\\t\"}", "{"] {
            assert_eq!(with_escaped_controls(other), None, "{other}");
        }
    }

    #[test]
    fn thinking_streams_while_a_local_call_waits_for_the_end() {
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("m".into()),
            None,
        )
        .unwrap();
        let accounts = Accounts::from_start(Ok(provider.clone()), "");
        let access = Access {
            accounts: &accounts,
            selection: None,
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let body = json!({"tools":[{"type":"function","function":{"name":"read"}}]});
        let written = r#"{"name":"read","arguments":{"path":"notes.txt"}}"#;
        let first = json!({"choices":[{"delta":{"content":written}}]});
        let thought = json!({"choices":[{"delta":{"reasoning":"Thinking."}}]});
        let native = json!({"choices":[{"delta":{"tool_calls":[{
            "index":0,"id":"native","function":{"name":"read","arguments":"{}"}
        }]}}]});
        let length = json!({"choices":[{"finish_reason":"length"}]});
        for end in [None, Some(&native), Some(&length)] {
            let mut output = Output {
                written: Written::for_request(&provider, &body),
                ..Output::default()
            };
            let mut reply = Reply::default();
            let shown = std::cell::RefCell::new((String::new(), String::new()));
            let mut on = |piece: Piece<'_>| match piece {
                Piece::Text(text) => shown.borrow_mut().0.push_str(text),
                Piece::Thought(text) => shown.borrow_mut().1.push_str(text),
                Piece::Doing(_) | Piece::PicturesRefused(_) => unreachable!(),
            };
            for chunk in [&first, &thought] {
                completions::take(&provider, &mut reply, chunk, &mut |piece| {
                    output.emit(&access, piece, &mut on);
                });
            }
            assert_eq!(*shown.borrow(), (String::new(), "Thinking.".into()));
            if let Some(chunk) = end {
                completions::take(&provider, &mut reply, chunk, &mut |piece| {
                    output.emit(&access, piece, &mut on);
                });
            }
            output.complete(&access, &mut reply, &mut on);
            if end.is_none() {
                assert!(shown.borrow().0.is_empty());
                assert!(reply.text.is_empty());
                assert_eq!(reply.calls[0].name, "read");
                assert_eq!(reply.calls[0].arguments, r#"{"path":"notes.txt"}"#);
            } else {
                assert_eq!(shown.borrow().0, written);
                assert_eq!(reply.text, written);
                if reply.saw_call {
                    assert_eq!(reply.calls.len(), 1);
                    assert_eq!(reply.calls[0].id, "native");
                } else {
                    assert!(reply.calls.is_empty());
                }
            }
        }
    }

    #[test]
    fn a_written_messages_call_replays_in_place_of_its_text() {
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            Some("messages".into()),
            Some("m".into()),
            None,
        )
        .unwrap();
        let accounts = Accounts::from_start(Ok(provider.clone()), "");
        let access = Access {
            accounts: &accounts,
            selection: None,
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let tools = json!([{"type":"function","function":{
            "name":"read","description":"Read a file.","parameters":{"type":"object"}
        }}]);
        let body = request(&provider, "Help.", &[], &tools, "chat", None);
        let mut output = Output {
            written: Written::for_request(&provider, &body),
            ..Output::default()
        };
        let text = r#"<tool_call>{"name":"read","parameters":{"path":"notes.txt"}}</tool_call>"#;
        let mut stream = messages::Stream::default();
        let mut reply = Reply::default();
        let mut on = |piece: Piece<'_>| assert!(!matches!(piece, Piece::Text(_)));
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
            json!({"type":"message_stop"}),
        ] {
            stream
                .take(&provider, &mut reply, &event, &mut |piece| {
                    output.emit(&access, piece, &mut on);
                })
                .unwrap();
        }
        output.complete(&access, &mut reply, &mut on);
        let (provider, reply) = finish(&access, provider, reply).unwrap();
        let result = Item::Result {
            id: reply.calls[0].id.clone(),
            text: "A note.".into(),
            ok: true,
            picture: None,
        };
        let items = [
            Item::user("Read the note.".into()),
            Item::Assistant {
                text: reply.text,
                calls: reply.calls,
                reasoning: reply.reasoning,
            },
            result,
        ];
        let next = request(&provider, "Help.", &items, &tools, "chat", None);
        let assistant = next["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant.len(), 1);
        let call = &assistant[0];
        assert_eq!(call["type"], "tool_use");
        assert_eq!(call["name"], "read");
        assert_eq!(call["input"], json!({"path":"notes.txt"}));
        assert_eq!(next["messages"][2]["content"][0]["tool_use_id"], call["id"]);
    }
    #[test]
    fn plan_error_does_not_repeat_the_request() {
        let request = "Please write a very long story about the harbour.";
        let asked = stopped::asked(&json!({"messages":[{"role":"user","content":request}]}));
        let mut provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("m".into()),
            None,
        )
        .unwrap();
        provider.plan = Some(chatgpt::PLAN);
        let accounts = Accounts::from_start(Ok(provider.clone()), "");
        let error = json!({"code":"plan_file","detail":request});
        let (mut failure, error) = Failure::http(422, &error.to_string()).unwrap();
        let mut stopped = Stopped::of("HTTP 422", &Value::Null, &error, None);
        stopped.clean(&accounts.read().redactions(), &asked);
        stopped.omit_repeated(&stopped::error_words(&error), &asked);
        failure.guard(&stopped);
        let result = failure.into_error(&accounts.read(), &provider, false);
        assert!(!result.message.contains(request));
    }

    #[test]
    fn refused_http_error_cannot_put_the_request_in_its_message_or_fields() {
        let request = "Please write a very long story about the harbour.";
        let asked = stopped::asked(&json!({"messages":[{"role":"user","content":request}]}));
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("m".into()),
            None,
        )
        .unwrap();
        let accounts = Accounts::from_start(Ok(provider.clone()), "");
        for error in [
            json!({"detail":request}),
            json!({"other":request}),
            json!({"detail":format!("{}{}", "x".repeat(8100), request)}),
        ] {
            let (mut failure, error) = Failure::http(422, &error.to_string()).unwrap();
            let mut stopped = Stopped::of("HTTP 422", &Value::Null, &error, None);
            stopped.clean(&accounts.read().redactions(), &asked);
            stopped.omit_repeated(&stopped::error_words(&error), &asked);
            failure.guard(&stopped);
            let result = failure.into_error(&accounts.read(), &provider, false);
            assert!(!result.message.contains(request));
            assert!(!result.data.unwrap().to_string().contains(request));
            assert!(stopped.provider_words_left_out);
        }
    }

    #[test]
    fn a_piece_of_a_stream_as_an_error_shows_its_message() {
        let text = "event: error\r\ndata: {\"error\":{\"message\":\"Provider diagnostic.\"}}\r\n\r\ndata: [DONE]\r\n";
        let (failure, _) = Failure::http(400, text).unwrap();
        assert_eq!(
            failure.legacy_message,
            "The provider refused (400): Provider diagnostic."
        );
        let error = RequestError {
            message: failure.legacy_message,
            data: Some(json!({"kind": "provider_error"}).into()),
            ..RequestError::from("")
        };
        assert_eq!(
            error.review_message(),
            "The provider could not complete the request."
        );
    }

    #[test]
    fn a_filtered_http_answer_has_no_request_error() {
        let error = json!({"code":"content_filter","message":"Filter fixture"});
        let chunk = json!({"choices":[{"finish_reason":"content_filter",
            "content_filter_results":{"error":error}}]});
        let json = json!({"error":error});
        assert!(Failure::http(400, &format!("data: {chunk}\n")).is_err());
        assert!(Failure::http(400, &json.to_string()).is_err());
    }

    /// Takes one request, says nothing for so long, then answers.
    fn asked(silence: Duration, private: bool) -> (String, Result<String, String>) {
        let (thoughts, said) = told_as(private, move |mut socket| {
            std::thread::sleep(silence);
            hello(&mut socket);
        });
        (thoughts, said.map_err(|error| error.message))
    }

    fn hello(socket: &mut TcpStream) {
        let answer = json!({"choices": [{"delta": {"content": "Hello."}}]});
        let _ = write!(socket, "data: {answer}\n\ndata: [DONE]\n\n");
    }

    fn told(
        answer: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (String, Result<String, RequestError>) {
        told_as(false, answer)
    }

    fn told_as(
        private: bool,
        answer: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (String, Result<String, RequestError>) {
        let ([_, thoughts, _], said) = heard(private, answer);
        (thoughts, said)
    }

    fn serve_sse(body: &Value, answer: impl FnOnce(TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let body = body.to_string();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let (mut asked, mut piece) = (Vec::new(), [0; 4096]);
            while !asked.ends_with(body.as_bytes()) {
                let size = socket.read(&mut piece).unwrap();
                asked.extend_from_slice(&piece[..size]);
            }
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            );
            answer(socket);
        });
        address
    }

    /// Takes one request and lets `answer` say the rest. The text and the thoughts that the
    /// person sees, and the text that is kept.
    fn heard(
        private: bool,
        answer: impl FnOnce(TcpStream) + Send + 'static,
    ) -> ([String; 3], Result<String, RequestError>) {
        let body = json!({});
        let address = serve_sse(&body, answer);
        let key = Some("sk-in-two-halves".into());
        let provider = Provider::new(Some(address), key, None, Some("a".into()), None);
        let accounts = Accounts::from_start(provider, "");
        let selection = accounts.read().initial();
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let mut shown = [const { String::new() }; 3];
        let request = |_: &Provider| Ok((body.clone(), false));
        let cancel = AtomicBool::new(false);
        let reply = stream_with(
            &access,
            request,
            &cancel,
            "answer",
            |piece| match piece {
                Piece::Text(text) => shown[0].push_str(text),
                Piece::Thought(text) => shown[1].push_str(text),
                Piece::Doing(doing) => {
                    shown[1].push_str(&doing.said);
                    shown[2] += &format!("{}\n", doing.short);
                }
                Piece::PicturesRefused(_) => {}
            },
            |_| private,
            StreamOptions::default(),
        );
        (shown, reply.map(|(_, reply)| reply.text))
    }

    #[test]
    fn an_answer_that_ends_without_a_reason_shows_all_of_its_text() {
        // The text, and what is an answer when the model came to its end, or the line broke.
        for (text, ended, broken) in [
            ("<think>One.</thi", "One.</thi", ""),
            (" \n<thi", " \n<thi", " \n<thi"),
            ("Is 1 <", "Is 1 <", "Is 1 <"),
        ] {
            for (last, answer) in [("data: [DONE]\n\n", ended), ("", broken)] {
                let (shown, said) = heard(false, move |mut socket| {
                    let piece = json!({"choices": [{"delta": {"content": text}}]});
                    let _ = write!(socket, "data: {piece}\n\n{last}");
                });
                let kept = said.unwrap_or_else(|error| error.said);
                assert_eq!([&*shown[0], &*kept], [answer; 2], "{text:?} {last:?}");
                assert_eq!(shown[1], text.strip_prefix("<think>").unwrap_or_default());
            }
        }
    }

    #[test]
    fn a_private_address_may_take_long_before_the_first_word() {
        let late = transport::SILENCE + Duration::from_millis(300);
        assert_eq!(asked(late, true), (QUIET[1].into(), Ok("Hello.".into())));
        assert_eq!(asked(late, false), (QUIET[1].into(), Err(SILENT.into())));
        let never = transport::FIRST_WORD + Duration::from_millis(300);
        assert_eq!(
            asked(never, true),
            (QUIET[1].into(), Err(FIRST_SILENT.into()))
        );
    }

    #[test]
    fn only_private_provider_addresses_get_the_long_first_wait() {
        for (address, private) in [
            ("http://localhost/v1", true),
            ("http://192.168.1.2/v1", true),
            ("https://[::1]/v1", true),
            ("https://192.168.1.2/v1", true),
            ("https://8.8.8.8/v1", false),
            ("https://example.com/v1", false),
        ] {
            let provider =
                Provider::new(Some(address.into()), None, None, Some("model".into()), None)
                    .unwrap();
            assert_eq!(transport::private_provider(&provider), private, "{address}");
        }
    }

    #[test]
    fn a_silent_provider_is_named_once_and_given_up_after_five_minutes() {
        let late = transport::QUIET + Duration::from_millis(600);
        assert_eq!(asked(late, false), (QUIET[1].into(), Ok("Hello.".into())));
        let never = transport::SILENCE + transport::QUIET;
        assert_eq!(asked(never, false), (QUIET[1].into(), Err(SILENT.into())));
        assert_eq!(
            asked(Duration::ZERO, false),
            (String::new(), Ok("Hello.".into()))
        );
    }

    #[test]
    fn a_long_tool_call_is_named_while_it_is_written() {
        let ([_, thoughts, live], _) = heard(false, |mut socket| {
            for at in 0..5 {
                let call = json!({"index": 0, "id": "c", "function": {"name": "write", "arguments": "x".repeat(800)}});
                let piece = json!({"choices": [{"delta": {"content": if at == 0 { "I write." } else { "" }, "tool_calls": [call]}}]});
                let _ = write!(socket, "data: {piece}\n\n");
                std::thread::sleep(transport::QUIET * 2 / 5);
            }
        });
        assert_eq!(thoughts, writing(800 * 4).said, "once a second in a test");
        let sizes = [2, 3, 4, 5].map(|calls| writing(800 * calls).short + "\n");
        assert_eq!(
            live,
            sizes.concat(),
            "at once where it has a line of its own"
        );
        // The line does not bring out the first half of a key, and signs of life are no progress.
        let (thoughts, _) = told(|mut socket| {
            let thought = |half: &str| json!({"choices": [{"delta": {"reasoning_content": half}}]});
            let call =
                json!({"index": 0, "id": "c", "function": {"name": "write", "arguments": "{"}});
            let call = json!({"choices": [{"delta": {"tool_calls": [call]}}]});
            let _ = write!(socket, "data: {}\n\n", thought("It is sk-in-two"));
            std::thread::sleep(transport::QUIET + Duration::from_millis(100));
            let _ = write!(socket, "data: {call}\n\n");
            for _ in 0..3 {
                std::thread::sleep(transport::QUIET / 2);
                let _ = write!(socket, "data: {{\"type\":\"ping\"}}\n\n");
            }
            let _ = write!(socket, "data: {}\n\n", thought("-halves."));
        });
        let line = writing(1).said;
        assert!(
            thoughts.matches(&line).count() == 1 && !thoughts.contains("sk-in"),
            "{thoughts}"
        );
        let piece = json!({"type": "response.function_call_arguments.delta", "delta": "ab"});
        assert_eq!(call_piece(Format::Responses, &piece), 2);
        let piece = json!({"type": "response.output_text.delta", "delta": "ab"});
        assert_eq!(call_piece(Format::Responses, &piece), 0);
        let piece = json!({"delta": {"type": "input_json_delta", "partial_json": "ab"}});
        assert_eq!(call_piece(Format::Messages, &piece), 2);
        // Two files at once: the first is whole, the second still grows.
        let two = json!([{"index": 0, "function": {"arguments": ""}},
            {"index": 1, "function": {"arguments": "abc"}}]);
        let piece = json!({"choices": [{"delta": {"tool_calls": two}}]});
        assert_eq!(call_piece(Format::ChatCompletions, &piece), 3);
    }

    #[test]
    fn a_stream_that_opens_without_a_word_is_named_too() {
        let (thoughts, said) = told(|mut socket| {
            let role = json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]});
            let _ = write!(socket, "data: {role}\n\n");
            std::thread::sleep(transport::QUIET + Duration::from_millis(600));
            hello(&mut socket);
        });
        assert_eq!(said.map_err(|error| error.message), Ok("Hello.".into()));
        assert_eq!(thoughts, QUIET[1]);
    }

    #[test]
    fn a_fault_that_passes_is_known_by_its_word_or_its_number() {
        for (error, again) in [
            (json!({"code": "internal_server_error"}), true),
            (json!({"code": "server_error"}), true),
            (json!({"code": null, "type": "server_error"}), true),
            (json!({"code": 503, "type": "ServiceUnavailable"}), true),
            (json!({"code": 400, "type": "server_error"}), false),
            (json!({"code": 501, "type": "NotImplementedError"}), false),
            (json!({"code": "invalid_prompt"}), false),
            (json!({"code": -1}), false),
            (json!("no"), false),
        ] {
            assert_eq!(passing(&error), again, "{error}");
        }
    }

    #[test]
    fn a_failure_says_whose_it_is_and_what_to_do() {
        let base = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("a".into()),
            None,
        );
        let accounts = Accounts::from_start(base, "");
        let registry = accounts.read();
        let (mut provider, ..) = registry.resolve(registry.initial().as_ref()).unwrap();
        provider.legacy = false;
        for (status, code, said) in [
            (Some(404), "", "does not know this model"),
            (None, "model_not_found", "does not know this model"),
            (Some(503), "", "a fault of its own"),
            (None, "server_error", "a fault of its own"),
            (Some(400), "", "Try again, or choose another model."),
        ] {
            let error = RequestError::failure(
                &registry,
                &provider,
                status,
                Some(code),
                "",
                String::new(),
                false,
            );
            assert!(
                error.message.contains(said),
                "{status:?} {code}: {}",
                error.message
            );
        }
    }

    #[test]
    fn a_provider_that_falls_silent_in_the_middle_is_given_up_and_what_it_said_stays() {
        for private in [false, true] {
            let (done, wait) = std::sync::mpsc::channel::<()>();
            let (thoughts, said) = told_as(private, move |mut socket| {
                let half = json!({"choices": [{"delta": {"content": "Half"}}]});
                let _ = write!(socket, "data: {half}\n\n");
                let _ = wait.recv();
            });
            drop(done);
            let error = said.unwrap_err();
            assert_eq!((&*error.message, &*error.said), (SILENT, "Half"));
            assert_eq!(thoughts, "");
        }
    }

    /// Without this a run is lost after half an hour of work, with "The provider went silent."
    #[test]
    fn an_order_asks_a_provider_again_that_falls_silent_in_the_middle_and_a_chat_does_not() {
        for order in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            let (done, wait) = std::sync::mpsc::channel::<()>();
            std::thread::spawn(move || {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
                let mut asked = [0; 4096];
                let (mut first, _) = listener.accept().unwrap();
                let _ = first.read(&mut asked).unwrap();
                let half = json!({"choices": [{"delta": {"content": "Half"}}]});
                let _ = write!(first, "{head}data: {half}\n\n");
                let (mut second, _) = listener.accept().unwrap();
                let _ = second.read(&mut asked).unwrap();
                let _ = write!(second, "{head}");
                hello(&mut second);
                let _ = wait.recv();
            });
            let accounts = money_accounts(&address, "openai-chat-completions", None);
            let selection = accounts.read().initial();
            let out = Box::new(std::io::sink());
            let client = if order {
                Client::for_order(out)
            } else {
                Client::new(out)
            };
            let access = Access {
                accounts: &accounts,
                selection: selection.as_ref(),
                host: Some((&client, "s")),
                role: Role::Worker,
                gate: None,
                step: "",
            };
            let answer = stream(
                &access,
                |_| Ok((json!({}), false)),
                &AtomicBool::new(false),
                "answer",
                |_| {},
            );
            drop(done);
            if order {
                assert_eq!(answer.unwrap().1.text, "Hello.");
            } else {
                assert_eq!(answer.err().unwrap().message, SILENT);
            }
        }
    }

    /// An answer in pieces whose line breaks: the last piece, which ends it, never comes.
    fn cut(listener: &TcpListener, events: &[Value]) {
        let (mut socket, _) = listener.accept().unwrap();
        let _ = socket.read(&mut [0; 4096]).unwrap();
        let events: String = events
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect();
        let head =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked";
        let _ = write!(socket, "{head}\r\n\r\n{:x}\r\n{events}\r\n", events.len());
    }

    fn check_stream_end(format: &str) {
        let events = money_events(format, false);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let broken_events = events.clone();
        let server = std::thread::spawn(move || cut(&listener, &broken_events));
        let accounts = money_accounts(&address, format, None);
        let selection = accounts.read().initial();
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let error = stream(
            &access,
            |_| Ok((json!({}), false)),
            &AtomicBool::new(false),
            "answer",
            |_| {},
        )
        .err()
        .unwrap();
        server.join().unwrap();
        assert!(error.message.starts_with(transport::LINE_BROKE));
        assert!(error.said.starts_with("abcd"));
        assert!(!error.stopped().unwrap().1.unexplained);

        let (answer, _, _) = money_request_with_end(format, None, None, events, false);
        let error = answer.unwrap_err();
        assert!(
            error
                .message
                .starts_with("The answer broke off before its end, and the provider gave no reason. It may have been a filter")
        );
        assert!(error.stopped().unwrap().1.unexplained);
    }

    #[test]
    fn completions_distinguishes_a_broken_connection_from_a_clean_end() {
        check_stream_end("openai-chat-completions");
    }

    #[test]
    fn responses_distinguishes_a_broken_connection_from_a_clean_end() {
        check_stream_end("openai-responses");
    }

    #[test]
    fn messages_distinguishes_a_broken_connection_from_a_clean_end() {
        check_stream_end("anthropic-messages");
    }

    /// The first answer is lost after 400 letters, the second try is refused.
    #[test]
    fn what_a_lost_answer_of_an_order_cost_is_counted_by_its_length_in_every_form() {
        let long = "a".repeat(400);
        for (format, events, said) in [
            (
                "openai-chat-completions",
                vec![json!({"choices":[{"delta":{"content":long}}]})],
                None,
            ),
            (
                "openai-responses",
                vec![json!({"type":"response.function_call_arguments.delta","delta":long})],
                None,
            ),
            (
                "anthropic-messages",
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":long}}),
                ],
                None,
            ),
            // The line breaks after the provider's last number, and before its last word.
            (
                "anthropic-messages",
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":long}}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
                ],
                Some(4),
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let mut asked = [0; 4096];
                cut(&listener, &events);
                let (mut second, _) = listener.accept().unwrap();
                let _ = second.read(&mut asked).unwrap();
                let _ = write!(
                    second,
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 2\r\n\r\n{{}}"
                );
            });
            let accounts = money_accounts(&address, format, None);
            let selection = accounts.read().initial();
            let wire = MoneyWire::default();
            let client = Client::for_order(Box::new(wire.clone()));
            let access = Access {
                accounts: &accounts,
                selection: selection.as_ref(),
                host: Some((&client, "s")),
                role: Role::Worker,
                gate: None,
                step: "",
            };
            let body = json!({"text": "b".repeat(200)});
            let answer = stream(
                &access,
                |_| Ok((body.clone(), false)),
                &AtomicBool::new(false),
                "answer",
                |_| {},
            );
            assert!(answer.is_err(), "{format}");
            server.join().unwrap();
            let lines = String::from_utf8(crate::client::lock(&wire.0).clone()).unwrap();
            let counted: Vec<Value> = lines
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .filter(|line: &Value| line["type"] == "usage")
                .collect();
            assert_eq!(counted.len(), 1, "{format}: {lines}");
            let usage = &counted[0]["usage"];
            if let Some(said) = said {
                assert_eq!(usage["output_tokens"], said, "{format}: {lines}");
                assert_ne!(counted[0]["estimated"], true, "{format}: {lines}");
                continue;
            }
            assert_eq!(counted[0]["estimated"], true, "{format}: {lines}");
            assert!(
                usage["output_tokens"].as_u64() >= Some(100),
                "{format}: {lines}"
            );
            assert!(
                usage["input_tokens"].as_u64() >= Some(50),
                "{format}: {lines}"
            );
        }
    }

    /// In the Responses form a refusal comes in pieces. The line breaks after the first one.
    #[test]
    fn an_order_does_not_ask_again_when_a_model_had_begun_to_refuse() {
        for no in [
            json!({"type": "response.refusal.delta", "delta": "I cannot"}),
            json!({"type": "response.content_part.added", "part": {"type": "refusal", "refusal": ""}}),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            let events = [no.clone()];
            let server = std::thread::spawn(move || cut(&listener, &events));
            let accounts = money_accounts(&address, "openai-responses", None);
            let selection = accounts.read().initial();
            let client = Client::for_order(Box::new(std::io::sink()));
            let access = Access {
                accounts: &accounts,
                selection: selection.as_ref(),
                host: Some((&client, "s")),
                role: Role::Worker,
                gate: None,
                step: "",
            };
            let mut asked = 0;
            let answer = stream(
                &access,
                |_| {
                    asked += 1;
                    Ok((json!({}), false))
                },
                &AtomicBool::new(false),
                "answer",
                |_| {},
            );
            server.join().unwrap();
            assert!(answer.unwrap().1.refused(), "{no}");
            assert_eq!(asked, 1, "{no}");
        }
    }

    #[test]
    fn an_answer_without_an_end_is_stopped_and_what_it_said_stays() {
        let (_, said) = told(|mut socket| {
            let more = json!({"choices": [{"delta": {"content": "A".repeat(1 << 20)}}]});
            while write!(socket, "data: {more}\n\n").is_ok() {}
        });
        let error = said.unwrap_err();
        assert_eq!(
            error.message,
            "The answer had no end, so NUVO stopped it. Try again, or choose another model. (chunk, no_end)"
        );
        assert!((8 << 20..=16 << 20).contains(&error.said.len()));
    }

    /// OpenRouter and Anthropic send such lines while a model thinks, and nobody sees them.
    #[test]
    fn a_provider_that_only_sends_signs_of_life_is_named_too_and_given_up_later() {
        // Longer than a provider may be without any sign, and longer than NUVO waits at all.
        let late = transport::SILENCE + transport::QUIET / 2;
        let never = transport::THINKING + transport::QUIET;
        for (time, answer) in [(late, Ok("Hello.")), (never, Err(ENDLESS))] {
            let (thoughts, said) = told(move |mut socket| {
                let start = Instant::now();
                while start.elapsed() < time {
                    let _ = write!(socket, ": still here\n\ndata: {{\"type\":\"ping\"}}\n\n");
                    std::thread::sleep(transport::QUIET / 10);
                }
                hello(&mut socket);
            });
            let said = said.map_err(|error| error.message);
            assert_eq!(
                said.as_deref().map_err(String::as_str),
                answer,
                "{thoughts}"
            );
            assert_eq!(thoughts, QUIET[1]);
        }
    }

    #[test]
    fn a_limit_of_one_minute_is_waited_out_and_an_empty_balance_is_not() {
        let seconds = Duration::from_secs;
        let mut waited = Duration::ZERO;
        let mut tries = 1;
        while let Some(wait) = next_wait(
            Limit::Passes,
            tries,
            TRIES,
            Some(seconds(0)),
            waited,
            PATIENCE,
        ) {
            // A provider that says "at once" is still not asked without a pause.
            assert!(tries < TRIES || wait >= seconds(8));
            waited += wait;
            tries += 1;
        }
        assert!(waited > seconds(500) && waited <= PATIENCE && tries < 16);
        assert_eq!(
            next_wait(
                Limit::Passes,
                1,
                TRIES,
                Some(seconds(59)),
                Duration::ZERO,
                PATIENCE
            ),
            Some(seconds(59))
        );
        assert_eq!(
            next_wait(
                Limit::Passes,
                1,
                TRIES,
                Some(seconds(3600)),
                Duration::ZERO,
                PATIENCE
            ),
            None
        );
        assert_eq!(
            next_wait(Limit::Stays, 1, TRIES, None, Duration::ZERO, PATIENCE),
            None
        );
        assert_eq!(
            next_wait(Limit::No, 1, TRIES, None, Duration::ZERO, PATIENCE),
            Some(seconds(2))
        );
        assert_eq!(
            next_wait(Limit::No, TRIES, TRIES, None, Duration::ZERO, PATIENCE),
            None
        );

        let refused = |status, code: &str, message: &str| {
            Failure::refused(Some(status), &json!({"code":code,"message":message})).limit()
        };
        assert!(refused(429, "rate_limit_exceeded", "Slow down") == Limit::Passes);
        assert!(refused(429, "insufficient_quota", "Add credit") == Limit::Stays);
        assert!(refused(429, "rate_limit_exceeded", "Request too large for m") == Limit::Stays);
        assert!(refused(500, "server_error", "Oops") == Limit::No);
        let full = "The system is currently experiencing high demand. Your request exceeds the \
             maximum usage size allowed during peak load";
        for status in [429, 500, 503] {
            assert!(refused(status, "made_up", full) == Limit::Passes);
        }
        assert!(refused(400, "made_up", full) == Limit::No);
        assert!(refused(429, "exceeded_current_quota_error", full) == Limit::Stays);
        assert!(refused(429, "no_capacity", "Request too large just now") == Limit::Passes);
        // The same inside an answer, where only the error speaks.
        for (error, limit) in [
            (json!({"code": "no_capacity"}), Limit::Passes),
            (json!({"message": full}), Limit::Passes),
            (json!({"type": "error", "message": full}), Limit::Passes),
            (json!({"code": "429", "message": "Wait"}), Limit::Passes),
            (
                json!({"code": "invalid_prompt", "message": full}),
                Limit::No,
            ),
        ] {
            assert_eq!(
                Failure::refused(status_in(&error), &error).limit(),
                limit,
                "{error}"
            );
        }
    }

    #[test]
    fn a_provider_that_stays_full_is_given_up_with_one_plain_sentence() {
        let error = json!({"error": {"code": "no_capacity", "message": "Made-up words"}});
        let (address, asked) = crate::stand_in::stand_in(move |_, _| (503, error.to_string()));
        let accounts = money_accounts(&format!("{address}/v1"), "openai-chat-completions", None);
        let selection = accounts.read().initial();
        let access = Access {
            accounts: &accounts,
            selection: selection.as_ref(),
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let mut told = Vec::new();
        let answer = stream_with(
            &access,
            |_| Ok((json!({}), false)),
            &AtomicBool::new(false),
            "answer",
            |piece| {
                if let Piece::Doing(doing) = piece {
                    told.push(doing.said.clone());
                }
            },
            |_| false,
            StreamOptions {
                patience: Some(Duration::from_secs(4)),
                ..StreamOptions::default()
            },
        );
        assert_eq!(told, [NO_CAPACITY[1]]);
        assert_eq!(crate::client::lock(&asked).len(), 2);
        assert_eq!(
            answer.err().unwrap().message,
            "The provider had no capacity, and NUVO tried for 2 seconds. Send the message again later, or choose another model with /model."
        );
        assert!(gave_up(Kind::TooManyRequests, Duration::from_secs(580)).contains("10 minutes."));
        for _ in 0..20 {
            let wait = spread(Duration::from_secs(8)).as_secs_f64();
            assert!((8.0..=10.0).contains(&wait), "{wait}");
        }
    }

    /// Each provider format, with the same numbers under its own names.
    #[test]
    fn later_missing_or_invalid_fields_keep_the_last_usage_counts() {
        let address = Some("http://127.0.0.1:1".into());
        let provider = Provider::new(address, None, None, Some("m".into()), None).unwrap();
        let completions = |usage: Value| json!({"usage": usage});
        let responses = |usage: Value| json!({"response": {"usage": usage}});
        let start = |usage: Value| json!({"type": "message_start", "message": {"usage": usage}});
        let delta = |usage: Value| json!({"type": "message_delta", "delta": {}, "usage": usage});
        let mut replies = [Reply::default(), Reply::default(), Reply::default()];
        let mut stream = messages::Stream::default();
        let mut said = |rows: [Value; 3]| {
            completions::count(&mut replies[0], &rows[0]);
            responses::count(&mut replies[1], &rows[1]);
            let reply = &mut replies[2];
            let step = stream.take(&provider, reply, &rows[2], &mut |_| {});
            assert!(step.is_ok());
            replies.each_ref().map(|reply| {
                let Usage {
                    input,
                    output,
                    cached_read,
                    cached_write,
                } = reply.usage;
                ([input, output, cached_read, cached_write], reply.cost)
            })
        };
        // Input first, output later.
        let first = said([
            completions(json!({"prompt_tokens": 23, "cost": 0.5,
                "prompt_tokens_details": {"cached_tokens": 11, "cache_write_tokens": 5}})),
            responses(json!({"input_tokens": 23, "cost": 0.5,
                "input_tokens_details": {"cached_tokens": 11, "cache_write_tokens": 5}})),
            start(json!({"input_tokens": 7, "cost": 0.5,
                "cache_read_input_tokens": 11, "cache_creation_input_tokens": 5})),
        ]);
        assert_eq!(first, [([23, 0, 11, 5], Some(0.5)); 3]);
        for (prompt, cost, output, expected) in [
            (json!(0), json!(0), json!(4), 4),
            (Value::Null, Value::Null, json!(6), 6),
            (json!("8"), json!("1"), json!("8"), 6),
            (json!(-8), json!(-1), json!(-8), 6),
        ] {
            let rows = said([
                completions(
                    json!({"prompt_tokens": prompt, "completion_tokens": output, "cost": cost,
                    "prompt_tokens_details": {"cached_tokens": prompt}}),
                ),
                responses(
                    json!({"input_tokens": prompt, "output_tokens": output, "cost": cost,
                    "input_tokens_details": prompt}),
                ),
                delta(
                    json!({"input_tokens": prompt, "output_tokens": output, "cost": cost,
                    "cache_read_input_tokens": prompt, "cache_creation_input_tokens": prompt}),
                ),
            ]);
            assert_eq!(rows, [([23, expected, 11, 5], Some(0.5)); 3]);
        }
        let empty = said([
            completions(json!({})),
            responses(Value::Null),
            delta(json!({})),
        ]);
        assert_eq!(empty, [([23, 6, 11, 5], Some(0.5)); 3]);
        // What nobody can have used or paid is no number.
        let wild = said([
            completions(json!({"completion_tokens": u64::MAX, "cost": 1e300})),
            responses(json!({"output_tokens": u64::MAX, "cost": 1e300})),
            delta(json!({"output_tokens": u64::MAX, "cost": 1e300})),
        ]);
        assert_eq!(wild, [([23, 6, 11, 5], Some(0.5)); 3]);
        // A free call says so.
        let mut free = Reply::default();
        free.charge(&json!(0));
        assert_eq!(free.cost, Some(0.0));
        assert!(free.counted() && !Reply::default().counted());
    }

    #[test]
    fn only_a_wait_of_more_than_a_minute_is_too_long() {
        // 25 December 2026, 02:50:45 UTC.
        let now = 1_798_167_045;
        assert_eq!(crate::client::utc(now), "2026-12-25T02:50:45Z");
        for seconds in [0, 1, 60] {
            assert_eq!(wait_words(seconds, now), None);
        }
        for (seconds, words) in [
            (61, "wait 1 minute and 1 second before retrying."),
            (3599, "wait 59 minutes and 59 seconds before retrying."),
            (
                3600,
                "until 25 December, 03:51 UTC, that is 1 hour from now.",
            ),
            (
                47_355,
                "until 25 December, 16:00 UTC, that is 13 hours and 9 minutes from now.",
            ),
            (
                90_000,
                "until 26 December, 03:51 UTC, that is 1 day and 1 hour from now.",
            ),
            (
                1_209_600,
                "until 8 January, 02:51 UTC, that is 14 days from now.",
            ),
        ] {
            let message = wait_words(seconds, now).unwrap();
            assert!(message.contains(words), "{message}");
        }
    }
}
