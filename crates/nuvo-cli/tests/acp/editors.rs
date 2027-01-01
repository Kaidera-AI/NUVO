// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What another app than KOS sees, such as the editor Zed.

use super::*;

fn editor(home: &Path, address: &str) -> Host {
    let mut host = Host::start(home, address, "mock", &[]);
    let can = json!({"terminal": true, "_meta": {"terminal_output": true, "terminal-auth": true}});
    let hello = json!({"protocolVersion": 1, "clientCapabilities": can});
    host.request("initialize", hello, "no");
    host
}

fn commands(updates: &[Value]) {
    let of = |id: &str| -> Vec<&Value> {
        updates
            .iter()
            .filter(|update| update["toolCallId"] == id && update["status"] != "in_progress")
            .collect()
    };
    for (id, data, code) in [
        ("good", "one line\n", json!(0)),
        ("bad", "[exit 1]", Value::Null),
    ] {
        let [begun, ended] = of(id)[..] else {
            panic!("{updates:?}");
        };
        let terminal = json!([{"type": "terminal", "terminalId": id}]);
        assert_eq!([&begun["content"], &ended["content"]], [&terminal; 2]);
        assert_eq!(
            begun["_meta"],
            json!({"terminal_info": {"terminal_id": id}})
        );
        let output = &ended["_meta"]["terminal_output"];
        assert_eq!(output["terminal_id"], id);
        let printed = output["data"].as_str().unwrap();
        assert!(printed.ends_with(data.trim_end()), "{printed}");
        assert_eq!(
            ended["_meta"]["terminal_exit"],
            json!({"terminal_id": id, "exit_code": code, "signal": null})
        );
    }
    let [begun, ended] = of("file")[..] else {
        panic!("{updates:?}");
    };
    assert_eq!([&begun["_meta"], &ended["_meta"]], [&Value::Null; 2]);
    assert_eq!(ended["content"][0]["type"], "content");
}

/// Zed shows the text of a command nowhere else.
#[test]
fn an_editor_gets_what_a_command_printed_for_its_own_terminal() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join("a.txt"), "one line\n").unwrap();
    let call = |id: &str, name: &str, input: Value| json!({"index": 0, "id": id, "function": {"name": name, "arguments": input.to_string()}});
    let step = |call: Value| {
        Say::Events(vec![
            json!({"choices": [{"delta": {"tool_calls": [call]}, "finish_reason": "tool_calls"}]}),
        ])
    };
    let (address, _seen) = model(vec![
        step(call("good", "bash", json!({"command": "cat a.txt"}))),
        step(call("bad", "bash", json!({"command": "cat missing.txt"}))),
        step(call("file", "read", json!({"path": "a.txt"}))),
        Say::Text("Done."),
    ]);
    let mut host = editor(home.path(), &address);
    let session = host.open(project.path());
    commands(&host.prompt(&session, "Look.", "no").updates);
    drop(host);

    let mut host = editor(home.path(), &address);
    commands(&load(&mut host, &session, project.path()).updates);
}

#[test]
fn an_editor_shows_no_words_for_the_model_under_a_command_that_was_refused() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // A file may hold the same words: a command that prints them has not been refused.
    let words = "The user did not allow this. Do not try it another way; ask what they want.";
    std::fs::write(project.path().join("words.txt"), words).unwrap();
    let (address, _seen) = model(vec![
        Say::Call("bash", json!({"command": "touch new.txt"})),
        Say::Text("What do you want instead?"),
        Say::Call("bash", json!({"command": "cat words.txt"})),
        Say::Text("That is what it says."),
    ]);
    let mut host = editor(home.path(), &address);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Make a file.", "no");
    let ended = turn
        .updates
        .iter()
        .find(|update| update["status"] == "failed")
        .unwrap();
    assert_eq!(ended["_meta"]["terminal_output"]["data"], "");
    assert!(!project.path().join("new.txt").exists());

    let turn = host.prompt(&session, "Look into words.txt.", "no");
    let shown = |update: &&Value| update["_meta"]["terminal_output"]["data"] == words;
    assert!(turn.updates.iter().any(|update| shown(&update)));
}

#[test]
fn an_editor_gets_an_error_as_one_sentence_without_the_details_for_kos() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let refused = json!({"error": {"message": "Incorrect API key provided."}});
    let (address, _seen) = model(vec![Say::Error(401, refused)]);
    let mut host = editor(home.path(), &address);
    let session = host.open(project.path());
    let error = &host.prompt(&session, "Hello.", "no").result["error"];
    assert_eq!(
        error,
        &json!({"code": -32603, "message": "The provider refused (401): Incorrect API key provided."})
    );
}
