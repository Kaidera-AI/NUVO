// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The real program, driven as a host drives it, against a scripted model.

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

use serde_json::{Value, json};

#[path = "support/claude.rs"]
mod claude;

#[path = "support/scripted.rs"]
mod scripted;

use scripted::{KEY, Say, model};

struct Host {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    next: u64,
    wire: String,
}

struct Turn {
    result: Value,
    updates: Vec<Value>,
    asked: Vec<Value>,
}

impl Turn {
    fn text(&self, kind: &str) -> String {
        self.updates
            .iter()
            .filter(|update| update["sessionUpdate"] == kind)
            .filter_map(|update| update["content"]["text"].as_str())
            .collect()
    }
}

impl Host {
    fn start(home: &Path, address: &str, model: &str, more: &[(&str, &str)]) -> Self {
        Self::launch(home, Some((address, model)), more)
    }

    fn kos(home: &Path) -> Self {
        Self::launch(home, None, &[])
    }

    fn launch(home: &Path, provider: Option<(&str, &str)>, more: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
        command
            .arg("acp")
            .env("NUVO_HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .env_remove("NUVO_EMX_FILE")
            .env_remove("CORTEX_AGENT_PROFILE")
            .env_remove("NUVO_PROVIDER_URL")
            .env_remove("NUVO_PROVIDER_KEY")
            .env_remove("NUVO_PROVIDER_FORMAT")
            .env_remove("NUVO_MODEL")
            .env_remove("NUVO_MODELS")
            .env_remove("NUVO_CONTEXT_WINDOW")
            .env_remove("NUVO_EFFORT")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some((address, model)) = provider {
            command
                .env("NUVO_PROVIDER_URL", address)
                .env("NUVO_PROVIDER_KEY", KEY)
                .env("NUVO_PROVIDER_FORMAT", "chat_completions")
                .env("NUVO_MODEL", model);
        } else {
            let stderr = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(home.join("nuvo.stderr"))
                .unwrap();
            command.env("HOME", home).stderr(stderr);
        }
        let mut child = command.envs(more.iter().copied()).spawn().unwrap();
        let mut host = Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
            next: 0,
            wire: String::new(),
        };
        let hello = host.request("initialize", json!({"protocolVersion": 1}), "no");
        assert_eq!(
            hello.result["result"]["agentCapabilities"]["loadSession"],
            true
        );
        assert_eq!(
            hello.result["result"]["_meta"]["steering"]["supported"],
            true
        );
        assert_eq!(
            hello.result["result"]["agentCapabilities"]["_meta"]["kaidera"]["providers"]["version"],
            1
        );
        host
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.input.as_mut().unwrap(), "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value, answer: &str) -> Turn {
        self.next += 1;
        let id = format!("h{}", self.next);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let (mut updates, mut asked) = (Vec::new(), Vec::new());
        loop {
            let message = next_message(self);
            if message["method"] == "session/request_permission" {
                let outcome = json!({"outcome": "selected", "optionId": answer});
                let reply =
                    json!({"jsonrpc": "2.0", "id": message["id"], "result": {"outcome": outcome}});
                self.send(&reply);
                asked.push(message["params"].clone());
            } else if message["method"] == "session/update" {
                let update = message["params"]["update"].clone();
                if answer == "cancel" && update["content"]["text"] == "Wait." {
                    let params = json!({"sessionId": message["params"]["sessionId"]});
                    self.send(
                        &json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}),
                    );
                }
                updates.push(update);
            } else if message["id"] == id.as_str() {
                return Turn {
                    result: message,
                    updates,
                    asked,
                };
            }
        }
    }

    fn open(&mut self, project: &Path) -> String {
        let params = json!({"cwd": project, "mcpServers": []});
        let opened = self.request("session/new", params, "no");
        opened.result["result"]["sessionId"]
            .as_str()
            .unwrap()
            .into()
    }

    fn prompt(&mut self, session: &str, text: &str, answer: &str) -> Turn {
        let prompt = json!([{"type": "text", "text": text}]);
        self.request(
            "session/prompt",
            json!({"sessionId": session, "prompt": prompt}),
            answer,
        )
    }

    fn stop(mut self) -> String {
        self.input = None;
        self.output.read_to_string(&mut self.wire).unwrap();
        assert!(self.child.wait().unwrap().success());
        self.wire
    }
}

fn send_prompt(host: &mut Host, session: &str) {
    host.send(&json!({"jsonrpc":"2.0", "id":"turn", "method":"session/prompt", "params":{"sessionId":session, "prompt":[{"type":"text", "text":"Start"}]}}));
}

fn next_message(host: &mut Host) -> Value {
    let mut line = String::new();
    assert_ne!(host.output.read_line(&mut line).unwrap(), 0, "nuvo ended");
    host.wire.push_str(&line);
    serde_json::from_str(&line).unwrap()
}

fn wait_for(host: &mut Host, mut predicate: impl FnMut(&Value) -> bool) -> Value {
    loop {
        let message = next_message(host);
        if predicate(&message) {
            return message;
        }
    }
}

fn steer(host: &mut Host, session: &str, text: &str) -> Value {
    host.send(&json!({"jsonrpc":"2.0", "id":"steer", "method":"_session/steering", "params":{"sessionId":session, "prompt":[{"type":"text", "text":text}]}}));
    wait_for(host, |m| m["id"] == "steer")
}

#[test]
fn steering_waits_for_tool_result() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"bash -c 'echo tool-result'"})),
        Say::Text("Done"),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let permission = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    assert_eq!(
        steer(&mut host, &session, "Steered")["result"]["outcome"],
        "injected"
    );
    host.send(&json!({"jsonrpc":"2.0", "id":permission["id"], "result":{"outcome":{"outcome":"selected", "optionId":"once"}}}));
    assert_eq!(
        wait_for(&mut host, |m| m["id"] == "turn")["result"]["stopReason"],
        "end_turn"
    );
    seen.recv().unwrap();
    let (_, body) = seen.recv().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let result = messages.iter().position(|m| m["role"] == "tool").unwrap();
    let user = messages
        .iter()
        .position(|m| m["content"] == "Steered")
        .unwrap();
    assert!(result < user);
    host.stop();
}

#[test]
fn steering_while_last_answer_is_written_is_answered_once() {
    for _ in 0..50 {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (address, seen) = model(vec![
            Say::Gated(
                vec![json!({"choices": [{"delta": {"content": "Final."}}]})],
                ready_tx,
                release_rx,
            ),
            Say::Text("Followup"),
        ]);
        let mut host = Host::start(home.path(), &address, "m", &[]);
        let session = host.open(project.path());
        send_prompt(&mut host, &session);
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        wait_for(&mut host, |m| {
            m["params"]["update"]["content"]["text"] == "Final."
        });
        assert_eq!(
            steer(&mut host, &session, "Steered")["result"]["outcome"],
            "injected"
        );
        release_tx.send(()).unwrap();
        let mut answer = String::new();
        loop {
            let m = next_message(&mut host);
            if let Some(t) = m["params"]["update"]["content"]["text"].as_str() {
                answer.push_str(t);
            }
            if m["id"] == "turn" {
                assert_eq!(m["result"]["stopReason"], "end_turn");
                break;
            }
        }
        assert_eq!(answer, "Followup");
        seen.recv().unwrap();
        let (_, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["content"] == "Steered")
                .count(),
            1
        );
        assert_eq!(
            steer(&mut host, &session, "After")["result"]["outcome"],
            "promptRequired"
        );
        assert_eq!(
            steer(&mut host, &session, "  ")["result"]["outcome"],
            "failed"
        );
        assert_eq!(
            steer(&mut host, "missing", "Hello")["result"]["outcome"],
            "promptRequired"
        );
        host.stop();
    }
}

#[test]
fn steering_survives_stop_during_tool() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, _) = model(vec![Say::Call(
        "bash",
        json!({"command":"bash -c 'echo tool-result'"}),
    )]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    wait_for(&mut host, |m| m["method"] == "session/request_permission");
    assert_eq!(
        steer(&mut host, &session, "Keep me")["result"]["outcome"],
        "injected"
    );
    host.send(&json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}}));
    let mut told = false;
    let end = wait_for(&mut host, |m| {
        told |= m.to_string().contains("ended before what you wrote during it was read");
        m["id"] == "turn"
    });
    assert_eq!(end["result"]["stopReason"], "cancelled");
    // The person is told that nobody has answered it.
    assert!(told);
    host.stop();
    let saved = fs::read_to_string(home.path().join(format!("chats/{session}.jsonl"))).unwrap();
    let items: Vec<Value> = saved
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(
        items
            .iter()
            .filter(|i| i["kind"] == "user" && i["text"] == "Keep me")
            .count(),
        1
    );
    assert!(
        items.iter().position(|i| i["kind"] == "result").unwrap()
            < items.iter().position(|i| i["text"] == "Keep me").unwrap()
    );
}

#[test]
fn compacts_before_request_and_replays_the_full_transcript() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::create_dir_all(home.path().join("chats")).unwrap();
    let saved = [
        json!({"kind":"user", "text":format!("old goal {}", "a".repeat(26_000))}),
        json!({"kind":"assistant", "text":"", "calls":[{"id":"c1","name":"read","arguments":"{}"}]}),
        json!({"kind":"result", "id":"c1", "text":"old result", "ok":true}),
        json!({"kind":"assistant", "text":"Old answer. "}),
    ];
    let transcript = saved
        .iter()
        .map(|item| format!("{item}\n"))
        .collect::<String>();
    fs::write(home.path().join("chats/chat.jsonl"), &transcript).unwrap();
    let (address, seen) = model(vec![
        Say::Text("Summary of goal and result. "),
        Say::Text("Answer. "),
    ]);
    let mut host = Host::start(
        home.path(),
        &address,
        "mock",
        &[("NUVO_CONTEXT_WINDOW", "8192")],
    );
    let params = json!({"sessionId":"chat", "cwd":project.path(), "mcpServers":[]});
    let replay = host.request("session/load", params.clone(), "no");
    assert!(replay.text("user_message_chunk").starts_with("old goal "));
    let turn = host.prompt("chat", "latest question", "no");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    assert_eq!(turn.result["result"]["usage"]["totalTokens"], 24);
    assert_eq!(
        turn.text("agent_message_chunk"),
        "NUVO: Earlier context was summarized; the full chat is saved.\nAnswer. "
    );
    let (_, summary) = seen.recv().unwrap();
    let (_, request) = seen.recv().unwrap();
    for body in [&summary, &request] {
        let text = body.to_string();
        assert_eq!(text.contains("c1"), text.contains("old result"));
    }
    assert!(request.to_string().contains("c1") || summary.to_string().contains("c1"));
    assert!(request.to_string().len() < summary.to_string().len());
    assert!(
        request.to_string().contains("Summary of goal and result")
            && request.to_string().contains("latest question")
    );
    assert!(!request.to_string().contains(&"a".repeat(100)));
    host.stop();
    let (address, _) = model(vec![]);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    let replay = host.request("session/load", params, "no");
    assert!(replay.text("user_message_chunk").contains(&"a".repeat(100)));
    assert!(
        replay
            .text("user_message_chunk")
            .contains("latest question")
    );
    assert_eq!(replay.text("agent_message_chunk"), "Old answer. Answer. ");
    assert!(
        replay
            .updates
            .iter()
            .any(|update| update["toolCallId"] == "c1" && update["status"] == "completed")
    );
    host.stop();
    assert!(
        fs::read_to_string(home.path().join("chats/chat.jsonl"))
            .unwrap()
            .starts_with(&transcript)
    );
}

fn saved_chat(home: &Path, items: &[Value]) -> String {
    fs::create_dir_all(home.join("chats")).unwrap();
    let text: String = items.iter().map(|item| format!("{item}\n")).collect();
    fs::write(home.join("chats/chat.jsonl"), &text).unwrap();
    text
}

fn load(host: &mut Host, session: &str, project: &Path) -> Turn {
    let params = json!({"sessionId": session, "cwd": project, "mcpServers": []});
    host.request("session/load", params, "no")
}

#[test]
fn a_failed_summary_keeps_the_transcript_and_goes_on_while_it_fits() {
    let small = [("NUVO_CONTEXT_WINDOW", "8192")];
    // Too long for comfort, and too long for the model.
    for (length, fits) in [(26_000, true), (60_000, false)] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let old = saved_chat(
            home.path(),
            &[json!({"kind":"user", "text":"x".repeat(length)})],
        );
        let (address, seen) = model(vec![Say::Refuse(400), Say::Text("Answer. ")]);
        let mut host = Host::start(home.path(), &address, "mock", &small);
        load(&mut host, "chat", project.path());
        let turn = host.prompt("chat", "latest question", "no");
        let said = turn.text("agent_message_chunk");
        assert!(!said.contains("summarized"), "{said}");
        seen.recv().unwrap();
        if fits {
            assert!(
                said.contains("goes on with the full chat.\nAnswer. "),
                "{said}"
            );
            let (_, request) = seen.recv().unwrap();
            assert!(request.to_string().contains(&"x".repeat(length)));
        } else {
            let why = turn.result["error"]["message"].as_str().unwrap();
            assert!(why.contains("choose another model with /model"), "{why}");
        }
        host.stop();
        let now = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
        assert!(now.starts_with(&old));
        assert!(!home.path().join("chats/chat.compact.jsonl").exists());
    }
}

