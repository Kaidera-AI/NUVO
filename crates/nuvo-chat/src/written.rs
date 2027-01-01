// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Hold the answer until NUVO can show it as text or hand its calls to the chat.

use std::collections::HashSet;

use serde_json::Value;

use crate::{
    config::{Format, Provider},
    model,
    store::Call,
};

pub(crate) struct Written {
    offered: HashSet<String>,
    held: Option<Held>,
}

#[derive(Default)]
struct Held {
    text: String,
    read: usize,
    calls: Vec<Call>,
    at: At,
    close: &'static str,
    array: bool,
}

#[derive(Default)]
enum At {
    #[default]
    Start,
    /// Mistral writes a list, or the name in front of the arguments.
    Named,
    Value,
    ArrayCall,
    ArraySeparator,
    Close,
    End,
}

impl Written {
    pub(crate) fn for_request(provider: &Provider, body: &Value) -> Option<Self> {
        if provider.url.scheme() != "http" {
            return None;
        }
        let offered: HashSet<_> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| match provider.format {
                Format::ChatCompletions => tool["function"]["name"].as_str(),
                Format::Messages | Format::Responses => tool["name"].as_str(),
            })
            .map(str::to_owned)
            .collect();
        let held = (!offered.is_empty()).then(Held::default);
        Some(Self { offered, held })
    }

    pub(crate) fn push(&mut self, piece: &str, show: impl FnOnce(&str)) {
        let Some(held) = &mut self.held else {
            show(piece);
            return;
        };
        held.text.push_str(piece);
        if held.advance(&self.offered).is_none() {
            self.release(show);
        }
    }

    pub(crate) fn release(&mut self, show: impl FnOnce(&str)) {
        if let Some(held) = self.held.take()
            && !held.text.is_empty()
        {
            show(&held.text);
        }
    }

    pub(crate) fn take_calls(&mut self) -> Option<Vec<Call>> {
        let held = self.held.as_ref()?;
        if held.calls.is_empty()
            || !matches!(held.at, At::Start | At::End)
            || held.read != held.text.len()
        {
            return None;
        }
        let mut calls = self.held.take()?.calls;
        for call in &mut calls {
            call.id = format!("call_{}", model::unique());
        }
        Some(calls)
    }
}

impl Held {
    /// None means this answer already contains something other than calls.
    fn advance(&mut self, offered: &HashSet<String>) -> Option<()> {
        const MISTRAL: &str = "[TOOL_CALLS]";
        loop {
            let text = &self.text[self.read..];
            let text = if matches!(self.at, At::ArrayCall | At::ArraySeparator) {
                text.trim_start_matches([' ', '\t', '\r', '\n'])
            } else {
                text.trim_start()
            };
            self.read = self.text.len() - text.len();
            if text.is_empty() && !matches!(self.at, At::Close) {
                return Some(());
            }
            let (rest, next) = match self.at {
                At::Start if text.starts_with(MISTRAL) => (&text[MISTRAL.len()..], At::Named),
                At::Named if !text.starts_with('[') => {
                    let Some((name, arguments)) = text.split_once("[ARGS]") else {
                        return (text.len() < 200).then_some(());
                    };
                    // Some models put an id of their own between the two.
                    let name = name.split("[CALL_ID]").next()?.trim();
                    let mut json =
                        serde_json::Deserializer::from_str(arguments).into_iter::<Value>();
                    let value = match json.next() {
                        Some(Ok(value)) => serde_json::json!({"name": name, "arguments": value}),
                        Some(Err(error)) if !error.is_eof() => return None,
                        _ => return Some(()),
                    };
                    self.calls.push(call(&value, offered)?);
                    (&arguments[json.byte_offset()..], At::Close)
                }
                At::Start => {
                    let (body, close) = if let Some(body) = text.strip_prefix("```") {
                        let body = after_word(body);
                        if body.is_empty() {
                            return Some(());
                        }
                        (body, "```")
                    } else if let Some(body) = text.strip_prefix("<tool_call>") {
                        (body, "</tool_call>")
                    } else if ["```", "<tool_call>", MISTRAL]
                        .iter()
                        .any(|mark| mark.starts_with(text))
                    {
                        return Some(());
                    } else {
                        (text, "")
                    };
                    self.close = close;
                    (body, At::Value)
                }
                At::Value | At::Named if self.calls.is_empty() && text.starts_with('[') => {
                    self.array = true;
                    (&text[1..], At::ArrayCall)
                }
                At::Value | At::ArrayCall if text.starts_with('{') => {
                    let mut json = serde_json::Deserializer::from_str(text).into_iter::<Value>();
                    let value = match json.next()? {
                        Ok(value) => value,
                        Err(error) if error.is_eof() => return Some(()),
                        Err(_) => return None,
                    };
                    self.calls.push(call(&value, offered)?);
                    let next = if self.array {
                        At::ArraySeparator
                    } else {
                        At::Close
                    };
                    (&text[json.byte_offset()..], next)
                }
                At::ArraySeparator if text.starts_with(',') => (&text[1..], At::ArrayCall),
                At::ArraySeparator if text.starts_with(']') => (&text[1..], At::Close),
                At::Close if !self.array && !self.close.is_empty() && text.starts_with('{') => {
                    (text, At::Value)
                }
                At::Close => {
                    if text.len() < self.close.len() && self.close.starts_with(text) {
                        return Some(());
                    }
                    let next = if self.array { At::End } else { At::Start };
                    (text.strip_prefix(self.close)?, next)
                }
                _ => return None,
            };
            self.read = self.text.len() - rest.len();
            self.at = next;
        }
    }
}

