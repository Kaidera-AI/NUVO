// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What must never cost a person the chat: NUVO killed or closed, files cut short, Stop at every
//! stage, another model, another account, a provider that sends rubbish.

use std::{collections::HashSet, sync::mpsc::Sender, time::Instant};

use super::*;

fn text_delta(text: &str) -> Value {
    json!({"choices": [{"delta": {"content": text}}]})
}

fn stop(host: &mut Host, session: &str) {
    host.send(&json!({"jsonrpc":"2.0", "method":"session/cancel", "params":{"sessionId":session}}));
}

fn allow(host: &mut Host, asked: &Value) {
    host.send(&json!({"jsonrpc":"2.0", "id":asked["id"], "result":{"outcome":{"outcome":"selected", "optionId":"once"}}}));
}

fn disable(host: &mut Host, id: &str) {
    let params = json!({"providerId": id});
    let done = host.request("_kaidera/providers/disable", params, "no");
    assert_eq!(done.result["result"], json!({}));
}

/// The time is only there so that a fault does not hang the tests.
fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn next_body(seen: &Receiver<(String, Value)>) -> Value {
    seen.recv_timeout(Duration::from_secs(60)).unwrap().1
}

/// The ids of the calls and of the results in one message or item, in any of the three formats.
fn calls_and_results(message: &Value) -> (Vec<String>, Vec<String>) {
    let (mut calls, mut results) = (Vec::new(), Vec::new());
    let id = |value: &Value| value.as_str().unwrap().to_owned();
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        calls.push(id(&call["id"]));
    }
    if message["role"] == "tool" {
        results.push(id(&message["tool_call_id"]));
    }
    let blocks = message["content"].as_array().into_iter().flatten();
    for block in blocks.chain([message]) {
        match block["type"].as_str() {
            Some("tool_use") => calls.push(id(&block["id"])),
            Some("tool_result") => results.push(id(&block["tool_use_id"])),
            Some("function_call") => calls.push(id(&block["call_id"])),
            Some("function_call_output") => results.push(id(&block["call_id"])),
            _ => {}
        }
    }
    (calls, results)
}

/// Every provider refuses a chat, for good, in which a call has no result right behind it, or an
/// id stands for two calls.
fn assert_paired(body: &Value) {
    let turns = body.get("messages");
    let messages = turns.or(body.get("input")).unwrap();
    let (mut open, mut known) = (HashSet::new(), HashSet::new());
    for message in messages.as_array().unwrap() {
        let (calls, results) = calls_and_results(message);
        for id in &results {
            assert!(open.remove(id), "a result without a call: {messages}");
        }
        if results.is_empty() && !open.is_empty() {
            // In the two message formats the answers to the last calls come before the next
            // assistant or user message. Only the Responses format may list calls in a row.
            assert!(
                turns.is_none() && !calls.is_empty(),
                "answer these calls before the next message: {messages}"
            );
        }
        for id in calls {
            assert!(known.insert(id.clone()), "{id} twice: {messages}");
            open.insert(id);
        }
    }
    assert!(open.is_empty(), "a call without a result: {messages}");
}

const STAGES: [&str; 9] = [
    "silent", "thought", "answer", "call", "question", "command", "between", "limit", "summary",
];

/// So small that the long saved chat of the stage "summary" has to be shortened first.
const SMALL: [(&str, &str); 1] = [("NUVO_CONTEXT_WINDOW", "8192")];

/// An answer that is just now at one stage.
struct Midway {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
    address: String,
    seen: Receiver<(String, Value)>,
    host: Host,
    session: String,
    /// Holds the provider until it is dropped.
    release: Sender<()>,
}

fn midway(stage: &str) -> Midway {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (ready, reached) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let bash =
        |command: &str| Say::Call("bash", json!({"command": format!("bash -c '{command}'")}));
    // It ends by itself when the folder of the test goes, also after NUVO was killed.
    let long = || bash("touch started; while [ -e started ]; do sleep 0.1; done");
    let begun = json!({"index":0, "id":"c", "function":{"name":"bash", "arguments":"{\"command\":\"touch never\"}"}});
    let begun = match stage {
        "thought" => json!({"reasoning_content":"Hm."}),
        "answer" => json!({"content":"Half"}),
        "call" => json!({"tool_calls":[begun]}),
        _ => json!({}),
    };
    let held = Say::Gated(vec![json!({"choices":[{"delta":begun}]})], ready, gate);
    let mut script = match stage {
        "question" | "command" => vec![long()],
        "between" => vec![bash("echo it ran"), held],
        "limit" => {
            let limit = json!({"error":{"code":"rate_limit_exceeded"}});
            vec![Say::RetryAfter(429, limit, 50)]
        }
        "summary" => vec![held, Say::Text("Summary.")],
        _ => vec![held],
    };
    script.push(Say::Text("Here."));
    let (address, seen) = model(script);
    let mut host = Host::start(home.path(), &address, "m", &SMALL);
    let session = if stage == "summary" {
        let long = json!({"kind":"user", "text":"word ".repeat(6_000)});
        let answer = json!({"kind":"assistant", "text":"Early answer."});
        saved_chat(home.path(), &[long, answer]);
        load(&mut host, "chat", project.path());
        "chat".into()
    } else {
        host.open(project.path())
    };
    send_prompt(&mut host, &session);
    if matches!(stage, "question" | "command" | "between") {
        let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
        if stage != "question" {
            allow(&mut host, &asked);
        }
    }
    match stage {
        "question" => {}
        "command" => wait_until("the command never started", || {
            project.path().join("started").exists()
        }),
        "thought" | "answer" | "limit" => {
            let signs = ["Hm.", "Half", "goes on by itself"];
            wait_for(&mut host, |m| {
                let text = m["params"]["update"]["content"]["text"].as_str();
                text.is_some_and(|text| signs.iter().any(|sign| text.contains(sign)))
            });
        }
        _ => reached.recv_timeout(Duration::from_secs(60)).unwrap(),
    }
    Midway {
        home,
        project,
        address,
        seen,
        host,
        session,
        release,
    }
}

/// The next question is answered. Gives what the model was told for it.
fn goes_on(
    host: &mut Host,
    session: &str,
    seen: &Receiver<(String, Value)>,
    stage: &str,
) -> String {
    let turn = host.prompt(session, "Go on", "no");
    let answer = turn.text("agent_message_chunk");
    assert!(answer.ends_with("Here."), "{stage}: {}", turn.result);
    let body = seen.try_iter().last().unwrap().1;
    assert_paired(&body);
    let told = body["messages"].to_string();
    for text in ["Start", "Go on"] {
        assert_eq!(told.matches(text).count(), 1, "{stage}: {told}");
    }
    assert_eq!(told.contains("it ran\""), stage == "between", "{told}");
    assert_eq!(told.contains("Summary."), stage == "summary", "{told}");
    told
}

#[test]
fn killed_at_every_stage_a_chat_opens_again_and_goes_on() {
    for stage in STAGES {
        let mut at = midway(stage);
        at.host.child.kill().unwrap();
        at.host.child.wait().unwrap();
        drop(at.release);
        let mut host = Host::start(at.home.path(), &at.address, "m", &SMALL);
        let opened = load(&mut host, &at.session, at.project.path());
        let asked = opened.text("user_message_chunk");
        assert!(asked.ends_with("Start"), "{stage}: {}", opened.result);
        let told = goes_on(&mut host, &at.session, &at.seen, stage);
        host.stop();
        // Nobody knows how far the command came, and the model hears that.
        let open = matches!(stage, "question" | "command");
        let stopped = "Stopped before it finished. It may have had some effect.";
        assert_eq!(told.contains(stopped), open, "{stage}: {told}");
        assert!(!at.project.path().join("never").exists(), "{stage}");
    }
}

#[test]
fn stop_ends_an_answer_at_every_stage_and_the_next_one_goes_on() {
    for stage in STAGES {
        let mut at = midway(stage);
        stop(&mut at.host, &at.session);
        let end = wait_for(&mut at.host, |m| m["id"] == "turn");
        assert_eq!(end["result"]["stopReason"], "cancelled", "{stage}: {end}");
        drop(at.release);
        let told = goes_on(&mut at.host, &at.session, &at.seen, stage);
        at.host.stop();
        for text in ["Half", "broke off before"] {
            assert_eq!(told.contains(text), stage == "answer", "{stage}: {told}");
        }
        assert!(!at.project.path().join("never").exists(), "{stage}");
    }
}

