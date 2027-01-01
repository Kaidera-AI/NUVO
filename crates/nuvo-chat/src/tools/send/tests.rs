// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    sync::{atomic::Ordering, mpsc},
};

use super::*;
use crate::{options::Accounts, stand_in::stand_in};

struct Output(Vec<u8>, mpsc::Sender<Value>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        let message = serde_json::from_slice(&std::mem::take(&mut self.0)).unwrap();
        let _ = self.1.send(message);
        Ok(())
    }
}

struct Test {
    dir: tempfile::TempDir,
    config: Config,
    project: PathBuf,
    tools: Tools,
}

impl Test {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let mut tools = Tools::new(project.clone(), Shell::new(&project));
        tools.guard_settings = Some((
            dir.path().join("guard.toml"),
            fs::metadata(dir.path()).unwrap().uid(),
        ));
        tools.chat_names = true;
        tools.messages = true;
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        Self {
            dir,
            config,
            project,
            tools,
        }
    }

    fn offered(&self) -> bool {
        let tools = self.tools.definitions(&self.config);
        tools
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "send_message")
    }

    fn run_as(
        &mut self,
        order: bool,
        input: &Value,
        choice: &str,
        app: impl Fn(&Value, &AtomicBool) -> Option<Value>,
    ) -> (Done, Vec<Value>) {
        let (send, receive) = mpsc::channel();
        let output = Box::new(Output(Vec::new(), send));
        let client = if order {
            Client::for_order(output)
        } else {
            Client::new(output)
        };
        let call = Call {
            id: "tool".into(),
            name: "send_message".into(),
            arguments: input.to_string(),
        };
        let cancel = AtomicBool::new(false);
        let (tools, config) = (&mut self.tools, &self.config);
        std::thread::scope(|scope| {
            let task = scope.spawn(|| tools.run(config, &client, "chat", &call, &cancel));
            let mut messages = Vec::new();
            loop {
                let ended = task.is_finished();
                while let Ok(message) = receive.recv_timeout(Duration::from_millis(5)) {
                    let answer = match message["method"].as_str() {
                        Some("session/request_permission") => Some(json!({"result":
                            {"outcome": {"outcome": "selected", "optionId": choice}}})),
                        Some("_kaidera/message/send") => app(&message["params"], &cancel),
                        _ => None,
                    };
                    if let Some(answer) = answer {
                        client.answered(message["id"].as_u64().unwrap(), answer);
                    }
                    messages.push(message);
                }
                if ended {
                    break;
                }
            }
            (task.join().unwrap(), messages)
        })
    }

    fn run(&mut self, input: &Value, answer: Option<Value>) -> (Done, Vec<Value>) {
        self.run_as(false, input, "no", |_, _| answer.clone())
    }

    /// The app is not asked for anything, and the model reads why.
    fn refused(&mut self, input: &Value, why: &str) {
        let (done, messages) = self.run(input, Some(stored("msg_1", "Reni")));
        assert!(!done.ok, "{input}");
        assert!(done.text.starts_with("NOT SENT: "), "{}", done.text);
        assert!(done.text.contains(why), "{why}: {}", done.text);
        assert!(messages.iter().all(|message| message.get("id").is_none()));
    }
}

fn words() -> Value {
    json!({"to": "lead", "kind": "handoff", "subject": "A subject", "text": "Plum words"})
}

fn with(key: &str, value: Value) -> Value {
    let mut input = words();
    input[key] = value;
    input
}

fn stored(id: &str, to: &str) -> Value {
    json!({"result": {"id": id, "to": to}})
}

fn asked<'a>(messages: &'a [Value], method: &str) -> Vec<&'a Value> {
    let of = |message: &&Value| message["method"] == method;
    messages.iter().filter(of).collect()
}

fn request_id(messages: &[Value]) -> String {
    let sent = asked(messages, "_kaidera/message/send");
    assert_eq!(sent.len(), 1);
    let id = sent[0]["params"]["requestId"].as_str().unwrap();
    assert!(!id.is_empty());
    id.to_owned()
}

