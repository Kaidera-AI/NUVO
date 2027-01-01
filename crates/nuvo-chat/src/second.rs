// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A fresh chat for a second model in a project it cannot change.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    agent::Chat,
    client::Client,
    config::Config,
    model::{Access, RequestError, Role},
    options::Selection,
    sandbox::{OrderSecrets, Place, Sandbox},
    shell::Shell,
    store::Item,
    tools::Tools,
};

/// Whoever starts orders looks for "content filter" and stops there.
pub(crate) const FILTERED: &str =
    " The provider's content filter stopped it, and NUVO does not send it again by itself.";

#[derive(Clone, Copy)]
pub(crate) struct Second<'a> {
    pub folder: &'a Path,
    pub read: &'a [Place],
    /// What the project tells every model in its `AGENTS.md`.
    pub notes: &'a str,
    pub env: &'a [(String, String)],
    pub deadline: Instant,
    pub signal: &'a AtomicBool,
    pub cancel: &'a AtomicBool,
    /// What an order hides from every program, and so from this model too.
    pub secrets: Option<&'a Arc<OrderSecrets>>,
    /// A review in a chat: it only looks, and its input is sent whole or not at all.
    pub in_chat: bool,
}

pub(crate) fn access<'a>(
    config: &'a Config,
    client: &'a Client,
    selection: &'a Selection,
    role: Role,
) -> Access<'a> {
    Access {
        accounts: &config.accounts,
        selection: Some(selection),
        host: Some((client, "")),
        role,
        gate: None,
        step: "",
    }
}