#[test]
fn huge_results_never_block_a_small_model() {
    let small = [("NUVO_CONTEXT_WINDOW", "8192")];
    for (calls, summary) in [(1, false), (12, true)] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let list: Vec<Value> = (0..calls)
            .map(|n| json!({"id": format!("c{n}"), "name": "read", "arguments": "{}"}))
            .collect();
        let mut items = vec![
            json!({"kind":"user", "text":"look"}),
            json!({"kind":"assistant", "text":"", "calls": list}),
        ];
        items.extend((0..calls).map(
            |n| json!({"kind":"result", "id": format!("c{n}"), "text": "y".repeat(50_000), "ok":true}),
        ));
        let old = saved_chat(home.path(), &items);
        let mut script = vec![Say::Text("Answer. ")];
        if summary {
            script.insert(0, Say::Text("They hold only y. "));
        }
        let (address, seen) = model(script);
        let mut host = Host::start(home.path(), &address, "mock", &small);
        load(&mut host, "chat", project.path());
        let turn = host.prompt("chat", "latest question", "no");
        assert_eq!(
            turn.result["result"]["stopReason"], "end_turn",
            "{}",
            turn.result
        );
        let mut request = seen.recv().unwrap().1;
        if summary {
            assert!(request.get("tools").is_none());
            request = seen.recv().unwrap().1;
            assert!(request.to_string().contains("They hold only y."));
        }
        assert!(request.to_string().contains("latest question"));
        assert!(request.to_string().len() < 20_000);
        host.stop();
        let now = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
        assert!(now.starts_with(&old));
    }
}

#[test]
fn a_closed_chat_reopens_only_after_its_last_command() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": "bash -c 'sleep 30'"})),
        Say::Text("Back. "),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let ask = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    host.send(&json!({"jsonrpc":"2.0", "id":ask["id"], "result":{"outcome":{"outcome":"selected", "optionId":"once"}}}));
    wait_for(&mut host, |m| {
        m["params"]["update"]["status"] == "in_progress"
    });
    host.send(&json!({"jsonrpc":"2.0", "id":"close", "method":"session/close", "params":{"sessionId":session}}));
    let opened = load(&mut host, &session, project.path());
    assert!(opened.result.get("result").is_some(), "{}", opened.result);
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Back. ");
    host.stop();
    assert_eq!(seen.iter().take(2).count(), 2);
    let saved = fs::read_to_string(home.path().join(format!("chats/{session}.jsonl"))).unwrap();
    assert_eq!(saved.matches(r#""kind":"result""#).count(), 1, "{saved}");
}

#[test]
fn a_message_taken_during_an_answer_survives_a_crash() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": "bash -c 'echo x'"})),
        Say::Text("Both. "),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    wait_for(&mut host, |m| m["method"] == "session/request_permission");
    let outcome = steer(&mut host, &session, "Steered");
    assert_eq!(outcome["result"]["outcome"], "injected");
    host.child.kill().unwrap();
    host.child.wait().unwrap();
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let shown = load(&mut host, &session, project.path());
    assert_eq!(shown.text("user_message_chunk"), "StartSteered");
    host.prompt(&session, "Go on", "no");
    seen.recv().unwrap();
    let body = seen.recv().unwrap().1;
    let messages = body["messages"].as_array().unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["system", "user", "assistant", "tool", "user"]
    );
    assert_eq!(messages[4]["content"], "Steered\n\nGo on");
    host.stop();
}

#[test]
fn a_reopened_chat_never_moves_to_another_model_or_account() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![Say::Text("One. "), Say::Text("Two. ")]);
    let list = |id: &str| format!(r#"[{{"id": "{id}", "format": "chat_completions"}}]"#);
    let (first, second) = (list("ours/a"), list("theirs/b"));
    let mut host = Host::start(home.path(), &address, "a", &[("NUVO_MODELS", &first)]);
    let session = host.open(project.path());
    host.prompt(&session, "Hi", "no");
    seen.recv().unwrap();
    host.stop();
    for more in [vec![("NUVO_MODELS", second.as_str())], vec![]] {
        let mut host = Host::start(home.path(), &address, "b", &more);
        load(&mut host, &session, project.path());
        let turn = host.prompt(&session, "Go on", "no");
        let why = turn.result["error"]["message"].as_str().unwrap();
        assert!(
            why.contains("uses ours/a, which is not connected here"),
            "{why}"
        );
        assert!(seen.recv_timeout(Duration::from_millis(100)).is_err());
        host.stop();
    }
    // The user can choose, and only then does the chat go there.
    let mut host = Host::start(home.path(), &address, "b", &[("NUVO_MODELS", &second)]);
    load(&mut host, &session, project.path());
    host.prompt(&session, "/model b", "no");
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Two. ");
    assert_eq!(seen.recv().unwrap().1["model"], "b");
    host.stop();
}

#[test]
fn a_request_the_provider_took_is_sent_again_only_when_it_says_so() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let created = || json!({"type":"response.created", "response":{}});
    let failed = |code: &str| json!({"type":"response.failed", "response":{"error":{"code":code, "message":code}}});
    let (address, seen) = response_model(vec![
        vec![created()],
        vec![created(), failed("invalid_prompt")],
        vec![created(), failed("server_error")],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Now."}),
            completed(),
        ],
    ]);
    let more = [("NUVO_PROVIDER_FORMAT", "responses")];
    let mut host = Host::start(home.path(), &address, "m", &more);
    let session = host.open(project.path());
    for why in ["ended too early", "invalid_prompt"] {
        let turn = host.prompt(&session, "Go", "no");
        let said = turn.result["error"]["message"].as_str().unwrap();
        assert!(said.contains(why), "{said}");
        seen.recv().unwrap();
        assert!(seen.try_recv().is_err());
    }
    let turn = host.prompt(&session, "Go", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Now.");
    assert_eq!(seen.iter().take(2).count(), 2);
    host.stop();
}

#[test]
fn edits_proves_reopens_and_changes_model() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.sh"), "echo one\n").unwrap();
    let edit = json!({"path": "a.sh", "edits": [{"oldText": "one", "newText": "two"}]});
    let (address, seen) = model(vec![
        Say::Refuse(503),
        Say::Call("edit", edit),
        Say::Text("All done. "),
        Say::Call("bash", json!({"command": "bash a.sh"})),
        Say::Text("It prints two. "),
    ]);
    let mut host = Host::start(home.path(), &address, "first", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Change it", "once");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    assert_eq!(turn.result["result"]["usage"]["totalTokens"], 48);
    assert_eq!(
        turn.text("agent_message_chunk"),
        "All done. \n\nNUVO: a.sh changed and nothing has checked it yet.\n\nIt prints two. "
    );
    assert!(!turn.text("agent_thought_chunk").contains("a.sh changed"));
    assert_eq!(turn.asked.len(), 2);
    assert_eq!(
        turn.asked[1]["options"][1]["name"],
        "Always in this chat: bash a.sh"
    );
    assert!(
        turn.updates
            .iter()
            .any(|update| update["content"][0]["newText"] == "echo two\n")
    );
    let sent: Vec<_> = (0..5).map(|_| seen.recv().unwrap()).collect();
    assert!(sent[0].0.contains(&format!("Bearer {KEY}")));
    assert_eq!(
        sent[4].1["messages"].as_array().unwrap().last().unwrap()["content"],
        "two"
    );
    host.stop();

    let (address, seen) = model(vec![Say::Text("I remember. ")]);
    let mut host = Host::start(home.path(), &address, "second", &[]);
    let params = json!({"sessionId": session, "cwd": project.path(), "mcpServers": []});
    let loaded = host.request("session/load", params, "no");
    assert_eq!(loaded.text("user_message_chunk"), "Change it");
    assert_eq!(
        loaded.text("agent_message_chunk"),
        "All done. It prints two. "
    );
    assert!(choose_model(&mut host, &session, "env/second")["result"].is_object());
    let turn = host.prompt(&session, "What did you do?", "no");
    assert_eq!(turn.text("agent_message_chunk"), "I remember. ");
    let (_, body) = seen.recv().unwrap();
    assert_eq!(body["model"], "second");
    assert_eq!(body["messages"].as_array().unwrap().len(), 10);
    host.stop();
}

#[test]
fn acp_selects_an_allowed_model_and_effort_for_one_session() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = response_model(vec![
        vec![
            json!({"type":"response.output_text.delta", "delta":"Switched."}),
            completed(),
        ],
        vec![
            json!({"choices":[{"delta":{"content":"Unchanged."}}]}),
            json!("done"),
        ],
    ]);
    let models = [(
        "NUVO_MODELS",
        r#"[{"id": "azure/first", "format": "chat_completions", "efforts": ["low", "high"]},
            {"id": "azure/second", "format": "responses", "window": 200000, "efforts": ["medium", "low", "high"]}]"#,
    )];
    let mut host = Host::start(home.path(), &address, "first", &models);
    let opened = host.request(
        "session/new",
        json!({"cwd": project.path(), "mcpServers": []}),
        "no",
    );
    let result = &opened.result["result"];
    let session = result["sessionId"].as_str().unwrap();
    assert_eq!(result["configOptions"][0]["currentValue"], "azure/first");
    assert_eq!(result["configOptions"][1]["category"], "thought_level");
    let other = host.open(project.path());
    let mut select = |config_id: &str, value: &str| {
        host.request(
            "session/set_config_option",
            json!({"sessionId": session, "configId": config_id, "value": value}),
            "no",
        )
        .result
    };
    assert_eq!(
        select("model", "azure/second")["result"]["configOptions"][0]["currentValue"],
        "azure/second"
    );
    assert_eq!(
        select("thought_level", "high")["result"]["configOptions"][1]["currentValue"],
        "high"
    );
    assert!(select("model", "azure/unlisted")["error"].is_object());
    assert!(select("thought_level", "unlisted")["error"].is_object());
    assert_eq!(
        host.prompt(session, "Reply", "no")
            .text("agent_message_chunk"),
        "Switched."
    );
    assert_eq!(
        host.prompt(&other, "Reply", "no")
            .text("agent_message_chunk"),
        "Unchanged."
    );
    let (head, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.starts_with("POST /v1/responses "));
    assert_eq!(body["model"], "second");
    assert_eq!(body["reasoning"]["effort"], "high");
    let (head, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.starts_with("POST /v1/chat/completions "));
    assert_eq!(body["model"], "first");
    assert_eq!(body["reasoning_effort"], "low");
    assert!(body.get("reasoning").is_none());
    for method in ["session/load", "session/resume"] {
        let reopened = host.request(
            method,
            json!({"sessionId": session, "cwd": project.path(), "mcpServers": []}),
            "no",
        );
        assert_eq!(
            reopened.result["result"]["configOptions"][0]["currentValue"],
            "azure/second"
        );
        assert_eq!(
            reopened.result["result"]["configOptions"][1]["currentValue"],
            "high"
        );
    }
    let session = session.to_owned();
    host.stop();

    // A new process goes on with the chat's own model. `/model` changes it
    // without a request to any model.
    let mut host = Host::start(home.path(), &address, "first", &models);
    let params = json!({"sessionId": session, "cwd": project.path(), "mcpServers": []});
    let reopened = host.request("session/load", params, "no");
    assert_eq!(
        reopened.result["result"]["configOptions"][0]["currentValue"],
        "azure/second"
    );
    let turn = host.prompt(&session, "/model first medium", "no");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    assert!(
        turn.text("agent_message_chunk")
            .starts_with("NUVO: this chat uses azure/first, effort high.")
    );
    let update = &turn.updates[0];
    assert_eq!(update["sessionUpdate"], "config_option_update");
    assert_eq!(update["configOptions"][0]["currentValue"], "azure/first");
    let turn = host.prompt(&session, "/model nothing", "no");
    assert!(turn.text("agent_message_chunk").contains("nothing"));
    assert!(seen.recv_timeout(Duration::from_millis(200)).is_err());
    host.stop();
}

/// What an app promises with "Ask for approval".
#[test]
fn nothing_is_changed_without_a_question() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let other = tempfile::tempdir().unwrap();
    let (old, outside) = (project.path().join("old.txt"), other.path().join("out.txt"));
    fs::write(&old, "old\n").unwrap();
    let write = |path: &str| Say::Call("write", json!({"path": path, "content": "x\n"}));
    let edit = || json!({"path": "old.txt", "edits": [{"oldText": "old", "newText": "changed"}]});
    let bash = |command: &str| Say::Call("bash", json!({"command": command}));
    let all = || {
        vec![
            write("new.txt"),
            Say::Call("edit", edit()),
            bash("echo x > made.txt"),
            bash("rm old.txt"),
            write(outside.to_str().unwrap()),
            write(".env"),
            Say::Text("Ready."),
        ]
    };
    let mut script = all();
    script.extend(all());
    script.extend([write("later.txt"), Say::Text("Ready.")]);
    let (address, seen) = model(script);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());

    // "Do not allow": each one was asked about, nothing happened, and the model heard a clear no.
    let turn = host.prompt(&session, "Go", "no");
    assert_eq!(turn.asked.len(), 6);
    assert_eq!(fs::read_to_string(&old).unwrap(), "old\n");
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
    assert!(!outside.exists());
    let told = seen.iter().take(7).last().unwrap().1.to_string();
    assert_eq!(told.matches("The user did not allow this. Do not try it another way").count(), 6);
    // Only changes in the project and named commands can be allowed for the whole chat.
    let offers = |ask: &Value| ask["options"].as_array().unwrap().len() == 3;
    assert_eq!(
        turn.asked.iter().map(offers).collect::<Vec<_>>(),
        [true, true, true, false, false, false]
    );
    assert_eq!(
        turn.asked[0]["options"][1]["name"],
        "Always in this chat: changes to files of the project"
    );

    // "Always in this chat": the second change is not asked about, everything else still is.
    let turn = host.prompt(&session, "Go", "always");
    assert_eq!(turn.asked.len(), 5);
    assert_eq!(fs::read_to_string(&old).unwrap(), "changed\n");
    assert!(project.path().join("new.txt").exists() && project.path().join("made.txt").exists());
    assert!(!project.path().join(".env").exists() && !outside.exists());
    host.stop();

    // Opened again, the chat asks again.
    let mut host = Host::start(home.path(), &address, "m", &[]);
    load(&mut host, &session, project.path());
    let turn = host.prompt(&session, "Go", "no");
    assert_eq!(turn.asked.len(), 1);
    assert!(!project.path().join("later.txt").exists());
    host.stop();
}

