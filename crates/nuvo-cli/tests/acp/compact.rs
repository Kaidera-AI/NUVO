// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! `/compact`: the person makes a chat shorter before it is full.

use super::*;

const SHORT: &str = "NUVO: this chat is still short, so there is nothing to sum up yet.";

fn chat(home: &Path, long: usize) {
    let one = |kind: &str, text: String| json!({"kind": kind, "text": text});
    saved_chat(
        home,
        &[
            one("user", "The oven is called Bertha. ".repeat(long)),
            one("assistant", "It bakes rye. ".repeat(long)),
            one("user", "And the second one?".into()),
            one("assistant", "The second oven is called Oskar.".into()),
        ],
    );
}

/// Kos has a row of its own for it.
fn host(home: &Path, address: &str, shows: bool) -> Host {
    let mut host = Host::start(home, address, "mock", &[]);
    let can = json!({"_meta": {"kaidera/activity": shows}});
    let hello = json!({"protocolVersion": 1, "clientCapabilities": can});
    host.request("initialize", hello, "no");
    host
}

fn rows(turn: &Turn) -> Vec<&Value> {
    let updates = turn.updates.iter();
    updates
        .filter(|update| update["sessionUpdate"] == "compaction_update")
        .collect()
}

#[test]
fn compact_makes_the_chat_shorter_when_the_person_asks() {
    for shows in [true, false] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        chat(home.path(), 400);
        let (address, seen) = model(vec![Say::Text("Two ovens."), Say::Text("Bertha.")]);
        let mut host = host(home.path(), &address, shows);
        load(&mut host, "chat", project.path());
        let turn = host.prompt("chat", "/compact Keep the names of the ovens.", "no");
        assert_eq!(turn.result["result"]["stopReason"], "end_turn");
        let states: Vec<_> = rows(&turn)
            .iter()
            .map(|row| row["status"].clone())
            .collect();
        let said = turn.text("agent_message_chunk");
        if shows {
            assert_eq!(states, ["in_progress", "completed"]);
            assert_eq!(said, "");
        } else {
            assert!(states.is_empty());
            assert!(said.contains("Earlier context was summarized"), "{said}");
        }
        let (_, asked) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        let asked = asked["messages"].to_string();
        assert!(asked.contains("Keep the names of the ovens."), "{asked}");
        assert!(asked.contains("It bakes rye. It bakes rye."));

        assert_eq!(
            host.prompt("chat", "Which is the first?", "no")
                .text("agent_message_chunk"),
            "Bertha."
        );
        let (_, next) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        let next = next["messages"].to_string();
        assert!(next.contains("Two ovens.") && next.contains("called Oskar"));
        assert!(!next.contains(&"It bakes rye. ".repeat(100)));
        assert!(!next.contains("/compact"), "{next}");
        host.stop();
    }
}

#[test]
fn compact_brings_a_quarter_million_tokens_below_forty_thousand_in_one_turn() {
    compact_long_chat(0, false);
}

#[test]
fn compact_retries_a_smaller_summary_when_a_named_window_overflows() {
    compact_long_chat(1, false);
}

#[test]
fn compact_keeps_its_goal_after_repeated_summary_overflow() {
    compact_long_chat(3, false);
}

#[test]
fn compact_reports_partial_progress_if_a_later_pass_fails() {
    compact_long_chat(0, true);
}