impl Second<'_> {
    /// The last answer of the model, without the keys of the account.
    pub(crate) fn ask(
        self,
        config: &Config,
        client: &Client,
        access: &Access<'_>,
        instruction: &str,
        prompts: impl IntoIterator<Item = Item>,
    ) -> Result<String, RequestError> {
        let who = access.role.name();
        let stop = || self.signal.load(Ordering::Relaxed) || Instant::now() >= self.deadline;
        let timed = |why: String| {
            if access.role == Role::Reviewer
                && Instant::now() >= self.deadline
                && !self.signal.load(Ordering::Relaxed)
            {
                RequestError::from("The review ran out of time. Try the review again.")
            } else {
                RequestError::from(why)
            }
        };
        let sandbox = if access.role == Role::Reviewer {
            Sandbox::review(self.folder, self.read, self.env.to_vec(), &stop)
        } else {
            Sandbox::read_only(self.folder, self.read, self.env.to_vec(), &stop)
        }
        .and_then(|sandbox| sandbox.hiding(self.secrets.cloned(), false))
        .map_err(timed)?;
        let folder = sandbox.folder.clone();
        let bash_unavailable = sandbox.bash_unavailable();
        let shell = Shell::order(sandbox, self.deadline, self.cancel).map_err(timed)?;
        let mut tools = Tools::new(folder, shell);
        tools.only_looks = self.in_chat;
        let mut system = format!("{}{instruction}", self.notes);
        if let Some(why) = bash_unavailable {
            system.push_str("\n\n");
            system.push_str(why);
        }
        let mut chat = Chat::read_only(config, tools, system, self.in_chat);
        let steering = chat.steering();
        for prompt in prompts {
            chat.take(prompt, &steering)?;
        }
        let ended = if access.role == Role::Reviewer {
            let cancel = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (done, wait) = std::sync::mpsc::channel::<()>();
                let cancel = &cancel;
                let stop = &stop;
                std::thread::Builder::new()
                    .spawn_scoped(scope, move || {
                        loop {
                            if stop() || self.cancel.load(Ordering::Relaxed) {
                                cancel.store(true, Ordering::Relaxed);
                                break;
                            }
                            let left = self.deadline.saturating_duration_since(Instant::now());
                            if wait.recv_timeout(left.min(Duration::from_millis(50)))
                                != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                            {
                                break;
                            }
                        }
                    })
                    .map_err(|_| {
                        RequestError::from(
                            "The review timer could not start. Try the review again.",
                        )
                    })?;
                let ended = chat.answer(config, client, cancel, &steering, access);
                drop(done);
                ended
            })
        } else {
            chat.answer(config, client, self.cancel, &steering, access)
        };
        let timed_out = access.role == Role::Reviewer
            && Instant::now() >= self.deadline
            && !self.signal.load(Ordering::Relaxed);
        // Stop its commands before returning to the worker's chat.
        chat.end_shell();
        if ended.as_ref().is_err_and(RequestError::is_final) {
            return Err(ended.err().unwrap());
        }
        if ended.as_ref().is_ok_and(|ended| ended.reason == "refusal") {
            let stopped = chat.stopped.take().map(|why| *why).unwrap_or_default();
            let filter = if stopped.safety_stop { FILTERED } else { "" };
            let says = config.accounts.redact(stopped.sentence());
            return Err(RequestError::halted(
                format!("The {who} was refused or filtered by the provider.{filter}{says}"),
                &access.provider()?.selection_id,
                &stopped,
            ));
        }
        if timed_out {
            let mut error = RequestError::from("The review ran out of time. Try the review again.");
            error.said = config.accounts.redact(chat.last_words().to_owned());
            return Err(error);
        }
        let ended = ended?;
        if ended.reason != "end_turn" {
            return Err(format!("The {who} could not finish its answer: {}.", ended.reason).into());
        }
        Ok(config.accounts.redact(chat.last_reply().to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::Accounts;
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::mpsc,
        time::Duration,
    };

    #[test]
    fn an_unfinished_review_ends_without_another_request() {
        let words = json!({"choices":[{"delta":{"content":"Partial finding."}}]});
        review_error(format!("data: {words}\n\n"));
    }

    #[test]
    fn an_empty_review_without_a_reason_ends_without_another_request() {
        review_error("data: [DONE]\n\n".into());
    }

    /// The provider answers so: the review ends as one that a filter may have stopped.
    fn review_error(answer: String) {
        let (address, requests) = crate::stand_in::stand_in(move |_, _| (200, answer.clone()));
        let folder = tempfile::tempdir().unwrap();
        let accounts = Accounts::for_host();
        accounts
            .read()
            .set(
                &json!({"providerId":"a", "label":"A", "baseUrl":format!("{address}/fixture"),
                "headers":{}, "models":[{"id":"one", "format":"openai-chat-completions"}]}),
            )
            .unwrap();
        let selection = accounts.read().initial().unwrap();
        let config = Config {
            accounts,
            home: folder.path().to_owned(),
            emx_file: None,
            cortex: None,
        };
        let client = Client::for_order(Box::new(std::io::sink()));
        let cancel = AtomicBool::new(false);
        let second = Second {
            folder: folder.path(),
            read: &[],
            notes: "",
            env: &[],
            deadline: Instant::now() + Duration::from_secs(10),
            signal: &cancel,
            cancel: &cancel,
            secrets: None,
            in_chat: false,
        };
        let access = access(&config, &client, &selection, Role::Reviewer);
        let error = second
            .ask(
                &config,
                &client,
                &access,
                "Review.",
                [Item::user("Review the change.".into())],
            )
            .unwrap_err();
        assert_eq!(crate::client::lock(&requests).len(), 1);
        assert!(error.stopped().unwrap().1.unexplained);
    }

    #[test]
    fn review_deadline_stops_the_request_and_keeps_the_partial_answer() {
        deadline_keeps_the_finding(false);
    }

    #[test]
    fn review_deadline_keeps_a_finding_that_came_before_a_look_at_a_file() {
        deadline_keeps_the_finding(true);
    }

    fn deadline_keeps_the_finding(reads: bool) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // This server serves only chat completions and has no Ollama version endpoint.
        let address = format!("http://{}/fixture", listener.local_addr().unwrap());
        let (done, wait) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let asked = || {
                let (socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(request.starts_with("POST /fixture/chat/completions "));
                let mut socket = reader.into_inner();
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n")
                    .unwrap();
                socket
            };
            let mut socket = asked();
            let said = json!({"choices":[{"delta":{"content":"Partial finding."}}]});
            write!(socket, "data: {said}\n\n").unwrap();
            if reads {
                let call = json!({"choices":[{"delta":{"tool_calls":[{"index":0, "id":"1",
                    "function":{"name":"read", "arguments":"{\"path\":\"none.txt\"}"}}]},
                    "finish_reason":"tool_calls"}]});
                write!(socket, "data: {call}\n\ndata: [DONE]\n\n").unwrap();
                socket.shutdown(std::net::Shutdown::Both).unwrap();
                socket = asked();
            }
            socket.flush().unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(15));
        });
        let folder = tempfile::tempdir().unwrap();
        let accounts = Accounts::for_host();
        accounts
            .read()
            .set(&json!({"providerId":"a", "label":"A", "baseUrl":address,
            "headers":{}, "models":[{"id":"one", "format":"openai-chat-completions"}]}))
            .unwrap();
        let selection = accounts.read().initial().unwrap();
        let config = Config {
            accounts,
            home: folder.path().to_owned(),
            emx_file: None,
            cortex: None,
        };
        let client = Client::for_order(Box::new(std::io::sink()));
        let cancel = AtomicBool::new(false);
        // Before the three seconds after which a silent provider ends a test.
        let deadline = Instant::now() + Duration::from_millis(1500);
        let second = Second {
            folder: folder.path(),
            read: &[],
            notes: "",
            env: &[],
            deadline,
            signal: &cancel,
            cancel: &cancel,
            secrets: None,
            in_chat: true,
        };
        let access = access(&config, &client, &selection, Role::Reviewer);
        let error = second
            .ask(
                &config,
                &client,
                &access,
                "Review.",
                [Item::user("Review the change.".into())],
            )
            .unwrap_err();
        done.send(()).unwrap();
        server.join().unwrap();
        assert!(Instant::now() < deadline + Duration::from_secs(3));
        assert!(error.message.contains("review ran out of time"));
        assert_eq!(error.said, "Partial finding.");
    }

    // The ordinary way through `ask` (167): the model answers, its answer ends by itself, and
    // nobody adds a sentence about time, a filter or a reason to it.

    // A refusal (148-155): the model says no, so the person reads one sentence that does not
    // repeat the provider's words, asks for nothing more, and claims no filter when none ran.
}