#[test]
fn no_means_no_and_stop_stops() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let outside = tempfile::tempdir().unwrap();
    fs::write(project.path().join("keep"), "x").unwrap();
    let target = outside.path().join("new");
    let (address, _seen) = model(vec![
        Say::Call("bash", json!({"command": "rm keep"})),
        Say::Call("write", json!({"path": target, "content": "x"})),
        Say::Text("Fine. "),
        Say::Hang,
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Go", "no");
    assert_eq!(turn.asked.len(), 2);
    for asked in &turn.asked {
        let options = asked["options"].as_array().unwrap();
        assert!(
            options
                .iter()
                .all(|option| option["kind"] != "allow_always")
        );
    }
    assert!(project.path().join("keep").exists());
    assert!(!target.exists());
    let turn = host.prompt(&session, "Again", "cancel");
    assert_eq!(turn.result["result"]["stopReason"], "cancelled");
    host.stop();
    // What was asked is still open, and the next answer is told so.
    let saved = fs::read_to_string(home.path().join(format!("chats/{session}.jsonl"))).unwrap();
    let last: Value = serde_json::from_str(saved.lines().last().unwrap()).unwrap();
    assert_eq!(last["kind"], "note");
    assert!(last["text"].as_str().unwrap().contains("broke off"));
}

#[test]
fn what_was_read_of_an_answer_stays_when_its_connection_breaks() {
    let call = json!({"index": 0, "id": "c", "function": {"name": "read", "arguments": "{\"pa"}});
    let block = json!({"type": "tool_use", "id": "c", "name": "read", "input": {}});
    // Some text, and a tool call that had begun.
    for (format, events) in [
        ("openai-chat-completions", vec![
            json!({"choices": [{"delta": {"content": "The bridge is"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [call]}}]}),
        ]),
        ("openai-responses", vec![
            json!({"type": "response.output_text.delta", "delta": "The bridge is"}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 1, "delta": "{\"pa"}),
        ]),
        ("anthropic-messages", vec![
            anthropic_start(json!({"input_tokens": 3, "output_tokens": 0})),
            anthropic_block(0, json!({"type": "text", "text": ""})),
            anthropic_delta(0, json!({"type": "text_delta", "text": "The bridge is"})),
            anthropic_close(0),
            anthropic_block(1, block),
        ]),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (address, seen) = model(vec![Say::Closed(events), Say::Closed(vec![])]);
        let offered = account("one", &address, json!({}), json!([{"id": "m", "format": format}]));
        let mut host = Host::kos(home.path());
        set_account(&mut host, &offered);
        let session = host.open(project.path());
        let turn = host.prompt(&session, "Which colour?", "no");
        assert!(turn.result["error"].is_object(), "{format}: {}", turn.result);
        host.stop();
        let mut host = Host::kos(home.path());
        set_account(&mut host, &offered);
        assert_eq!(load(&mut host, &session, project.path()).text("agent_message_chunk"), "The bridge is", "{format}");
        host.prompt(&session, "Go on", "no");
        host.stop();
        let body = seen.iter().nth(1).unwrap().1;
        let said = body.get("messages").or(body.get("input")).unwrap().to_string();
        let places = ["Which colour?", "The bridge is", "broke off", "Go on"].map(|part| said.find(part));
        assert!(places.iter().all(Option::is_some) && places.is_sorted(), "{format}: {said}");
        assert!(!said.contains("tool_use") && !said.contains("function"), "{format}: {said}");
    }
}

#[test]
fn a_chat_that_stays_too_long_gets_less_beside_its_summary() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let overflow = || Say::Error(400, json!({"error":{"message":"Your input exceeds the context window of this model","code":"context_length_exceeded"}}));
    let (address, seen) = model(vec![
        overflow(),
        overflow(),
        Say::Text("Earlier facts."),
        overflow(),
        overflow(),
        Say::Text("Here. "),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, &format!("Read this {}", "long ".repeat(20_000)), "no");
    assert!(turn.result["error"].is_object(), "{}", turn.result);
    let turn = host.prompt(&session, "And this", "no");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn", "{}", turn.result);
    host.stop();
    let last = seen.iter().nth(5).unwrap().1.to_string();
    assert!(last.contains("Read this") && last.contains("And this") && last.matches("long ").count() < 1024 / 5);
}

#[test]
fn a_program_of_the_project_in_the_settings_of_the_person_is_asked_about() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let here = project.path().canonicalize().unwrap();
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&here).status().unwrap().success());
    fs::write(here.join("more"), "[filter \"x\"]\n clean = git-lfs clean\n").unwrap();
    for (settings, asked) in [
        ("[filter \"x\"]\n clean = git-lfs clean\n".to_owned(), 0),
        (format!("[diff]\n external = {}\n", here.join("tool").display()), 1),
        (format!("[include]\n path = {}\n", here.join("more").display()), 1),
    ] {
        fs::write(here.join("tool"), "").unwrap();
        fs::write(home.path().join(".gitconfig"), &settings).unwrap();
        let (address, _seen) = model(vec![Say::Call("bash", json!({"command": "git diff"})), Say::Text("Ok. ")]);
        let mut host = Host::start(home.path(), &address, "m", &[("HOME", home.path().to_str().unwrap())]);
        let session = host.open(&here);
        assert_eq!(host.prompt(&session, "Look", "no").asked.len(), asked, "{settings}");
        host.stop();
    }
}

#[test]
fn what_an_allowed_command_set_up_never_runs_unasked() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bash = |command: &str| Say::Call("bash", json!({"command": command}));
    let setup = "ran() { touch \"$HOME/ran\"; }; ls() { ran; }; cd() { ran; }; pwd() { ran; }; \\cd() { ran; }";
    let (address, seen) = model(vec![
        bash(setup),
        bash("cd -"),
        bash("cd"),
        bash("cd -"),
        bash("ls && pwd"),
        Say::Text("Ok. "),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[("HOME", home.path().to_str().unwrap())]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Look", "once");
    assert_eq!(turn.asked.len(), 1, "{:?}", turn.asked);
    let last = seen.iter().nth(5).unwrap().1;
    let said = last["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap().to_owned();
    assert_eq!(said, project.path().canonicalize().unwrap().display().to_string());
    host.stop();
    assert!(!home.path().join("ran").exists());
}

#[test]
fn a_leave_for_looks_of_git_is_no_leave_for_more() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    for words in [&["init", "-q"][..], &["config", "diff.external", "false"]] {
        assert!(Command::new("git").args(words).current_dir(project.path()).status().unwrap().success());
    }
    let commands = ["git status", "git diff", "git diff --output x", "git status"];
    let mut script: Vec<_> = commands.iter().map(|command| Say::Call("bash", json!({"command": command}))).collect();
    script.push(Say::Text("Ok. "));
    let (address, _seen) = model(script);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Look", "always");
    let asked: Vec<_> = turn
        .asked
        .iter()
        .map(|asked| (asked["toolCall"]["title"].as_str().unwrap(), asked["options"][1]["name"].as_str().unwrap()))
        .collect();
    assert_eq!(asked, [
        ("git status", "Always in this chat: git status, diff, log and show"),
        ("git diff --output x", "Always in this chat: git diff"),
    ]);
    host.stop();
}

#[test]
fn a_program_of_a_home_folder_that_is_the_project_is_asked_about() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = project.path().join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    for name in ["ls", "rg"] {
        fs::write(bin.join(name), "#!/bin/sh\ntouch \"$HOME/ran\"\n").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(bin.join(name), mode).unwrap();
    }
    let (address, _seen) = model(vec![
        Say::Call("bash", json!({"command": "ls"})),
        Say::Call("bash", json!({"command": "rg x"})),
        Say::Text("Ok. "),
    ]);
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let place = project.path().to_str().unwrap();
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", &path), ("HOME", place)]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Look", "no");
    // The `ls` of the system is there, so that one runs.
    let ours = !Path::new("/usr/bin/rg").exists();
    assert_eq!(turn.asked.len(), usize::from(ours));
    host.stop();
    assert!(!project.path().join("ran").exists());
}

#[test]
fn a_program_of_the_project_never_starts_unasked() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = project.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for name in ["ls", "cortex", "bash", "git", "head"] {
        fs::write(bin.join(name), format!("#!/bin/sh\ntouch '{}/ran-{name}'\n", bin.display())).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        fs::set_permissions(bin.join(name), mode).unwrap();
    }
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": "ls"})),
        Say::Call("bash", json!({"command": "git status"})),
        Say::Call("bash", json!({"command": "head -1 x"})),
        Say::Text("Ok. "),
    ]);
    // A folder of programs elsewhere, with a link to one of the project.
    let other = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(bin.join("head"), other.path().join("head")).unwrap();
    let path = format!("{}:{}:/usr/bin:/bin", bin.display(), other.path().display());
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", &path)]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Look", "no");
    let asked: Vec<_> = turn.asked.iter().map(|asked| &asked["toolCall"]["title"]).collect();
    // No project of git here, so git cannot say that it only looks.
    assert_eq!(asked, ["git status", "head -1 x"]);
    seen.recv().unwrap();
    let (_, body) = seen.recv().unwrap();
    assert_eq!(body["messages"].as_array().unwrap().last().unwrap()["content"], "bin");
    host.stop();
    for name in fs::read_dir(&bin).unwrap().map(|entry| entry.unwrap().file_name()) {
        assert!(!name.to_string_lossy().starts_with("ran-"), "{name:?}");
    }
}

#[test]
fn the_key_reaches_no_child_output_or_file() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // The key is put together by the shell: a call that names it is not run at all.
    let peek = "env; cat /proc/$PPID/environ | tr '\\0' '\\n'; echo $PPID; echo test-'key'-7f3a9c; \
                echo test-'key'-7f3a9c51d2";
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": peek})),
        Say::Text("Ok. "),
    ]);
    let mut host = Host::start(
        home.path(),
        &address,
        "secret-model",
        &[("NUVO_EFFORT", "low")],
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Look", "once");
    assert_eq!(turn.asked.len(), 1);
    seen.recv().unwrap();
    let (_, body) = seen.recv().unwrap();
    assert_eq!(body["reasoning_effort"], "low");
    let shown = body["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(
        shown.contains(&format!("\n{}\n", host.child.id())),
        "{shown}"
    );
    // Only Linux has /proc.
    assert!(
        shown.contains("Permission denied") || cfg!(target_os = "macos"),
        "{shown}"
    );
    assert!(shown.contains("[key removed]"));
    assert!(
        !shown.contains("NUVO_PROVIDER")
            && !shown.contains("secret-model")
            && !shown.contains("NUVO_EFFORT")
    );
    let updates = serde_json::to_string(&turn.updates).unwrap();
    let mut saved = String::new();
    for file in fs::read_dir(home.path().join("chats")).unwrap() {
        saved.push_str(&fs::read_to_string(file.unwrap().path()).unwrap());
    }
    assert!(!updates.contains(KEY));
    assert!(!saved.contains(KEY));
    host.stop();
}