/// An app that ends closes the pipe.
#[test]
fn a_closed_app_keeps_what_was_said_and_leaves_no_command_behind() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (ready, _reached) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let beat = "bash -c 'while :; do echo >> beat; sleep 0.02; done'";
    let (address, seen) = model(vec![
        Say::Gated(vec![text_delta("The bridge is")], ready, gate),
        Say::Call("bash", json!({"command": beat})),
        Say::Text("Here."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    wait_for(&mut host, |m| {
        m["params"]["update"]["content"]["text"] == "The bridge is"
    });
    host.stop();
    drop(release);

    let mut host = Host::start(home.path(), &address, "m", &[]);
    let opened = load(&mut host, &session, project.path());
    assert_eq!(opened.text("agent_message_chunk"), "The bridge is");
    send_prompt(&mut host, &session);
    let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    allow(&mut host, &asked);
    let beats = || fs::metadata(project.path().join("beat")).map_or(0, |info| info.len());
    wait_until("the command never started", || beats() > 0);
    host.stop();
    wait_until("the command runs on", || {
        let before = beats();
        std::thread::sleep(Duration::from_millis(150));
        beats() == before
    });

    let mut host = Host::start(home.path(), &address, "m", &[]);
    load(&mut host, &session, project.path());
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Here.");
    host.stop();
    let bodies: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_paired(&bodies[2]);
    assert!(bodies[1].to_string().contains("broke off before"));
}

/// The plug was pulled while everything that belongs to a chat was written.
#[test]
fn a_chat_with_all_its_files_cut_short_opens_and_goes_on() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let whole = saved_chat(
        home.path(),
        &[
            json!({"kind":"user", "text":"First question"}),
            json!({"kind":"assistant", "text":"First answer."}),
            json!({"kind":"user", "text":"Second question"}),
            json!({"kind":"assistant", "text":"", "calls":[
                {"id":"c1", "name":"read", "arguments":"{}"}, {"id":"c2", "name":"read", "arguments":"{}"}]}),
            json!({"kind":"result", "id":"c1", "text":"One result", "ok":true}),
        ],
    );
    let file = |end: &str| home.path().join(format!("chats/chat.{end}"));
    let torn = r#"{"kind":"result","id":"c2","te"#;
    fs::write(file("jsonl"), format!("{whole}{torn}")).unwrap();
    let summary = json!({"kind":"compaction", "through":1, "text":"First summary"});
    fs::write(
        file("compact.jsonl"),
        format!("{summary}\n{{\"kind\":\"comp"),
    )
    .unwrap();
    fs::write(file("inbox.jsonl"), "\"Third question\"\n\"Fourth que").unwrap();
    fs::write(file("model.json"), "").unwrap();

    let (address, seen) = model(vec![Say::Text("Here."), Say::Text("Still here.")]);
    let models = json!([{"id":"m", "format":"openai-chat-completions"}]);
    for (at, answer) in ["Here.", "Still here."].into_iter().enumerate() {
        let mut host = Host::kos(home.path());
        set_account(
            &mut host,
            &account("a", &address, json!({}), models.clone()),
        );
        let opened = load(&mut host, "chat", project.path());
        assert!(opened.result["result"].is_object(), "{}", opened.result);
        let asked = opened.text("user_message_chunk");
        assert!(asked.starts_with("First questionSecond questionThird question"));
        if at == 0 {
            // Which model it had is lost: the person chooses, NUVO does not guess.
            let waits = host.prompt("chat", "Go on", "no");
            assert_eq!(
                waits.result["error"]["data"]["kaidera"]["kind"],
                "model_gone"
            );
            assert!(choose_model(&mut host, "chat", "a/m")["result"].is_object());
        }
        let turn = host.prompt("chat", "Go on", "no");
        assert_eq!(turn.text("agent_message_chunk"), answer, "{}", turn.result);
        host.stop();
        let body = next_body(&seen);
        assert_paired(&body);
        let said = body["messages"].to_string();
        for text in ["First summary", "Second question", "One result"] {
            assert_eq!(said.matches(text).count(), 1, "{text}: {said}");
        }
        assert_eq!(said.matches("Third question").count(), 1, "{said}");
        assert!(!said.contains("First question"), "{said}");
    }
    let now = fs::read_to_string(file("jsonl")).unwrap();
    assert!(now.starts_with(&whole));
    // Nothing is thrown away unseen.
    assert!(fs::read_to_string(file("damaged")).unwrap().ends_with(torn));
}

#[test]
fn a_chat_that_cannot_be_saved_says_so_and_loses_nothing() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![Say::Text("One."), Say::Text("Three.")]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    host.prompt(&session, "First", "no");
    next_body(&seen);
    let file = home.path().join(format!("chats/{session}.jsonl"));
    let aside = home.path().join("aside");
    fs::rename(&file, &aside).unwrap();
    fs::create_dir(&file).unwrap();
    let turn = host.prompt(&session, "Second", "no");
    let why = turn.result["error"]["message"].as_str().unwrap();
    assert!(why.starts_with("NUVO cannot save this chat"), "{why}");
    assert!(seen.try_recv().is_err());
    fs::remove_dir(&file).unwrap();
    fs::rename(&aside, &file).unwrap();
    let turn = host.prompt(&session, "Third", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Three.");
    host.stop();
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let opened = load(&mut host, &session, project.path());
    assert_eq!(opened.text("user_message_chunk"), "FirstThird");
    assert_eq!(opened.text("agent_message_chunk"), "One.Three.");
    host.stop();
}

#[test]
fn a_chat_on_a_full_disk_opens_whole_and_goes_on() {
    small_disk::mounted(
        "worst::a_chat_on_a_full_disk_opens_whole_and_goes_on",
        |home| {
            let project = tempfile::tempdir().unwrap();
            let (address, seen) = model(vec![Say::Text("One."), Say::Text("Three.")]);
            let mut host = Host::start(home, &address, "m", &[]);
            let session = host.open(project.path());
            // Here nothing belongs to root, so NUVO may add that it cannot read the guard's settings.
            let first = host.prompt(&session, "First", "no");
            assert!(first.text("agent_message_chunk").starts_with("One."));
            next_body(&seen);
            let filler = small_disk::fill(home);
            let refused = host.prompt(&session, &"x".repeat(16 * 1024), "no");
            assert_eq!(
                refused.result["error"]["message"],
                "NUVO cannot save this chat: the disk is full. Make room, then go on."
            );
            assert!(seen.try_recv().is_err());
            host.stop();

            let mut host = Host::start(home, &address, "m", &[]);
            let opened = load(&mut host, &session, project.path());
            assert_eq!(opened.text("user_message_chunk"), "First");
            assert_eq!(opened.text("agent_message_chunk"), "One.");
            fs::remove_file(filler).unwrap();
            let third = host.prompt(&session, "Third", "no");
            assert!(third.text("agent_message_chunk").starts_with("Three."));
            host.stop();
            let mut host = Host::start(home, &address, "m", &[]);
            let opened = load(&mut host, &session, project.path());
            assert_eq!(opened.text("user_message_chunk"), "FirstThird");
            assert_eq!(opened.text("agent_message_chunk"), "One.Three.");
            host.stop();
        },
    );
}

#[test]
fn a_full_disk_while_the_model_answers_says_so_and_go_on_works() {
    small_disk::mounted(
        "worst::a_full_disk_while_the_model_answers_says_so_and_go_on_works",
        |home| {
            let project = tempfile::tempdir().unwrap();
            let (ready, reached) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let (address, seen) = model(vec![
                Say::Gated(vec![text_delta(&"Half of ".repeat(3000))], ready, gate),
                Say::Text("Again."),
            ]);
            let mut host = Host::start(home, &address, "m", &[]);
            let session = host.open(project.path());
            send_prompt(&mut host, &session);
            wait_for(&mut host, |m| {
                m["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Half of"))
            });
            reached.recv_timeout(Duration::from_secs(60)).unwrap();
            let filler = small_disk::fill(home);
            release.send(()).unwrap();
            // The person saw the answer and reads why it is not kept.
            let ended = wait_for(&mut host, |m| m["id"] == "turn");
            assert_eq!(
                ended["error"]["message"],
                "NUVO cannot save this chat: the disk is full. Make room, then go on."
            );
            fs::remove_file(filler).unwrap();
            let turn = host.prompt(&session, "Go on", "no");
            assert_eq!(
                turn.text("agent_message_chunk"),
                "Again.",
                "{}",
                turn.result
            );
            // The model is told no half answer; it ran no tool, so nothing runs twice.
            let (_, body) = seen.try_iter().last().unwrap();
            let told = body["messages"].to_string();
            assert!(
                told.contains("Go on") && !told.contains("Half of"),
                "{told}"
            );
            host.stop();
        },
    );
}