fn compact_long_chat(overflows: usize, fail_later: bool) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // The same four-bytes-per-token estimate NUVO uses before the provider reports usage.
    let history = "rye ".repeat(10_000);
    let question = format!("Which oven is still free? {}", "Details. ".repeat(10_000));
    let mut items: Vec<_> = (0..23)
        .flat_map(|at| {
            [
                json!({"kind":"user", "text":format!("Oven note {at}.")}),
                json!({"kind":"assistant", "text":history}),
            ]
        })
        .collect();
    items.push(json!({"kind":"user", "text":question}));
    items.push(json!({"kind":"assistant", "text":"", "calls":[{"id":"open-oven-call", "name":"read", "arguments":"{}"}]}));
    items.push(json!({"kind":"result", "id":"open-oven-call", "text":"Still looking.", "ok":true}));
    let transcript = saved_chat(home.path(), &items);
    let mut script = Vec::new();
    for _ in 0..overflows {
        script.push(Say::Error(
            400,
            json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}),
        ));
    }
    if fail_later {
        script.push(Say::Text("The ovens bake rye."));
        script.push(Say::Error(
            403,
            json!({"error":{"message":"This account is closed."}}),
        ));
    } else {
        script.extend((0..24).map(|_| Say::Text("The ovens bake rye.")));
    }
    let (address, seen) = model(script);
    let mut host = if overflows != 0 {
        Host::start(
            home.path(),
            &address,
            "mock",
            &[("NUVO_CONTEXT_WINDOW", "196384")],
        )
    } else {
        host(home.path(), &address, true)
    };
    if overflows != 0 {
        host.request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"_meta": {"kaidera/activity": true}}}),
            "no",
        );
    }
    load(&mut host, "chat", project.path());

    let turn = host.prompt("chat", "/compact", "no");
    let row = rows(&turn).pop().unwrap();
    if fail_later {
        assert_eq!(row["status"], "failed");
        let error = row["error"].to_string();
        assert!(
            error.contains("saved the summaries") && error.contains("This account is closed."),
            "{error}"
        );
        let saved = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
        assert!(saved == transcript, "the original transcript changed");
        let checkpoints = fs::read_to_string(home.path().join("chats/chat.compact.jsonl")).unwrap();
        assert_eq!(checkpoints.lines().count(), 1);
        assert!(checkpoints.contains("The ovens bake rye."));
        host.stop();
        return;
    }
    assert_eq!(row["status"], "completed");
    let summaries: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert!(
        summaries.len() >= 2,
        "{} summaries within /compact",
        summaries.len()
    );
    let first = summaries[0]["messages"].to_string();
    assert!(first.contains("Oven note 16."));
    if overflows != 0 {
        assert!(summaries[1]["messages"].to_string().len() < first.len() * 2 / 3);
    }
    assert!(
        summaries
            .iter()
            .all(|body| !body.to_string().contains(&question))
    );

    host.prompt("chat", "Go on.", "no");
    let (_, next) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let bytes = next.to_string().len();
    assert!(bytes < 40_000 * 4, "{bytes} request bytes after /compact");
    let next = next.to_string();
    assert!(next.contains(&question) && next.contains("The ovens bake rye."));
    host.stop();
}

/// One question and a lot of finished tool work, stopped before the answer: an ordinary long turn.
fn compact_open_work(steps: usize, step: usize) -> usize {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let question = format!("Which oven is still free? {}", "Details. ".repeat(2_200));
    let mut items = vec![json!({"kind":"user", "text":question})];
    for at in 0..steps {
        let id = format!("oven-{at}");
        items.push(json!({"kind":"assistant", "text":"", "calls":[{"id":id, "name":"read", "arguments":"{}"}]}));
        items.push(json!({"kind":"result", "id":id, "text":"rye ".repeat(step), "ok":true}));
    }
    saved_chat(home.path(), &items);
    let (address, seen) = model((0..24).map(|_| Say::Text("The ovens bake rye.")).collect());
    let mut host = host(home.path(), &address, true);
    load(&mut host, "chat", project.path());

    let turn = host.prompt("chat", "/compact", "no");
    let row = rows(&turn).pop().unwrap();
    assert_eq!(row["status"], "completed", "{row}");
    let summaries = seen.try_iter().count();

    host.prompt("chat", "Go on.", "no");
    let (_, next) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let next = next.to_string();
    assert!(next.len() < 40_000 * 4, "{} request bytes", next.len());
    assert!(next.contains(&question), "the open question is not whole");
    assert!(next.contains("The ovens bake rye."));
    host.stop();
    summaries
}

#[test]
fn compact_shortens_the_finished_work_of_a_question_that_is_still_open() {
    assert!(compact_open_work(50, 5_000) >= 2);
}

#[test]
fn compact_in_one_pass_keeps_a_long_open_question_whole() {
    assert_eq!(compact_open_work(1, 25_000), 1);
}

#[test]
fn compact_tells_the_model_once_which_programs_still_ran() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    chat(home.path(), 400);
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": "sleep 97 & sleep 0.1"})),
        Say::Text("Started."),
        Say::Text("Two ovens."),
        Say::Text("Bertha."),
        Say::Text("Bertha."),
    ]);
    let mut host = host(home.path(), &address, false);
    load(&mut host, "chat", project.path());
    host.prompt("chat", "Start a server.", "once");
    assert_eq!(
        host.prompt("chat", "/compact", "no").result["result"]["stopReason"],
        "end_turn"
    );
    // Two answers of the first message and the summary.
    for _ in 0..3 {
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    for _ in 0..2 {
        let turn = host.prompt("chat", "Which is the first?", "no");
        assert_eq!(turn.text("agent_message_chunk"), "Bertha.");
        let (_, request) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        let request = request["messages"].to_string();
        assert!(
            request.contains(
                "When the earlier part of this chat was shortened, these programs still ran in the background: sleep 97."
            ),
            "{request}"
        );
        assert_eq!(request.matches("still ran in the background").count(), 1);
    }
    host.stop();
}