/// Models write json, bash or nothing after the three marks of a block.
fn after_word(text: &str) -> &str {
    text.trim_start_matches(|c: char| c.is_ascii_alphabetic())
}

fn fields(value: &Value) -> Option<(&str, &Value)> {
    let value = if value.get("name").is_some() {
        value
    } else {
        value.get("function")?
    };
    let name = value["name"].as_str()?;
    let arguments = value.get("arguments").or_else(|| value.get("parameters"))?;
    Some((name, arguments))
}

fn call(value: &Value, offered: &HashSet<String>) -> Option<Call> {
    let (name, arguments) = fields(value)?;
    if !offered.contains(name) {
        return None;
    }
    let arguments = match arguments {
        Value::Object(_) => arguments.to_string(),
        Value::String(text) if serde_json::from_str::<Value>(text).ok()?.is_object() => {
            text.clone()
        }
        _ => return None,
    };
    Some(Call {
        id: String::new(),
        name: name.into(),
        arguments,
    })
}

/// Keep the notice for answers that look like calls, even if the JSON is broken or stands in a block between sentences.
/// Plain JSON counts only for a `small` model: from the others it may be what the person asked for.
pub(crate) fn looks_like_call(text: &str, small: bool) -> bool {
    let block = |block: &str| {
        block.starts_with("tool_code\n") || small && starts_like_call(after_word(block), small)
    };
    starts_like_call(text, small) || text.split("```").skip(1).step_by(2).any(block)
}