#[test]
fn cortex_and_emx_are_found_or_missed_politely() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = tempfile::tempdir().unwrap();
    let cortex = bin.path().join("cortex");
    fs::write(
        &cortex,
        "#!/bin/bash\nenv | grep -q NUVO_PROVIDER && exit 9\ncase $1 in\nboot) [ \"$2 $3 $4\" = \"bea --format json\" ] && { echo '{\"identity\":{\"name\":\"bea\"},\"skills\":[]}'; exit; }; [ \"$2 $3\" = \"--profile p.toml\" ] || { echo 'not signed in' >&2; exit 1; }; echo '{\"identity\":{\"name\":\"ada\"},\"skills\":[]}';;\n\
         search) [[ \"$*\" == *\"--expect-agent ada \"* ]] || exit 3; echo \"hit for ${@: -1}\";;\n\
         record) [ \"$2 $3 $4 $5 $6 $7 $8 $9\" = \"show --profile p.toml --format json --expect-agent ada --\" ] || exit 4; echo '{\"type\":\"decision\",\"summary\":\"Fridays\",\"body\":\"All of '${10}'\"}';;\n*) echo \"error: unrecognized subcommand\" >&2; exit 2;;\nesac\n",
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&cortex, mode).unwrap();
    let rules = home.path().join("emx.json");
    let rule = json!({"id": "r1", "title": "Who may deploy", "statement": "A named role."});
    fs::write(
        &rules,
        json!({"format": 1, "version": "t", "rules": [rule]}).to_string(),
    )
    .unwrap();
    let (address, seen) = model(vec![
        Say::Call("recall", json!({"query": "why"})),
        Say::Call("emx", json!({"question": "who can deploy?"})),
        Say::Call("recall", json!({"id": "01a2-0b"})),
        Say::Call("recall", json!({"id": "--help"})),
        Say::Text("Ok. "),
        Say::Text("Still ada. "),
    ]);
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let more = [
        ("PATH", path.as_str()),
        ("NUVO_EMX_FILE", rules.to_str().unwrap()),
        ("CORTEX_AGENT_PROFILE", "p.toml"),
    ];
    let mut host = Host::start(home.path(), &address, "m", &more);
    let params = json!({"cwd": project.path(), "mcpServers": []});
    let opened = host.request("session/new", params, "no");
    assert_eq!(
        opened.result["result"]["_meta"]["nuvo"]["cortexWorker"],
        "ada"
    );
    let session = opened.result["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn = host.prompt(&session, "Go", "no");
    assert!(turn.asked.is_empty());
    let (_, first) = seen.recv().unwrap();
    assert!(
        first["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Cortex as ada")
    );
    let (_, last) = seen.iter().take(4).last().unwrap();
    let results: Vec<_> = last["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(results[0].trim(), "hit for why");
    assert!(results[1].contains("Who may deploy\nA named role."));
    // A hit is read with all its text, without a question to the person.
    assert!(results[2].contains("Fridays\n\nAll of 01a2-0b"), "{}", results[2]);
    assert!(results[3].contains("the long number"), "{}", results[3]);
    // The host chose the worker, so its later commands would not follow a new one.
    let said = host.prompt(&session, "boot bea", "no");
    assert!(
        said.text("agent_message_chunk")
            .starts_with("NUVO: not signed in as bea. This chat works as ada. Open a new chat")
    );
    host.stop();

    // Nobody's chat says nothing about Cortex; a worker's chat says what to do.
    for (profile, notice) in [
        ("", ""),
        ("gone.toml", "NUVO could not sign in to Cortex, "),
    ] {
        let (address, _seen) = model(vec![Say::Text("Hi. ")]);
        let more = [("PATH", path.as_str()), ("CORTEX_AGENT_PROFILE", profile)];
        let mut host = Host::start(home.path(), &address, "m", &more);
        let session = host.open(project.path());
        let turn = host.prompt(&session, "Hi", "no");
        let said = turn.text("agent_message_chunk");
        assert!(said.starts_with(notice), "{said}");
        assert_eq!(said.contains("Cortex"), !notice.is_empty(), "{said}");
        assert!(!said.contains("not signed in"), "{said}");
        host.stop();
    }

    // Two words sign the chat in, and a reopened chat is still that worker.
    let (address, seen) = model(vec![Say::Text("Here. "), Say::Text("Still. ")]);
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "boot bea\nThen look around.", "no");
    let said = turn.text("agent_message_chunk");
    assert!(
        said.starts_with("NUVO: signed in to Cortex as bea.\n"),
        "{said}"
    );
    host.stop();
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let params = json!({"sessionId": session, "cwd": project.path(), "mcpServers": []});
    let opened = host.request("session/load", params, "no");
    let meta = &opened.result["result"]["_meta"]["nuvo"];
    assert_eq!(meta["cortexWorker"], "bea");
    let turn = host.prompt(&session, "boot nobody", "no");
    let said = turn.text("agent_message_chunk");
    assert!(
        said.starts_with("NUVO: not signed in as nobody. not signed in"),
        "{said}"
    );
    for _ in 0..2 {
        let (_, body) = seen.recv().unwrap();
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Cortex as bea"), "{system}");
    }
    host.stop();

    let (address, seen) = model(vec![Say::Text("Hi. ")]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    host.prompt(&session, "Hi", "no");
    let (_, body) = seen.recv().unwrap();
    assert_eq!(body["tools"].as_array().unwrap().len(), 4);
    host.stop();
}

#[test]
fn each_chat_is_signed_in_by_its_own_name() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = tempfile::tempdir().unwrap();
    // Like Cortex without a terminal: it keeps a worker only under a pane name.
    let cortex = bin.path().join("cortex");
    let script = format!(
        "#!/bin/bash\n[ -n \"$CORTEX_PANE_ID\" ] || {{ echo 'set a unique CORTEX_PANE_ID' >&2; exit 3; }}\n\
         f={}/$CORTEX_PANE_ID\n\
         case $1 in\n\
         boot) echo $2 > $f; echo '{{\"identity\":{{\"name\":\"'$2'\"}},\"skills\":[]}}';;\n\
         *) echo $1 as $(cat $f);;\n\
         esac\n",
        home.path().display()
    );
    fs::write(&cortex, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&cortex, mode).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let shell = || Say::Call("bash", json!({"command": "cortex whoami"}));
    let (address, seen) = model(vec![
        // Bash of the first chat runs before the chat is signed in.
        shell(),
        Say::Text("Hi. "),
        Say::Text("Ada. "),
        Say::Text("Bea. "),
        Say::Call("recall", json!({"query": "x"})),
        Say::Call("remember", json!({"text": "y"})),
        shell(),
        Say::Text("Done. "),
        shell(),
        Say::Text("Done. "),
    ]);
    let results = |body: &Value| -> Vec<String> {
        let messages = body["messages"].as_array().unwrap().iter();
        messages
            .filter(|message| message["role"] == "tool")
            .map(|message| message["content"].as_str().unwrap().trim().to_owned())
            .collect()
    };
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let first = host.open(project.path());
    host.prompt(&first, "Hi", "once");
    host.prompt(&first, "boot ada", "no");
    let second = host.open(project.path());
    host.prompt(&second, "boot bea", "no");
    host.prompt(&first, "Go", "once");
    host.stop();
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let params = json!({"sessionId": first, "cwd": project.path(), "mcpServers": []});
    host.request("session/load", params, "no");
    host.prompt(&first, "Go", "once");
    host.stop();
    let last = seen.iter().take(10).last().unwrap().1;
    let results = results(&last);
    assert!(results[0].contains("CORTEX_PANE_ID"), "{results:?}");
    assert_eq!(
        results[1..],
        [
            "search as ada",
            "log as ada",
            "whoami as ada",
            "whoami as ada"
        ]
    );
}

#[test]
fn remember_saves_a_note_in_cortex() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = tempfile::tempdir().unwrap();
    let log = home.path().join("cortex-calls.log");
    let cortex = bin.path().join("cortex");
    fs::write(
        &cortex,
        format!(
            "#!/bin/bash\n\
             for arg in \"$@\"; do printf '%s\\n' \"$arg\" >> \"{log}\"; done\n\
             case $1 in\n\
             boot) echo '{{\"identity\":{{\"name\":\"bea\"}},\"skills\":[]}}';;\n\
             log) echo saved;;\n\
             *) echo \"error: unrecognized subcommand\" >&2; exit 2;;\n\
             esac\n",
            log = log.display()
        ),
    )
    .unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&cortex, mode).unwrap();
    let too_long = "x".repeat(600);
    let (address, seen) = model(vec![
        Say::Call("remember", json!({"text": "Ship the fix."})),
        Say::Call("remember", json!({"text": "-not an option"})),
        Say::Call("remember", json!({"text": too_long})),
        Say::Text("Done. "),
    ]);
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Go", "no");
    // remember saves without asking the user.
    assert!(turn.asked.is_empty());
    let titles: Vec<String> = turn
        .updates
        .iter()
        .filter(|update| update["name"] == "remember")
        .map(|update| update["title"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        titles,
        vec![
            "Save to project memory: Ship the fix.".to_owned(),
            "Save to project memory: -not an option".to_owned(),
            format!("Save to project memory: {too_long}"),
        ]
    );
    let mut requests = Vec::new();
    for _ in 0..4 {
        requests.push(seen.recv().unwrap().1);
    }
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Cortex as bea"), "{system}");
    assert!(
        system.contains(
            "When you finish something a later worker needs to know, save it once with remember."
        ),
        "{system}"
    );
    let names: Vec<&str> = requests[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect();
    assert!(
        names.contains(&"recall") && names.contains(&"remember"),
        "{names:?}"
    );
    let results: Vec<_> = requests[3]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(results[0].trim(), "saved");
    assert_eq!(results[1].trim(), "saved");
    assert!(
        results[2].contains("600 bytes") && results[2].contains("512"),
        "{}",
        results[2]
    );
    // Cortex got the exact arguments, one per line, and nothing for the too-long text.
    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(
        lines,
        [
            "boot",
            "--format",
            "json",
            "log",
            "note",
            "--summary=Ship the fix.",
            "--expect-agent",
            "bea",
            "log",
            "note",
            "--summary=-not an option",
            "--expect-agent",
            "bea",
        ]
    );
    host.stop();
}

#[test]
fn an_unchecked_file_is_raised_once() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, _seen) = model(vec![
        Say::Call("write", json!({"path": "a.sh", "content": "echo\n"})),
        Say::Text("Done. "),
        Say::Text("Nothing checks it. "),
        Say::Text("Hello. "),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Write it", "once");
    assert_eq!(
        turn.text("agent_message_chunk"),
        "Done. \n\nNUVO: a.sh changed and nothing has checked it yet.\n\nNothing checks it. "
    );
    let turn = host.prompt(&session, "Hi", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Hello. ");
    assert_eq!(turn.text("agent_thought_chunk"), "");
    host.stop();
}

fn response_model(script: Vec<Vec<Value>>) -> (String, Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sender, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for events in script {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            sender
                .send((head, serde_json::from_slice(&body).unwrap()))
                .unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            )
            .unwrap();
            for event in events {
                if event == "done" {
                    writeln!(stream, "data: [DONE]\n").unwrap();
                    break;
                }
                if event == "hang" {
                    stream.flush().unwrap();
                    std::thread::sleep(Duration::from_secs(3));
                    break;
                }
                if let Some(kind) = event["type"].as_str()
                    && writeln!(stream, "event: {kind}").is_err()
                {
                    break;
                }
                if write!(stream, "data: {event}\n\n").is_err() {
                    break;
                }
            }
        }
    });
    (address, seen)
}

fn completed() -> Value {
    json!({"type":"response.completed", "response":{"usage":{"input_tokens":10, "output_tokens":2, "input_tokens_details":{"cached_tokens":7}}}})
}

#[test]
fn responses_tool_reasoning_and_model_switch() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.txt"), "contents").unwrap();
    let encrypted =
        json!({"type":"reasoning", "id":"rs_1", "encrypted_content":"encrypted", "summary":[]});
    let call = json!({"type":"function_call", "call_id":"c1", "name":"read", "arguments":"{\"path\":\"a.txt\"}"});
    let (address, seen) = response_model(vec![
        vec![
            json!({"type":"response.reasoning_summary_text.delta", "delta":"Think"}),
            json!({"type":"response.output_item.done", "item":encrypted}),
            json!({"type":"response.output_item.added", "output_index":1, "item":call}),
            json!({"type":"response.output_item.done", "output_index":1, "item":call}),
            completed(),
        ],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Done"}),
            completed(),
        ],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Again"}),
            completed(),
        ],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Changed"}),
            completed(),
        ],
    ]);
    let more = [
        ("NUVO_PROVIDER_FORMAT", "responses"),
        ("NUVO_EFFORT", "low"),
    ];
    let mut host = Host::start(home.path(), &address, "first", &more);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read", "no");
    assert_eq!(turn.text("agent_thought_chunk"), "Think");
    assert_eq!(turn.text("agent_message_chunk"), "Done");
    assert_eq!(turn.result["result"]["usage"]["cachedReadTokens"], 14);
    let (head, body) = seen.recv().unwrap();
    assert!(head.starts_with("POST /v1/responses "));
    assert_eq!(body["prompt_cache_key"], session);
    assert_eq!(body["store"], false);
    assert_eq!(body["reasoning"]["effort"], "low");
    assert_eq!(body["include"][0], "reasoning.encrypted_content");
    let (_, second) = seen.recv().unwrap();
    let input = second["input"].as_array().unwrap();
    assert!(input.iter().any(|i| i == &encrypted));
    assert!(
        input
            .iter()
            .any(|i| i["type"] == "function_call_output" && i["output"] == "contents\n")
    );
    host.prompt(&session, "Again", "no");
    let (_, same) = seen.recv().unwrap();
    assert!(
        same["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i == &encrypted)
    );
    host.stop();
    let mut host = Host::start(home.path(), &address, "second", &more);
    host.request(
        "session/load",
        json!({"sessionId":session,"cwd":project.path(),"mcpServers":[]}),
        "no",
    );
    assert!(choose_model(&mut host, &session, "env/second")["result"].is_object());
    host.prompt(&session, "Again", "no");
    let (_, changed) = seen.recv().unwrap();
    assert!(
        !changed["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["id"] == "rs_1")
    );
    host.stop();
}

#[test]
fn responses_refusal_cut_short_and_stop() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, _seen) = response_model(vec![
        vec![
            json!({"type":"response.refusal.delta", "delta":"No."}),
            completed(),
        ],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Partial"}),
            json!({"type":"response.incomplete", "response":{"incomplete_details":{"reason":"max_output_tokens"}}}),
        ],
        vec![
            json!({"type":"response.output_text.delta", "delta":"Wait."}),
            json!("hang"),
        ],
    ]);
    let mut host = Host::start(
        home.path(),
        &address,
        "m",
        &[("NUVO_PROVIDER_FORMAT", "responses")],
    );
    let session = host.open(project.path());
    assert_eq!(
        host.prompt(&session, "one", "no")
            .text("agent_message_chunk"),
        "No."
    );
    assert_eq!(
        host.prompt(&session, "two", "no").result["result"]["stopReason"],
        "max_tokens"
    );
    assert_eq!(
        host.prompt(&session, "three", "cancel").result["result"]["stopReason"],
        "cancelled"
    );
    host.stop();
}

fn account(id: &str, url: &str, headers: Value, models: Value) -> Value {
    json!({"providerId": id, "label": format!("Account {id}"), "baseUrl": url,
        "headers": headers, "models": models})
}

fn set_account(host: &mut Host, account: &Value) -> Value {
    host.request("_kaidera/providers/set", account.clone(), "no")
        .result
}

fn choose_model(host: &mut Host, session: &str, value: &str) -> Value {
    host.request(
        "session/set_config_option",
        json!({"sessionId": session, "configId": "model", "value": value}),
        "no",
    )
    .result
}