#[test]
fn a_review_on_a_full_disk_names_the_disk_not_the_git_changes() {
    small_disk::mounted(
        "worst::a_review_on_a_full_disk_names_the_disk_not_the_git_changes",
        |home| {
            let project = review_project();
            let path = project.path();
            let findings = r#"[{"severity":"high","file":"main.rs","line":1,"message":"The entry point is missing."}]"#;
            let (address, seen) = model(vec![Say::Text("Ready."), Say::Text(findings)]);
            let mut host = review_host(home, &address);
            let session = host.open(path);
            assert!(
                host.prompt(&session, "Ready.", "no")
                    .text("agent_message_chunk")
                    .starts_with("Ready.")
            );
            fs::write(path.join("main.rs"), "fn after_chat() {}\n").unwrap();
            let filler = small_disk::fill(home);
            let first = host
                .prompt(&session, "/review", "no")
                .text("agent_message_chunk");
            fs::remove_file(filler).unwrap();
            let second = host
                .prompt(&session, "/review", "no")
                .text("agent_message_chunk");
            // No model is asked for the refused one, and the later one shows its findings.
            assert_eq!(seen.try_iter().count(), 2);
            assert!(second.contains("main.rs:1"), "{second}");
            // The person is told that the disk is full, not that the project's Git could not be read.
            assert!(
                first.contains("the disk is full. Make room, then go on."),
                "{first}"
            );
            assert!(!first.contains("go on.,"), "{first}");
            host.stop();
        },
    );
}

/// The first message found no room for the list of private files. Later there is room again.
#[test]
fn a_review_works_again_after_the_first_look_could_not_be_saved() {
    let (home, project) = (tempfile::tempdir().unwrap(), review_project());
    let path = project.path();
    let findings = r#"[{"severity":"high","file":"main.rs","line":1,"message":"The entry point is missing."}]"#;
    let (address, _) = model(vec![Say::Text("Ready."), Say::Text(findings)]);
    let mut host = review_host(home.path(), &address);
    let session = host.open(path);
    let blocked = home.path().join(format!("chats/{session}.private.new"));
    fs::create_dir(&blocked).unwrap();
    host.prompt(&session, "Ready.", "no");
    fs::remove_dir(blocked).unwrap();
    fs::write(path.join("main.rs"), "fn after_chat() {}\n").unwrap();
    let shown = host
        .prompt(&session, "/review", "no")
        .text("agent_message_chunk");
    assert!(shown.contains("main.rs:1"), "{shown}");
    host.stop();
}

#[test]
fn a_stop_and_a_model_change_on_a_full_disk_say_what_happened() {
    small_disk::mounted(
        "worst::a_stop_and_a_model_change_on_a_full_disk_say_what_happened",
        |home| {
            let project = tempfile::tempdir().unwrap();
            let (ready, reached) = mpsc::channel();
            let (release, gate) = mpsc::channel();
            let (address, _) = model(vec![
                Say::Text("First."),
                Say::Gated(vec![text_delta(&"Half ".repeat(3000))], ready, gate),
                Say::Text("Later."),
            ]);
            let models = r#"[{"id":"local/worker","format":"chat_completions"},{"id":"local/other","format":"chat_completions"}]"#;
            let mut host = Host::start(home, &address, "worker", &[("NUVO_MODELS", models)]);
            let session = host.open(project.path());
            host.prompt(&session, "First", "no");
            send_prompt(&mut host, &session);
            wait_for(&mut host, |m| {
                m["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Half"))
            });
            reached.recv_timeout(Duration::from_secs(60)).unwrap();
            let filler = small_disk::fill(home);
            stop(&mut host, &session);
            // The answer stops; the person reads why what came of it is not kept.
            let stopped = wait_for(&mut host, |m| m["id"] == "turn");
            assert_eq!(
                stopped["error"]["message"],
                "NUVO cannot save this chat: the disk is full. Make room, then go on."
            );
            drop(release);
            // A model chosen meanwhile is not changed, and the person reads why.
            let chosen = host.request(
                "session/set_config_option",
                json!({"sessionId": session, "configId": "model", "value": "local/other"}),
                "no",
            );
            assert_eq!(
                chosen.result["error"]["message"],
                "NUVO cannot save this chat's model: the disk is full. Make room, then go on."
            );
            fs::remove_file(filler).unwrap();
            let turn = host.prompt(&session, "Go on", "no");
            assert_eq!(
                turn.text("agent_message_chunk"),
                "Later.",
                "{}",
                turn.result
            );
            assert_eq!(
                turn.result["result"]["_meta"]["kaidera"]["model"],
                "local/worker"
            );
            host.stop();
        },
    );
}

#[test]
fn a_full_disk_while_a_chat_is_shortened_gives_no_advice_about_models() {
    small_disk::mounted(
        "worst::a_full_disk_while_a_chat_is_shortened_gives_no_advice_about_models",
        |home| {
            let project = tempfile::tempdir().unwrap();
            saved_chat(
                home,
                &[
                    json!({"kind":"user","text":"word ".repeat(6_000)}),
                    json!({"kind":"assistant","text":"Early answer."}),
                ],
            );
            let (address, seen) = model(vec![
                Say::Text("Summary."),
                Say::Text("Here."),
                Say::Text("Summary."),
                Say::Text("Here."),
            ]);
            let mut host = Host::start(home, &address, "m", &SMALL);
            load(&mut host, "chat", project.path());
            let filler = small_disk::fill(home);
            let first = host.prompt("chat", "Go on", "no");
            // One summary was asked for; the person is told only what to do about the disk.
            assert_eq!(
                first.result["error"]["message"],
                "NUVO cannot save this chat: the disk is full. Make room, then go on."
            );
            fs::remove_file(filler).unwrap();
            let second = host.prompt("chat", "Go on", "no");
            assert_eq!(
                second.result["result"]["stopReason"], "end_turn",
                "{}",
                second.result
            );
            assert_eq!(seen.try_iter().count(), 3, "two summaries and one answer");
            host.stop();
        },
    );
}

/// One question with a picture, one call that reads a picture, one answer, in each format.
fn picture_turn(model: &str, turn: usize) -> [Say; 2] {
    let (id, answer) = (format!("call_{turn}"), format!("Answer {turn}."));
    let path = r#"{"path":"dot.gif"}"#;
    match model {
        "chat/other" => {
            let call = json!({"index":0, "id":id, "function":{"name":"read", "arguments":path}});
            let called = json!({"reasoning_content":"plain-thought", "tool_calls":[call]});
            [
                Say::Events(vec![json!({"choices":[{"delta":called}]})]),
                Say::Events(vec![text_delta(&answer)]),
            ]
        }
        "strict/other" => {
            let thought = json!({"type":"reasoning", "id":format!("rs_{turn}"), "encrypted_content":"encrypted-thought", "summary":[]});
            let call =
                json!({"type":"function_call", "call_id":id, "name":"read", "arguments":path});
            [
                Say::Events(vec![
                    json!({"type":"response.output_item.done", "output_index":0, "item":thought}),
                    json!({"type":"response.output_item.added", "output_index":1, "item":call}),
                    json!({"type":"response.output_item.done", "output_index":1, "item":call}),
                    completed(),
                ]),
                Say::Events(vec![
                    json!({"type":"response.output_text.delta", "delta":answer}),
                    completed(),
                ]),
            ]
        }
        _ => {
            let thought = claude_thought(&format!("signed-thought-{turn}"));
            [
                claude_turn("tool_use", vec![thought, claude_read(&id, "dot.gif")]),
                claude_turn("end_turn", vec![claude_text(&answer)]),
            ]
        }
    }
}

#[test]
fn a_chat_moves_through_all_three_formats_with_calls_and_pictures_behind_it() {
    const CLAUDE: &str = "strict/claude-opus-5-6";
    // Every change from one format to another is made once.
    for models in [
        ["chat/other", "strict/other", CLAUDE, "chat/other"],
        [CLAUDE, "strict/other", "chat/other", CLAUDE],
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(project.path().join("dot.gif"), scripted::GIF_BYTES).unwrap();
        let script = models
            .iter()
            .enumerate()
            .flat_map(|(turn, model)| picture_turn(model, turn));
        let (url, seen) = claude::model(script.collect());
        let mut host = Host::kos(home.path());
        set_account(&mut host, &claude_account(&url));
        let chat = json!([{"id":"other", "format":"openai-chat-completions"}]);
        set_account(&mut host, &account("chat", &url, json!({}), chat));
        let session = host.open(project.path());
        for (turn, model) in models.iter().enumerate() {
            assert!(choose_model(&mut host, &session, model)["result"].is_object());
            let picture =
                json!({"type":"image", "mimeType":"image/gif", "data":scripted::GIF_DATA});
            let prompt = json!([{"type":"text", "text":format!("Question {turn}")}, picture]);
            let done = prompt_blocks(&mut host, &session, prompt);
            let answer = done.text("agent_message_chunk");
            assert_eq!(answer, format!("Answer {turn}."), "{}", done.result);
            for asked in 0..2 {
                let (head, body) = seen.recv_timeout(Duration::from_secs(60)).unwrap();
                assert_paired(&body);
                let said = body.to_string();
                let (kind, own) = match *model {
                    "chat/other" => ("image_url", "plain-thought"),
                    "strict/other" => ("input_image", "encrypted-thought"),
                    _ => ("image", "signed-thought"),
                };
                assert_eq!(
                    said.matches(&format!("\"type\":\"{kind}\"")).count(),
                    2 * turn + 1 + asked,
                    "{head}"
                );
                for before in 0..turn {
                    assert!(said.contains(&format!("Question {before}")), "{said}");
                    assert!(said.contains(&format!("Answer {before}.")), "{said}");
                }
                // What a model thought goes back to nobody else.
                for thought in ["plain-thought", "encrypted-thought", "signed-thought"] {
                    assert!(thought == own || !said.contains(thought), "{said}");
                }
            }
        }
        host.stop();
    }
}

