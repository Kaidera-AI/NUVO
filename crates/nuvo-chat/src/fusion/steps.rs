// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the person sees of two models at work: one row in the chat for each step, now and when the
//! chat is opened again. No model reads these rows.

use std::{collections::VecDeque, io, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::keep::Change;
use crate::{
    client::{Client, log, tool_content},
    options::Accounts,
    store::Store,
};

const ROW_CHARS: usize = 20_000;
const UNCHECKED: &str = "unchecked";

/// The changes left by messages that ended without a verdict.
#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Unchecked {
    changes: VecDeque<EarlierChange>,
    #[serde(rename = "earlier changes left out")]
    omitted: usize,
}

#[derive(Clone, Deserialize, Serialize)]
struct EarlierChange {
    change: String,
    #[serde(rename = "files with no diff")]
    left_out: Vec<PathBuf>,
    #[serde(rename = "file names left out")]
    unnamed: usize,
}

impl EarlierChange {
    fn size(&self) -> usize {
        (self.change.len()
            + self
                .left_out
                .iter()
                .map(|file| file.as_os_str().len())
                .sum::<usize>())
        .max(1)
    }
}

impl Unchecked {
    pub(super) fn open(store: Option<&Store>) -> Self {
        store
            .and_then(|store| store.remembered(UNCHECKED))
            .unwrap_or_default()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub(super) fn has_files(&self) -> bool {
        self.changes
            .iter()
            .any(|change| change.change.starts_with("diff --git ") || !change.left_out.is_empty())
    }

    pub(super) fn add(&mut self, change: Change, most: usize) {
        let mut room = most.saturating_sub(change.text.len());
        let mut left_out = change.left_out;
        let kept = left_out
            .iter()
            .take_while(|file| {
                let size = file.as_os_str().len();
                if size > room {
                    return false;
                }
                room -= size;
                true
            })
            .count();
        let unnamed = left_out.len() - kept;
        left_out.truncate(kept);
        self.changes.push_back(EarlierChange {
            change: change.text,
            left_out,
            unnamed,
        });
        let mut size: usize = self.changes.iter().map(EarlierChange::size).sum();
        while size > most && self.changes.len() > 1 {
            size -= self.changes.pop_front().unwrap().size();
            self.omitted += 1;
        }
    }

    pub(super) fn save(&self, store: &Store) {
        if self.is_empty() {
            if let Err(error) = store.forget(UNCHECKED)
                && error.kind() != io::ErrorKind::NotFound
            {
                log("NUVO could not clear the unchecked changes for this chat.");
            }
        } else if let Err(why) = store.remember(UNCHECKED, self) {
            log(&why);
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Step {
    pub id: String,
    /// The message it belongs to.
    pub turn: String,
    /// "look", "talk", "help", "check", "takeover" or "result".
    pub step: String,
    /// `<account>/<model>`
    pub model: String,
    /// For the person: "Check by DeepSeek V4.1 Flash".
    pub title: String,
    pub attempt: u32,
    /// Empty while it runs, then "completed" or "failed".
    pub status: String,
    pub text: String,
    /// Its place among the saved items of the chat.
    pub at: usize,
    /// So many items from `at` on are this step itself, and a chat that is opened again does not
    /// show them as an answer.
    pub hides: usize,
    /// What the partner did and said while it had the pen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<Value>,
    /// The commands NUVO ran again to decide whose work stayed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) tests: Vec<Value>,
    /// A filter or a refusal took the partner out here: the line at the head of the next answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub head: String,
    /// The place of that answer among the saved items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<usize>,
}

/// All steps of a chat, saved beside it.
pub(crate) struct Steps {
    pub list: Vec<Step>,
}

impl Steps {
    pub(crate) fn open(store: Option<&Store>) -> Self {
        Self {
            list: store
                .and_then(|store| store.remembered("steps"))
                .unwrap_or_default(),
        }
    }

    /// Show the step and save it: the first time as a new row, afterwards as the end of that row.
    pub(crate) fn show(
        &mut self,
        client: &Client,
        session: &str,
        store: Option<&Store>,
        accounts: &Accounts,
        mut step: Step,
    ) -> Result<(), String> {
        let at = self.list.iter().position(|row| row.id == step.id);
        if let Some(at) = at {
            step = Step {
                status: step.status,
                text: step.text,
                hides: step.hides,
                at: step.at,
                commands: step.commands,
                head: step.head,
                ..self.list[at].clone()
            };
        }
        step.clean(accounts);
        if let Some(store) = store {
            let mut saved: Vec<_> = self.list.iter().collect();
            if let Some(at) = at {
                saved[at] = &step;
            } else {
                saved.push(&step);
            }
            store.remember("steps", &saved)?;
        }
        if client.is_order() {
            client.send(&json!({
                "type": "step", "id": step.id, "turn": step.turn, "step": step.step,
                "model": step.model, "attempt": step.attempt, "title": step.title,
                "status": if at.is_none() { "in_progress" } else { &step.status },
            }));
        } else if client.shows_partner() {
            client.update(session, step.update(at.is_some()));
        }
        if let Some(at) = at {
            self.list[at] = step;
        } else {
            self.list.push(step);
        }
        Ok(())
    }

    /// The line of the last stopped partner stands at the head of the answer at this place.
    pub(super) fn headed(&mut self, store: Option<&Store>, answer: usize) -> Result<(), String> {
        let Some(row) = self.list.iter_mut().rfind(|row| !row.head.is_empty()) else {
            return Ok(());
        };
        row.answer = Some(answer);
        store.map_or(Ok(()), |store| store.remember("steps", &self.list))
    }

    pub(super) fn tested(
        &mut self,
        store: Option<&Store>,
        tests: Vec<Value>,
    ) -> Result<(), String> {
        if tests.is_empty() {
            return Ok(());
        }
        if let Some(row) = self.list.last_mut().filter(|row| row.step == "takeover") {
            row.tests = tests;
            if let Some(store) = store {
                store.remember("steps", &self.list)?;
            }
        }
        Ok(())
    }
}

impl Step {
    fn clean(&mut self, accounts: &Accounts) {
        for field in [&mut self.title, &mut self.text, &mut self.head] {
            *field = accounts.redact(std::mem::take(field));
            if let Some((end, _)) = field.char_indices().nth(ROW_CHARS) {
                field.truncate(end);
            }
        }
    }

    fn update(&self, ended: bool) -> Value {
        let meta = json!({"kaidera/step": {
            "turn": self.turn, "step": self.step, "model": self.model, "attempt": self.attempt,
        }});
        if ended {
            json!({
                "sessionUpdate": "tool_call_update", "toolCallId": self.id, "status": self.status,
                "content": tool_content(&self.text, None), "_meta": meta,
            })
        } else {
            json!({
                "sessionUpdate": "tool_call", "toolCallId": self.id, "kind": "think",
                "title": self.title, "status": "in_progress", "_meta": meta,
            })
        }
    }

    pub(crate) fn replay(mut self, client: &Client, session: &str, accounts: &Accounts) {
        if !matches!(self.status.as_str(), "completed" | "failed") {
            self.status = "failed".into();
            self.text = "NUVO was ended before this step was done.".into();
        }
        self.clean(accounts);
        client.update(session, self.update(false));
        for update in std::mem::take(&mut self.commands) {
            client.update(session, update);
        }
        client.update(session, self.update(true));
        for update in self.tests {
            client.update(session, update);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Seek};

    use super::*;

    #[test]
    fn unchecked_changes_keep_the_newest_within_the_limit_and_name_omissions() {
        let mut earlier = Unchecked::default();
        let most = 18;
        for (text, left_out) in [
            ("first excerpt", vec![]),
            ("middle", vec!["note".into()]),
            ("latest", vec!["a name too long to fit".into()]),
        ] {
            earlier.add(
                Change {
                    text: text.into(),
                    left_out,
                    ..Change::default()
                },
                most,
            );
        }
        assert_eq!(earlier.omitted, 1);
        assert_eq!(earlier.changes[0].change, "middle");
        assert_eq!(earlier.changes[0].left_out, [PathBuf::from("note")]);
        assert_eq!(earlier.changes[1].change, "latest");
        assert_eq!(earlier.changes[1].unnamed, 1);
        assert!(
            earlier
                .changes
                .iter()
                .map(EarlierChange::size)
                .sum::<usize>()
                <= most
        );
    }

    #[test]
    fn two_rows_open_together_and_order_lines_have_no_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let accounts = Accounts::for_host();
        let private = "private fixture phrase";
        accounts
            .read()
            .set(&json!({
                "providerId":"a","label":"A","baseUrl":"https://example.test","models":[],
                "headers":{"x-fixture":private}
            }))
            .unwrap();
        for order in [false, true] {
            let mut output = tempfile::tempfile().unwrap();
            let wire = Box::new(output.try_clone().unwrap());
            let client = if order {
                Client::for_order(wire)
            } else {
                Client::new(wire)
            };
            client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/partner":true}}}));
            let mut rows = Steps::open(None);
            let mut row = Step {
                id: "first".into(),
                turn: "turn".into(),
                step: "look".into(),
                model: "a/one".into(),
                title: format!("Look by {private}"),
                attempt: 1,
                status: String::new(),
                text: String::new(),
                at: 1,
                hides: 0,
                commands: Vec::new(),
                tests: Vec::new(),
                head: String::new(),
                answer: None,
            };
            let mut other = Step {
                id: "second".into(),
                model: "a/two".into(),
                ..row.clone()
            };
            rows.show(&client, "chat", Some(&store), &accounts, row.clone())
                .unwrap();
            rows.show(&client, "chat", Some(&store), &accounts, other.clone())
                .unwrap();
            row.status = "completed".into();
            row.text = format!("{private}{}", "é".repeat(ROW_CHARS));
            other.status = "failed".into();
            rows.show(&client, "chat", Some(&store), &accounts, row)
                .unwrap();
            rows.show(&client, "chat", Some(&store), &accounts, other)
                .unwrap();

            let saved = Steps::open(Some(&store)).list;
            assert_eq!(saved, rows.list);
            assert_eq!(saved.len(), 2);
            assert!(!saved[0].title.contains(private));
            assert!(!saved[0].text.contains(private));
            assert_eq!(saved[0].text.chars().count(), ROW_CHARS);

            output.rewind().unwrap();
            let mut events: Vec<Value> = BufReader::new(output)
                .lines()
                .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
                .collect();
            if order {
                assert_eq!(
                    events[2],
                    json!({
                        "type":"step","id":"first","turn":"turn","step":"look","model":"a/one",
                        "attempt":1,"status":"completed","title":saved[0].title,
                    })
                );
                assert!(events.iter().all(|event| event.get("text").is_none()));
            } else {
                for event in &mut events {
                    *event = event["params"]["update"].take();
                }
                assert_eq!(
                    events[0],
                    json!({
                        "sessionUpdate":"tool_call","toolCallId":"first","kind":"think",
                        "title":saved[0].title,"status":"in_progress",
                        "_meta":{"kaidera/step":{"turn":"turn","step":"look","model":"a/one","attempt":1}},
                    })
                );
                assert_eq!(events[1]["toolCallId"], "second");
                assert_eq!(events[2]["_meta"], events[0]["_meta"]);
                assert_eq!(
                    events[2]["content"],
                    json!(tool_content(&saved[0].text, None))
                );
                assert_eq!(events[3]["toolCallId"], "second");
            }
            assert_eq!(
                events
                    .iter()
                    .map(|event| event["status"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["in_progress", "in_progress", "completed", "failed"]
            );
        }
    }
}