#[test]
fn compact_leaves_a_short_chat_alone() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![Say::Text("Bertha.")]);
    let mut host = host(home.path(), &address, true);
    let session = host.open(project.path());
    for asked in [false, true] {
        if asked {
            host.prompt(&session, "What is the oven called?", "no");
            seen.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        let turn = host.prompt(&session, "/compact", "no");
        assert_eq!(turn.text("agent_message_chunk"), SHORT);
        assert!(rows(&turn).is_empty());
        assert!(seen.try_recv().is_err());
    }
    host.stop();
}

#[test]
fn a_message_right_after_compact_is_taken() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, _seen) = model(Vec::new());
    let mut host = host(home.path(), &address, true);
    let session = host.open(project.path());
    // The chat has to be free before the app hears that the turn is over.
    for time in 0..300 {
        let turn = host.prompt(&session, "/compact", "no");
        assert_eq!(
            turn.result["result"]["stopReason"], "end_turn",
            "{time}: {}",
            turn.result
        );
    }
    host.stop();
}

#[test]
fn a_compact_that_fails_says_why_and_keeps_the_chat() {
    for shows in [true, false] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        chat(home.path(), 400);
        let before = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
        let refused = json!({"error": {"message": "This account is closed."}});
        let (address, seen) = model(vec![Say::Error(403, refused), Say::Text("Bertha.")]);
        let mut host = host(home.path(), &address, shows);
        load(&mut host, "chat", project.path());
        let turn = host.prompt("chat", "/compact", "no");
        assert_eq!(turn.result["result"]["stopReason"], "end_turn");
        let said = if shows {
            let rows = rows(&turn);
            assert_eq!(rows.last().unwrap()["status"], "failed");
            rows.last().unwrap()["error"].to_string()
        } else {
            turn.text("agent_message_chunk")
        };
        assert!(said.contains("This account is closed."), "{said}");
        assert_eq!(
            fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap(),
            before
        );
        seen.recv_timeout(Duration::from_secs(2)).unwrap();
        host.prompt("chat", "Which is the first?", "no");
        let (_, next) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(next.to_string().contains("It bakes rye. It bakes rye."));
        host.stop();
    }
}

#[test]
fn compact_can_be_stopped() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    chat(home.path(), 400);
    let before = fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap();
    let (_hold, gate) = mpsc::channel();
    let (address, _seen) = model(vec![Say::GatedText("Two ovens.", gate)]);
    let mut host = host(home.path(), &address, true);
    load(&mut host, "chat", project.path());
    let prompt = json!([{"type": "text", "text": "/compact"}]);
    let turn = host.request_with(
        "session/prompt",
        json!({"sessionId": "chat", "prompt": prompt}),
        "no",
        |host, message| {
            let update = &message["params"]["update"];
            if update["status"] == "in_progress" {
                // What is written meanwhile waits for its own turn.
                let outcome = &steer(host, "chat", "/compact")["result"]["outcome"];
                assert_eq!(outcome, "promptRequired");
                let params = json!({"sessionId": "chat"});
                host.send(&json!({"jsonrpc": "2.0", "method": "session/cancel", "params": params}));
            }
            false
        },
    );
    assert_eq!(turn.result["result"]["stopReason"], "cancelled");
    assert_eq!(rows(&turn).last().unwrap()["status"], "cancelled");
    assert_eq!(turn.text("agent_message_chunk"), "");
    host.stop();
    assert_eq!(
        fs::read_to_string(home.path().join("chats/chat.jsonl")).unwrap(),
        before
    );
}

/// An answer after which the chat takes so many tokens.
fn counted(answer: &str, tokens: usize) -> Say {
    Say::Events(vec![
        json!({"choices":[{"delta":{"content":answer}}]}),
        json!({"choices":[], "usage":{"prompt_tokens":tokens, "completion_tokens":10}}),
    ])
}

const OVERFLOW: &str = "context_length_exceeded";