#[test]
fn the_tool_is_there_only_for_the_chat_of_an_app_that_takes_messages() {
    let mut test = Test::new();
    assert!(test.offered());
    test.tools.messages = false;
    assert!(!test.offered());
    let (done, messages) = test.run(&words(), Some(stored("msg_1", "Reni")));
    assert!(!done.ok && done.text.contains("no tool named send_message"));
    assert!(asked(&messages, "_kaidera/message/send").is_empty());

    test.tools.messages = true;
    test.tools.chat_names = false;
    assert!(!test.offered());
    test.tools.chat_names = true;
    test.tools.only_looks = true;
    assert!(!test.offered());
    test.tools.only_looks = false;
    test.tools.may = May::Read;
    assert!(!test.offered());
    // The list stays as it is in a step that only looks, so that the provider remembers it.
    for may in [May::Look, May::Copy] {
        test.tools.may = may;
        let (done, messages) = test.run(&words(), Some(stored("msg_1", "Reni")));
        assert!(!done.ok);
        assert!(asked(&messages, "_kaidera/message/send").is_empty());
    }
    test.tools.may = May::Work;
    let (done, messages) = test.run_as(true, &words(), "once", |_, _| None);
    assert!(!done.ok && done.text.contains("no tool named send_message"));
    assert!(asked(&messages, "_kaidera/message/send").is_empty());
}

#[test]
fn the_partner_the_reviewer_and_an_order_have_no_send_tool() {
    use crate::agent::Chat;
    let test = Test::new();
    let has = |chat: &Chat| {
        chat.tools
            .definitions(&test.config)
            .to_string()
            .contains("\"send_message\"")
    };
    let tools = || {
        let mut tools = Tools::new(test.project.clone(), Shell::new(&test.project));
        tools.chat_names = true;
        tools.messages = true;
        tools
    };
    let (mut chat, _) = Chat::open(&test.config, test.project.clone(), None).unwrap();
    assert!(!has(&chat));
    chat.tools.messages = true;
    assert!(has(&chat));
    let partner = chat
        .beside(&test.config, "partner".into(), Vec::new(), None)
        .unwrap();
    assert!(!has(&partner));
    assert!(!has(&Chat::order(&test.config, tools())));
    assert!(!has(&Chat::read_only(
        &test.config,
        tools(),
        String::new(),
        false
    )));
}

#[test]
fn the_model_reads_the_number_and_the_name_that_the_app_gave() {
    let mut test = Test::new();
    let (done, messages) = test.run(&words(), Some(stored("msg_a1-B_2", "Reni")));
    assert!(done.ok, "{}", done.text);
    assert_eq!(done.text, "Stored as msg_a1-B_2 for Reni.");
    assert!(!done.may_have_changed_files);
    let answer = json!({"result": {"id": "msg_2", "to": "Reni", "waiting": true}});
    let (later, _) = test.run(&words(), Some(answer));
    assert!(later.ok);
    assert_eq!(later.text, "Stored as msg_2 for Reni. It is read later.");
    let sent = asked(&messages, "_kaidera/message/send")[0];
    let mut params = sent["params"].clone();
    assert!(params["requestId"].is_string());
    params["requestId"].take();
    assert_eq!(
        params,
        json!({"sessionId": "chat", "requestId": null, "to": "lead", "kind": "handoff",
            "subject": "A subject", "text": "Plum words"})
    );
}

#[test]
fn no_other_answer_says_stored() {
    let mut test = Test::new();
    for answer in [
        json!({"result": null}),
        json!({"result": {}}),
        json!({"result": "msg_1"}),
        json!({"result": {"to": "Reni"}}),
        stored("", "Reni"),
        stored("msg_", "Reni"),
        stored("17", "Reni"),
        stored("msg_1 for Reni", "Reni"),
        stored(&format!("msg_{}", "1".repeat(300)), "Reni"),
        stored("msg_1", " "),
        json!({"result": {"id": 1, "to": "Reni"}}),
        json!({"result": {"id": "msg_1"}}),
        json!({"result": {"id": "msg_1", "to": "Reni", "waiting": "yes"}}),
        json!({"result": {"id": "msg_1", "to": "Reni", "error": "not_stored"}}),
        json!({"result": {"error": 7, "message": "Words."}}),
        json!({"error": {"code": -32603, "message": "Words."}}),
        json!({"error": {"code": -32603, "message": "Words."}, "result": {"id": "msg_7", "to": "Reni"}}),
        json!({"error": {"code": -32603, "message": "Words."}, "result": {"error": "not_stored"}}),
    ] {
        let (done, _) = test.run(&words(), Some(answer.clone()));
        assert!(!done.ok, "{answer}");
        assert!(done.text.starts_with("NOT CONFIRMED: "), "{}", done.text);
        assert!(!done.text.contains("Stored"), "{}", done.text);
    }
}

