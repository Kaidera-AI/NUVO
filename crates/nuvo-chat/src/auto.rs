// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Choose a model for a chat and keep it as long as the account offers it.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    client::lock,
    config::Format,
    model::{self, Access, Reply, RequestError},
    options::{Model, Selection},
    stopped::Stopped,
    store::{Item, Store},
};

pub(crate) const ID: &str = "auto";
pub(crate) const CHATS_ONLY: &str = "Auto is only for the main model in a chat.";
const MESSAGE_CHARS: usize = 4000;
const TIME_LIMIT: Duration = Duration::from_secs(15);
const FILTERED: &str = "the provider's filter stopped this message while NUVO chose a model for it, so NUVO sent it to no other model.";
const REFUSED: &str = "the model that NUVO asked refused this message while NUVO chose a model for it, so NUVO sent it to no other model.";
const MAYBE_FILTERED: &str = "the provider ended its answer without a reason while NUVO chose a model for this message. It may have been a filter, so NUVO sent it to no other model.";
const INPUT_WEIGHT: f64 = 3.0;
const QUESTION: &str = "Classify the work requested in the user's message. Easy means a question, a look, a small text, or one small change. Hard means work across several files, an undiagnosed fault, or design. Anything else is normal. Reply with exactly one word: easy, normal, or hard.";

pub(crate) fn named(name: &str) -> bool {
    name.split_once('/')
        .map_or(name, |(_, model)| model)
        .eq_ignore_ascii_case(ID)
}

/// Incomplete or unreadable details never stop an account from being offered.
pub(crate) fn optional<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Ok(Option::<Value>::deserialize(deserializer)?
        .and_then(|value| serde_json::from_value(value).ok()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Price {
    currency: String,
    per_tokens: u64,
    input: f64,
    cached_input: Option<f64>,
    output: f64,
}

#[derive(Clone, Copy)]
pub(crate) struct UsdPrice {
    pub(crate) input: f64,
    pub(crate) cached_input: Option<f64>,
    pub(crate) output: f64,
}

impl Price {
    fn valid(&self) -> bool {
        let valid = |amount: f64| amount.is_finite() && amount >= 0.0;
        !self.currency.trim().is_empty()
            && self.per_tokens > 0
            && valid(self.input)
            && valid(self.output)
            && self.cached_input.is_none_or(valid)
    }

    pub(crate) fn usd(&self) -> Option<UsdPrice> {
        if self.currency != "USD" || !self.valid() {
            return None;
        }
        let unit = self.per_tokens as f64;
        Some(UsdPrice {
            input: self.input / unit,
            cached_input: self.cached_input.map(|input| input / unit),
            output: self.output / unit,
        })
    }
}

#[derive(Clone, Copy, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Strength {
    Easy,
    Normal,
    Hard,
}

impl Strength {
    fn word(self) -> &'static str {
        match self {
            Self::Easy => "easy",
            Self::Normal => "normal",
            Self::Hard => "hard",
        }
    }
}

pub(crate) struct Rated {
    currency: String,
    cost: f64,
    strength: Strength,
}

impl Rated {
    pub(crate) fn new(price: Price, strength: Strength) -> Option<Self> {
        let valid = |amount: f64| amount.is_finite() && amount >= 0.0;
        if !price.valid() {
            return None;
        }
        let unit = price.per_tokens as f64;
        let cost = INPUT_WEIGHT * (price.input / unit) + price.output / unit;
        valid(cost).then_some(Self {
            currency: price.currency,
            cost,
            strength,
        })
    }
}

pub(crate) fn offer(models: &mut Vec<Model>, account: &str, has_auto: bool) {
    if !has_auto && let Some(currency) = shared_currency(models) {
        let auto = Model::automatic(
            account,
            candidates(models, currency).map(|(model, _)| model),
        );
        models.insert(0, auto);
    }
}

fn candidates<'a>(
    models: &'a [Model],
    currency: &'a str,
) -> impl Iterator<Item = (&'a Model, &'a Rated)> {
    models.iter().filter_map(move |model| {
        let rated = model.rated.as_ref()?;
        (rated.currency == currency).then_some((model, rated))
    })
}

fn shared_currency(models: &[Model]) -> Option<&str> {
    models
        .iter()
        .filter_map(|model| Some(model.rated.as_ref()?.currency.as_str()))
        .find(|currency| candidates(models, currency).nth(1).is_some())
}