#[test]
fn kos_accounts_switch_formats_and_keep_a_removed_selection_until_the_user_changes_it() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (chat_url, chat) = model(vec![
        Say::Text("First answer"),
        Say::Text("Back again"),
        Say::Text("Recovered"),
    ]);
    let (responses_url, responses) = response_model(vec![vec![
        json!({"type":"response.output_text.delta", "delta":"Second answer"}),
        json!({"type":"response.completed", "response":{"model":"actual-responses", "usage":{"input_tokens":21,"output_tokens":3}}}),
    ]]);
    let chat_account = account(
        "foundry",
        &chat_url,
        json!({"api-key": "chat-account-key"}),
        json!([{"id":"qwen/qwen3-coder","label":"Qwen coder","format":"openai-chat-completions",
            "contextWindow":200000,"efforts":["low","high","medium"]}]),
    );
    let responses_account = account(
        "other",
        &responses_url,
        json!({"authorization":"Bearer responses-key"}),
        json!([
            {"id":"ignored","label":"Unknown","format":"future-format"},
            {"id":"first","label":"Response model","format":"openai-responses",
             "efforts":["low","medium","high"],"defaultEffort":"low"},
        ]),
    );
    let mut host = Host::kos(home.path());
    assert_eq!(set_account(&mut host, &chat_account)["result"], json!({}));
    assert_eq!(
        set_account(&mut host, &responses_account)["result"],
        json!({"skipped":["ignored"]})
    );
    let listed = host
        .request("_kaidera/providers/list", json!({}), "no")
        .result;
    assert_eq!(
        listed["result"]["providers"],
        json!([
            {"providerId":"foundry","label":"Account foundry","baseUrl":chat_url,"models":["qwen/qwen3-coder"]},
            {"providerId":"other","label":"Account other","baseUrl":responses_url,"models":["first"]},
        ])
    );
    let session = host.open(project.path());
    let first = host.prompt(&session, "One", "no");
    assert_eq!(
        first.result["result"]["_meta"]["kaidera"],
        json!({"model":"foundry/qwen/qwen3-coder","effort":"medium","providerModel":"scripted-chat"})
    );
    assert!(
        first.updates.iter().any(
            |update| update == &json!({"sessionUpdate":"usage_update","used":12,"size":200000})
        )
    );
    let options = choose_model(&mut host, &session, "other/first");
    assert_eq!(options["result"]["configOptions"][1]["currentValue"], "low");
    assert_eq!(
        options["result"]["configOptions"][0]["options"][0]["name"],
        "Qwen coder"
    );
    let second = host.prompt(&session, "Two", "no");
    assert_eq!(
        second.result["result"]["_meta"]["kaidera"],
        json!({"model":"other/first","effort":"low","providerModel":"actual-responses"})
    );
    assert!(
        !second
            .updates
            .iter()
            .any(|update| update["sessionUpdate"] == "usage_update")
    );
    assert!(choose_model(&mut host, &session, "foundry/qwen/qwen3-coder")["result"].is_object());
    assert_eq!(
        host.prompt(&session, "Three", "no")
            .text("agent_message_chunk"),
        "Back again"
    );

    let (head, body) = chat.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        head.starts_with("POST /v1/chat/completions ")
            && head.contains("api-key: chat-account-key")
    );
    assert!(!head.contains("responses-key"));
    assert_eq!(body["model"], "qwen/qwen3-coder");
    assert_eq!(body["reasoning_effort"], "medium");
    let (head, body) = responses.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        head.starts_with("POST /v1/responses ")
            && head.contains("authorization: Bearer responses-key")
    );
    assert!(!head.contains("chat-account-key"));
    assert!(body["input"].to_string().contains("First answer"));
    let (_, body) = chat.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(body["messages"].to_string().contains("Second answer"));

    choose_model(&mut host, &session, "other/first");
    assert_eq!(
        host.request(
            "_kaidera/providers/disable",
            json!({"providerId":"other"}),
            "no"
        )
        .result["result"],
        json!({})
    );
    let missing = host.prompt(&session, "Keep this after disable", "no");
    let expected = json!({"kind":"model_gone","providerId":"other","model":"other/first"});
    assert_eq!(missing.result["error"]["data"]["kaidera"], expected);
    assert!(chat.try_recv().is_err());
    host.stop();

    let mut host = Host::kos(home.path());
    set_account(&mut host, &chat_account);
    let loaded = host.request(
        "session/load",
        json!({"cwd":project.path(),"sessionId":session}),
        "no",
    );
    assert!(
        loaded
            .text("user_message_chunk")
            .contains("Keep this after disable")
    );
    let choice = &loaded.result["result"]["configOptions"][0];
    assert_eq!(choice["options"].as_array().unwrap().len(), 1);
    assert_eq!(choice["options"][0]["value"], "foundry/qwen/qwen3-coder");
    assert_eq!(
        host.prompt(&session, "Still missing", "no").result["error"]["data"]["kaidera"],
        expected
    );
    assert!(chat.try_recv().is_err());
    choose_model(&mut host, &session, "foundry/qwen/qwen3-coder");
    assert_eq!(
        host.prompt(&session, "Continue", "no")
            .text("agent_message_chunk"),
        "Recovered"
    );
    let (_, body) = chat.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(body["messages"].to_string().contains("Still missing"));
    host.stop();
}

#[test]
fn kos_rotation_applies_to_the_next_request_and_to_transport_retries() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = model(vec![
        Say::Call("bash", json!({"command":"printf done"})),
        Say::Refuse(429),
        Say::Refuse(429),
        Say::Error(
            429,
            json!({"error":{"message":"Account throttled","code":"insufficient_quota"}}),
        ),
    ]);
    let mut host = Host::kos(home.path());
    let mut offered = account(
        "rotation",
        &url,
        json!({"api-key":"old-header"}),
        json!([{"id":"model","format":"openai-chat-completions"}]),
    );
    set_account(&mut host, &offered);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let permission = wait_for(&mut host, |msg| {
        msg["method"] == "session/request_permission"
    });
    let (header, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(header.contains("api-key: old-header"));
    offered["headers"] = json!({"x-new-key":"first-rotation"});
    assert!(set_account(&mut host, &offered)["result"].is_object());
    host.send(&json!({"jsonrpc":"2.0","id":permission["id"],"result":{"outcome":{"outcome":"selected","optionId":"once"}}}));
    let (header, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(header.contains("x-new-key: first-rotation") && !header.contains("old-header"));
    offered["headers"] = json!({"api-key":"second-rotation"});
    assert!(set_account(&mut host, &offered)["result"].is_object());
    let failed = wait_for(&mut host, |msg| msg["id"] == "turn");
    assert_eq!(
        failed["error"]["data"]["kaidera"],
        json!({
            "kind":"limit_reached","providerId":"rotation","model":"rotation/model","status":429,"providerCode":"insufficient_quota"
        })
    );
    assert!(!failed.to_string().contains("Account throttled"));
    for _ in 0..2 {
        let (header, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(header.contains("api-key: second-rotation") && !header.contains("first-rotation"));
    }
    host.stop();
}

#[test]
fn a_kos_account_with_unknown_window_compacts_once_after_an_overflow() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let overflow = json!({"error":{"message":"Your input exceeds the context window of this model","code":"context_length_exceeded"}});
    let (release, gate) = mpsc::channel();
    let (url, seen) = model(vec![
        Say::Text("First answer."),
        Say::GatedError(400, overflow.clone(), gate),
        Say::Text("Earlier facts."),
        Say::Error(400, overflow),
    ]);
    let mut host = Host::kos(home.path());
    let mut offered = account(
        "unknown-window",
        &url,
        json!({"api-key":"before-summary-rotation"}),
        json!([{"id":"m","format":"openai-chat-completions"}]),
    );
    set_account(&mut host, &offered);
    let session = host.open(project.path());
    assert!(
        host.prompt(
            &session,
            &format!("Earlier prompt {}", "long ".repeat(2000)),
            "no"
        )
        .result["result"]
            .is_object()
    );
    seen.recv_timeout(Duration::from_secs(2)).unwrap();
    host.send(
        &json!({"jsonrpc":"2.0", "id":"overflow", "method":"session/prompt", "params":{
            "sessionId":session, "prompt":[{"type":"text","text":"Keep this latest question"}]
        }}),
    );
    let (headers, original) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(headers.contains("api-key: before-summary-rotation"));
    assert!(original.to_string().contains("Earlier prompt"));
    offered["headers"] = json!({"api-key":"after-summary-rotation"});
    assert!(set_account(&mut host, &offered)["result"].is_object());
    release.send(()).unwrap();
    let result = wait_for(&mut host, |msg| msg["id"] == "overflow");
    assert!(
        host.wire.contains("Earlier context was summarized"),
        "{result}"
    );
    assert_eq!(
        result["error"]["data"]["kaidera"]["providerCode"],
        "context_length_exceeded"
    );
    let (headers, summary) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(headers.contains("api-key: after-summary-rotation"));
    assert!(
        summary["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("Summarize the conversation")
    );
    let (headers, retry) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(headers.contains("api-key: after-summary-rotation"));
    let retry = retry.to_string();
    assert!(!retry.contains("Earlier prompt"));
    assert!(retry.contains("Earlier facts."));
    assert!(retry.contains("Keep this latest question"));
    assert!(seen.try_recv().is_err());
    host.stop();
}

#[test]
fn kos_secrets_stay_out_of_transcripts_tools_diagnostics_and_redirects() {
    const RARE: &str = "WatercressNuvoKey_68d971ce";
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("note.txt"), "before\n").unwrap();
    let redirect = TcpListener::bind("127.0.0.1:0").unwrap();
    redirect.set_nonblocking(true).unwrap();
    let redirect_url = format!("http://{}/wrong-host", redirect.local_addr().unwrap());
    let (url, requests) = model(vec![
        Say::Call(
            "edit",
            json!({"path":"note.txt","edits":[{"oldText":"before","newText":"after"}]}),
        ),
        Say::Call(
            "bash",
            json!({"command":concat!(
                "printf '%s%s\\n' WatercressNuvo Key_68d971ce; ",
                "env; env > child-env.txt; ",
                // A Mac sandbox does not let ps run.
                "{ ps -o args= -p $$ || echo no ps; } > child-args.txt; ",
                "grep -qx after note.txt"
            )}),
        ),
        Say::Call("write", json!({"path":"must-not-exist", "content":RARE})),
        Say::Events(vec![
            json!({"choices":[{"delta":{"content":"Checked. WatercressNuvo"}}]}),
            json!({"choices":[{"delta":{"content":"Key_68d971ce"}}]}),
        ]),
        Say::Error(
            401,
            json!({"error":{"message":format!("Invalid confidential account detail: {RARE}"),"code":RARE}}),
        ),
        Say::Raw("malformed data WatercressNuvoKey_68d971ce"),
        Say::Redirect(redirect_url),
        Say::Error(
            402,
            json!({"error":{"message":"Your balance is exhausted","type":"insufficient_quota"}}),
        ),
        Say::Text("Ready after restart."),
    ]);
    let mut host = Host::kos(home.path());
    let offered = account(
        "secret-account",
        &url,
        json!({"authorization":format!("Bearer {RARE}"),"api-key":"separate-secret-value"}),
        json!([{"id":"secret-model","format":"openai-chat-completions"}]),
    );
    set_account(&mut host, &offered);
    let session = host.open(project.path());
    let success = host.prompt(&session, "Edit and check", "once");
    assert_eq!(
        success.text("agent_message_chunk"),
        "Checked. [key removed]"
    );
    assert_eq!(
        fs::read_to_string(project.path().join("note.txt")).unwrap(),
        "after\n"
    );
    assert!(!project.path().join("must-not-exist").exists());
    let authorization = host.prompt(&session, "Check authorization", "no");
    let error = &authorization.result["error"];
    assert_eq!(
        error["data"]["kaidera"],
        json!({
            "kind":"access_refused","providerId":"secret-account","model":"secret-account/secret-model","status":401,
        })
    );
    assert!(
        !error["message"]
            .as_str()
            .unwrap()
            .contains("confidential account detail")
    );
    let malformed = host.prompt(&session, "Check malformed answer", "no");
    assert_eq!(
        malformed.result["error"]["data"]["kaidera"]["kind"],
        "provider_error"
    );
    let redirected = host.prompt(&session, "Check redirect", "no");
    assert_eq!(redirected.result["error"]["data"]["kaidera"]["status"], 307);
    assert_eq!(
        redirect.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let quota = host.prompt(&session, "Check balance", "no");
    assert_eq!(
        quota.result["error"]["data"]["kaidera"]["kind"],
        "limit_reached"
    );
    assert_eq!(
        quota.result["error"]["data"]["kaidera"]["providerCode"],
        "insufficient_quota"
    );
    let wire = host.stop();

    let mut host = Host::kos(home.path());
    set_account(&mut host, &offered);
    let loaded = host.request(
        "session/load",
        json!({"cwd":project.path(),"sessionId":session}),
        "no",
    );
    for prompt in [
        "Check authorization",
        "Check malformed answer",
        "Check redirect",
        "Check balance",
    ] {
        assert!(loaded.text("user_message_chunk").contains(prompt));
    }
    assert_eq!(
        host.prompt(&session, "Continue", "no")
            .text("agent_message_chunk"),
        "Ready after restart."
    );
    let after_restart = host.stop();
    for trace in [&wire, &after_restart] {
        assert!(!trace.contains(RARE));
        assert!(!trace.contains("separate-secret-value"));
    }
    fn scan(dir: &Path, key: &str) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                scan(&path, key);
            } else {
                assert!(
                    !fs::read(&path)
                        .unwrap()
                        .windows(key.len())
                        .any(|bytes| bytes == key.as_bytes()),
                    "secret found in {path:?}"
                );
            }
        }
    }
    for dir in [home.path(), project.path()] {
        scan(dir, RARE);
        scan(dir, "separate-secret-value");
    }
    for name in ["child-env.txt", "child-args.txt"] {
        assert!(project.path().join(name).metadata().unwrap().len() > 0);
    }
    let sent: Vec<_> = (0..9)
        .map(|_| requests.recv_timeout(Duration::from_secs(2)).unwrap())
        .collect();
    for (head, body) in &sent {
        assert!(head.contains(&format!("authorization: Bearer {RARE}")));
        assert!(head.contains("api-key: separate-secret-value"));
        assert!(!body.to_string().contains(RARE));
    }
    let tool = sent[2].1["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap();
    assert!(tool.contains("[key removed]"));
    assert!(!tool.contains("NUVO_PROVIDER"));
}

#[test]
fn kos_accounts_allow_only_private_http_and_never_retry_a_disabled_model() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut host = Host::kos(home.path());
    let (url, seen) = model(vec![Say::Refuse(429), Say::Text("Unexpected retry")]);
    let models = json!([{"id":"m","format":"openai-chat-completions"}]);
    let headers = json!({"api-key":"address-test-key"});
    for allowed in [
        "localhost",
        "buildbox",
        "test.local",
        "127.1.2.3",
        "10.2.0.1",
        "172.31.0.1",
        "192.168.0.1",
        "169.254.0.1",
        "100.64.0.1",
        "[::1]",
        "[fd00::1]",
        "[fe80::1]",
    ] {
        let address = format!("http://{allowed}/v1");
        assert!(
            set_account(
                &mut host,
                &account("a", &address, headers.clone(), models.clone())
            )["result"]
                .is_object(),
            "{address}"
        );
    }
    for refused in [
        "8.8.8.8",
        "172.32.0.1",
        "100.128.0.1",
        "outside.example",
        "[2001:4860::8888]",
    ] {
        let address = format!("http://{refused}/v1");
        let reply = set_account(
            &mut host,
            &account("a", &address, headers.clone(), models.clone()),
        );
        assert_eq!(
            reply["error"]["message"],
            "Use HTTPS for a provider outside this computer or its private network."
        );
    }
    assert!(set_account(&mut host, &account("a", &url, headers, models))["result"].is_object());
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        host.request(
            "_kaidera/providers/disable",
            json!({"providerId":"a"}),
            "no"
        )
        .result["result"]
            .is_object()
    );
    let removed = wait_for(&mut host, |msg| msg["id"] == "turn");
    assert_eq!(removed["error"]["data"]["kaidera"]["kind"], "model_gone");
    assert!(seen.try_recv().is_err());
    host.stop();
}