#[test]
fn a_very_long_chat_is_shortened_also_when_nobody_named_the_size_of_the_model() {
    for (tokens, summary) in [(170_000, false), (181_000, true)] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut script = vec![counted("Rye.", tokens), Say::Text("Bertha.")];
        if summary {
            script.insert(1, Say::Text("Two ovens."));
        }
        let (address, seen) = model(script);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        let session = host.open(project.path());
        let long = "The oven is called Bertha. ".repeat(400);
        host.prompt(&session, &long, "no");
        let turn = host.prompt(&session, "And its name?", "no");
        host.stop();
        let said = turn.text("agent_message_chunk");
        assert_eq!(said.contains("was summarized"), summary, "{said}");
        assert!(said.ends_with("Bertha."), "{said}");
        let last = seen.iter().last().unwrap().1.to_string();
        assert_eq!(last.contains("Two ovens."), summary);
        assert_eq!(last.contains(&long), !summary);
        assert!(last.contains("And its name?"));
    }
}

#[test]
fn without_a_named_size_a_failed_summary_leaves_the_full_chat_and_is_not_tried_at_each_step() {
    let empty = json!({"choices":[{"delta":{}, "finish_reason":"stop"}]});
    for failed in [Say::Refuse(400), Say::Events(vec![empty])] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(project.path().join("a.txt"), "rye").unwrap();
        let (address, seen) = model(vec![
            counted("Rye.", 181_000),
            failed,
            Say::Call("read", json!({"path":"a.txt"})),
            counted("Bertha.", 182_000),
        ]);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        let session = host.open(project.path());
        let long = "The oven is called Bertha. ".repeat(400);
        host.prompt(&session, &long, "no");
        let turn = host.prompt(&session, "And its name?", "no");
        host.stop();
        let said = turn.text("agent_message_chunk");
        assert!(
            said.contains("Bertha.") && said.contains("goes on with the full chat."),
            "{said}"
        );
        // The person has nothing to do.
        assert!(!said.contains("Try again"), "{said}");
        let sent: Vec<_> = seen.iter().map(|(_, body)| body.to_string()).collect();
        assert_eq!(sent.len(), 4);
        assert!(sent[2].contains(&long) && sent[3].contains(&long));
    }
}

#[test]
fn a_very_long_chat_with_a_smaller_model_than_thought_is_shortened_until_it_takes_it() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let turn = |at: usize| {
        let answer = "word ".repeat(18_000);
        [
            json!({"kind":"user", "text":format!("Question {at}")}),
            json!({"kind":"assistant", "text":answer}),
        ]
    };
    saved_chat(home.path(), &(0..9).flat_map(turn).collect::<Vec<_>>());
    let refuse = || Say::Error(400, json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}));
    let (address, seen) = model(vec![
        refuse(),
        Say::Text("First facts."),
        Say::Text("All facts."),
        Say::Text("Here."),
    ]);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    load(&mut host, "chat", project.path());
    let turn = host.prompt("chat", "Keep this latest question", "no");
    host.stop();
    let said = turn.text("agent_message_chunk");
    assert!(
        said.contains("was summarized") && said.ends_with("Here."),
        "{said}"
    );
    assert!(!said.contains("full chat."), "{said}");
    let sent: Vec<_> = seen.iter().map(|(_, body)| body.to_string()).collect();
    let sizes: Vec<_> = sent.iter().map(String::len).collect();
    assert!(
        sizes[0] > 600_000 && sizes[1] < sizes[0] * 2 / 3,
        "{sizes:?}"
    );
    let last = sent.last().unwrap();
    assert!(last.contains("facts.") && last.contains("Keep this latest question"));
}