fn plain(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// Kimi numbers its calls like this. Anthropic takes only letters, digits, `_` and `-`, and each
/// id once in a chat.
#[test]
fn a_chat_with_calls_of_kimi_goes_on_with_claude() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.txt"), "contents").unwrap();
    let call = || {
        let call = json!({"index":0, "id":"functions.read:0", "function":{"name":"read", "arguments":"{\"path\":\"a.txt\"}"}});
        Say::Events(vec![json!({"choices":[{"delta":{"tool_calls":[call]}}]})])
    };
    let (address, seen) = model(vec![
        call(),
        Say::Text("One."),
        call(),
        Say::Text("Two."),
        Say::Events(anthropic_text("Three.")),
    ]);
    let mut host = Host::kos(home.path());
    let kimi = json!([{"id":"kimi", "format":"openai-chat-completions"}]);
    set_account(&mut host, &account("open", &address, json!({}), kimi));
    set_account(&mut host, &anthropic_account(&address, json!({})));
    let session = host.open(project.path());
    choose_model(&mut host, &session, "open/kimi");
    host.prompt(&session, "First", "no");
    host.prompt(&session, "Second", "no");
    choose_model(&mut host, &session, "anthropic/claude");
    let turn = host.prompt(&session, "Third", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Three.");
    host.stop();
    let body = seen.try_iter().last().unwrap().1;
    for message in body["messages"].as_array().unwrap() {
        let (calls, results) = calls_and_results(message);
        for id in calls.iter().chain(&results) {
            assert!(plain(id), "{id}");
        }
    }
    assert_paired(&body);
}

/// Open models sometimes run the name of a tool together with their own marks. OpenAI and
/// Anthropic refuse a chat with such a name in it, every time.
#[test]
fn an_odd_tool_name_does_not_end_the_chat() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let script = vec![
        Say::Call("read<|channel|>commentary", json!({"path":"a.txt"})),
        Say::Text("Fine."),
    ];
    let (address, _seen) = scripted::model_with(script, |_, body, say| {
        let messages = body["messages"].as_array().unwrap().iter();
        let mut calls = messages.flat_map(|m| m["tool_calls"].as_array().into_iter().flatten());
        if calls.all(|call| plain(call["function"]["name"].as_str().unwrap())) {
            return say;
        }
        let why =
            "Invalid 'messages[2].tool_calls[0].function.name': string does not match pattern.";
        Say::Error(400, json!({"error":{"message":why}}))
    });
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read it", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Fine.", "{}", turn.result);
    host.stop();
}

#[test]
fn calls_with_the_same_id_are_told_apart_and_the_chat_can_be_shortened() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("big.txt"), "word ".repeat(9_000)).unwrap();
    let calls: Vec<Value> = (0..12)
        .map(|index| json!({"index":index, "id":"call_0", "function":{"name":"read", "arguments":"{\"path\":\"big.txt\"}"}}))
        .collect();
    let (address, seen) = model(vec![
        Say::Events(vec![json!({"choices":[{"delta":{"tool_calls":calls}}]})]),
        Say::Text("They hold only words."),
        Say::Text("Fine."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &SMALL);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read them", "no");
    assert!(
        turn.text("agent_message_chunk").ends_with("Fine."),
        "{}",
        turn.result
    );
    host.stop();
    for (_, body) in seen.try_iter() {
        assert_paired(&body);
    }
}

/// Some small servers count from the start in each answer. An app takes the second `call_0` for
/// the first, and the person never sees that a command runs.
#[test]
fn a_number_a_server_gives_twice_in_a_chat_stands_for_one_call_only() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.txt"), "contents").unwrap();
    let call = || {
        let call = json!({"index":0, "id":"call_0", "function":{"name":"read", "arguments":"{\"path\":\"a.txt\"}"}});
        Say::Events(vec![json!({"choices":[{"delta":{"tool_calls":[call]}}]})])
    };
    let (address, seen) = model(vec![
        call(),
        call(),
        Say::Text("Fine."),
        call(),
        Say::Text("Fine."),
    ]);
    let shown = |turn: &Turn| -> Vec<Value> {
        let calls = turn
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call");
        calls.map(|call| call["toolCallId"].clone()).collect()
    };
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let mut numbers = shown(&host.prompt(&session, "Read it", "no"));
    host.stop();
    // Also in a chat that was closed and opened again.
    let mut host = Host::start(home.path(), &address, "m", &[]);
    load(&mut host, &session, project.path());
    numbers.extend(shown(&host.prompt(&session, "Again", "no")));
    host.stop();
    assert_eq!(numbers.len(), 3);
    assert_eq!(numbers[0], "call_0");
    assert!(numbers[1] != numbers[0] && numbers[2] != numbers[0] && numbers[1] != numbers[2]);
    for (_, body) in seen.try_iter() {
        assert_paired(&body);
    }
}

/// In a chat that an older NUVO saved, the same number stands for two commands.
#[test]
fn an_old_chat_with_a_number_twice_shows_each_command_with_its_own_result() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let call = |command: &str| {
        let arguments = json!({"command": command}).to_string();
        json!({"id": "call_0", "name": "bash", "arguments": arguments})
    };
    let result = |text: &str| json!({"kind":"result", "id":"call_0", "text":text, "ok":true});
    let old = saved_chat(
        home.path(),
        &[
            json!({"kind":"user", "text":"Where am I?"}),
            json!({"kind":"assistant", "text":"", "calls":[call("pwd")]}),
            result("/here"),
            json!({"kind":"assistant", "text":"", "calls":[call("git status"), call("ls")]}),
            result("clean"),
            result("a.txt"),
            json!({"kind":"assistant", "text":"Here."}),
        ],
    );
    let (address, seen) = model(vec![Say::Text("Fine.")]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let opened = load(&mut host, "chat", project.path());
    let of = |kind: &str, field: fn(&Value) -> &Value| -> Vec<(String, String)> {
        let some = opened.updates.iter().filter(|u| u["sessionUpdate"] == kind);
        some.map(|u| {
            let id = u["toolCallId"].as_str().unwrap().to_owned();
            (id, field(u).as_str().unwrap().to_owned())
        })
        .collect()
    };
    let calls = of("tool_call", |u| &u["rawInput"]["command"]);
    let results = of("tool_call_update", |u| &u["content"][0]["content"]["text"]);
    let pairs: Vec<_> = calls.iter().zip(&results).collect();
    let ids: HashSet<_> = calls.iter().map(|(id, _)| id).collect();
    assert_eq!((ids.len(), results.len()), (3, 3), "{pairs:?}");
    for (id, command) in &calls {
        let (_, text) = results.iter().find(|(result, _)| result == id).unwrap();
        let wanted = match command.as_str() {
            "pwd" => "/here",
            "ls" => "a.txt",
            _ => "clean",
        };
        assert_eq!(text, wanted, "{command}");
    }
    assert_eq!(calls[0].0, "call_0");
    host.prompt("chat", "Go on", "no");
    host.stop();
    assert_paired(&seen.recv().unwrap().1);
    // What was saved stays as it was.
    let now = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
    assert!(now.starts_with(&old));
}

/// The new question alone is more than half of what the model reads, so no target of NUVO's fits,
/// but the shortened chat does.
#[test]
fn a_shortened_chat_is_sent_also_when_nothing_more_can_go() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut items = Vec::new();
    for at in 0..21 {
        items.push(json!({"kind":"user", "text":format!("Part {at}. {}", "word ".repeat(1_200))}));
        items.push(json!({"kind":"assistant", "text":"Fine."}));
    }
    saved_chat(home.path(), &items);
    let script = (0..40).map(|_| Say::Text("Fine.")).collect();
    let (address, seen) = scripted::model_with(script, move |_, body, say| {
        if body.to_string().len() <= 70_000 {
            return say;
        }
        Say::Error(
            400,
            json!({"error":{"code":"context_length_exceeded", "message":"Too long."}}),
        )
    });
    let mut host = Host::start(home.path(), &address, "m", &[]);
    load(&mut host, "chat", project.path());
    let question = format!("And now? {}", "paste ".repeat(7_500));
    let turn = host.prompt("chat", &question, "no");
    host.stop();
    assert!(
        turn.text("agent_message_chunk").ends_with("Fine."),
        "{}",
        turn.result
    );
    let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert!(sent.last().unwrap().to_string().contains(question.trim()));
    assert!(sent.len() < 20, "{} requests", sent.len());
}