fn best(models: &[Model], class: Strength) -> Option<&Model> {
    // An existing Auto chat can keep going when only one priced model remains.
    let currency = shared_currency(models).or_else(|| {
        models
            .iter()
            .find_map(|model| Some(model.rated.as_ref()?.currency.as_str()))
    })?;
    candidates(models, currency)
        .min_by(|(_, a), (_, b)| {
            let rank = |rated: &Rated| rated.strength.min(class);
            rank(b)
                .cmp(&rank(a))
                .then_with(|| a.cost.total_cmp(&b.cost))
        })
        .map(|(model, _)| model)
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Choice {
    Pending,
    Chosen { class: Strength, model: String },
}

pub(crate) fn resolve(
    access: &Access<'_>,
    store: &Store,
    current: &Mutex<Option<Selection>>,
    prompt: Option<&Item>,
    cancel: &AtomicBool,
) -> Result<Option<Selection>, RequestError> {
    resolve_with(access, store, current, cancel, |access| {
        classify(access, prompt, cancel)
    })
}

fn resolve_with(
    access: &Access<'_>,
    store: &Store,
    current: &Mutex<Option<Selection>>,
    cancel: &AtomicBool,
    ask: impl FnOnce(&Access<'_>) -> Result<Strength, RequestError>,
) -> Result<Option<Selection>, RequestError> {
    let Some((selection, choice)) = access
        .selection
        .and_then(|selection| Some((selection, selection.auto.as_ref()?)))
    else {
        return Ok(access.selection.cloned());
    };
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let explicit = |model: &str| Selection {
        model: model.into(),
        effort: selection.effort.clone(),
        auto: None,
    };
    let (class, previous) = match choice.as_ref() {
        Choice::Chosen { class, model } => {
            if access
                .accounts
                .read()
                .auto_models(&selection.model)
                .iter()
                .any(|offered| !offered.automatic && offered.selection_id == *model)
            {
                return Ok(Some(explicit(model)));
            }
            (*class, Some(model))
        }
        Choice::Pending => {
            let cheapest = {
                let registry = access.accounts.read();
                best(registry.auto_models(&selection.model), Strength::Easy)
                    .map(|model| Selection {
                        model: model.selection_id.clone(),
                        effort: None,
                        auto: None,
                    })
                    .ok_or_else(|| registry.missing_model(&selection.model))?
            };
            let class = ask(&Access {
                selection: Some(&cheapest),
                ..*access
            });
            if cancel.load(Ordering::Relaxed)
                && !class.as_ref().err().is_some_and(RequestError::is_final)
            {
                return Ok(None);
            }
            (class?, None)
        }
    };

    let (model, label) = {
        let registry = access.accounts.read();
        let model = best(registry.auto_models(&selection.model), class)
            .ok_or_else(|| registry.missing_model(previous.unwrap_or(&selection.model)))?;
        (
            explicit(&model.selection_id),
            registry.redact(model.label.clone()),
        )
    };
    {
        let mut current = lock(current);
        // Changing the model during a turn applies to the next message.
        if let Some(current) = current.as_mut()
            && current
                .auto
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, choice))
        {
            let mut saved = current.clone();
            saved.auto = Some(Arc::new(Choice::Chosen {
                class,
                model: model.model.clone(),
            }));
            store.remember("model", &saved)?;
            *current = saved;
        }
    }
    if let Some((client, session)) = access.host {
        let label = label.replace(['\r', '\n'], " ");
        let reason = if previous.is_some() {
            " and the previous model is no longer available"
        } else {
            ""
        };
        client.notice(
            session,
            &format!(
                "Auto took {label}: this looks like {} work{reason}.\n",
                class.word()
            ),
        );
    }
    Ok(Some(model))
}