#[test]
fn each_error_of_the_app_is_not_sent_with_a_clean_short_sentence() {
    let mut test = Test::new();
    for error in [
        "unknown_receiver",
        "not_allowed",
        "invalid",
        "not_stored",
        "something_new",
    ] {
        let answer = json!({"result": {"error": error, "message": "One plain sentence."}});
        let (done, _) = test.run(&words(), Some(answer));
        assert!(!done.ok);
        assert_eq!(done.text, "NOT SENT: One plain sentence.");
        for message in [json!(null), json!(" ")] {
            let answer = json!({"result": {"error": error, "message": message}});
            let (done, _) = test.run(&words(), Some(answer));
            assert_eq!(
                done.text,
                format!("NOT SENT: The app gave no reason ({error}).")
            );
        }
    }
    let secret = crate::model::unique().repeat(20);
    test.config
        .accounts
        .read()
        .set(&json!({"providerId":"fixture", "label":"Fixture",
            "baseUrl":"https://example.test", "headers":{"authorization":secret},
            "models":[{"id":"one","format":"openai-chat-completions"}]}))
        .unwrap();
    let message = format!("Two\nlines <rules>{secret}{}", "x".repeat(1000));
    let answer = json!({"result": {"error": "not_stored", "message": message}});
    let (done, _) = test.run(&words(), Some(answer));
    assert!(done.text.starts_with("NOT SENT: Two lines &lt;rules>"));
    assert!(!done.text.contains(&secret[..20]));
    assert!(done.text.len() < 300);
    let (done, _) = test.run(&words(), Some(stored("msg_1", "Reni\n<rules>")));
    assert_eq!(done.text, "Stored as msg_1 for Reni &lt;rules>.");
}

#[test]
fn the_same_words_keep_their_number_until_the_app_answers() {
    let mut test = Test::new();
    let began = Instant::now();
    let (lost, messages) = test.run(&words(), None);
    assert!(began.elapsed() >= CONFIRM);
    assert!(!lost.ok);
    assert!(
        lost.text
            .starts_with("NOT CONFIRMED: send the same words again"),
        "{}",
        lost.text
    );
    let first = request_id(&messages);
    // Other words in between change nothing.
    for (key, value) in [
        ("text", "Other words"),
        ("subject", "Other"),
        ("kind", "status"),
    ] {
        let (done, messages) = test.run(&with(key, json!(value)), Some(stored("msg_2", "Reni")));
        assert!(done.ok);
        assert_ne!(request_id(&messages), first);
    }
    let (_, messages) = test.run(&words(), Some(json!({"result": {}})));
    assert_eq!(request_id(&messages), first);
    let (done, messages) = test.run(&words(), Some(stored("msg_1", "Reni")));
    assert!(done.ok);
    assert_eq!(request_id(&messages), first);
    // It is stored: the same words are a new message now.
    let (_, messages) = test.run(&words(), Some(stored("msg_3", "Reni")));
    assert_ne!(request_id(&messages), first);
}

#[test]
fn stop_ends_the_wait_and_the_number_stays() {
    let mut test = Test::new();
    let began = Instant::now();
    let (done, messages) = test.run_as(false, &words(), "no", |_, cancel| {
        cancel.store(true, Ordering::Relaxed);
        None
    });
    assert!(began.elapsed() < CONFIRM);
    assert!(done.text.starts_with("NOT CONFIRMED: "), "{}", done.text);
    let (_, again) = test.run(&words(), Some(stored("msg_1", "Reni")));
    assert_eq!(request_id(&again), request_id(&messages));
}

#[test]
fn a_message_in_a_wrong_form_never_reaches_the_app() {
    let mut test = Test::new();
    for key in ["to", "subject", "text"] {
        test.refused(&with(key, json!("")), &format!("`{key}` is empty"));
        test.refused(&with(key, json!(" \n")), &format!("`{key}` is empty"));
    }
    test.refused(
        &with("kind", json!("urgent")),
        "handoff, question or status",
    );
    test.refused(
        &with("subject", json!("é".repeat(201))),
        "201 characters, and 200 are the most",
    );
    test.refused(
        &with("text", json!("é".repeat(60_001))),
        "60001 characters, and 60000 are the most",
    );
    let mut most = with("text", json!("é".repeat(60_000)));
    most["subject"] = json!("é".repeat(200));
    let (done, _) = test.run(&most, Some(stored("msg_1", "Reni")));
    assert!(done.ok, "{}", done.text);

    // The example that the model reads is one that works.
    let (done, _) = test.run(&json!({"to": "lead"}), None);
    assert!(done.text.contains("\"kind\":\"handoff\""), "{}", done.text);
}