#[test]
fn a_long_question_that_is_still_open_stays_whole_when_the_first_summary_was_too_long() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Longer than what stays beside a summary after the provider refused the chat itself.
    let brief = "Move the ovens to the new shop. ".repeat(1_250);
    let brief = brief.trim_end();
    let mut items: Vec<_> = (0..14)
        .flat_map(|at| {
            [
                json!({"kind":"user", "text":format!("Question {at}")}),
                json!({"kind":"assistant", "text":"word ".repeat(8_000)}),
            ]
        })
        .collect();
    items.push(json!({"kind":"user", "text":brief}));
    // The work on it was interrupted.
    for id in ["c1", "c2", "c3"] {
        let call = json!({"id":id, "name":"read", "arguments":"{}"});
        items.push(json!({"kind":"assistant", "text":"", "calls":[call]}));
        items.push(json!({"kind":"result", "id":id, "text":"rye ".repeat(12_000), "ok":true}));
    }
    saved_chat(home.path(), &items);
    let mut script = vec![Say::Error(
        400,
        json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}),
    )];
    script.extend((0..8).map(|_| Say::Text("Facts.")));
    let (address, seen) = model(script);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    load(&mut host, "chat", project.path());
    let turn = host.prompt("chat", "Go on with it.", "no");
    host.stop();
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    let (last, summaries) = sent.split_last().unwrap();
    assert!((2..=5).contains(&summaries.len()), "{}", summaries.len());
    assert!(summaries.iter().all(|body| body.get("tools").is_none()));
    let last = last.to_string();
    assert!(last.contains("Facts.") && last.contains("Go on with it."));
    // The question is in the part that was summed up; the newest work on it is not.
    // With its quotation marks: the name of a temporary folder may have the same letters.
    let has = ["c1", "c2", "c3"].map(|id| last.contains(&format!("\"{id}\"")));
    assert_eq!(has, [false, true, true]);
    assert!(last.contains(brief), "{}", last.len());
}

/// The app names a larger window than the model has. A text is pasted, and the model wants to read
/// a file on top: that is too much. It is summed up, the model reads again, and so on.
fn goes_round(refuses: impl Fn(&str, usize) -> bool + Send + 'static) -> (Turn, usize) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("big.txt"), "rye bread\n".repeat(5_000)).unwrap();
    let mut answers = 0;
    let (address, seen) = scripted::model_with(
        (0..60).map(|_| Say::Text("Facts.")).collect(),
        move |_, body, say| {
            let body = body.to_string();
            if body.contains("Summarize the earlier conversation") {
                return say;
            }
            answers += 1;
            if refuses(&body, answers) {
                Say::Error(400, json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}))
            } else if body.contains("rye bread") {
                Say::Text("I have seen it.")
            } else {
                Say::Call("read", json!({"path":"big.txt"}))
            }
        },
    );
    let window = [("NUVO_CONTEXT_WINDOW", "200000")];
    let mut host = Host::start(home.path(), &address, "mock", &window);
    let session = host.open(project.path());
    let turn = host.prompt(&session, &"log 000000 worker ok\n".repeat(4_700), "no");
    host.stop();
    (turn, seen.try_iter().count())
}

#[test]
fn a_file_beside_a_long_text_is_seen_although_the_model_is_smaller_than_the_app_says() {
    let (turn, requests) = goes_round(|body, _| body.len() > 128_000);
    let said = turn.text("agent_message_chunk");
    assert!(said.contains("I have seen it."), "{requests}: {said}");
    assert!(said.contains("smaller than what the app names"), "{said}");
    assert!(requests <= 12, "{requests}");
}