/// For example after a change from a large model to one on the person's own computer. Nobody says
/// how much that one reads.
#[test]
fn a_long_chat_gets_as_short_as_a_much_smaller_model_needs_it() {
    const READS: usize = 60_000;
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut taken = 0;
    let script = (0..60).map(|_| Say::Text("Fine.")).collect();
    let (address, seen) = scripted::model_with(script, move |_, body, say| {
        if taken < 8 {
            taken += 1;
            return say;
        }
        if body.to_string().len() <= READS {
            return say;
        }
        Say::Error(
            400,
            json!({"error":{"code":"context_length_exceeded", "message":"Too long."}}),
        )
    });
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    for at in 0..8 {
        let words = format!("Part {at}. {}", "word ".repeat(8_000));
        host.prompt(&session, &words, "no");
    }
    let turn = host.prompt(&session, "And now?", "no");
    host.stop();
    assert!(
        turn.text("agent_message_chunk").ends_with("Fine."),
        "{}",
        turn.result
    );
    let sent: Vec<_> = seen.try_iter().skip(8).map(|(_, body)| body).collect();
    let last = sent.last().unwrap().to_string();
    assert!(last.len() <= READS && last.contains("And now?"), "{last}");
    assert!(sent.len() < 20, "{} requests", sent.len());
}

#[test]
fn a_very_long_chat_is_shortened_twice_and_goes_on() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.txt"), "contents").unwrap();
    // As full as the model says it is.
    let full = |answer: &str| {
        let usage = json!({"choices":[], "usage":{"prompt_tokens":5500, "completion_tokens":10}});
        Say::Events(vec![text_delta(answer), usage])
    };
    let (address, seen) = model(vec![
        full("Answer one."),
        Say::Text("Summary one."),
        Say::Call("read", json!({"path":"a.txt"})),
        full("Answer two."),
        Say::Text("Summary two."),
        full("Answer three."),
        Say::Text("Answer four."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &SMALL);
    let session = host.open(project.path());
    let question = |name: &str| format!("Question {name} {}", "word ".repeat(1_600));
    for (name, notices) in [("one", 0), ("two", 1), ("three", 1)] {
        let turn = host.prompt(&session, &question(name), "no");
        let said = turn.text("agent_message_chunk");
        assert_eq!(said.matches("was summarized").count(), notices, "{said}");
        assert!(
            said.ends_with(&format!("Answer {name}.")),
            "{}",
            turn.result
        );
    }
    host.stop();

    // Opened again, all of it is there to read, and the model goes on from the last summary.
    let mut host = Host::start(home.path(), &address, "m", &SMALL);
    let opened = load(&mut host, &session, project.path());
    assert_eq!(
        opened.text("user_message_chunk"),
        ["one", "two", "three"].map(question).concat()
    );
    assert_eq!(
        opened.text("agent_message_chunk"),
        "Answer one.Answer two.Answer three."
    );
    let turn = host.prompt(&session, "Question four", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Answer four.");
    host.stop();

    let bodies: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(bodies.len(), 7);
    bodies.iter().for_each(assert_paired);
    let said: Vec<_> = bodies.iter().map(|b| b["messages"].to_string()).collect();
    assert!(said[1].contains("Question one") && !said[2].contains(&question("one")));
    assert!(said[2].contains("Summary one.") && said[2].contains(&question("two")));
    // The second summary is made from the first one and what came since.
    for part in ["Summary one.", "Question two", "Answer two."] {
        assert!(said[4].contains(part), "{part}: {}", said[4]);
    }
    for last in &said[5..] {
        assert!(last.contains("Summary two.") && last.contains(&question("three")));
        assert!(!last.contains("Summary one.") && !last.contains(&question("two")));
        // What the user wrote is known by its first words, also after two summaries.
        assert!(last.contains("Question one") && last.contains("Question two"));
    }
}

#[test]
fn two_chats_at_once_keep_to_their_own_accounts() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut host = Host::kos(home.path());
    let mut sides = Vec::new();
    for (name, first, next) in [
        ("one", "Blue.", "Blue again."),
        ("two", "Red.", "Red again."),
    ] {
        let (ready, reached) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (address, seen) = model(vec![
            Say::Gated(vec![text_delta(first)], ready, gate),
            Say::Text(next),
        ]);
        let models = json!([{"id":"m", "format":"openai-chat-completions"}]);
        let key = json!({"api-key": format!("key-of-{name}")});
        set_account(&mut host, &account(name, &address, key, models));
        let session = host.open(project.path());
        assert!(choose_model(&mut host, &session, &format!("{name}/m"))["result"].is_object());
        host.send(
            &json!({"jsonrpc":"2.0", "id":name, "method":"session/prompt", "params":{
            "sessionId":session, "prompt":[{"type":"text", "text":format!("Asked in {name}")}]}}),
        );
        sides.push((name, session, first, seen, reached, release));
    }
    for (.., reached, _) in &sides {
        reached.recv_timeout(Duration::from_secs(60)).unwrap();
    }
    // Both answers are on their way. A chat that answers takes no second question, and says so.
    let busy = host.prompt(&sides[0].1, "Too early", "no");
    let why = busy.result["error"]["message"].as_str().unwrap();
    assert!(why.contains("still answering"), "{why}");
    // One account goes away; neither answer is cut.
    disable(&mut host, "one");
    for (.., release) in sides.iter().rev() {
        release.send(()).unwrap();
    }
    let mut open = 2;
    while open > 0 {
        let message = next_message(&mut host);
        if matches!(message["id"].as_str(), Some("one" | "two")) {
            assert_eq!(message["result"]["stopReason"], "end_turn", "{message}");
            open -= 1;
        }
    }
    let gone = host.prompt(&sides[0].1, "And now?", "no");
    assert_eq!(
        gone.result["error"]["data"]["kaidera"],
        json!({"kind":"model_gone", "providerId":"one", "model":"one/m"})
    );
    let turn = host.prompt(&sides[1].1, "And now?", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Red again.");
    let wire = host.stop();
    for ((name, session, first, seen, ..), requests) in sides.iter().zip([1, 2]) {
        let shown: String = wire
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|message| message["params"]["sessionId"] == session.as_str())
            .filter_map(|m| {
                m["params"]["update"]["content"]["text"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        assert!(shown.starts_with(first), "{shown}");
        let asked: Vec<_> = seen.try_iter().collect();
        assert_eq!(asked.len(), requests);
        let saved = fs::read_to_string(home.path().join(format!("chats/{session}.jsonl"))).unwrap();
        for (head, body) in asked {
            assert!(head.contains(&format!("api-key: key-of-{name}")));
            assert!(body.to_string().contains(&format!("Asked in {name}")));
        }
        let other = if *name == "one" { "two" } else { "one" };
        assert!(saved.contains(first) && !saved.contains(&format!("Asked in {other}")));
    }
}

#[test]
fn an_account_changed_in_the_middle_of_an_answer_lets_it_end_and_counts_for_the_next() {
    for removed in [false, true] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ready, _reached) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (old, seen_old) = model(vec![Say::Gated(
            vec![text_delta("The whole answer.")],
            ready,
            gate,
        )]);
        let (new, seen_new) = model(vec![Say::Text("From the new one.")]);
        let offered = |address: &str, key: &str| {
            let models = json!([{"id":"m", "format":"openai-chat-completions"}]);
            account("a", address, json!({"api-key": key}), models)
        };
        let mut host = Host::kos(home.path());
        set_account(&mut host, &offered(&old, "old-key"));
        let session = host.open(project.path());
        send_prompt(&mut host, &session);
        wait_for(&mut host, |m| {
            m["params"]["update"]["content"]["text"] == "The whole answer."
        });
        if removed {
            disable(&mut host, "a");
        } else {
            set_account(&mut host, &offered(&new, "new-key"));
        }
        release.send(()).unwrap();
        let end = wait_for(&mut host, |m| m["id"] == "turn");
        assert_eq!(end["result"]["stopReason"], "end_turn", "{end}");
        if removed {
            let gone = host.prompt(&session, "Nobody there", "no");
            assert_eq!(
                gone.result["error"]["data"]["kaidera"]["kind"],
                "model_gone"
            );
            assert!(seen_new.try_recv().is_err());
            // The same account comes back: the chat goes on without another choice.
            set_account(&mut host, &offered(&new, "new-key"));
        }
        let turn = host.prompt(&session, "Go on", "no");
        assert_eq!(turn.text("agent_message_chunk"), "From the new one.");
        host.stop();
        assert_eq!(seen_old.try_iter().count(), 1);
        let (head, body) = seen_new.recv_timeout(Duration::from_secs(60)).unwrap();
        assert!(head.contains("api-key: new-key") && !head.contains("old-key"));
        let said = body["messages"].to_string();
        assert!(said.contains("The whole answer."), "{said}");
        assert_eq!(said.contains("Nobody there"), removed, "{said}");
    }
}

#[test]
fn an_account_removed_during_a_command_leaves_a_chat_that_another_model_can_take_over() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"bash -c 'echo it ran'"})),
        Say::Events(anthropic_text("I take over.")),
    ]);
    let mut host = Host::kos(home.path());
    let models = json!([{"id":"m", "format":"openai-chat-completions"}]);
    set_account(&mut host, &account("a", &address, json!({}), models));
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    set_account(&mut host, &anthropic_account(&address, json!({})));
    disable(&mut host, "a");
    allow(&mut host, &asked);
    let end = wait_for(&mut host, |m| m["id"] == "turn");
    assert_eq!(
        end["error"]["data"]["kaidera"]["kind"], "model_gone",
        "{end}"
    );
    next_body(&seen);
    assert!(seen.try_recv().is_err());
    choose_model(&mut host, &session, "anthropic/claude");
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "I take over.");
    host.stop();
    let body = next_body(&seen);
    assert_paired(&body);
    assert!(body.to_string().contains("it ran"));
}

