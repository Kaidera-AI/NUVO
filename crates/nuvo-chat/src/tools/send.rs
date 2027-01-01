// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A message to another worker. The app stores it, and only the app can say that it did.

use std::sync::atomic::Ordering;

use super::*;
use crate::skills::no_rules;

const KINDS: [&str; 3] = ["handoff", "question", "status"];
/// The app answers within 20 seconds. A test waits less.
const CONFIRM: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 30 });
const NOT_CONFIRMED: &str = "NOT CONFIRMED: send the same words again. The app did not say whether it stored the message, and it stores the same words only once.";

pub(super) fn definition() -> Value {
    json!({"type": "function", "function": {
        "name": "send_message",
        "description": "Send a message to your lead or to another worker. Only this tool sends: words that you print reach nobody. It is sent when the answer says \"Stored as\" with a number.",
        "parameters": {"type": "object", "properties": {
            "to": {"type": "string", "description": "lead, or the name or address of another worker"},
            "kind": {"type": "string", "enum": KINDS},
            "subject": {"type": "string", "description": "At most 200 characters"},
            "text": {"type": "string", "description": "The whole message with every list it speaks of, at most 60000 characters"},
        }, "required": ["to", "kind", "subject", "text"]},
    }})
}

/// What is wrong with a message, and what to do. It never repeats the words of the message.
fn problem(input: &Value) -> Option<String> {
    for (key, most) in [("to", usize::MAX), ("subject", 200), ("text", 60_000)] {
        let words = input[key].as_str().unwrap_or_default();
        if words.trim().is_empty() {
            return Some(format!("`{key}` is empty. Fill it in and send again."));
        }
        let long = words.chars().count();
        if long > most {
            return Some(format!(
                "`{key}` has {long} characters, and {most} are the most. Make it shorter and send again."
            ));
        }
    }
    let kind = input["kind"].as_str().unwrap_or_default();
    (!KINDS.contains(&kind))
        .then(|| "`kind` is handoff, question or status. Choose one and send again.".into())
}

/// What the app answered, if that is clear: the message is stored, or it is not.
fn heard(answer: &Value, clean: impl Fn(&str) -> String) -> Option<Result<String, String>> {
    // Both an error and a result is no clear answer.
    if !answer["error"].is_null() {
        return None;
    }
    let answer = &answer["result"];
    if let Some(error) = answer["error"].as_str().filter(|_| answer["id"].is_null()) {
        let said = clean(answer["message"].as_str().unwrap_or_default());
        let said = if said.is_empty() {
            format!("The app gave no reason ({}).", clean(error))
        } else {
            said
        };
        return Some(Err(format!("NOT SENT: {said}")));
    }
    let id = answer["id"].as_str().filter(|id| {
        let letter = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
        id.len() <= 100
            && id
                .strip_prefix("msg_")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(letter))
    })?;
    let name = clean(answer["to"].as_str()?);
    let later = match &answer["waiting"] {
        Value::Null | Value::Bool(false) => "",
        Value::Bool(true) => " It is read later.",
        _ => return None,
    };
    (answer["error"].is_null() && !name.is_empty())
        .then(|| Ok(format!("Stored as {id} for {name}.{later}")))
}

impl Turn<'_> {
    pub(super) fn send_message(&mut self, input: &Value) -> Outcome {
        if let Some(why) = problem(input) {
            return Err(format!("NOT SENT: {why}").into());
        }
        let to = input["to"].as_str().unwrap_or_default().trim();
        if to != "lead" {
            self.shown["content"] = json!(tool_content(
                input["text"].as_str().unwrap_or_default(),
                None
            ));
            self.ask(None, false)?;
        }
        if self.cancel.load(Ordering::Relaxed) {
            return Err("NOT SENT: the person stopped the answer.".into());
        }
        let mut message = json!({"sessionId": self.session, "to": to, "kind": input["kind"],
            "subject": input["subject"], "text": input["text"]});
        // The app stores a message once for each number, so a lost answer costs nothing.
        let open = &mut self.tools.unconfirmed;
        let known = open.iter().position(|(words, _)| *words == message);
        let (words, number) = known.map_or_else(
            || (message.clone(), crate::model::unique()),
            |at| open.swap_remove(at),
        );
        message["requestId"] = json!(number);
        self.begin();
        let end = Some(Instant::now() + CONFIRM);
        let answer = self
            .client
            .request("_kaidera/message/send", message, end, self.cancel);
        let clean = |text: &str| {
            let text = no_rules(&self.config.accounts.redact(text.to_owned()));
            chat_name(&mcp::inline(&text))
        };
        match heard(&answer, clean) {
            Some(said) => said.map_err(Into::into),
            None => {
                self.tools.unconfirmed.push((words, number));
                Err(NOT_CONFIRMED.into())
            }
        }
    }
}

#[cfg(test)]
mod tests;