fn classify(
    access: &Access<'_>,
    prompt: Option<&Item>,
    cancel: &AtomicBool,
) -> Result<Strength, RequestError> {
    let Some(Item::User { text, .. }) = prompt.filter(|item| item.picture_count() == 0) else {
        return Ok(Strength::Normal);
    };
    let prompt = Item::user(text.chars().take(MESSAGE_CHARS).collect());
    let deadline = Instant::now() + TIME_LIMIT;
    let session = access.host.map_or("", |(_, session)| session);
    let answer = model::stream_once(
        access,
        |provider| {
            model::request(
                provider,
                QUESTION,
                std::slice::from_ref(&prompt),
                &json!([]),
                session,
                None,
            )
        },
        cancel,
        "choose",
        deadline,
    );
    // A filter's no holds for every model, also when it came late or without a reason.
    let answer = match answer {
        Ok((provider, reply))
            if (reply.refused()
                || provider.format == Format::ChatCompletions
                    && !reply.complete
                    && !reply.cancelled
                    // Some servers never give a reason. A whole word of the question is an answer.
                    && (word_of(&reply).is_none() || !reply.calls.is_empty()))
                && !(reply.cancelled && cancel.load(Ordering::Relaxed)) =>
        {
            let refused = reply.refused();
            let mut stopped = reply.stopped.map(|stopped| *stopped).unwrap_or_default();
            if !refused {
                stopped.unexplained = true;
            }
            if (!refused || !reply.filtered && !reply.refusal.is_empty())
                && stopped.provider_words.is_none()
                && !stopped.provider_words_left_out
            {
                let words = if reply.refusal.is_empty() || reply.text.starts_with(&reply.refusal) {
                    &reply.text
                } else {
                    &reply.refusal
                };
                if !words.is_empty() {
                    stopped.provider_words = Some(words.clone());
                    let body = model::request(
                        &provider,
                        QUESTION,
                        std::slice::from_ref(&prompt),
                        &json!([]),
                        session,
                        None,
                    );
                    stopped.clean(
                        &access.accounts.read().redactions(),
                        &crate::stopped::asked(&body),
                    );
                }
            }
            return Err(halted(&provider.selection_id, &stopped));
        }
        Err(error) if error.is_final() => {
            let (model, stopped) = error.stopped().unwrap_or_default();
            return Err(halted(model, &stopped));
        }
        answer => answer,
    };
    Ok(class_of(
        answer
            .ok()
            .filter(|_| Instant::now() <= deadline)
            .map(|(_, reply)| reply),
    ))
}

/// Why the person's message went to no model, before one was chosen for it.
pub(crate) fn why(stopped: &Stopped) -> &'static str {
    if stopped.unexplained && stopped.provider_words.is_some() {
        "the provider ended its answer without a reason while NUVO chose a model, so NUVO sent it to no other model. Check the provider's response before trying again."
    } else if stopped.unexplained {
        MAYBE_FILTERED
    } else if stopped.refused {
        REFUSED
    } else {
        FILTERED
    }
}

fn halted(model: &str, stopped: &Stopped) -> RequestError {
    let why = why(stopped).replacen('t', "T", 1);
    let message = format!("{why}{}", stopped.short_sentence());
    RequestError::halted(message, model, stopped)
}

fn class_of(reply: Option<Reply>) -> Strength {
    reply
        .filter(|reply| {
            !reply.cancelled && !reply.filtered && !reply.cut_short && reply.calls.is_empty()
        })
        .and_then(|reply| word_of(&reply))
        .unwrap_or(Strength::Normal)
}