/// The model reads one file after the other, and its provider refuses after each `every` answers.
/// It ends when `done` files were read. With `grows` it is a log that changes.
fn reads(
    window: &[(&str, &str)],
    (every, files, done): (usize, usize, usize),
    grows: bool,
) -> (Turn, usize) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let write = |folder: &Path, file: usize, at: usize| {
        let text = format!("rye bread {file} {at}\n").repeat(2_000);
        fs::write(folder.join(format!("{file}.txt")), text).unwrap();
    };
    (0..files).for_each(|file| write(project.path(), file, 0));
    let folder = project.path().to_owned();
    let (mut read, mut since) = (0, 0);
    let (address, seen) = scripted::model_with(
        (0..200).map(|_| Say::Text("Facts.")).collect(),
        move |_, body, say| {
            if body
                .to_string()
                .contains("Summarize the earlier conversation")
            {
                return say;
            }
            if since == every {
                since = 0;
                return Say::Error(400, json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}));
            }
            if read == done {
                return Say::Text("I have seen all.");
            }
            let file = read % files;
            (read, since) = (read + 1, since + 1);
            if grows {
                write(&folder, file, read);
            }
            // The same call, written in another way each time.
            let input = format!("{{{}\"path\":\"{file}.txt\"}}", " ".repeat(read));
            let call = json!([{"index":0, "id":format!("call{read}"), "type":"function",
                "function":{"name":"read", "arguments":input}}]);
            Say::Events(vec![
                json!({"choices":[{"index":0,"delta":{"tool_calls":call},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ])
        },
    );
    let mut host = Host::start(home.path(), &address, "mock", window);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read the files.", "no");
    host.stop();
    (turn, seen.try_iter().count())
}

#[test]
fn a_model_that_asks_only_for_the_same_comes_to_an_end() {
    let named = [("NUVO_CONTEXT_WINDOW", "200000")];
    for window in [&named[..], &[]] {
        for (every, files, rounds) in [(1, 1, 6), (4, 4, 12), (5, 2, 12)] {
            let (turn, requests) = reads(window, (every, files, 140), false);
            let why = turn.result["error"].to_string();
            let case = format!("{window:?} {every} {files} {requests}: {why}");
            assert!(why.contains("the same things again and again"), "{case}");
            assert!(requests <= (every + 2) * rounds, "{case}");
        }
    }
}

#[test]
fn a_model_that_gets_on_after_each_summary_goes_on() {
    let named = [("NUVO_CONTEXT_WINDOW", "200000")];
    for window in [&named[..], &[]] {
        // Nine files one by one; one file that it looks at again and again; and a log that grows.
        for (every, files, done, grows) in [(1, 9, 9, false), (3, 1, 18, false), (3, 1, 40, true)] {
            let (turn, requests) = reads(window, (every, files, done), grows);
            let said = turn.text("agent_message_chunk");
            assert!(
                said.contains("I have seen all."),
                "{every} {files} {requests}: {}",
                turn.result
            );
        }
    }
}

/// Nothing is refused here: five large files in one answer are too much for the size that is known.
#[test]
fn a_model_that_asks_for_too_much_at_once_comes_to_an_end() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let calls: Vec<_> = (0..5)
        .map(|file| {
            let text = format!("rye bread {file}\n").repeat(4_000);
            fs::write(project.path().join(format!("{file}.txt")), text).unwrap();
            json!({"index":file, "id":format!("call{file}"), "type":"function", "function":{
                "name":"read", "arguments":json!({"path":format!("{file}.txt")}).to_string()}})
        })
        .collect();
    let (address, seen) = scripted::model_with(
        (0..60).map(|_| Say::Text("Facts.")).collect(),
        move |_, body, say| {
            let body = body.to_string();
            if body.contains("Summarize the earlier conversation") {
                return say;
            }
            if body.matches("rye bread").count() > 0 {
                return Say::Text("I have seen it.");
            }
            Say::Events(vec![
                json!({"choices":[{"index":0,"delta":{"tool_calls":calls},"finish_reason":null}]}),
                json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
            ])
        },
    );
    let window = [("NUVO_CONTEXT_WINDOW", "20000")];
    let mut host = Host::start(home.path(), &address, "mock", &window);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read the files.", "no");
    host.stop();
    let requests = seen.try_iter().count();
    let ends = turn.result["error"].to_string().contains("again and again")
        || turn.text("agent_message_chunk").contains("I have seen it.");
    assert!(ends && requests <= 16, "{requests}: {}", turn.result);
}

#[test]
fn one_wrong_refusal_does_not_make_the_next_messages_shorter() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut first = true;
    let (address, seen) = scripted::model_with(
        (0..12).map(|_| Say::Text("Good.")).collect(),
        move |_, body, say| {
            if body.to_string().contains("log 000000") && std::mem::take(&mut first) {
                return Say::Error(400, json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}));
            }
            say
        },
    );
    let window = [("NUVO_CONTEXT_WINDOW", "200000")];
    let mut host = Host::start(home.path(), &address, "mock", &window);
    let session = host.open(project.path());
    host.prompt(&session, &"log 000000 worker ok\n".repeat(2_000), "no");
    let long = "The oven bakes rye and wheat. ".repeat(5_000);
    let turn = host.prompt(&session, &long, "no");
    host.stop();
    assert!(turn.result.get("error").is_none(), "{}", turn.result);
    let last = seen.try_iter().last().unwrap().1.to_string();
    assert!(last.contains(long.trim()), "{}", last.len());
}

#[test]
fn a_message_that_is_too_long_by_itself_is_named() {
    let (turn, requests) = goes_round(|_, _| true);
    let why = turn.result["error"].to_string();
    assert!(
        why.contains("Your last message is too long"),
        "{requests}: {why}"
    );
    assert!(why.contains("save it as a file"), "{why}");
    assert!(requests <= 3, "{requests}");
}

