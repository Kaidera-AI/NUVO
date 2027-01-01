// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! `nuvo answer`: one text without tools.

use super::*;

const ASK: &str = "Write a commit message for this change:\n+pub fn bake() {}\n";
const TEXT: &str = "Add the function bake\n\nIt does nothing yet.";

fn ask(address: &str, args: &[&str], input: &str) -> Child {
    let mut nuvo = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .arg("answer")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("NUVO_HOME", std::env::temp_dir().join("nuvo-answer-home"))
        .env("NUVO_PROVIDER_URL", address)
        .env("NUVO_PROVIDER_KEY", KEY)
        .env("NUVO_MODEL", "order-model")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // One that refuses at once has gone before it reads the question.
    let _ = write!(nuvo.stdin.take().unwrap(), "{input}");
    nuvo
}

fn from_app(address: &str, question: &str) -> Child {
    let mut input = account(address, KEY);
    input["question"] = json!(question);
    ask(
        "invalid legacy provider",
        &["--account", "-"],
        &input.to_string(),
    )
}

fn no_key(output: &Output) {
    let all = [output.stdout.as_slice(), &output.stderr].concat();
    assert!(!String::from_utf8_lossy(&all).contains(KEY));
}

#[test]
fn a_person_gets_the_bare_text_and_the_model_gets_no_tools() {
    let (address, seen) = model(vec![Say::Text(TEXT)]);
    let output = finish(ask(&address, &[], ASK), 0);
    assert_eq!(String::from_utf8_lossy(&output.stdout), format!("{TEXT}\n"));
    assert!(output.stderr.is_empty());
    let (_, body) = seen.try_recv().unwrap();
    assert!(body.get("tools").is_none(), "{body}");
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["content"], ASK);
}

#[test]
fn an_app_gets_what_the_call_cost_and_then_the_text() {
    let (address, seen) = model(vec![Say::Text(TEXT)]);
    let output = finish(from_app(&address, ASK), 0);
    let events = events(&output);
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["method"], "_kaidera/usage");
    let call = &events[0]["params"]["call"];
    assert_eq!(call["purpose"], "text");
    assert_eq!(call["model"], "entry-1/chosen");
    assert_eq!(
        events[1],
        json!({"jsonrpc": "2.0", "id": 1, "result": {"text": TEXT}})
    );
    assert_eq!(seen.try_iter().count(), 1);
    no_key(&output);
}

#[test]
fn an_app_reads_why_there_is_no_text() {
    let filtered = json!({"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]});
    let cut = json!({"choices":[{"index":0,"delta":{"content":"Add"},"finish_reason":"length"}]});
    let key = json!({"error":{"message":format!("The key {KEY} is wrong."),"type":"invalid"}});
    for (say, word, stop) in [
        (
            Say::Events(vec![filtered]),
            "filter stopped this text",
            true,
        ),
        (Say::Events(vec![cut]), "too long", false),
        (Say::Text(" \n"), "may have been a filter", false),
        (Say::Error(401, key), "refused access", false),
    ] {
        let (address, seen) = model(vec![say]);
        let output = finish(from_app(&address, ASK), 1);
        let end = events(&output).pop().unwrap();
        let error = &end["error"];
        assert!(error["message"].as_str().unwrap().contains(word), "{end}");
        assert_eq!(
            error["data"]["kaidera"]["safetyStop"] == true,
            stop,
            "{end}"
        );
        assert_eq!(seen.try_iter().count(), 1, "{end}");
        no_key(&output);
    }
}

#[test]
fn without_a_question_or_an_account_nobody_is_asked() {
    let (address, seen) = model(vec![Say::Text(TEXT)]);
    let no_account = json!({"question": ASK, "model": "account/order-model"}).to_string();
    let said = |output: &Output| events(output)[0]["error"]["message"].clone();
    let empty = finish(from_app(&address, " \n"), 1);
    assert_eq!(said(&empty), "There is no question on standard input.");
    for input in ["", "{", &no_account] {
        let output = finish(ask(&address, &["--account", "-"], input), 1);
        assert_eq!(said(&output), "Invalid account on standard input.");
    }
    finish(ask(&address, &[], "\n"), 1);
    finish(ask(&address, &["--account", "file"], ASK), 2);
    assert_eq!(seen.try_iter().count(), 0);
}

#[test]
fn a_stop_ends_the_text_and_still_says_so() {
    let (address, seen) = model(vec![Say::Hang]);
    let child = from_app(&address, ASK);
    seen.recv_timeout(Duration::from_secs(10)).unwrap();
    let id = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    rustix::process::kill_process(id, rustix::process::Signal::TERM).unwrap();
    let end = events(&finish(child, 1)).pop().unwrap();
    let why = "Stopped before the text was complete.";
    assert_eq!(end["error"]["message"], why);
}