#[test]
fn a_model_chosen_in_the_middle_of_an_answer_counts_for_the_next_one() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"bash -c 'echo it ran'"})),
        Say::Text("Done."),
        Say::Events(anthropic_text("Now me.")),
    ]);
    let mut host = Host::kos(home.path());
    let models = json!([{"id":"m", "format":"openai-chat-completions"}]);
    set_account(&mut host, &account("a", &address, json!({}), models));
    set_account(&mut host, &anthropic_account(&address, json!({})));
    let session = host.open(project.path());
    choose_model(&mut host, &session, "a/m");
    send_prompt(&mut host, &session);
    let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    assert!(choose_model(&mut host, &session, "anthropic/claude")["result"].is_object());
    allow(&mut host, &asked);
    let end = wait_for(&mut host, |m| m["id"] == "turn");
    assert_eq!(end["result"]["_meta"]["kaidera"]["model"], "a/m", "{end}");
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Now me.");
    host.stop();
    let bodies: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    let asked: Vec<_> = bodies.iter().map(|body| &body["model"]).collect();
    assert_eq!(asked, ["m", "m", "claude"]);
    bodies.iter().for_each(assert_paired);
}

/// An app that lost its window opens the chat anew while NUVO still answers in it.
#[test]
fn a_chat_opened_again_during_its_answer_keeps_what_was_said() {
    let mut at = midway("answer");
    let opened = load(&mut at.host, &at.session, at.project.path());
    assert_eq!(opened.text("user_message_chunk"), "Start");
    assert_eq!(opened.text("agent_message_chunk"), "Half");
    drop(at.release);
    let told = goes_on(&mut at.host, &at.session, &at.seen, "answer");
    assert_eq!(told.matches("Half").count(), 1, "{told}");
    at.host.stop();
}

