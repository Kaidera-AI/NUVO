// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Names requested in a chat.

use super::*;

fn titles(turn: &Turn) -> Vec<&Value> {
    turn.updates
        .iter()
        .filter(|update| {
            update["title"].is_string() && update["sessionUpdate"] == "session_info_update"
        })
        .collect()
}

#[test]
fn rename_command_needs_no_model_and_cleans_the_name() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![]);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    let session = host.open(project.path());
    for (command, title) in [
        ("/rename Oven list", Some("Oven list")),
        ("/rename", None),
        ("/rename   two   words ", Some("two words")),
    ] {
        let turn = host.prompt(&session, command, "no");
        assert_eq!(turn.result["result"]["stopReason"], "end_turn");
        let rows = titles(&turn);
        assert_eq!(rows.len(), usize::from(title.is_some()));
        if let Some(title) = title {
            assert_eq!(rows[0]["title"], title);
            assert!(
                !rows[0]["_meta"]["kaidera"]["rename"]
                    .as_str()
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                turn.text("agent_message_chunk"),
                format!("This chat is now called \"{title}\".")
            );
        } else {
            assert_eq!(
                turn.text("agent_message_chunk"),
                "Type /rename and the new name of this chat."
            );
        }
        assert!(seen.try_recv().is_err());
    }
    assert_eq!(
        steer(&mut host, &session, "/rename Later")["result"]["outcome"],
        "promptRequired"
    );
    host.stop();
}

#[test]
fn name_chat_tool_sends_marked_title_and_is_offered() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("name_chat", json!({"name":"  Oven   list "})),
        Say::Text("Done."),
    ]);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Call this chat Oven list.", "no");
    let rows = titles(&turn);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["title"], "Oven list");
    assert!(
        !rows[0]["_meta"]["kaidera"]["rename"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert!(turn.asked.is_empty());
    let (_, request) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "name_chat")
    );
    let (_, next) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        next["messages"]
            .to_string()
            .contains("This chat is now called")
    );
    host.stop();
}

#[test]
fn name_chat_is_not_offered_in_an_order() {
    let project = tempfile::tempdir().unwrap();
    fs::write(project.path().join("order.txt"), "Answer the question.").unwrap();
    let (address, seen) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
    let output = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args([
            "run",
            "--order",
            "order.txt",
            "--minutes",
            "1",
            "--result",
            "result.txt",
        ])
        .current_dir(project.path())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("NUVO_HOME", project.path().join("nuvo-home"))
        .env("NUVO_PROVIDER_URL", address)
        .env("NUVO_PROVIDER_KEY", KEY)
        .env("NUVO_PROVIDER_FORMAT", "chat_completions")
        .env("NUVO_MODEL", "order-model")
        .env("NUVO_EFFORT", "low")
        .output()
        .unwrap();
    assert!(output.status.success());
    let (_, request) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        !request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["function"]["name"] == "name_chat")
    );
}