fn word_of(reply: &Reply) -> Option<Strength> {
    let word = reply.text.trim();
    [Strength::Easy, Strength::Normal, Strength::Hard]
        .into_iter()
        .find(|strength| word.eq_ignore_ascii_case(strength.word()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Role, options::Accounts};

    struct Fixture {
        accounts: Accounts,
        home: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let fixture = Self {
                accounts: Accounts::for_host(),
                home: tempfile::tempdir().unwrap(),
            };
            fixture.set(
                "own",
                json!([
                    rated("cheap", "easy", 1000, 1, 1),
                    rated("large", "hard", 1000, 3, 1),
                    rated("middle", "normal", 2000, 2, 12)
                ]),
            );
            fixture
        }

        fn set(&self, account: &str, models: Value) {
            self.accounts
                .read()
                .set(&json!({"providerId":account,"label":account,
                "baseUrl":"https://example.test","headers":{},"models":models}))
                .unwrap();
        }

        fn auto(&self) -> Mutex<Option<Selection>> {
            let choice = self
                .accounts
                .read()
                .select(None, "model", "own/auto")
                .unwrap();
            Mutex::new(Some(choice))
        }

        fn store(&self) -> Store {
            Store::open(self.home.path(), "fixture").unwrap()
        }

        fn turn(
            &self,
            current: &Mutex<Option<Selection>>,
            ask: impl FnOnce(&Access<'_>) -> Strength,
        ) -> Result<String, RequestError> {
            let selection = lock(current).clone();
            let access = Access {
                accounts: &self.accounts,
                selection: selection.as_ref(),
                host: None,
                role: Role::Worker,
                gate: None,
                step: "",
            };
            resolve_with(
                &access,
                &self.store(),
                current,
                &AtomicBool::new(false),
                |access| Ok(ask(access)),
            )
            .map(|selection| selection.unwrap().model)
        }
    }

    fn rated(id: &str, strength: &str, unit: u64, input: u64, output: u64) -> Value {
        json!({"id":id,"format":"openai-chat-completions","strength":strength,
            "price":{"currency":"USD","perTokens":unit,"input":input,"output":output}})
    }

    fn no_question(_: &Access<'_>) -> Strength {
        panic!("Only a new Auto selection should ask a question.");
    }

    #[test]
    fn auto_stops_on_a_done_without_a_finish_reason() {
        let error = classification_error(
            "openai-chat-completions",
            vec![json!({"choices":[{"delta":{"content":"I can"}}]})],
        );
        assert!(error.is_final());
        assert!(error.message.contains("I can"), "{}", error.message);
    }

    #[test]
    fn auto_stops_when_the_only_failure_detail_repeats_the_request() {
        let error = classification_error(
            "openai-responses",
            vec![json!({
                "type":"response.failed", "response":{"error":{"detail":QUESTION}}
            })],
        );
        assert!(error.is_final());
        let (_, stopped) = error.stopped().unwrap();
        assert!(stopped.unexplained);
        assert!(stopped.provider_words_left_out);
    }

    #[test]
    fn auto_stops_on_a_word_beside_a_tool_call_without_a_finish_reason() {
        let error = classification_error(
            "openai-chat-completions",
            vec![
                json!({"choices":[{"delta":{"content":"hard", "tool_calls":[{"index":0,
                "id":"1", "function":{"name":"read", "arguments":"{}"}}]}}]}),
            ],
        );
        assert!(error.is_final());
    }

    #[test]
    fn auto_stops_on_empty_finish_reason() {
        let error = classification_error(
            "openai-chat-completions",
            vec![json!({"choices":[{"delta":{"content":"I can"},"finish_reason":""}]})],
        );
        assert!(error.is_final());
    }

    #[test]
    fn auto_shows_the_words_of_a_responses_refusal() {
        let error = classification_error(
            "openai-responses",
            vec![
                json!({"type":"response.refusal.delta","delta":"I cannot help."}),
                json!({"type":"response.completed","response":{"output":[]}}),
            ],
        );
        assert!(error.is_final());
        assert!(
            error.message.contains("I cannot help."),
            "{}",
            error.message
        );
    }

    fn classification_error(format: &str, events: Vec<Value>) -> RequestError {
        use std::{
            io::{Read, Write},
            net::TcpListener,
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut piece = [0; 4096];
            loop {
                let n = socket.read(&mut piece).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&piece[..n]);
                if let Some(end) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]);
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let _ = write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            );
            for event in events {
                let _ = write!(socket, "data: {event}\n\n");
            }
            let _ = write!(socket, "data: [DONE]\n\n");
        });
        classify_with(format, &address)
    }

    fn classify_with(format: &str, address: &str) -> RequestError {
        let fixture = Fixture::new();
        fixture
            .accounts
            .read()
            .set(&json!({"providerId":"own","label":"own",
            "baseUrl":address,"headers":{},"models":[
                {"id":"cheap","format":format,"strength":"easy",
                 "price":{"currency":"USD","perTokens":1000,"input":1,"output":1}},
                rated("large", "hard", 1000, 3, 1)
            ]}))
            .unwrap();
        let current = fixture.auto();
        let selection = lock(&current).clone();
        let access = Access {
            accounts: &fixture.accounts,
            selection: selection.as_ref(),
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        resolve(
            &access,
            &fixture.store(),
            &current,
            Some(&Item::user("A small task".into())),
            &AtomicBool::new(false),
        )
        .err()
        .expect("Auto must end the turn")
    }

    #[test]
    fn auto_does_not_choose_another_model_after_an_unfinished_classification() {
        let (address, asked) = crate::stand_in::stand_in(|_, _| {
            let words = json!({"choices":[{"delta":{"content":"The task looks"}}]});
            (200, format!("data: {words}\n\n"))
        });
        let error = classify_with("openai-chat-completions", &format!("{address}/v1"));
        assert_eq!(lock(&asked).len(), 1);
        assert!(error.stopped().unwrap().1.unexplained);
        assert!(error.message.contains("ended its answer without a reason"));
    }

    #[test]
    fn auto_explains_why_an_answer_that_began_was_stopped() {
        let stopped = Stopped {
            unexplained: true,
            ..Stopped::broken("chunk", None)
        };
        assert!(why(&stopped).contains("ended its answer without a reason"));
    }

    #[test]
    fn a_filter_during_auto_classification_wins_over_stop() {
        let fixture = Fixture::new();
        let current = fixture.auto();
        let selected = lock(&current).clone();
        let access = Access {
            accounts: &fixture.accounts,
            selection: selected.as_ref(),
            host: None,
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let cancel = AtomicBool::new(false);
        let result = resolve_with(&access, &fixture.store(), &current, &cancel, |_| {
            cancel.store(true, Ordering::Relaxed);
            Err(halted(
                "fixture",
                &Stopped {
                    safety_stop: true,
                    ..Stopped::default()
                },
            ))
        });
        assert!(result.is_err_and(|error| error.is_final()));
    }

    #[test]
    fn auto_asks_once_and_keeps_the_model() {
        let fixture = Fixture::new();
        let current = fixture.auto();
        let model = fixture
            .turn(&current, |access| {
                assert_eq!(access.provider().unwrap().model, "cheap");
                Strength::Hard
            })
            .unwrap();
        assert_eq!(model, "own/large");
        assert_eq!(fixture.turn(&current, no_question).unwrap(), model);
        let reopened = Mutex::new(fixture.store().remembered("model"));
        assert_eq!(fixture.turn(&reopened, no_question).unwrap(), model);
    }

    #[test]
    fn auto_uses_a_hard_classification() {
        let fixture = Fixture::new();
        let reply = Reply {
            text: " hard ".into(),
            ..Reply::default()
        };
        assert_eq!(
            fixture
                .turn(&fixture.auto(), |_| class_of(Some(reply)))
                .unwrap(),
            "own/large"
        );
    }

    #[test]
    fn auto_takes_normal_when_the_answer_is_unusable() {
        let fixture = Fixture::new();
        for reply in [
            None,
            Some(Reply {
                text: "easy or hard".into(),
                ..Reply::default()
            }),
            Some(Reply {
                text: "easy".into(),
                cancelled: true,
                ..Reply::default()
            }),
        ] {
            let model = fixture.turn(&fixture.auto(), |_| class_of(reply)).unwrap();
            assert_eq!(model, "own/middle");
        }
    }

    #[test]
    fn auto_takes_the_cheapest_that_is_strong_enough() {
        let fixture = Fixture::new();
        let auto = fixture.auto();
        assert_eq!(
            fixture.turn(&auto, |_| Strength::Normal).unwrap(),
            "own/middle"
        );
        fixture.set(
            "own",
            json!([
                rated("cheap", "easy", 1000, 1, 1),
                rated("large", "normal", 1000, 3, 1),
                rated("middle", "normal", 2000, 2, 12)
            ]),
        );
        assert_eq!(
            fixture.turn(&fixture.auto(), |_| Strength::Hard).unwrap(),
            "own/middle"
        );
    }

    #[test]
    fn auto_chooses_again_when_its_model_is_gone() {
        let fixture = Fixture::new();
        let auto = fixture.auto();
        assert_eq!(
            fixture.turn(&auto, |_| Strength::Hard).unwrap(),
            "own/large"
        );
        fixture.set(
            "own",
            json!([
                rated("cheap", "easy", 1000, 1, 1),
                rated("middle", "normal", 2000, 2, 12)
            ]),
        );
        assert_eq!(fixture.turn(&auto, no_question).unwrap(), "own/middle");
        let reopened = Mutex::new(fixture.store().remembered("model"));
        fixture.set("own", json!([rated("last", "easy", 1000, 1, 1)]));
        assert_eq!(fixture.turn(&reopened, no_question).unwrap(), "own/last");
    }

    #[test]
    fn auto_stays_inside_the_account() {
        let fixture = Fixture::new();
        fixture.set(
            "other",
            json!([
                rated("free", "hard", 1000, 0, 0),
                rated("super", "hard", 1000, 1, 2)
            ]),
        );
        let auto = fixture.auto();
        assert_eq!(
            fixture
                .turn(&auto, |access| {
                    assert_eq!(access.provider().unwrap().selection_id, "own/cheap");
                    Strength::Hard
                })
                .unwrap(),
            "own/large"
        );
        fixture
            .accounts
            .read()
            .disable(&json!({"providerId":"own","reason":"budget"}))
            .unwrap();
        let error = fixture.turn(&auto, no_question).unwrap_err();
        assert_eq!(
            error.message,
            "The budget for this provider is used up. Raise it in KOS or choose another model."
        );
        assert_eq!(error.data.unwrap()["providerId"], "own");
    }
}