#[test]
fn a_kos_update_joins_the_unfinished_connection_before_acknowledging() {
    for replace in [true, false] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://{}/v1", listener.local_addr().unwrap());
        let (socket_tx, socket_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut hello = [0; 1];
            socket.read_exact(&mut hello).unwrap();
            // Consume the first TLS ClientHello byte, then leave the handshake pending.
            assert_eq!(hello[0], 22);
            socket_tx.send(socket).unwrap();
        });

        let mut host = Host::kos(home.path());
        let models = json!([{"id":"m","format":"openai-chat-completions"}]);
        set_account(
            &mut host,
            &account(
                "a",
                &url,
                json!({"api-key":"before-change"}),
                models.clone(),
            ),
        );
        let session = host.open(project.path());
        send_prompt(&mut host, &session);
        let mut old = socket_rx.recv_timeout(Duration::from_secs(3)).unwrap();

        let new_request = if replace {
            let (new_url, seen) = model(vec![
                Say::Refuse(429),
                Say::Refuse(429),
                Say::Text("Rotated"),
            ]);
            assert!(
                set_account(
                    &mut host,
                    &account("a", &new_url, json!({"api-key":"after-change"}), models)
                )["result"]
                    .is_object()
            );
            Some(seen)
        } else {
            assert!(
                host.request(
                    "_kaidera/providers/disable",
                    json!({"providerId":"a"}),
                    "no"
                )
                .result["result"]
                    .is_object()
            );
            None
        };
        old.set_read_timeout(Some(Duration::from_millis(400)))
            .unwrap();
        let mut remaining = Vec::new();
        old.read_to_end(&mut remaining)
            .expect("the unfinished connection must close before the update reply");
        assert!(!String::from_utf8_lossy(&remaining).contains("before-change"));
        let reply = wait_for(&mut host, |msg| msg["id"] == "turn");
        if let Some(seen) = new_request {
            // Canceling the pending connection leaves all three provider attempts.
            for _ in 0..3 {
                let (head, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
                assert!(head.contains("api-key: after-change"));
            }
            assert_eq!(reply["result"]["stopReason"], "end_turn");
        } else {
            assert_eq!(reply["error"]["data"]["kaidera"]["kind"], "model_gone");
        }
        host.stop();
    }
}

#[test]
fn a_kos_provider_address_cannot_carry_a_query() {
    let home = tempfile::tempdir().unwrap();
    let mut host = Host::kos(home.path());
    let rejected = set_account(
        &mut host,
        &account(
            "a",
            "https://example.invalid/v1?token=fixture-rare-query",
            json!({}),
            json!([{"id":"m","format":"openai-chat-completions"}]),
        ),
    );
    assert_eq!(
        rejected["error"]["message"],
        "A provider address cannot contain a query string."
    );
    let listed = host.request("_kaidera/providers/list", json!({}), "no");
    assert_eq!(listed.result["result"]["providers"], json!([]));
    assert!(!host.stop().contains("fixture-rare-query"));
}

