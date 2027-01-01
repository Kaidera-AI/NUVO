// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Why an answer has no proper end: what the provider says about it, for the person and for the
//! file beside the chat. It never holds a key or a part of the request.

use crate::{
    model::{part_of_a_key, plain_word},
    options::Redactions,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

/// So much of the provider's words is kept, in characters.
const WORDS: usize = 2000;
/// So many of them stand in one sentence.
const SHOWN: usize = 240;
/// A piece of the provider's words of this length that is also in the request repeats it, in
/// bytes of letters and digits. That is a third as many characters in Chinese or Japanese.
const PIECE: usize = 24;
/// A whole message as short as this says too little to be known again, if it is not quoted.
const COMMON: usize = 15;
/// So much of them is looked at, in characters: a stand-in may send a whole page.
const READ: usize = 8000;
/// The parts of a request that hold what was asked. The tools are NUVO's own.
const ASKED: [&str; 4] = ["input", "messages", "system", "instructions"];
/// But not in these fields: the words of the form itself, pictures and sealed thoughts.
const NOT_ASKED: [&str; 14] = [
    "type",
    "role",
    "id",
    "call_id",
    "tool_call_id",
    "tool_use_id",
    "name",
    "status",
    "detail",
    "data",
    "url",
    "image_url",
    "encrypted_content",
    "signature",
];

/// What is known about the end of an answer. The names are those of NUVO's `end` line.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Stopped {
    /// The last event of the stream, or the HTTP status.
    pub provider_event: String,
    /// The finish, incomplete or stop reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_code: Option<String>,
    /// Which filters stopped it, if the provider names them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub provider_filters: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_words: Option<String>,
    /// The words repeat a part of the request, so they are left out.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub provider_words_left_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// A filter or a safety check of the provider did it.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub safety_stop: bool,
    /// The model itself refused.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub refused: bool,
    /// The provider gave no reason, so it may have been a filter.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unexplained: bool,
}

impl Stopped {
    /// `body` is the last event or the body of a refused request, `error` the error in it.
    pub fn of(event: &str, body: &Value, error: &Value, request_id: Option<String>) -> Self {
        let (response, delta) = (&body["response"], &body["delta"]);
        let first = |values: &[&Value]| values.iter().find_map(|value| word(value));
        let mut words = error["message"]
            .as_str()
            .or(error["detail"].as_str())
            .or(error.as_str())
            .or(delta["stop_details"]["explanation"].as_str())
            .unwrap_or_default()
            .trim()
            .to_owned();
        if let Some(more) = error["misalignment"]["detailed_explanation"].as_str() {
            words = format!("{words} {}", more.trim()).trim().to_owned();
        }
        Self {
            provider_event: event.to_owned(),
            provider_reason: first(&[
                &response["incomplete_details"]["reason"],
                &body["choices"][0]["finish_reason"],
                &delta["stop_reason"],
            ]),
            provider_code: first(&[
                &error["details"]["error_code"],
                &error["code"],
                &error["type"],
                &delta["stop_details"]["category"],
            ])
            .filter(|code| code != "error"),
            provider_filters: filters(body, error),
            provider_words: (!words.is_empty()).then(|| words.chars().take(READ).collect()),
            provider_words_left_out: false,
            request_id: request_id
                .or_else(|| first(&[&body["request_id"], &error["request_id"], &response["id"]])),
            ..Self::default()
        }
    }

    /// The connection ended before the answer did.
    pub fn broken(event: &str, request_id: Option<String>) -> Self {
        let event = if event.is_empty() { "no event" } else { event };
        Self {
            provider_event: event.to_owned(),
            provider_reason: Some("no_end".into()),
            request_id,
            ..Self::default()
        }
    }

    /// An empty answer with a word for its end that NUVO does not know, or without any.
    pub fn empty(reason: Option<String>, request_id: Option<String>) -> Self {
        Self {
            provider_event: "empty answer".into(),
            unexplained: reason.is_none(),
            provider_reason: reason,
            request_id,
            ..Self::default()
        }
    }