fn starts_like_call(text: &str, small: bool) -> bool {
    let text = text.trim_start();
    if text.starts_with("[TOOL_CALLS]") {
        return true;
    }
    let marked = text.strip_prefix("<tool_call>");
    if marked.is_none() && !small {
        return false;
    }
    let text = marked.unwrap_or(text).trim_start();
    let text = text.strip_prefix('[').unwrap_or(text).trim_start();
    if !text.starts_with('{') {
        return false;
    }
    if let Some(Ok(value)) = serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .next()
        && fields(&value).is_some()
    {
        return true;
    }
    let start: String = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .take(400)
        .collect();
    ["{\"name\":", "{\"function\":", "{\"type\":\"function\""]
        .iter()
        .any(|head| start.starts_with(head))
        && (start.contains("\"parameters\":") || start.contains("\"arguments\":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ: &str = r#"{"name":"read","arguments":{"path":"notes.txt"}}"#;
    const NESTED: &str = r#"{"function":{"name":"read","arguments":"{\"path\":\"notes.txt\"}"}}"#;
    const PARAMETERS: &str = r#"{"parameters":{"path":"notes.txt"},"name":"read"}"#;
    const UNKNOWN: &str = r#"{"name":"other","arguments":{}}"#;

    fn written() -> Written {
        Written {
            offered: ["read".into()].into(),
            held: Some(Held::default()),
        }
    }

    #[test]
    fn whole_answers_become_calls_even_when_split_into_letters() {
        for (answer, count) in [
            (format!(" \n{READ} "), 1),
            (format!("{READ}{NESTED}"), 2),
            (format!("[{READ}, {PARAMETERS}]"), 2),
            (format!("```json\n[{READ}, {NESTED}]\n```"), 2),
            (format!("```json\n{READ}\n{NESTED}\n```"), 2),
            (
                format!("<tool_call>{NESTED}</tool_call>\n```\n{PARAMETERS}\n```"),
                2,
            ),
            (format!("```bash\n{READ}\n```"), 1),
            (format!("[TOOL_CALLS][{READ}, {NESTED}]"), 2),
            (format!("[TOOL_CALLS] [{READ}]"), 1),
            (r#"[TOOL_CALLS]read[ARGS]{"path":"notes.txt"}"#.repeat(2), 2),
            (
                r#"[TOOL_CALLS]read[CALL_ID]a1b2c3d4e[ARGS]{"path": "notes.txt"}"#.into(),
                1,
            ),
        ] {
            let mut written = written();
            for letter in answer.as_bytes().chunks(1) {
                written.push(std::str::from_utf8(letter).unwrap(), |_| panic!("{answer}"));
            }
            let calls = written.take_calls().unwrap();
            assert_eq!(calls.len(), count);
            assert!(calls.iter().all(|call| {
                !call.id.is_empty()
                    && call.name == "read"
                    && call.arguments == r#"{"path":"notes.txt"}"#
            }));
            assert_eq!(
                calls
                    .iter()
                    .map(|call| &call.id)
                    .collect::<HashSet<_>>()
                    .len(),
                count
            );
        }
    }

    #[test]
    fn any_invalid_member_releases_the_whole_answer() {
        for (prefix, invalid) in [
            (format!("{READ}\n"), "Example."),
            (format!("[{READ},"), UNKNOWN),
            (format!("[{READ},"), "]"),
            (format!("[{READ}]"), READ),
            (format!("```{READ}"), "more"),
            (String::new(), r#"{"name":"read","arguments":"[]"}"#),
            (String::new(), r#"{"name":"read","arguments":{,}}"#),
            (String::new(), "```json\n{\"color\":\"blue\"}"),
            ("```bash".into(), "\necho hello\n```"),
            ("[TOOL_CALLS]other[ARGS]".into(), "{}"),
            ("[TOOL".into(), "] is a mark."),
        ] {
            let mut written = written();
            written.push(&prefix, |_| panic!("{prefix}"));
            let mut shown = String::new();
            written.push(invalid, |text| shown.push_str(text));
            assert_eq!(shown, format!("{prefix}{invalid}"));
            written.push(" next", |text| shown.push_str(text));
            assert_eq!(shown, format!("{prefix}{invalid} next"));
            assert!(written.take_calls().is_none());
        }
    }

    #[test]
    fn an_unfinished_answer_is_shown_when_it_ends() {
        for answer in [
            format!("[{READ}"),
            format!("```json\n{READ}\n``"),
            format!("{READ} <tool_ca"),
            r#"{"name":"read","arguments":{"#.into(),
        ] {
            let mut written = written();
            written.push(&answer, |_| panic!("{answer}"));
            assert!(written.take_calls().is_none());
            let mut shown = String::new();
            written.release(|text| shown.push_str(text));
            assert_eq!(shown, answer);
        }
    }
}