/// A project with a skill, and a model that refuses what `refuses` says. Gives back the turn, the
/// number of requests and the last one.
fn with_skill(
    skill: usize,
    notes: usize,
    question: &str,
    refuses: impl Fn(&str, usize) -> bool + Send + 'static,
) -> (Turn, usize, String) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let folder = project.path().join(".agents/skills/inspect");
    fs::create_dir_all(&folder).unwrap();
    let body = "Look at the crust. ".repeat(skill / 19);
    let text = format!("---\ndescription: Look at bread\n---\n{body}\n");
    fs::write(folder.join("SKILL.md"), text).unwrap();
    if notes > 0 {
        let text = "Rye comes first. ".repeat(notes / 17);
        fs::write(project.path().join("AGENTS.md"), text).unwrap();
    }
    let mut answers = 0;
    let (address, seen) = scripted::model_with(
        (0..30).map(|_| Say::Text("Good.")).collect(),
        move |_, body, say| {
            answers += 1;
            if refuses(&body.to_string(), answers) {
                return Say::Error(400, json!({"error":{"message":OVERFLOW, "code":OVERFLOW}}));
            }
            say
        },
    );
    let window = [("NUVO_CONTEXT_WINDOW", "200000")];
    let mut host = Host::start(home.path(), &address, "mock", &window);
    let session = host.open(project.path());
    let turn = host.prompt(&session, &format!("/inspect {question}"), "no");
    host.stop();
    let requests: Vec<_> = seen.try_iter().collect();
    let last = requests.last().unwrap().1.to_string();
    (turn, requests.len(), last)
}

#[test]
fn a_long_question_with_a_skill_gets_through_with_less_of_the_skill() {
    let long = "The oven bakes rye and wheat. ".repeat(4_300);
    let (turn, _, last) = with_skill(4_000, 0, &long, |_, answers| answers == 1);
    assert!(turn.result.get("error").is_none(), "{}", turn.result);
    assert!(last.contains(long.trim()), "{}", last.len());
}

#[test]
fn after_less_of_a_skill_the_smaller_size_is_tried_too() {
    let (turn, requests, last) = with_skill(8_000, 30_000, "the oven", |_, answers| answers < 5);
    let case = format!("{requests} {}: {}", last.len(), turn.result);
    assert!(turn.result.get("error").is_none(), "{case}");
    assert!(last.contains("the oven"), "{case}");
}

/// So many turns of 22,500 tokens each.
fn long_chat(home: &Path, turns: usize) {
    let turn = |at: usize| {
        [
            json!({"kind":"user", "text":format!("Question {at}")}),
            json!({"kind":"assistant", "text":"word ".repeat(18_000)}),
        ]
    };
    saved_chat(home, &(0..turns).flat_map(turn).collect::<Vec<_>>());
}

fn tokens(body: &Value) -> usize {
    body.to_string().len() / 4
}

/// Without a limit such a chat goes out as it is; see the change to a smaller model below.
#[test]
fn a_chat_stays_below_the_tokens_a_minute_that_the_host_names() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    long_chat(home.path(), 11);
    let (address, seen) = model((0..9).map(|_| Say::Text("Facts.")).collect());
    let limits = [
        ("NUVO_CONTEXT_WINDOW", "1000000"),
        ("NUVO_TOKENS_PER_MINUTE", "200000"),
    ];
    let mut host = Host::start(home.path(), &address, "mock", &limits);
    load(&mut host, "chat", project.path());
    let question = "Bertha bakes rye. ".repeat(2_000);
    let turn = host.prompt("chat", &question, "no");
    host.stop();
    assert!(turn.result.get("error").is_none(), "{}", turn.result);
    let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    let sizes: Vec<_> = sent.iter().map(tokens).collect();
    assert!(sizes.iter().all(|size| *size < 105_000), "{sizes:?}");
    let last = sent.last().unwrap().to_string();
    assert!(last.contains(question.trim()) && last.contains("Facts."));
}

