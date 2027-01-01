// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A provider without capacity: NUVO waits, says so, goes on, and writes one line without a word
//! of anybody.

use super::*;

const FULL: &str = "The system is currently experiencing high demand and cannot process your request. Your request exceeds the maximum usage size allowed during peak load. Marker-Quist-7946";
const QUESTION: &str = "Paint the marker-bicycle yellow.";

fn no_capacity() -> Value {
    json!({"error": {"code": "no_capacity", "message": FULL}})
}

fn faults(home: &Path) -> Vec<Value> {
    let text = fs::read_to_string(home.join("faults.jsonl")).unwrap_or_default();
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Asks once with this script and gives the turn, the lines, and how many requests went out.
fn ask(model_id: &str, script: Vec<Say>, answer: &str) -> (Turn, Vec<Value>, usize) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(script);
    let mut host = Host::kos(home.path());
    let models = json!([{"id": model_id, "format": "openai-chat-completions"}]);
    let headers = json!({"api-key": "marker-key-4417"});
    set_account(&mut host, &account("made-up", &address, headers, models));
    let session = host.open(project.path());
    let turn = host.request_with(
        "session/prompt",
        json!({"sessionId": session, "prompt": [{"type": "text", "text": QUESTION}]}),
        "no",
        |host, message| {
            let text = message["params"]["update"]["content"]["text"].as_str();
            if answer == "stop" && text.is_some_and(|text| text.contains("goes on by itself")) {
                stops(host, &session);
            }
            false
        },
    );
    host.stop();
    let lines = faults(home.path());
    let written = fs::read_to_string(home.path().join("faults.jsonl")).unwrap_or_default();
    let port = address.split(':').nth(2).unwrap().trim_end_matches("/v1");
    let marks = ["marker", "demand", "made-up", "127.0.0.1", port, &session];
    for mark in marks {
        assert!(!written.to_lowercase().contains(mark), "{mark}: {written}");
    }
    (turn, lines, seen.try_iter().count())
}

fn stops(host: &mut Host, session: &str) {
    host.send(&json!({"jsonrpc": "2.0", "method": "session/cancel",
        "params": {"sessionId": session}}));
}

#[test]
fn a_provider_that_is_full_is_asked_again_and_one_line_says_so() {
    let begun = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c",
        "function": {"name": "bash", "arguments": "{\"comm"}}]}}]});
    for (script, tries, status) in [
        // Inside an answer that the provider had taken, also after a call that nobody saw.
        (vec![Say::Events(vec![no_capacity()])], 2, Value::Null),
        (
            vec![Say::Events(vec![begun, no_capacity()])],
            2,
            Value::Null,
        ),
        (vec![Say::RetryAfter(429, no_capacity(), 0)], 2, json!(429)),
        // Another fault in between does not use up the patience.
        (
            vec![
                Say::RetryAfter(503, no_capacity(), 0),
                Say::RetryAfter(503, no_capacity(), 0),
                Say::RetryAfter(500, json!({"error": {"message": "Oops"}}), 0),
                Say::Events(vec![no_capacity()]),
            ],
            5,
            Value::Null,
        ),
    ] {
        let mut script = script;
        script.push(Say::Text("Here."));
        let (turn, lines, sent) = ask("m", script, "no");
        assert_eq!(turn.text("agent_message_chunk"), "Here.", "{}", turn.result);
        let said = turn.text("agent_thought_chunk");
        assert_eq!(said.matches("goes on by itself").count(), 1, "{said}");
        assert!(said.contains("no capacity"), "{said}");
        assert_eq!(sent, tries);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let mut line = lines[0].clone();
        let time = line["time"].take();
        assert!(time.as_str().is_some_and(|time| time.ends_with('Z')));
        assert!(line["waited"].take().is_u64());
        let mut wanted = json!({"time": null, "program": "nuvo",
            "version": env!("CARGO_PKG_VERSION"), "model": "m", "kind": "no_capacity",
            "status": status, "code": "no_capacity", "size": "under_50k", "tries": tries,
            "waited": null, "ended": "went_on"});
        if status.is_null() {
            wanted.as_object_mut().unwrap().remove("status");
        }
        assert_eq!(line, wanted);
    }
}

#[test]
fn an_empty_balance_is_not_waited_for_and_words_are_not_shown_twice() {
    let empty = json!({"error": {"type": "exceeded_current_quota_error", "message": FULL}});
    let half = json!({"choices": [{"delta": {"content": "Half"}}]});
    for (say, shown, kind, code) in [
        (
            Say::Error(429, empty),
            "",
            "quota_used_up",
            "exceeded_current_quota_error",
        ),
        (
            Say::Events(vec![half, no_capacity()]),
            "Half",
            "no_capacity",
            "no_capacity",
        ),
        (
            Say::Error(
                400,
                json!({"error": {"code": "marker_code", "message": FULL}}),
            ),
            "",
            "unknown",
            "other",
        ),
    ] {
        // The name of the model holds a word of a person, so it stays out.
        let (turn, lines, sent) = ask("Marker of Quist", vec![say, Say::Text("Never.")], "no");
        assert!(turn.result["error"].is_object(), "{}", turn.result);
        assert_eq!(turn.text("agent_message_chunk"), shown);
        assert_eq!((sent, lines.len()), (1, 1), "{lines:?}");
        assert_eq!(
            ["kind", "code", "ended", "model"].map(|name| lines[0][name].as_str().unwrap()),
            [kind, code, "given_up", "other"]
        );
    }
}

#[test]
fn stop_ends_the_wait_for_capacity_at_once() {
    let begun = std::time::Instant::now();
    let (turn, lines, sent) = ask("m", vec![Say::RetryAfter(429, no_capacity(), 50)], "stop");
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert_eq!(turn.result["result"]["stopReason"], "cancelled");
    assert_eq!((sent, lines.len()), (1, 1), "{lines:?}");
    assert_eq!(lines[0]["ended"], "stopped");
}