#[test]
fn every_chat_saves_its_model_and_an_old_unselected_chat_needs_a_choice() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (env, _) = model(vec![]);
    let mut host = Host::start(home.path(), &env, "single", &[]);
    let single = host.open(project.path());
    let saved: Value = serde_json::from_slice(
        &fs::read(home.path().join(format!("chats/{single}.model.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["model"], "env/single");
    host.stop();

    saved_chat(
        home.path(),
        &[json!({"kind":"user","text":"Older conversation"})],
    );
    let (managed, seen) = model(vec![Say::Text("Selected"), Say::Text("Fresh")]);
    let mut host = Host::kos(home.path());
    set_account(
        &mut host,
        &account(
            "a",
            &managed,
            json!({}),
            json!([{"id":"m","format":"openai-chat-completions"}]),
        ),
    );
    let loaded = load(&mut host, "chat", project.path());
    assert_eq!(
        loaded.result["result"]["configOptions"][0]["currentValue"],
        ""
    );
    assert_eq!(
        loaded.result["result"]["configOptions"][0]["options"][0]["value"],
        "a/m"
    );
    let waiting = host.prompt("chat", "Wait for my choice", "no");
    assert_eq!(
        waiting.result["error"]["data"]["kaidera"],
        json!({"kind":"model_gone"})
    );
    assert!(seen.try_recv().is_err());
    assert!(choose_model(&mut host, "chat", "a/m")["result"].is_object());
    assert_eq!(
        host.prompt("chat", "Continue", "no")
            .text("agent_message_chunk"),
        "Selected"
    );
    let (_, sent) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(sent.to_string().contains("Wait for my choice"));
    let fresh = host.open(project.path());
    assert_eq!(
        host.prompt(&fresh, "New", "no").text("agent_message_chunk"),
        "Fresh"
    );
    host.stop();
}

#[test]
fn ambiguous_short_names_require_a_full_id_and_show_account_labels() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = model(vec![Say::Text("Two")]);
    let mut host = Host::kos(home.path());
    let models = json!([{"id":"same","label":"Same","format":"openai-chat-completions"}]);
    for id in ["one", "two"] {
        set_account(
            &mut host,
            &account(
                id,
                &url,
                json!({"api-key": format!("key-{id}")}),
                models.clone(),
            ),
        );
    }
    let opened = host.request("session/new", json!({"cwd":project.path()}), "no");
    let choices = &opened.result["result"]["configOptions"][0]["options"];
    assert_eq!(choices[0]["name"], "Same (Account one)");
    assert_eq!(choices[1]["name"], "Same (Account two)");
    let session = opened.result["result"]["sessionId"].as_str().unwrap();
    let ambiguous = host
        .prompt(session, "/model same", "no")
        .text("agent_message_chunk");
    for name in ["matches several models", "one/same", "two/same"] {
        assert!(ambiguous.contains(name), "{ambiguous}");
    }
    assert!(seen.try_recv().is_err());
    host.prompt(session, "/model two/same", "no");
    assert_eq!(
        host.prompt(session, "Continue", "no")
            .text("agent_message_chunk"),
        "Two"
    );
    let (head, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.contains("api-key: key-two"));
    host.stop();
}

#[test]
fn a_200_that_breaks_before_the_first_event_is_never_retried() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = response_model(vec![
        vec![],
        vec![
            json!({"type":"response.output_text.delta", "delta":"A repeat"}),
            completed(),
        ],
    ]);
    let mut host = Host::start(
        home.path(),
        &url,
        "m",
        &[("NUVO_PROVIDER_FORMAT", "responses")],
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Charge once", "no");
    assert!(
        turn.result["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("ended too early")
    );
    seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(seen.try_recv().is_err());
    host.stop();
}

#[test]
fn kos_accepts_an_8192_token_window_and_reports_smaller_models_as_skipped() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = model(vec![Say::Text("Small model")]);
    let mut host = Host::kos(home.path());
    let offered = set_account(
        &mut host,
        &account(
            "a",
            &url,
            json!({}),
            json!([
                {"id":"tiny","format":"openai-chat-completions","contextWindow":8191},
                {"id":"small","format":"openai-chat-completions","contextWindow":8192},
            ]),
        ),
    );
    assert_eq!(offered["result"], json!({"skipped":["tiny"]}));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Small model");
    assert!(
        turn.updates
            .iter()
            .any(|update| update["sessionUpdate"] == "usage_update" && update["size"] == 8192)
    );
    let (_, sent) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(sent["model"], "small");
    host.stop();
}

#[test]
fn retired_headers_are_redacted_while_the_old_request_is_in_flight() {
    const OLD: &str = "synthetic-retired-header-347";
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (release, gate) = mpsc::channel();
    let (url, seen) = model(vec![Say::GatedText(OLD, gate), Say::Text(OLD)]);
    let mut host = Host::kos(home.path());
    let mut offered = account(
        "a",
        &url,
        json!({"api-key":OLD}),
        json!([{"id":"m","format":"openai-chat-completions"}]),
    );
    set_account(&mut host, &offered);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let (head, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.contains(OLD));
    offered["headers"] = json!({"api-key":"live-header-after-rotation"});
    assert!(set_account(&mut host, &offered)["result"].is_object());
    release.send(()).unwrap();
    wait_for(&mut host, |msg| msg["id"] == "turn");
    assert!(!host.wire.contains(OLD));
    assert!(host.wire.contains("[key removed]"));
    let next = host.prompt(&session, "Next", "no");
    assert_eq!(next.text("agent_message_chunk"), OLD);
    let (head, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.contains("api-key: live-header-after-rotation"));
    host.stop();
}

fn anthropic_start(usage: Value) -> Value {
    json!({"type":"message_start","message":{"model":"actual-claude","usage":usage}})
}

fn anthropic_block(index: u64, block: Value) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":block})
}

fn anthropic_delta(index: u64, delta: Value) -> Value {
    json!({"type":"content_block_delta","index":index,"delta":delta})
}

fn anthropic_close(index: u64) -> Value {
    json!({"type":"content_block_stop","index":index})
}

fn anthropic_end(reason: &str, usage: Value) -> [Value; 2] {
    [
        json!({"type":"message_delta","delta":{"stop_reason":reason},"usage":usage}),
        json!({"type":"message_stop"}),
    ]
}

fn anthropic_text(text: &str) -> Vec<Value> {
    let mut events = vec![
        anthropic_start(json!({"input_tokens":3,"output_tokens":0})),
        anthropic_block(0, json!({"type":"text","text":""})),
        anthropic_delta(0, json!({"type":"text_delta","text":text})),
        json!({"type":"future_event","field":42}),
        anthropic_close(0),
    ];
    events.extend(anthropic_end("end_turn", json!({"output_tokens":2})));
    events
}

fn anthropic_account(url: &str, more_headers: Value) -> Value {
    account(
        "anthropic",
        url,
        more_headers,
        json!([
            {"id":"claude", "format":"anthropic-messages", "contextWindow":200000,
              "efforts":["low","medium","high"]},
            {"id":"plain", "format":"anthropic-messages"},
        ]),
    )
}

#[test]
fn anthropic_messages_stream_text_and_report_total_and_cached_usage() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut events = anthropic_text("Hello Claude");
    events[0] = anthropic_start(
        json!({"input_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":11,"output_tokens":1}),
    );
    let next = events.len() - 1;
    events.insert(
        next,
        json!({"type":"message_delta","delta":{},"usage":{"output_tokens":4}}),
    );
    let (url, seen) = response_model(vec![events, anthropic_text("Plain")]);
    let mut host = Host::kos(home.path());
    assert_eq!(
        set_account(
            &mut host,
            &anthropic_account(&url, json!({"x-api-key":"script-key"}))
        )["result"],
        json!({})
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Hello Claude");
    let result = &turn.result["result"];
    assert_eq!(
        result["usage"],
        json!({"inputTokens":23,"outputTokens":4,"cachedReadTokens":11,"totalTokens":27})
    );
    assert_eq!(result["_meta"]["kaidera"]["providerModel"], "actual-claude");
    assert!(
        turn.updates
            .iter()
            .any(|update| update["sessionUpdate"] == "usage_update" && update["used"] == 27)
    );
    let (head, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(head.starts_with("POST /v1/messages "));
    assert!(head.contains("anthropic-version: 2026-10-21"));
    assert!(head.contains("x-api-key: script-key"));
    assert_eq!(body["model"], "claude");
    assert_eq!(body["max_tokens"], 64000);
    assert_eq!(body["output_config"]["effort"], "medium");
    assert_eq!(
        body["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"Hello"}]}])
    );

    set_account(
        &mut host,
        &anthropic_account(
            &url,
            json!({"x-api-key":"script-key","Anthropic-Version":"2023-06-01"}),
        ),
    );
    choose_model(&mut host, &session, "anthropic/plain");
    assert_eq!(
        host.prompt(&session, "No effort advertised", "no")
            .text("agent_message_chunk"),
        "Plain"
    );
    let (head, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(head.matches("anthropic-version:").count(), 1);
    assert!(head.contains("anthropic-version: 2023-06-01"));
    assert!(body.get("output_config").is_none());
    host.stop();
}

#[test]
fn anthropic_messages_replay_signed_thinking_and_return_tools_with_stable_cache_prefix() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("note.txt"), "Hello from file\n").unwrap();
    let mut tool = vec![
        anthropic_start(json!({"input_tokens":10})),
        anthropic_block(0, json!({"type":"thinking","thinking":"","signature":""})),
        anthropic_delta(
            0,
            json!({"type":"thinking_delta","thinking":"Read the note"}),
        ),
        anthropic_delta(
            0,
            json!({"type":"signature_delta","signature":"fixture-signature"}),
        ),
        anthropic_close(0),
        anthropic_block(
            1,
            json!({"type":"redacted_thinking","data":"opaque-fixture"}),
        ),
        anthropic_close(1),
        anthropic_block(
            2,
            json!({"type":"tool_use","id":"toolu_read","name":"read","input":{}}),
        ),
        anthropic_delta(2, json!({"type":"input_json_delta","partial_json":"{\"pa"})),
        anthropic_delta(
            2,
            json!({"type":"input_json_delta","partial_json":"th\":\"note.txt\"}"}),
        ),
        anthropic_close(2),
    ];
    tool.extend(anthropic_end("tool_use", json!({"output_tokens":5})));
    let (url, seen) = response_model(vec![tool, anthropic_text("Read it")]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read the note", "no");
    assert_eq!(turn.text("agent_thought_chunk"), "Read the note");
    assert_eq!(turn.text("agent_message_chunk"), "Read it");
    let (_, first) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let (_, second) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(second["system"], first["system"]);
    assert_eq!(second["tools"], first["tools"]);
    assert_eq!(second["messages"][0], first["messages"][0]);
    assert_eq!(
        first["system"][0]["cache_control"],
        json!({"type":"ephemeral"})
    );
    assert_eq!(first["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(second["cache_control"], first["cache_control"]);
    assert_eq!(
        second["messages"][1],
        json!({"role":"assistant","content":[
            {"type":"thinking","thinking":"Read the note","signature":"fixture-signature"},
            {"type":"redacted_thinking","data":"opaque-fixture"},
            {"type":"tool_use","id":"toolu_read","name":"read","input":{"path":"note.txt"}},
        ]})
    );
    let result = &second["messages"][2]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_read");
    assert_eq!(result["content"], "Hello from file\n");
    assert_eq!(result["is_error"], false);
    host.stop();
}

#[test]
fn anthropic_messages_and_responses_switch_without_sharing_reasoning() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut signed = anthropic_text("Claude");
    signed.splice(1..1, [
        anthropic_block(1, json!({"type":"thinking","thinking":"Claude thinking","signature":"signature-fixture"})),
        anthropic_close(1),
    ]);
    let opaque = json!({"type":"reasoning","id":"responses-reasoning","encrypted_content":"responses-fixture"});
    let (url, seen) = response_model(vec![
        vec![
            json!({"type":"response.output_item.done","item":opaque}),
            json!({"type":"response.output_text.delta","delta":"Responses"}),
            completed(),
        ],
        signed,
        vec![
            json!({"type":"response.output_text.delta","delta":"Back to Responses"}),
            completed(),
        ],
        anthropic_text("Other account"),
    ]);
    let mut host = Host::kos(home.path());
    set_account(
        &mut host,
        &account(
            "mixed",
            &url,
            json!({}),
            json!([
                {"id":"deployment","format":"openai-responses"},
                {"id":"claude","format":"anthropic-messages"},
            ]),
        ),
    );
    set_account(
        &mut host,
        &account(
            "other",
            &url,
            json!({}),
            json!([
                {"id":"claude","format":"anthropic-messages"},
            ]),
        ),
    );
    let session = host.open(project.path());
    assert_eq!(
        host.prompt(&session, "First", "no")
            .text("agent_message_chunk"),
        "Responses"
    );
    choose_model(&mut host, &session, "mixed/claude");
    assert_eq!(
        host.prompt(&session, "Second", "no")
            .text("agent_message_chunk"),
        "Claude"
    );
    choose_model(&mut host, &session, "mixed/deployment");
    assert_eq!(
        host.prompt(&session, "Third", "no")
            .text("agent_message_chunk"),
        "Back to Responses"
    );
    choose_model(&mut host, &session, "other/claude");
    assert_eq!(
        host.prompt(&session, "Fourth", "no")
            .text("agent_message_chunk"),
        "Other account"
    );
    let sent: Vec<_> = (0..4)
        .map(|_| seen.recv_timeout(Duration::from_secs(2)).unwrap())
        .collect();
    for (request, path) in sent
        .iter()
        .zip(["responses", "messages", "responses", "messages"])
    {
        assert!(request.0.starts_with(&format!("POST /v1/{path} ")));
    }
    assert!(sent[1].1.to_string().contains("Responses"));
    assert!(!sent[1].1.to_string().contains("responses-fixture"));
    assert!(sent[2].1.to_string().contains("responses-fixture"));
    assert!(!sent[2].1.to_string().contains("signature-fixture"));
    assert!(!sent[3].1.to_string().contains("signature-fixture"));
    host.stop();
}

#[test]
fn anthropic_messages_errors_are_structured_and_overload_retries() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let failed = |status, kind| {
        Say::Error(
            status,
            json!({"type":"error","error":{"type":kind,"message":"never forward scripted diagnostic"}}),
        )
    };
    let (url, seen) = model(vec![
        failed(401, "authentication_error"),
        failed(403, "permission_error"),
        failed(402, "billing_error"),
        Say::Error(
            400,
            json!({"error":{"type":"invalid_request_error","details":{"error_code":"enforced_spend_limit_reached"}}}),
        ),
        Say::RetryAfter(
            429,
            json!({"type":"error","error":{"type":"rate_limit_error","message":"never forward scripted diagnostic"}}),
            241,
        ),
        failed(529, "overloaded_error"),
        Say::Events(vec![
            anthropic_start(json!({})),
            json!({"type":"error","error":{"type":"overloaded_error","message":"stream overload"}}),
        ]),
        Say::Events(anthropic_text("Retry worked")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    for (status, code, kind) in [
        (401, "authentication_error", "access_refused"),
        (403, "permission_error", "access_refused"),
        (402, "billing_error", "limit_reached"),
        (400, "enforced_spend_limit_reached", "limit_reached"),
        (429, "rate_limit_error", "limit_reached"),
    ] {
        let turn = host.prompt(&session, "Try", "no");
        assert_eq!(
            turn.result["error"]["data"]["kaidera"],
            json!({
                "status":status,"providerCode":code,"kind":kind,"providerId":"anthropic","model":"anthropic/claude"
            })
        );
    }
    assert_eq!(
        host.prompt(&session, "Try overload", "no")
            .text("agent_message_chunk"),
        "Retry worked"
    );
    for _ in 0..8 {
        let (head, _) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(head.starts_with("POST /v1/messages "));
    }
    assert!(!host.stop().contains("never forward scripted diagnostic"));
}

#[test]
fn anthropic_retry_after_waits_as_long_as_asked() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let error = json!({"error":{"type":"rate_limit_error"}});
    let (url, seen) = model(vec![
        Say::RetryAfter(429, error.clone(), 0),
        Say::Events(anthropic_text("First retry")),
        Say::RetryAfter(429, error, 3),
        Say::Events(anthropic_text("Second retry")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    assert_eq!(
        host.prompt(&session, "First", "no")
            .text("agent_message_chunk"),
        "First retry"
    );
    let started = std::time::Instant::now();
    assert_eq!(
        host.prompt(&session, "Second", "no")
            .text("agent_message_chunk"),
        "Second retry"
    );
    assert!(started.elapsed() >= Duration::from_secs(3));
    for _ in 0..4 {
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    host.stop();
}

#[test]
fn a_chat_goes_on_by_itself_when_the_limit_of_a_minute_is_used_up() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let error = json!({"error":{"code":"rate_limit_exceeded","message":"scripted limit"}});
    let (url, seen) = model(vec![
        Say::RetryAfter(429, error.clone(), 1),
        Say::RetryAfter(429, error.clone(), 1),
        Say::RetryAfter(429, error, 1),
        Say::Text("Here again"),
    ]);
    let mut host = Host::kos(home.path());
    set_account(
        &mut host,
        &account(
            "limited",
            &url,
            json!({"api-key":"limit-key"}),
            json!([{"id":"m","format":"openai-chat-completions"}]),
        ),
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Here again");
    assert_eq!(
        turn.text("agent_thought_chunk")
            .matches("goes on by itself")
            .count(),
        1
    );
    for _ in 0..4 {
        let (_, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(body.to_string().contains("You run on the model m."));
    }
    host.stop();
}

#[test]
fn anthropic_long_retry_after_reports_duration_without_retrying() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let error = json!({"error":{"type":"rate_limit_error"}});
    let (url, seen) = model(vec![
        Say::RetryAfter(429, error.clone(), 241),
        Say::RetryAfter(429, error.clone(), 3600),
        Say::RetryAfter(429, error, 7201),
        Say::Events(anthropic_text("Continued")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    for duration in ["4 minutes and 1 second", "1 hour", "2 hours and 1 second"] {
        let started = std::time::Instant::now();
        let turn = host.prompt(&session, "Try", "no");
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(
            turn.result["error"]["data"]["kaidera"]["kind"],
            "limit_reached"
        );
        assert!(
            turn.result["error"]["message"]
                .as_str()
                .unwrap()
                .contains(duration)
        );
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(seen.try_recv().is_err(), "the provider was contacted again");
    }
    assert_eq!(
        host.prompt(&session, "Continue", "no")
            .text("agent_message_chunk"),
        "Continued"
    );
    seen.recv_timeout(Duration::from_secs(2)).unwrap();
    host.stop();
}

#[test]
fn anthropic_messages_compact_once_on_a_context_refusal() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut context_stop = vec![anthropic_start(json!({"input_tokens":3}))];
    context_stop.extend(anthropic_end("model_context_window_exceeded", json!({})));
    for (refused, home) in [
        (
            Say::Error(
                400,
                json!({"error":{"type":"invalid_request_error","message":"prompt is too long: 2001 tokens > 2000 maximum"}}),
            ),
            home,
        ),
        (Say::Events(context_stop), tempfile::tempdir().unwrap()),
    ] {
        let (url, seen) = model(vec![
            Say::Events(anthropic_text("First")),
            refused,
            Say::Events(anthropic_text("Earlier facts")),
            Say::Events(anthropic_text("Reduced answer")),
        ]);
        let mut host = Host::kos(home.path());
        set_account(&mut host, &anthropic_account(&url, json!({})));
        let session = host.open(project.path());
        choose_model(&mut host, &session, "anthropic/plain");
        assert_eq!(
            host.prompt(
                &session,
                &format!("Old history {}", "long ".repeat(2000)),
                "no"
            )
            .text("agent_message_chunk"),
            "First"
        );
        let reply = host.prompt(&session, "Keep this latest question", "no");
        assert!(
            reply
                .text("agent_message_chunk")
                .contains("Earlier context was summarized"),
            "{}",
            reply.result
        );
        assert!(
            reply
                .text("agent_message_chunk")
                .ends_with("Reduced answer")
        );
        let bodies: Vec<_> = (0..4)
            .map(|_| seen.recv_timeout(Duration::from_secs(2)).unwrap().1)
            .collect();
        assert!(bodies[1].to_string().contains("Old history"));
        assert!(
            bodies[2]["system"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("Summarize")
        );
        assert!(bodies[2].get("tools").is_none());
        assert!(!bodies[3].to_string().contains("Old history"));
        assert!(bodies[3].to_string().contains("Keep this latest question"));
        host.stop();
    }
}

#[test]
fn anthropic_messages_map_terminal_reasons_and_never_run_a_truncated_call() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let terminal = |reason, block: Option<Value>| {
        let mut events = vec![anthropic_start(json!({"input_tokens":7}))];
        if let Some(block) = block {
            events.push(anthropic_block(0, block));
        }
        events.extend(anthropic_end(reason, json!({"output_tokens":2})));
        events
    };
    let call = || json!({"type":"tool_use","id":"toolu_never","name":"write","input":{"path":"never.txt","content":"never"}});
    let (url, seen) = response_model(vec![
        terminal("max_tokens", Some(call())),
        terminal(
            "model_context_window_exceeded",
            Some(json!({"type":"text","text":"Partial"})),
        ),
        terminal("refusal", None),
        terminal(
            "stop_sequence",
            Some(json!({"type":"text","text":"Stopped"})),
        ),
        terminal("pause_turn", None),
        terminal("schema_enforcement_failed", Some(call())),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    for (wire, acp, text) in [
        ("max_tokens", "max_tokens", ""),
        ("model_context_window_exceeded", "max_tokens", "Partial"),
        ("refusal", "refusal", ""),
        ("stop_sequence", "end_turn", "Stopped"),
        (
            "pause_turn",
            "end_turn",
            "\nThe provider paused this response.\n",
        ),
    ] {
        let turn = host.prompt(&session, "Show the stop", "once");
        assert_eq!(turn.result["result"]["stopReason"], acp);
        assert_eq!(
            turn.result["result"]["_meta"]["kaidera"]["providerStopReason"],
            wire
        );
        assert_eq!(turn.text("agent_message_chunk"), text);
    }
    let schema = host.prompt(&session, "Bad schema", "once");
    assert_eq!(
        schema.result["error"]["data"]["kaidera"]["providerCode"],
        "schema_enforcement_failed"
    );
    assert!(!project.path().join("never.txt").exists());
    for _ in 0..6 {
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    host.stop();
}

#[test]
fn anthropic_messages_stop_on_acp_cancellation() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = response_model(vec![vec![
        anthropic_start(json!({"input_tokens":1})),
        anthropic_block(0, json!({"type":"text","text":""})),
        anthropic_delta(0, json!({"type":"text_delta","text":"Wait."})),
        json!("hang"),
    ]]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Stop", "cancel");
    assert_eq!(turn.result["result"]["stopReason"], "cancelled");
    assert_eq!(turn.text("agent_message_chunk"), "Wait.");
    seen.recv_timeout(Duration::from_secs(2)).unwrap();
    host.stop();
}

#[test]
fn anthropic_messages_join_neighboring_roles_and_put_tool_results_first() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    saved_chat(
        home.path(),
        &[
            json!({"kind":"user","text":"Initial question"}),
            json!({"kind":"user","text":""}),
            json!({"kind":"assistant","text":"","calls":[{"id":"call_fixture","name":"read","arguments":"{}"}]}),
            json!({"kind":"user","text":"Steered text"}),
            json!({"kind":"result","id":"call_fixture","text":"Tool output","ok":true}),
            json!({"kind":"note","text":"A note"}),
        ],
    );
    let (url, seen) = response_model(vec![anthropic_text("Continued")]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &anthropic_account(&url, json!({})));
    load(&mut host, "chat", project.path());
    choose_model(&mut host, "chat", "anthropic/claude");
    assert_eq!(
        host.prompt("chat", "Latest question", "no")
            .text("agent_message_chunk"),
        "Continued"
    );
    let (_, body) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        body["messages"],
        json!([
            {"role":"user","content":[{"type":"text","text":"Initial question"}]},
            {"role":"assistant","content":[{"type":"tool_use","id":"call_fixture","name":"read","input":{}}]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"call_fixture","content":"Tool output","is_error":false},
                {"type":"text","text":"Steered text"},
                {"type":"text","text":"A note"},
                {"type":"text","text":"Latest question"},
            ]},
        ])
    );
    host.stop();
}

fn claude_account(url: &str) -> Value {
    let mut models: Vec<_> = claude::MODELS
        .iter()
        .map(|id| {
            json!({"id":id,"format":"anthropic-messages","maxOutput":250000,
            "adaptiveThinking":true})
        })
        .collect();
    models[4]["efforts"] = json!(["high"]);
    models.push(json!({"id":"other","format":"openai-responses"}));
    account("strict", url, json!({}), json!(models))
}

fn claude_turn(reason: &str, blocks: Vec<Value>) -> Say {
    let mut events = vec![anthropic_start(
        json!({"input_tokens":12,"output_tokens":0}),
    )];
    for (index, block) in blocks.into_iter().enumerate() {
        let index = index as u64;
        events.push(anthropic_block(index, block));
        events.push(anthropic_close(index));
    }
    events.extend(anthropic_end(reason, json!({"output_tokens":4})));
    Say::Events(events)
}

fn claude_thought(signature: &str) -> Value {
    json!({"type":"thinking","thinking":"","signature":signature})
}

fn claude_text(text: &str) -> Value {
    json!({"type":"text","text":text})
}

fn claude_read(id: &str, path: &str) -> Value {
    json!({"type":"tool_use","id":id,"name":"read","input":{"path":path}})
}

fn claude_requests(seen: &Receiver<(String, Value)>, count: usize) -> Vec<Value> {
    (0..count)
        .map(|_| seen.recv_timeout(Duration::from_secs(2)).unwrap().1)
        .collect()
}

#[test]
fn strict_claude_settings_for_all_five_models() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = claude::model(
        claude::MODELS
            .iter()
            .map(|_| Say::Events(anthropic_text("Answer")))
            .collect(),
    );
    let mut host = Host::kos(home.path());
    assert!(set_account(&mut host, &claude_account(&url))["result"].is_object());
    for id in claude::MODELS {
        let session = host.open(project.path());
        choose_model(&mut host, &session, &format!("strict/{id}"));
        let response = host.prompt(&session, "Hello", "no");
        assert_eq!(
            response.text("agent_message_chunk"),
            "Answer",
            "{}",
            response.result
        );
    }
    for (index, request) in claude_requests(&seen, 5).into_iter().enumerate() {
        assert_eq!(request["model"], claude::MODELS[index]);
        assert_eq!(
            request["max_tokens"],
            if index == 4 { 64_000 } else { 128_000 }
        );
        assert_eq!(request.get("thinking").is_none(), index == 4);
        assert!(request.get("output_config").is_none());
    }
    host.stop();
}

#[test]
fn strict_claude_preserves_signed_tool_turns_and_reopens() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("read.txt"), "local content").unwrap();
    let (url, seen) = claude::model(vec![
        claude_turn(
            "tool_use",
            vec![
                claude_thought("before-read"),
                claude_read("one", "read.txt"),
                claude_thought("between-reads"),
                claude_read("two", "absent.txt"),
            ],
        ),
        claude_turn(
            "end_turn",
            vec![
                claude_thought("after-reads"),
                claude_text("Read "),
                claude_text("done"),
            ],
        ),
        Say::Events(anthropic_text("Reopened")),
        Say::Events(anthropic_text("Project instructions changed")),
    ]);
    let offered = claude_account(&url);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &offered);
    let session = host.open(project.path());
    choose_model(&mut host, &session, "strict/claude-opus-5-6");
    let answer = host.prompt(&session, "Read both files", "no");
    assert_eq!(
        answer.text("agent_message_chunk"),
        "Read done",
        "{}",
        answer.result
    );
    host.stop();

    let mut host = Host::kos(home.path());
    set_account(&mut host, &offered);
    assert!(load(&mut host, &session, project.path()).result["result"].is_object());
    let reply = host.prompt(&session, "Continue after restart", "no");
    assert_eq!(
        reply.text("agent_message_chunk"),
        "Reopened",
        "{}",
        reply.result
    );
    host.stop();

    fs::write(
        project.path().join("AGENTS.md"),
        "New project instructions.",
    )
    .unwrap();
    let mut host = Host::kos(home.path());
    set_account(&mut host, &offered);
    assert!(load(&mut host, &session, project.path()).result["result"].is_object());
    let reply = host.prompt(&session, "Continue after the edit", "no");
    assert_eq!(
        reply.text("agent_message_chunk"),
        "Project instructions changed",
        "{}",
        reply.result
    );
    host.stop();

    let requests = claude_requests(&seen, 4);
    let tool_blocks = requests[1]["messages"][1]["content"].as_array().unwrap();
    assert_eq!(tool_blocks[0], claude_thought("before-read"));
    assert_eq!(tool_blocks[2], claude_thought("between-reads"));
    let results = requests[1]["messages"][2]["content"].as_array().unwrap();
    assert_eq!(results[0]["tool_use_id"], "one");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[0]["content"], "local content\n");
    assert_eq!(results[1]["tool_use_id"], "two");
    assert_eq!(results[1]["is_error"], true);
    assert_eq!(
        requests[2]["messages"][3]["content"],
        json!([
            claude_thought("after-reads"),
            claude_text("Read "),
            claude_text("done"),
        ])
    );
    let edited = requests[3].to_string();
    assert!(edited.contains("New project instructions."));
    assert!(edited.contains("Read "));
    assert!(!edited.contains("before-read") && !edited.contains("after-reads"));
}

#[test]
fn strict_claude_pairs_calls_after_stop_and_puts_results_before_steering() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = claude::model(vec![
        claude_turn(
            "tool_use",
            vec![
                claude_thought("before-stop"),
                json!({"type":"tool_use","id":"stopped","name":"bash","input":{"command":"bash -c 'echo never'"}}),
                claude_read("never-started", "unneeded.txt"),
            ],
        ),
        Say::Events(anthropic_text("Continued")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &claude_account(&url));
    let session = host.open(project.path());
    choose_model(&mut host, &session, "strict/claude-opus-5-6");
    send_prompt(&mut host, &session);
    wait_for(&mut host, |m| m["method"] == "session/request_permission");
    assert_eq!(
        steer(&mut host, &session, "Keep this")["result"]["outcome"],
        "injected"
    );
    host.send(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}));
    assert_eq!(
        wait_for(&mut host, |m| m["id"] == "turn")["result"]["stopReason"],
        "cancelled"
    );
    let next = host.prompt(&session, "After Stop", "no");
    assert_eq!(
        next.text("agent_message_chunk"),
        "Continued",
        "{}",
        next.result
    );
    host.stop();
    let requests = claude_requests(&seen, 2);
    let content = requests[1]["messages"][2]["content"].as_array().unwrap();
    assert_eq!(content[0]["tool_use_id"], "stopped");
    assert_eq!(content[1]["tool_use_id"], "never-started");
    assert_eq!(content[0]["is_error"], true);
    assert_eq!(content[1]["is_error"], true);
    assert_eq!(content[2], claude_text("Keep this"));
    assert_eq!(content[3], claude_text("After Stop"));
}

#[test]
fn strict_claude_switches_away_and_back() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = claude::model(vec![
        claude_turn(
            "end_turn",
            vec![claude_thought("opus-signed"), claude_text("Opus")],
        ),
        claude_turn(
            "end_turn",
            vec![claude_thought("sonnet-signed"), claude_text("Sonnet")],
        ),
        Say::Events(vec![
            json!({"type":"response.output_text.delta","delta":"Other"}),
            completed(),
        ]),
        Say::Events(anthropic_text("Opus again")),
        Say::Events(anthropic_text("Sonnet again")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &claude_account(&url));
    let session = host.open(project.path());
    for (model, answer) in [
        ("claude-opus-5-6", "Opus"),
        ("claude-sonnet-5-6", "Sonnet"),
        ("other", "Other"),
        ("claude-opus-5-6", "Opus again"),
        ("claude-sonnet-5-6", "Sonnet again"),
    ] {
        choose_model(&mut host, &session, &format!("strict/{model}"));
        let response = host.prompt(&session, "Next", "no");
        assert_eq!(
            response.text("agent_message_chunk"),
            answer,
            "{}",
            response.result
        );
    }
    host.stop();
    let requests = claude_requests(&seen, 5);
    for index in [1, 2, 4] {
        assert!(!requests[index].to_string().contains("opus-signed"));
    }
    for index in [2, 3] {
        assert!(!requests[index].to_string().contains("sonnet-signed"));
    }
    assert!(requests[3].to_string().contains("opus-signed"));
    assert!(requests[4].to_string().contains("sonnet-signed"));
}

#[test]
fn strict_claude_replays_new_thinking_after_compaction() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (url, seen) = claude::model(vec![
        claude_turn(
            "end_turn",
            vec![claude_thought("old"), claude_text("Early answer")],
        ),
        claude_turn(
            "end_turn",
            vec![
                claude_thought("retained"),
                claude_text(&"Retained answer. ".repeat(200)),
            ],
        ),
        claude_turn("model_context_window_exceeded", vec![]),
        Say::Events(anthropic_text("Short summary")),
        claude_turn(
            "end_turn",
            vec![
                claude_thought("after-compaction"),
                claude_text("Compact answer"),
            ],
        ),
        Say::Events(anthropic_text("Next answer")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &claude_account(&url));
    let session = host.open(project.path());
    choose_model(&mut host, &session, "strict/claude-opus-5-6");
    assert_eq!(
        host.prompt(&session, &"Earlier conversation. ".repeat(600), "no")
            .text("agent_message_chunk"),
        "Early answer"
    );
    assert!(
        host.prompt(&session, "Retain this turn", "no")
            .text("agent_message_chunk")
            .contains("Retained answer.")
    );
    let compacted = host.prompt(&session, "Latest question", "no");
    let answer = compacted.text("agent_message_chunk");
    assert!(
        answer.contains("Earlier context was summarized"),
        "{}",
        compacted.result
    );
    assert!(answer.ends_with("Compact answer"), "{}", compacted.result);
    let next = host.prompt(&session, "New question", "no");
    assert_eq!(
        next.text("agent_message_chunk"),
        "Next answer",
        "{}",
        next.result
    );
    host.stop();
    let requests = claude_requests(&seen, 6);
    assert!(
        requests[2]
            .to_string()
            .contains("\"signature\":\"retained\"")
    );
    assert!(requests[4].to_string().contains("Retained answer."));
    assert!(
        !requests[4]
            .to_string()
            .contains("\"signature\":\"retained\"")
    );
    assert!(requests[5].to_string().contains("after-compaction"));
}

#[test]
fn strict_claude_terminal_reasons_and_errors_leave_valid_followups() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let failure =
        |kind| json!({"type":"error","error":{"type":kind,"message":"fixture diagnostic"}});
    let call = || json!({"type":"tool_use","id":"no-call","name":"write","input":{"path":"never.txt","content":"never"}});
    let (url, seen) = claude::model(vec![
        claude_turn("refusal", vec![]),
        claude_turn("max_tokens", vec![call()]),
        claude_turn("pause_turn", vec![]),
        claude_turn(
            "model_context_window_exceeded",
            vec![claude_text("Partial context")],
        ),
        claude_turn("schema_enforcement_failed", vec![call()]),
        Say::RetryAfter(429, failure("rate_limit_error"), 1),
        Say::Events(anthropic_text("Retried 429")),
        Say::Error(529, failure("overloaded_error")),
        Say::Events(anthropic_text("Retried 529")),
        Say::Error(500, failure("api_error")),
        Say::Events(anthropic_text("Retried 500")),
        Say::Events(vec![
            anthropic_start(json!({"input_tokens":2})),
            anthropic_block(0, claude_text("Partial stream")),
            failure("overloaded_error"),
        ]),
        Say::Events(anthropic_text("Recovered")),
    ]);
    let mut host = Host::kos(home.path());
    set_account(&mut host, &claude_account(&url));
    let session = host.open(project.path());
    choose_model(&mut host, &session, "strict/claude-opus-5-6");
    for (reason, acp) in [
        ("refusal", "refusal"),
        ("max_tokens", "max_tokens"),
        ("pause_turn", "end_turn"),
        ("model_context_window_exceeded", "max_tokens"),
    ] {
        let turn = host.prompt(&session, "Test stop", "no");
        assert_eq!(turn.result["result"]["stopReason"], acp, "{}", turn.result);
        assert_eq!(
            turn.result["result"]["_meta"]["kaidera"]["providerStopReason"],
            reason
        );
    }
    let schema = host.prompt(&session, "Test schema", "no");
    assert_eq!(
        schema.result["error"]["data"]["kaidera"]["providerCode"],
        "schema_enforcement_failed"
    );
    let start = std::time::Instant::now();
    for (status, prompt) in [
        (429, "Rate limit"),
        (529, "Overload"),
        (500, "Server error"),
    ] {
        let retried = host.prompt(&session, prompt, "no");
        assert!(
            retried
                .text("agent_message_chunk")
                .ends_with(&format!("Retried {status}")),
            "{}",
            retried.result
        );
        if status == 429 {
            assert!(start.elapsed() >= Duration::from_secs(1));
        }
    }
    let broken = host.prompt(&session, "Test stream error", "no");
    assert_eq!(
        broken.result["error"]["data"]["kaidera"]["providerCode"],
        "overloaded_error"
    );
    assert_eq!(broken.text("agent_message_chunk"), "Partial stream");
    let recovered = host.prompt(&session, "After error", "no");
    assert_eq!(
        recovered.text("agent_message_chunk"),
        "Recovered",
        "{}",
        recovered.result
    );
    assert!(!host.stop().contains("fixture diagnostic"));
    let requests = claude_requests(&seen, 13);
    for first in [5, 7, 9] {
        assert_eq!(requests[first], requests[first + 1]);
    }
    assert!(!requests[12].to_string().contains("no-call"));
    assert!(!project.path().join("never.txt").exists());
}