#[test]
fn rubbish_ends_an_answer_with_a_sentence_and_never_the_chat() {
    let page = |body: &[u8]| {
        let head = b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n";
        Say::Bytes([head, body].concat())
    };
    let all = || {
        vec![
            page(b""),
            page(b"<html><body>Rubbish: sign in to this network</body></html>"),
            page(b"data: Rubbish\n\n"),
            page(b"data: 5\n\ndata: null\n\ndata: []\n\ndata: \"Rubbish\"\n\n"),
            page(b"data: \xff\xfe\0\n\n"),
            page(br#"data: {"choices":[{"delta":{"con"#),
            page(&[b"x".repeat(100_000), b"\n".to_vec()].concat()),
        ]
    };
    let events = |events: Value| Say::Events(events.as_array().unwrap().clone());
    for (format, own, good) in [
        (
            "openai-chat-completions",
            vec![
                events(json!([{"choices":"x", "usage":"y", "model":7}])),
                events(
                    json!([{"choices":[{"delta":{"content":5, "tool_calls":"x", "refusal":1}}]}]),
                ),
                events(
                    json!([{"choices":[{"delta":{"tool_calls":[5, {"index":-1}, {"index":99_999_999_999_u64, "id":7, "function":"x"}]}}]}]),
                ),
            ],
            vec![text_delta("Fine.")],
        ),
        (
            "openai-responses",
            vec![
                events(
                    json!([{"type":"response.output_item.done", "output_index":3, "item":{"type":"function_call", "name":"read"}}]),
                ),
                events(json!([{"type":"response.completed", "response":5}])),
                events(json!([{"type":"response.failed", "response":null}])),
            ],
            vec![
                json!({"type":"response.output_text.delta", "delta":"Fine."}),
                completed(),
            ],
        ),
        (
            "anthropic-messages",
            vec![
                events(
                    json!([{"type":"content_block_delta", "index":4, "delta":{"type":"text_delta", "text":"x"}}]),
                ),
                events(json!([{"type":"message_stop"}])),
                events(json!([{"type":"content_block_start", "content_block":5}])),
            ],
            anthropic_text("Fine."),
        ),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rubbish: Vec<Say> = all().into_iter().chain(own).collect();
        let count = rubbish.len();
        let script = rubbish
            .into_iter()
            .flat_map(|say| [say, Say::Events(good.clone())]);
        let (address, seen) = model(script.collect());
        let mut host = Host::kos(home.path());
        let models = json!([{"id":"m", "format":format}]);
        set_account(&mut host, &account("a", &address, json!({}), models));
        let session = host.open(project.path());
        let mut empty = Vec::new();
        for case in 0..count {
            let bad = host.prompt(&session, "Go", "no");
            // After an answer without a word NUVO asks once more by itself.
            if bad.text("agent_message_chunk") == "Fine." {
                empty.push(case);
                continue;
            }
            let why = bad.result["error"]["message"].as_str().unwrap_or_default();
            assert!(why.ends_with(['.', ')']), "{format} {case}: {}", bad.result);
            assert!(!why.contains("Rubbish"), "{format} {case}: {why}");
            assert_eq!(bad.text("agent_message_chunk"), "", "{format} {case}");
            let turn = host.prompt(&session, "Again", "no");
            let answer = turn.text("agent_message_chunk");
            assert_eq!(answer, "Fine.", "{format} {case}: {}", turn.result);
        }
        host.stop();
        let own: &[usize] = match format {
            // The other form says nothing about its end, so that is a fault and no empty answer.
            "openai-responses" => &[8],
            _ => &[],
        };
        assert_eq!(empty, own, "{format}");
        let bodies: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
        // Nothing the provider took is sent twice.
        assert_eq!(bodies.len(), 2 * count, "{format}");
        bodies.iter().for_each(assert_paired);
        let log = fs::read_to_string(home.path().join("nuvo.stderr")).unwrap();
        assert!(!log.contains("panicked"), "{log}");
    }
}

#[test]
fn a_call_that_is_rubbish_goes_back_to_the_model() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let calls: Vec<Value> = [
        ("no_such_tool", "{}"),
        ("read", "not json"),
        ("no_such_tool", "{}"),
        ("read", "[1]"),
        ("no_such_tool", "{}"),
        ("write", "{\"path\":5}"),
        ("no_such_tool", "{}"),
        ("bash", ""),
    ]
    .into_iter()
    .enumerate()
    .map(|(index, (name, arguments))| {
        json!({"index":index, "function":{"name":name, "arguments":arguments}})
    })
    .collect();
    let count = calls.len();
    let (address, seen) = model(vec![
        Say::Events(vec![json!({"choices":[{"delta":{"tool_calls":calls}}]})]),
        Say::Text("Fine."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Go", "once");
    assert_eq!(turn.text("agent_message_chunk"), "Fine.");
    assert!(turn.asked.is_empty());
    let failed = turn.updates.iter().filter(|u| u["status"] == "failed");
    assert_eq!(failed.count(), count);
    host.stop();
    let body = seen.try_iter().last().unwrap().1;
    assert_paired(&body);
    for message in body["messages"].as_array().unwrap() {
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            let arguments = call["function"]["arguments"].as_str().unwrap();
            assert!(
                serde_json::from_str::<Value>(arguments)
                    .unwrap()
                    .is_object()
            );
        }
    }
}

#[test]
fn stop_in_the_middle_of_a_call_runs_nothing_in_any_format() {
    let input = r#"{"command":"touch never"}"#;
    let call = json!({"type":"function_call", "call_id":"c", "name":"bash", "arguments":input});
    for (format, begun) in [
        (
            "openai-responses",
            vec![
                json!({"type":"response.output_item.added", "output_index":0, "item":call}),
                json!({"type":"response.output_item.done", "output_index":0, "item":call}),
            ],
        ),
        (
            "anthropic-messages",
            vec![
                anthropic_start(json!({"input_tokens":3, "output_tokens":0})),
                anthropic_block(0, claude_text("Half")),
                anthropic_close(0),
                anthropic_block(
                    1,
                    json!({"type":"tool_use", "id":"c", "name":"bash", "input":{"command":"touch never"}}),
                ),
                anthropic_close(1),
            ],
        ),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (ready, reached) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        // Refused without another try, so the end comes at once.
        let (address, seen) = model(vec![
            Say::Gated(begun, ready, gate),
            Say::Error(400, json!({"error":{"message":"no"}})),
        ]);
        let mut host = Host::kos(home.path());
        let models = json!([{"id":"m", "format":format}]);
        set_account(&mut host, &account("a", &address, json!({}), models));
        let session = host.open(project.path());
        send_prompt(&mut host, &session);
        reached.recv_timeout(Duration::from_secs(60)).unwrap();
        stop(&mut host, &session);
        let end = wait_for(&mut host, |m| m["id"] == "turn");
        assert_eq!(end["result"]["stopReason"], "cancelled", "{format}: {end}");
        drop(release);
        host.prompt(&session, "Go on", "once");
        host.stop();
        assert!(!project.path().join("never").exists(), "{format}");
        let said = seen.try_iter().last().unwrap().1;
        assert_paired(&said);
        let messages = said.get("messages").or(said.get("input")).unwrap();
        assert!(!messages.to_string().contains("touch never"), "{messages}");
    }
}

#[test]
fn a_message_taken_during_an_answer_that_fails_waits_for_the_next_one() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (release, gate) = mpsc::channel();
    let (address, seen) = model(vec![
        Say::GatedError(400, json!({"error":{"message":"No."}}), gate),
        Say::Text("Both."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    next_body(&seen);
    let taken = steer(&mut host, &session, "Steered");
    assert_eq!(taken["result"]["outcome"], "injected");
    release.send(()).unwrap();
    let mut told = false;
    let end = wait_for(&mut host, |m| {
        told |= m.to_string().contains("It is saved; write again to go on.");
        m["id"] == "turn"
    });
    assert!(end["error"].is_object() && told, "{end}");
    let turn = host.prompt(&session, "Go on", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Both.");
    host.stop();
    let body = next_body(&seen);
    assert_eq!(body["messages"][1]["content"], "Start\n\nSteered\n\nGo on");
}

/// Such as Ollama or llama.cpp on the own computer.
#[test]
fn a_model_without_a_key_and_without_efforts_is_asked_without_both() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![Say::Text("Here.")]);
    let mut host = Host::kos(home.path());
    let models = json!([{"id":"local", "format":"openai-chat-completions"}]);
    set_account(&mut host, &account("own", &address, json!({}), models));
    let opened = host.request("session/new", json!({"cwd":project.path()}), "no");
    let options = opened.result["result"]["configOptions"].as_array().unwrap();
    assert_eq!(options.len(), 1, "{options:?}");
    assert_eq!(options[0]["currentValue"], "own/local");
    let session = opened.result["result"]["sessionId"].as_str().unwrap();
    let turn = host.prompt(session, "Hello", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Here.");
    host.stop();
    let (head, body) = seen.recv_timeout(Duration::from_secs(60)).unwrap();
    let head = head.to_ascii_lowercase();
    assert!(
        !head.contains("authorization:") && !head.contains("key:"),
        "{head}"
    );
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn a_chat_lies_in_the_home_folder_and_only_its_owner_can_read_it() {
    use std::os::unix::fs::PermissionsExt;
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, _seen) = model(vec![Say::Text("Here.")]);
    let mut host = Host::start(home.path(), &address, "m", &[("NUVO_HOME", "")]);
    let session = host.open(project.path());
    host.prompt(&session, "Hello", "no");
    host.stop();
    let chats = home.path().join(".local/share/nuvo/chats");
    let open = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o077;
    assert_eq!(open(&chats), 0);
    let mut files = 0;
    for file in fs::read_dir(&chats).unwrap() {
        let file = file.unwrap().path();
        assert_eq!(open(&file), 0, "{}", file.display());
        files += 1;
    }
    assert!(files >= 2 && chats.join(format!("{session}.jsonl")).exists());
}

/// A picture that the model does not take costs only itself: the one before it is still sent.
#[test]
fn a_refused_picture_does_not_take_the_others_with_it() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let refuse = || {
        Say::Error(
            400,
            json!({"error":{"message":"The image is too large in one dimension"}}),
        )
    };
    let (address, seen) = model(vec![
        Say::Text("One."),
        refuse(),
        Say::Text("Two."),
        Say::Text("Three."),
        refuse(),
        refuse(),
        Say::Text("Four."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    let picture = json!({"type":"image", "mimeType":"image/gif", "data":scripted::GIF_DATA});
    let mut say = |text: &str, prompt: Value| {
        let turn = host.request(
            "session/prompt",
            json!({"sessionId":session, "prompt":prompt}),
            "no",
        );
        let said = turn.text("agent_message_chunk");
        assert!(said.starts_with(text), "{said} {}", turn.result);
        said.matches("did not take the picture").count()
    };
    let words = |text: &str| json!({"type":"text", "text":text});
    assert_eq!(say("One.", json!([words("First"), picture])), 0);
    assert_eq!(say("Two.", json!([words("Second"), picture])), 1);
    assert_eq!(say("Three.", json!([words("Third")])), 0);
    // Two refusals in one answer are one line for the person.
    assert_eq!(say("Four.", json!([words("Fourth"), picture])), 1);
    host.stop();
    let sent: Vec<_> = seen
        .try_iter()
        .map(|(_, body)| body.to_string().matches("image_url\":{").count())
        .collect();
    assert_eq!(sent, [1, 2, 1, 1, 2, 1, 0]);
}

/// Cortex may take seconds. Whoever opens a chat meanwhile can still stop the other ones.
#[test]
fn stop_does_not_wait_until_another_chat_is_open() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let bin = tempfile::tempdir().unwrap();
    let (cortex, slow) = (bin.path().join("cortex"), bin.path().join("slow"));
    let script = "#!/bin/bash\nwhile [ -e \"${0%/*}/slow\" ]; do sleep 0.02; done\n\
                  # As a program that stays after Cortex and holds its output open.\n\
                  [ ! -e \"${0%/*}/stays\" ] || sleep 60 &\n\
                  echo '{\"identity\":{\"name\":\"ada\"},\"skills\":[]}'\n";
    fs::write(&cortex, script).unwrap();
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
    fs::set_permissions(&cortex, mode).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let (address, _seen) = model(vec![Say::Hang]);
    let mut host = Host::start(home.path(), &address, "m", &[("PATH", path.as_str())]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    wait_for(&mut host, |m| {
        m["params"]["update"]["content"]["text"] == "Wait."
    });

    // A picture written during the answer is pending but does not delay Stop.
    for picture in [
        json!({"type":"image", "mimeType":"image/gif", "data":scripted::GIF_DATA}),
        json!({"type":"resource", "resource":{
            "uri":"file:///see.gif", "mimeType":"image/gif", "blob":scripted::GIF_DATA
        }}),
    ] {
        let prompt = json!([{"type":"text", "text":"See"}, picture]);
        let params = json!({"sessionId":session, "prompt":prompt});
        host.send(
            &json!({"jsonrpc":"2.0", "id":"steer", "method":"_session/steering", "params":params}),
        );
        let steered = wait_for(&mut host, |m| m["id"] == "steer");
        assert_eq!(steered["result"]["outcome"], "injected");
    }

    fs::write(&slow, "").unwrap();
    let open = json!({"cwd": project.path(), "mcpServers": []});
    host.send(&json!({"jsonrpc":"2.0", "id":"open", "method":"session/new", "params":open}));
    stop(&mut host, &session);
    let first = wait_for(&mut host, |m| m["id"] == "turn" || m["id"] == "open");
    assert_eq!(first["id"], "turn");
    assert_eq!(first["result"]["stopReason"], "cancelled");
    fs::write(bin.path().join("stays"), "").unwrap();
    fs::remove_file(slow).unwrap();
    let opened = wait_for(&mut host, |m| m["id"] == "open");
    assert!(opened["result"]["sessionId"].is_string(), "{opened}");
    host.stop();
}

/// A harmless name may lead out of the project. The question says where, and shows the change.
#[test]
fn a_question_about_a_file_elsewhere_names_it_and_shows_the_change() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let other = tempfile::tempdir().unwrap();
    let other = other.path().canonicalize().unwrap();
    let write = |name: &str, text: &str| fs::write(other.join(name), text).unwrap();
    write("profile", "one\ntwo\n");
    write("kept", "one\ntwo\n");
    write("secrets.yaml", "token: old-token\n");
    let link = |to: &str, name: &str| {
        std::os::unix::fs::symlink(other.join(to), project.path().join(name)).unwrap();
    };
    link("profile", "notes.txt");
    link("secrets.yaml", "more.txt");
    link("new", "new.txt");
    let edit = |new: &str| {
        let edits = json!([{"oldText":"two", "newText":new}]);
        Say::Call("edit", json!({"path":"notes.txt", "edits":edits}))
    };
    let (address, _seen) = model(vec![
        edit("2"),
        Say::Call(
            "write",
            json!({"path":"more.txt", "content":"token: next\n"}),
        ),
        Say::Call("write", json!({"path":"new.txt", "content":"new\n"})),
        Say::Text("Done."),
        edit("3"),
        Say::Text("Not done."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let diff = |name: &str, old: Value, new: &str| json!([{"type":"diff", "path":other.join(name), "oldText":old, "newText":new}]);
    for (title, name, end, content) in [
        (
            "Edit notes.txt",
            "profile",
            "",
            diff("profile", json!("two"), "2"),
        ),
        (
            "Write more.txt",
            "secrets.yaml",
            " — all that is in it now is replaced — it may hold secrets, so the change is not shown",
            Value::Null,
        ),
        (
            "Write new.txt",
            "new",
            "",
            diff("new", Value::Null, "new\n"),
        ),
    ] {
        let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
        let real = other.join(name);
        let call = &asked["params"]["toolCall"];
        assert_eq!(
            call["title"],
            format!("{title} — this is the file {}{end}", real.display())
        );
        assert_eq!(call["content"], content);
        allow(&mut host, &asked);
    }
    wait_for(&mut host, |m| m["id"] == "turn");
    let read = |name: &str| fs::read_to_string(other.join(name)).unwrap();
    assert_eq!(read("profile"), "one\n2\n");
    assert_eq!(read("secrets.yaml"), "token: next\n");
    assert_eq!(read("new"), "new\n");
    assert!(!host.wire.contains("old-token"));

    // Another aim while the person reads the question.
    write("profile", "one\ntwo\n");
    send_prompt(&mut host, &session);
    let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    fs::remove_file(project.path().join("notes.txt")).unwrap();
    link("kept", "notes.txt");
    allow(&mut host, &asked);
    let done = wait_for(&mut host, |m| m["params"]["update"]["status"] == "failed");
    assert!(done.to_string().contains("is another one"), "{done}");
    wait_for(&mut host, |m| m["id"] == "turn");
    assert_eq!(
        (read("profile"), read("kept")),
        ("one\ntwo\n".into(), "one\ntwo\n".into())
    );
    host.stop();
}

#[test]
fn a_command_behind_a_stopped_one_is_said_to_be_not_started() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let call = |at: usize, command: &str| json!({"index":at, "id":format!("call-{at}"), "function":{"name":"bash", "arguments":json!({"command":command}).to_string()}});
    let calls = [call(0, "touch started; sleep 60"), call(1, "touch never")];
    let (address, seen) = model(vec![
        Say::Events(vec![
            json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        ]),
        Say::Text("Here."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
    allow(&mut host, &asked);
    wait_until("the command never started", || {
        project.path().join("started").exists()
    });
    stop(&mut host, &session);
    wait_for(&mut host, |m| m["id"] == "turn");
    host.stop();

    let mut host = Host::start(home.path(), &address, "m", &[]);
    let opened = load(&mut host, &session, project.path());
    let shown = |id: &str| {
        let mut updates = opened.updates.iter();
        let done = updates
            .find(|update| update["toolCallId"] == id && update["sessionUpdate"] != "tool_call");
        done.unwrap().to_string()
    };
    let not_started = "Not started, because the answer ended before.";
    assert!(!shown("call-0").contains(not_started));
    assert!(shown("call-1").contains(not_started));
    let told = goes_on(&mut host, &session, &seen, "two commands");
    assert_eq!(told.matches(not_started).count(), 1, "{told}");
    host.stop();
    assert!(!project.path().join("never").exists());
}

/// Behind a company's proxy nothing else reaches the internet. KOS hands its address over.
#[test]
fn an_account_of_the_app_goes_through_the_proxy_of_the_computer() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", proxy.local_addr().unwrap());
    let (note, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in proxy.incoming() {
            let mut stream = stream.unwrap();
            let mut first = String::new();
            BufReader::new(&stream).read_line(&mut first).unwrap();
            let _ = note.send(first);
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n");
        }
    });
    let mut host = Host::launch(home.path(), None, &[("HTTPS_PROXY", &address)]);
    let models = json!([{"id":"m","format":"openai-chat-completions"}]);
    let account = account("a", "https://provider.example/v1", json!({}), models);
    assert!(set_account(&mut host, &account)["result"].is_object());
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    let first = asked.recv_timeout(Duration::from_secs(20));
    assert_eq!(
        first.as_deref(),
        Ok("CONNECT provider.example:443 HTTP/1.1\r\n")
    );
}

/// KOS takes the address of such a proxy too, so NUVO must be able to use it.
#[test]
fn an_account_of_the_app_goes_through_a_socks_proxy_too() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("socks5h://{}", proxy.local_addr().unwrap());
    let (note, asked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in proxy.incoming() {
            let mut first = [0];
            stream.unwrap().read_exact(&mut first).unwrap();
            let _ = note.send(first[0]);
        }
    });
    let mut host = Host::launch(home.path(), None, &[("HTTPS_PROXY", &address)]);
    let models = json!([{"id":"m","format":"openai-chat-completions"}]);
    let account = account("a", "https://provider.example/v1", json!({}), models);
    assert!(set_account(&mut host, &account)["result"].is_object());
    let session = host.open(project.path());
    send_prompt(&mut host, &session);
    // The first byte names version 5; a proxy for http would be asked with the "C" of CONNECT.
    assert_eq!(asked.recv_timeout(Duration::from_secs(20)), Ok(5));
}

#[test]
fn a_stop_when_nothing_runs_and_a_broken_line_keep_the_next_message_working() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Text("First answer."),
        Say::Text("Second answer."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    // Stop with nothing running: no answer comes, and nothing is remembered against the next message.
    stop(&mut host, &session);
    let turn = host.prompt(&session, "First", "no");
    assert_eq!(
        turn.result["result"]["stopReason"], "end_turn",
        "{}",
        turn.result
    );
    assert_eq!(turn.text("agent_message_chunk"), "First answer.");
    // A line that is no JSON is passed over, an unknown request is refused, and both leave the chat alive.
    writeln!(host.input.as_mut().unwrap(), "{{not json").unwrap();
    let unknown = host.request("session/nothing", json!({"sessionId": session}), "no");
    assert_eq!(
        unknown.result["error"]["code"], -32601,
        "{}",
        unknown.result
    );
    assert_eq!(unknown.result["error"]["message"], "Method not found");
    let turn = host.prompt(&session, "Second", "no");
    assert_eq!(
        turn.result["result"]["stopReason"], "end_turn",
        "{}",
        turn.result
    );
    assert_eq!(turn.text("agent_message_chunk"), "Second answer.");
    host.stop();
    assert_eq!(seen.try_iter().count(), 2);
}

#[test]
fn a_chat_whose_folder_is_gone_or_moved_opens_with_the_folder_it_has_now() {
    let (home, temp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let project = temp.path().join("project");
    fs::create_dir(&project).unwrap();
    let (address, _) = model(vec![
        Say::Text("Earlier answer."),
        Say::Text("Later answer."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(&project);
    assert_eq!(
        host.prompt(&session, "Earlier", "no").result["result"]["stopReason"],
        "end_turn"
    );
    host.stop();
    let moved = temp.path().join("moved");
    fs::rename(&project, &moved).unwrap();
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let gone = load(&mut host, &session, &project);
    assert_eq!(
        gone.result["error"]["message"], "The project folder does not exist.",
        "{}",
        gone.result
    );
    let opened = load(&mut host, &session, &moved);
    assert!(opened.result["result"].is_object(), "{}", opened.result);
    assert_eq!(opened.text("user_message_chunk"), "Earlier");
    assert_eq!(opened.text("agent_message_chunk"), "Earlier answer.");
    let turn = host.prompt(&session, "Later", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Later answer.");
    host.stop();
}