#[test]
fn the_tokens_a_minute_are_learned_from_the_answer_of_the_provider() {
    for refused in [true, false] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        long_chat(home.path(), 7);
        let (status, body) = if refused {
            let error = json!({"error":{"message":"Too many requests"}});
            ("429 No", error.to_string())
        } else {
            let event = json!({"choices":[{"delta":{"content":"Rye."}, "finish_reason":"stop"}]});
            ("200 OK", format!("data: {event}\n\ndata: [DONE]\n\n"))
        };
        // A wait does not help, so the time that the provider names is not waited out.
        let begun = std::time::Instant::now();
        let head = "connection: close\r\nretry-after: 40\r\nx-ratelimit-limit-tokens: 100000";
        let first = format!("HTTP/1.1 {status}\r\n{head}\r\n\r\n{body}");
        let mut script = vec![Say::Bytes(first.into())];
        script.extend((0..9).map(|_| Say::Text("Facts.")));
        let (address, seen) = model(script);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        load(&mut host, "chat", project.path());
        if !refused {
            host.prompt("chat", "Which bread?", "no");
        }
        let turn = host.prompt("chat", "Keep this latest question", "no");
        host.stop();
        assert!(begun.elapsed() < Duration::from_secs(30));
        assert!(turn.result.get("error").is_none(), "{}", turn.result);
        let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
        let sizes: Vec<_> = sent.iter().map(tokens).collect();
        assert!(sizes[0] > 150_000, "{sizes:?}");
        assert!(sizes[1..].iter().all(|size| *size < 55_000), "{sizes:?}");
        let last = sent.last().unwrap().to_string();
        assert!(last.contains("Keep this latest question") && last.contains("Facts."));
    }
}

#[test]
fn after_a_change_to_a_smaller_model_the_next_message_is_shortened_first() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    long_chat(home.path(), 7);
    let mut script = vec![counted("Rye.", 160_000)];
    script.extend((0..9).map(|_| counted("Facts.", 1_000)));
    let (address, seen) = model(script);
    let models = [(
        "NUVO_MODELS",
        r#"[{"id":"work/large", "format":"chat_completions", "window":1000000},
            {"id":"work/small", "format":"chat_completions", "window":1000000, "tokens_per_minute":100000}]"#,
    )];
    let mut host = Host::start(home.path(), &address, "large", &models);
    load(&mut host, "chat", project.path());
    host.prompt("chat", "Which bread?", "no");
    // Nobody named a limit for this one: the chat goes out as it is.
    let sent: Vec<_> = seen.try_iter().map(|(_, body)| tokens(&body)).collect();
    assert!(sent.len() == 1 && sent[0] > 150_000, "{sent:?}");
    choose_model(&mut host, "chat", "work/small");
    let turn = host.prompt("chat", "Keep this latest question", "no");
    host.stop();
    let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    let sizes: Vec<_> = sent.iter().map(tokens).collect();
    assert!(sizes.iter().all(|size| *size < 55_000), "{sizes:?}");
    let last = sent.last().unwrap();
    assert_eq!(last["model"], "small");
    assert!(last.to_string().contains("Keep this latest question"));
    let mut shown = turn.updates.iter();
    let shown = shown.find(|update| update["sessionUpdate"] == "usage_update");
    assert_eq!(shown.unwrap()["size"], 1_000_000);
}

#[test]
fn a_chat_that_can_never_pass_in_a_minute_is_not_sent() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    long_chat(home.path(), 2);
    let (address, seen) = model((0..9).map(|_| Say::Text("Facts.")).collect());
    let limit = [("NUVO_TOKENS_PER_MINUTE", "200000")];
    let mut host = Host::start(home.path(), &address, "mock", &limit);
    load(&mut host, "chat", project.path());
    let turn = host.prompt("chat", &"word ".repeat(180_000), "no");
    let why = turn.result["error"].to_string();
    assert_eq!(seen.try_iter().count(), 0, "{why}");
    for part in ["about 27", "200000 tokens a minute", "/compact", "/model"] {
        assert!(why.contains(part), "{why}");
    }
    // The chat itself goes on.
    let turn = host.prompt("chat", "Go on without it.", "no");
    host.stop();
    assert!(turn.result.get("error").is_none(), "{}", turn.result);
}

#[test]
fn a_chat_that_no_summary_made_smaller_than_a_minute_is_not_sent() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    long_chat(home.path(), 11);
    let refused = json!({"error": {"message": "This account is closed."}});
    let (address, seen) = model(vec![Say::Error(403, refused), Say::Text("Sent.")]);
    let limit = [("NUVO_TOKENS_PER_MINUTE", "200000")];
    let mut host = Host::start(home.path(), &address, "mock", &limit);
    load(&mut host, "chat", project.path());
    let turn = host.prompt("chat", "And its name?", "no");
    host.stop();
    let why = turn.result["error"].to_string();
    // Only the summary was asked for.
    assert_eq!(seen.try_iter().count(), 1, "{why}");
    assert!(
        why.contains("This account is closed.") && why.contains("200000 tokens a minute"),
        "{why}"
    );
}
