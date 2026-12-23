// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The other end of the pipe: updates, and questions to the user.

use std::{
    collections::HashMap,
    io::Write,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::Duration,
};

use serde_json::{Value, json};

use crate::model::Usage;

pub const POLL: Duration = Duration::from_millis(50);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    Once,
    Always,
    No,
}

pub struct Client {
    out: Mutex<Box<dyn Write + Send>>,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, Sender<Value>>>,
    order: bool,
}

impl Client {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            out: Mutex::new(out),
            next: AtomicU64::new(1),
            waiting: Mutex::default(),
            order: false,
        }
    }

    pub fn for_order(out: Box<dyn Write + Send>) -> Self {
        Self {
            order: true,
            ..Self::new(out)
        }
    }

    pub fn is_order(&self) -> bool {
        self.order
    }

    pub(crate) fn send(&self, message: &Value) {
        let mut out = lock(&self.out);
        // A closed pipe also ends the reader, which stops every turn.
        let _ = writeln!(out, "{message}").and_then(|()| out.flush());
    }

    pub fn reply(&self, id: &Value, result: Result<Value, String>) {
        self.send(&match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(message) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
            }
        });
    }

    pub fn reply_prompt(&self, id: &Value, result: Result<Value, crate::model::RequestError>) {
        match result {
            Ok(result) => self.reply(id, Ok(result)),
            Err(why) => {
                let mut error = json!({"code": -32603, "message": why.message});
                if let Some(data) = why.data {
                    error["data"] = json!({"kaidera": data});
                }
                self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
            }
        }
    }

    pub fn unknown_method(&self, id: &Value) {
        let error = json!({"code": -32601, "message": "Method not found"});
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
    }

    pub fn update(&self, session: &str, update: Value) {
        if self.order {
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => self.send(&json!({
                    "type": "text", "text": update["content"]["text"],
                })),
                Some("tool_call") => self.send(&json!({
                    "type": "tool_call", "id": update["toolCallId"],
                    "name": update["name"], "arguments": update["rawInput"],
                })),
                _ => {}
            }
            return;
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": update},
        }));
    }

    pub fn tool_result(
        &self,
        session: &str,
        id: &str,
        ok: bool,
        refused: bool,
        text: &str,
        content: Value,
    ) {
        if self.order {
            let mut event = json!({"type": "tool_result", "id": id, "ok": ok, "result": text});
            if refused {
                event["refused"] = json!(true);
            }
            self.send(&event);
        } else {
            self.update(
                session,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": if ok { "completed" } else { "failed" },
                    "content": [content],
                }),
            );
        }
    }

    pub fn answer_usage(&self, usage: Usage) {
        self.send(&json!({"type": "usage", "usage": {
            "input_tokens": usage.input,
            "cached_input_tokens": usage.cached_read,
            "output_tokens": usage.output,
        }}));
    }

    pub fn text(&self, session: &str, kind: &str, text: &str) {
        self.update(
            session,
            json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
        );
    }

    /// Something the person has to know: in the chat, or for an order in the host's log.
    pub fn tell(&self, session: &str, text: &str) {
        if self.order {
            log(text);
        } else {
            self.notice(session, text);
        }
    }

    pub fn notice(&self, session: &str, text: &str) {
        if !self.order {
            self.text(session, "agent_message_chunk", text);
        }
    }

    pub fn answered(&self, id: u64, message: Value) {
        if let Some(waiting) = lock(&self.waiting).remove(&id) {
            let _ = waiting.send(message);
        }
    }

    /// Ask the user. Anything but a clear yes is a no.
    pub fn ask(
        &self,
        session: &str,
        call: Value,
        always: Option<&str>,
        cancel: &AtomicBool,
    ) -> Answer {
        let mut options = vec![json!({"optionId": "once", "name": "Allow", "kind": "allow_once"})];
        if let Some(what) = always {
            let name = format!("Always in this chat: {what}");
            options.push(json!({"optionId": "always", "name": name, "kind": "allow_always"}));
        }
        options.push(json!({"optionId": "no", "name": "Do not allow", "kind": "reject_once"}));
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        lock(&self.waiting).insert(id, sender);
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {"sessionId": session, "toolCall": call, "options": options},
        }));
        let answer = loop {
            match receiver.recv_timeout(POLL) {
                Ok(message) => break message,
                Err(RecvTimeoutError::Timeout) if !cancel.load(Ordering::Relaxed) => {}
                Err(_) => break Value::Null,
            }
        };
        lock(&self.waiting).remove(&id);
        // Stop came with or before the answer.
        if cancel.load(Ordering::Relaxed) {
            return Answer::No;
        }
        let outcome = &answer["result"]["outcome"];
        match (outcome["outcome"].as_str(), outcome["optionId"].as_str()) {
            (Some("selected"), Some("once")) => Answer::Once,
            (Some("selected"), Some("always")) if always.is_some() => Answer::Always,
            _ => Answer::No,
        }
    }
}

/// A line for the log of the host. Nobody may be reading there, and that holds nothing up.
pub(crate) fn log(text: &str) {
    let line = format!("{}\n", text.trim_end());
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stderr().write_all(line.as_bytes());
        let _ = done.send(());
    });
    let _ = wait.recv_timeout(std::time::Duration::from_millis(200));
}