    /// NUVO sends the request nowhere again by itself.
    pub fn is_final(&self) -> bool {
        self.safety_stop || self.refused || self.unexplained
    }

    /// The provider names no reason at all, so it may have been a filter.
    pub fn says_nothing(&self) -> bool {
        self.provider_reason.is_none()
            && self.provider_code.is_none()
            && self.provider_words.is_none()
    }

    /// Back from the data of an error.
    pub fn from_fields(data: &Value) -> Option<Self> {
        data.get("providerEvent")?;
        Self::deserialize(data).ok()
    }

    /// The fields for NUVO's `end` line, for an app and for the file beside the chat.
    pub fn fields(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        }
    }

    /// Takes out the keys, and the words if they repeat the request.
    pub(crate) fn clean(&mut self, keys: &Redactions, asked: &[String]) {
        if let Some(words) = self.provider_words.clone() {
            self.omit_repeated(&words, asked);
        }
        // A key goes out before the cut: half a key is not known as one.
        self.provider_words = self
            .provider_words
            .take()
            .map(|words| keys.redact(words).chars().take(WORDS).collect());
        for word in [
            &mut self.provider_reason,
            &mut self.provider_code,
            &mut self.request_id,
        ] {
            if word
                .as_deref()
                .is_some_and(|word| part_of_a_key(keys, word))
            {
                *word = None;
            }
        }
        self.provider_filters
            .retain(|name| !part_of_a_key(keys, name));
        if part_of_a_key(keys, &self.provider_event) {
            self.provider_event = "event".into();
        }
    }

    /// Also check the complete text used by the error formatter.
    pub(crate) fn omit_repeated(&mut self, words: &str, asked: &[String]) {
        if repeats(words, asked) {
            self.provider_words = None;
            self.provider_words_left_out = true;
        }
    }

    /// What the provider says, as one more sentence for the person. An app shows only the start
    /// of an error, so there the words are short.
    pub fn short_sentence(&self) -> String {
        let Some(words) = &self.provider_words else {
            return self.sentence();
        };
        let Some((end, _)) = words.char_indices().nth(SHOWN) else {
            return self.sentence();
        };
        let words = &words[..end];
        format!(" The provider says: “{words}…”{}", self.details())
    }

    /// The same with all words that are kept.
    pub fn sentence(&self) -> String {
        let words = match &self.provider_words {
            Some(words) => format!(" The provider says: “{words}”"),
            None if self.provider_words_left_out => {
                " The provider's words repeat a part of the request and are left out.".into()
            }
            None => String::new(),
        };
        format!("{words}{}", self.details())
    }

    /// What stands behind the words, which a chat keeps apart.
    pub fn behind_words(&self) -> String {
        if self.provider_words.is_some() {
            self.details()
        } else {
            self.sentence()
        }
    }

    /// Event, reason, code and number of the request, in brackets.
    pub fn details(&self) -> String {
        let mut parts = vec![self.provider_event.clone()];
        let filters = self.provider_filters.iter();
        let words = [&self.provider_reason, &self.provider_code];
        for word in words.into_iter().flatten().chain(filters) {
            if !parts.contains(word) {
                parts.push(word.clone());
            }
        }
        if let Some(id) = &self.request_id {
            parts.push(format!("request {id}"));
        }
        parts.retain(|part| !part.is_empty());
        if parts.is_empty() {
            return String::new();
        }
        format!(" ({})", parts.join(", "))
    }
}

pub(crate) fn error_words(error: &Value) -> String {
    error["message"]
        .as_str()
        .or(error["detail"].as_str())
        .or(error.as_str())
        .map_or_else(|| error.to_string(), str::to_owned)
}

/// The name of an event. Chat Completions names the piece, and an error there has no name.
pub fn event(chunk: &Value) -> &str {
    ["type", "object"]
        .into_iter()
        .find_map(|field| chunk[field].as_str().filter(|name| plain_word(name)))
        .unwrap_or(if chunk["error"].is_null() {
            "chunk"
        } else {
            "error"
        })
}