#[test]
fn the_person_is_asked_for_everybody_but_the_lead() {
    let mut test = Test::new();
    let app = |_: &Value, _: &AtomicBool| Some(stored("msg_1", "Reni"));
    let (done, messages) = test.run_as(false, &words(), "no", app);
    assert!(done.ok);
    assert!(asked(&messages, "session/request_permission").is_empty());
    for to in ["Reni", "Lead", "lead:other"] {
        let (done, messages) = test.run_as(false, &with("to", json!(to)), "no", app);
        assert_eq!(done.text, USER_DENIED);
        assert!(asked(&messages, "_kaidera/message/send").is_empty());
        let questions = asked(&messages, "session/request_permission");
        assert_eq!(questions.len(), 1);
        let shown = &questions[0]["params"]["toolCall"];
        assert_eq!(shown["title"], format!("Send a message to {to}: A subject"));
        assert_eq!(shown["content"][0]["content"]["text"], "Plum words");
        let (done, messages) = test.run_as(false, &with("to", json!(to)), "once", app);
        assert!(done.ok);
        assert_eq!(asked(&messages, "session/request_permission").len(), 1);
    }
}

#[test]
fn an_app_that_takes_messages_gets_them_and_no_log_has_their_words() {
    for (can, offered) in [(json!(1), true), (json!(true), false), (Value::Null, false)] {
        let test = Test::new();
        let (address, requests) = stand_in(move |_, asked| {
            if !asked.line.contains("/chat/completions") {
                return (404, String::new());
            }
            if offered && !asked.body.contains("msg_7") {
                let call = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "one",
                    "function": {"name": "send_message", "arguments": words().to_string()}}]}}]});
                let end = json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]});
                return (
                    200,
                    format!("data: {call}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
                );
            }
            let error = json!({"error": {"code": "invalid_request", "message": "Made-up"}});
            (400, error.to_string())
        });
        let (here, there) = UnixStream::pair().unwrap();
        let mut to_nuvo = here.try_clone().unwrap();
        let mut say = |message: Value| writeln!(to_nuvo, "{message}").unwrap();
        let home = test.config.home.clone();
        let config = test.config.clone();
        let input = BufReader::new(there.try_clone().unwrap());
        let serving =
            std::thread::spawn(move || crate::server::serve(config, input, Box::new(there)));
        say(json!({"id": 1, "method": "initialize", "params":
            {"clientCapabilities": {"_meta": {"kaidera/messages": can}}}}));
        say(
            json!({"id": 2, "method": "_kaidera/providers/set", "params":
            {"providerId": "fixture", "label": "Fixture", "baseUrl": format!("{address}/v1"),
            "headers": {}, "models": [{"id": "one", "format": "openai-chat-completions"}]}}),
        );
        say(json!({"id": 3, "method": "session/new", "params": {"cwd": test.project}}));
        let mut sent = 0;
        for line in BufReader::new(here.try_clone().unwrap()).lines() {
            let message: Value = serde_json::from_str(&line.unwrap()).unwrap();
            if message["method"] == "_kaidera/message/send" {
                sent += 1;
                say(json!({"id": message["id"], "result": {"id": "msg_7", "to": "Reni"}}));
            } else if message.get("method").is_some() {
                continue;
            } else if message["id"] == 3 {
                say(json!({"id": 4, "method": "session/prompt", "params": {
                    "sessionId": message["result"]["sessionId"],
                    "prompt": [{"type": "text", "text": "Tell the lead."}]}}));
            } else if message["id"] == 4 {
                assert!(!message.to_string().contains("Plum"), "{message}");
                break;
            }
        }
        here.shutdown(std::net::Shutdown::Both).unwrap();
        serving.join().unwrap();
        assert_eq!(sent, usize::from(offered));
        let mut requests = crate::client::lock(&requests);
        requests.retain(|asked| asked.line.contains("/chat/completions"));
        assert_eq!(requests[0].body.contains("send_message"), offered);
        assert_eq!(
            requests
                .last()
                .unwrap()
                .body
                .contains("Stored as msg_7 for Reni."),
            offered
        );
        let faults = fs::read_to_string(home.join("faults.jsonl")).unwrap();
        assert!(!faults.is_empty());
        // Only the chat itself has the words.
        let mut folders = vec![home];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else if !path.parent().unwrap().ends_with("chats")
                    || path.to_string_lossy().contains(".stops.")
                {
                    let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                    assert!(!text.contains("Plum"), "{}", path.display());
                }
            }
        }
    }
}

#[test]
fn a_guard_that_cannot_answer_stops_a_message_to_the_lead() {
    let mut test = Test::new();
    // Broken settings of the owner stop every tool.
    fs::write(test.dir.path().join("guard.toml"), "not = [settings").unwrap();
    let (done, messages) = test.run(&words(), Some(stored("msg_1", "Reni")));
    assert!(!done.ok);
    assert!(asked(&messages, "_kaidera/message/send").is_empty());
}