/// The texts of a request, to be compared with the provider's words.
pub fn asked(body: &Value) -> Vec<String> {
    fn collect(value: &Value, texts: &mut Vec<String>) {
        match value {
            Value::String(text) => texts.push(text.trim().to_owned()),
            Value::Array(list) => list.iter().for_each(|value| collect(value, texts)),
            Value::Object(fields) => fields
                .iter()
                .filter(|(name, _)| !NOT_ASKED.contains(&name.as_str()))
                .for_each(|(_, value)| collect(value, texts)),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    for part in ASKED {
        collect(&body[part], &mut texts);
    }
    texts
}

/// A content filter or a safety check ended the answer. NUVO never sends that request again by
/// itself, also not to another model.
pub fn by_safety(body: &Value, error: &Value) -> bool {
    let codes = [
        &error["code"],
        &error["type"],
        &error["details"]["error_code"],
        &error["innererror"]["code"],
    ];
    let says = |word: &str| {
        error["message"]
            .as_str()
            .is_some_and(|words| words.to_lowercase().contains(word))
    };
    // Some name it only in their words, as Claude does: "Output blocked by content filtering policy".
    // Only whole phrases: a stopped message is hidden for good, and a fault may speak of filters.
    let in_words = [
        "blocked by content filter",
        "blocked by our content filter",
        "blocked by the content filter",
        "content management policy",
        "content blocked by label",
        "flagged for possible",
        "flagged for potential",
    ];
    codes
        .iter()
        .filter_map(|code| code.as_str())
        .any(is_safety)
        || error["misalignment"].is_object()
        || in_words.into_iter().any(says)
        // This code also stands for a mistake in the request. The words tell which it is.
        || error["code"] == "invalid_prompt" && ["policy", "flagged", "safety"].into_iter().any(says)
        || [
            &body["choices"][0]["finish_reason"],
            &body["response"]["incomplete_details"]["reason"],
            &body["delta"]["stop_reason"],
        ]
        .into_iter()
        .filter_map(|reason| reason.as_str())
        .any(names_a_filter)
        || blocked(body).next().is_some()
}

/// Every maker has a word of its own for why it stopped: "content_filter", "sensitive", "SAFETY".
fn names_a_filter(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "filter",
        "safety",
        "policy",
        "blocked",
        "blocklist",
        "prohibited",
        "sensitive",
        "recitation",
        "guardrail",
        "refus",
    ]
    .into_iter()
    .any(|word| reason.contains(word))
}

fn is_safety(code: &str) -> bool {
    matches!(
        code,
        "content_filter" | "safety_system" | "ResponsibleAIPolicyViolation"
    ) || code.ends_with("_policy")
        || code.ends_with("_policy_violation")
}

/// Azure says it beside the error, also when there is none.
fn blocked(body: &Value) -> impl Iterator<Item = &Value> {
    body["response"]["content_filters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|filter| filter["blocked"] == true)
}

fn filters(body: &Value, error: &Value) -> Vec<String> {
    let mut names = Vec::new();
    let results = blocked(body)
        .map(|filter| &filter["content_filter_results"])
        .chain([
            &body["choices"][0]["content_filter_results"],
            &error["innererror"]["content_filter_result"],
        ]);
    for (name, result) in results.filter_map(Value::as_object).flatten() {
        if result["filtered"] == true && plain_word(name) && !names.contains(name) {
            names.push(name.clone());
        }
    }
    names
}

fn word(value: &Value) -> Option<String> {
    match value {
        Value::String(word) if plain_word(word) => Some(word.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn repeats(words: &str, asked: &[String]) -> bool {
    // Spaces, line ends, quotes and escapes may come back in another form.
    fn letters(text: &str) -> String {
        let mut escaped = false;
        text.chars()
            .filter(|c| {
                // The letter of "\n" is none.
                let escape = escaped;
                escaped = *c == '\\' && !escape;
                !escape && c.is_alphanumeric()
            })
            .flat_map(char::to_lowercase)
            .collect()
    }
    let said = letters(words);
    let pieces: HashSet<&[u8]> = said.as_bytes().windows(PIECE).collect();
    asked.iter().any(|text| {
        let short = letters(text);
        if short.len() >= PIECE {
            return short
                .as_bytes()
                .windows(PIECE)
                .any(|piece| pieces.contains(piece));
        }
        // "Try again" is not worth hiding, unless the provider quotes it.
        let quoted = || {
            words.match_indices(text.as_str()).any(|(at, _)| {
                words[..at].ends_with(['"', '\'', '`', '“', '‘', '«', '„', '「'])
                    || words[..at].ends_with(": ")
            })
        };
        !short.is_empty() && said.contains(&short) && (short.len() >= COMMON || quoted())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn omitted_only_words_are_not_an_explanation() {
        let request = "Please write a very long story about the harbour.";
        let asked = asked(&json!({"input":request}));
        let error = json!({"detail":request});
        let mut stopped = Stopped::of("response.failed", &Value::Null, &error, None);
        stopped.clean(&Redactions::default(), &asked);
        assert!(stopped.provider_words_left_out);
        assert!(stopped.says_nothing());
        stopped.provider_code = Some("other".into());
        assert!(!stopped.says_nothing());
    }

    #[test]
    fn a_safety_stop_is_known_in_every_form() {
        let response = |response: Value| json!({"type":"response.failed","response":response});
        for (body, error) in [
            (json!({}), json!({"code":"content_filter"})),
            (
                json!({}),
                json!({"code":"cyber_policy","message":"Stopped."}),
            ),
            (json!({}), json!({"code":"bio_policy"})),
            (json!({}), json!({"code":"misalignment_policy_violation"})),
            (json!({}), json!({"code":"new_policy_violation"})),
            (json!({}), json!({"code":"x","misalignment":{}})),
            (
                json!({}),
                json!({"code":"400","innererror":{"code":"ResponsibleAIPolicyViolation"}}),
            ),
            (
                json!({}),
                json!({"code":"invalid_prompt","message":"Your prompt was flagged as a risk."}),
            ),
            (
                response(json!({"content_filters":[{"blocked":true}]})),
                Value::Null,
            ),
            (
                response(json!({"incomplete_details":{"reason":"content_filter"}})),
                Value::Null,
            ),
            (
                json!({"choices":[{"finish_reason":"content_filter"}]}),
                Value::Null,
            ),
            // GLM and Gemini name it so.
            (
                json!({"choices":[{"finish_reason":"sensitive"}]}),
                Value::Null,
            ),
            (json!({"choices":[{"finish_reason":"SAFETY"}]}), Value::Null),
            (
                json!({"delta":{"stop_reason":"guardrail_intervened"}}),
                Value::Null,
            ),
            // Some say it only in words.
            (
                json!({}),
                json!({"type":"invalid_request_error","message":"Output blocked by content filtering policy"}),
            ),
            (
                json!({}),
                json!({"message":"Response content blocked by label 'Fixture'."}),
            ),
        ] {
            assert!(by_safety(&body, &error), "{body} {error}");
        }
        for (body, error) in [
            (json!({}), json!({"code":"server_error","message":"policy"})),
            (
                json!({}),
                json!({"code":"invalid_prompt","message":"The input is empty."}),
            ),
            (json!({}), json!({"type":"invalid_request_error"})),
            (
                json!({}),
                json!({"type":"invalid_request_error","message":"Unknown parameter: 'content_filter'."}),
            ),
            (
                json!({}),
                json!({"message":"The content filter service is unavailable."}),
            ),
            (
                json!({}),
                json!({"message":"This account is flagged for non-payment."}),
            ),
            (
                response(json!({"content_filters":[{"blocked":false}]})),
                Value::Null,
            ),
            (response(json!({"error":null})), Value::Null),
            (json!({"delta":{"stop_reason":"end_turn"}}), Value::Null),
            (json!({"choices":[{"finish_reason":"stop"}]}), Value::Null),
            (
                json!({"choices":[{"finish_reason":"insufficient_system_resource"}]}),
                Value::Null,
            ),
        ] {
            assert!(!by_safety(&body, &error), "{body} {error}");
        }
    }

    #[test]
    fn all_that_the_provider_says_is_kept() {
        let body = json!({"type":"response.failed","response":{"id":"resp_1",
            "content_filters":[
                {"blocked":true,"source_type":"completion","content_filter_results":{
                    "violence":{"filtered":true,"severity":"high"},"hate":{"filtered":false}}},
                {"blocked":false,"content_filter_results":{"sexual":{"filtered":true}}}]}});
        let stopped = Stopped::of(event(&body), &body, &Value::Null, None);
        assert_eq!(
            stopped.sentence(),
            " (response.failed, violence, request resp_1)"
        );
        let body = json!({"type":"message_delta","delta":{"stop_reason":"refusal",
            "stop_details":{"type":"refusal","category":"cyber","explanation":"Not this one."}}});
        let stopped = Stopped::of(event(&body), &body, &Value::Null, Some("req_1".into()));
        assert_eq!(
            stopped.sentence(),
            " The provider says: “Not this one.” (message_delta, refusal, cyber, request req_1)"
        );
        let error = json!({"code":"server_error","message":"A fault.",
            "misalignment":{"detailed_explanation":"More of it."}});
        let stopped = Stopped::of("HTTP 500", &json!({"error":error}), &error, None);
        assert_eq!(
            serde_json::to_value(stopped).unwrap(),
            json!({"providerEvent":"HTTP 500","providerCode":"server_error",
                "providerWords":"A fault. More of it."})
        );
    }

    #[test]
    fn error_detail_and_serialized_error_do_not_repeat_the_request() {
        let request = "Please write a very long story about the harbour.";
        let asked = asked(&json!({"messages":[{"role":"user","content":request}]}));
        for error in [json!({"detail":request}), json!({"other":request})] {
            let mut stopped = Stopped::of("HTTP 422", &Value::Null, &error, None);
            stopped.clean(&Redactions::default(), &asked);
            stopped.omit_repeated(&error_words(&error), &asked);
            assert!(stopped.provider_words_left_out, "{error}");
            assert!(!stopped.sentence().contains(request));
            assert!(!serde_json::to_string(&stopped).unwrap().contains(request));
        }
    }

    #[test]
    fn words_that_repeat_the_request_are_left_out() {
        let asked = asked(&json!({"model":"a","instructions":"You are a helper.",
            "input":[{"role":"user","content":[{"type":"input_text",
                "text":"Please write a very long story about the harbour."}]},
                {"role":"user","content":"Say hello"},
                {"role":"user","content":"港の自転車について詳しく書いてください"}]}));
        assert_eq!(asked.len(), 4);
        for words in [
            "This was stopped: a very long story about the harbour",
            "Stopped: write\\n  a VERY long\nstory about",
            "The prompt “Say hello” is not allowed.",
            "Not allowed: 自転車について詳しく",
        ] {
            let error = json!({"message":words,"code":"x"});
            let mut stopped = Stopped::of("error", &Value::Null, &error, None);
            stopped.clean(&Redactions::default(), &asked);
            assert_eq!(stopped.provider_words, None, "{words}");
            assert!(stopped.sentence().contains("are left out. (error, x)"));
        }
        for words in [
            "Invalid value: 'input_text'. This model reads only text.",
            "We say hello to nobody.",
        ] {
            let error = json!({"message":words});
            let mut stopped = Stopped::of("error", &Value::Null, &error, None);
            stopped.clean(&Redactions::default(), &asked);
            assert!(stopped.provider_words.is_some(), "{words}");
        }
    }

    #[test]
    fn long_words_are_cut_in_the_sentence_only() {
        let error = json!({"message":"ä".repeat(300)});
        let stopped = Stopped::of("error", &Value::Null, &error, None);
        assert_eq!(
            stopped.provider_words.as_ref().unwrap().chars().count(),
            300
        );
        assert!(stopped.sentence().ends_with("ä” (error)"));
        let sentence = stopped.short_sentence();
        assert!(sentence.ends_with("ä…” (error)"));
        assert!(sentence.chars().count() < SHOWN + 60);
    }
}
