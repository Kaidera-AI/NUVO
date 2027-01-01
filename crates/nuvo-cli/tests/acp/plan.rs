// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A chat that a person's own ChatGPT plan pays for, in an app that keeps the accounts.

use super::*;
use crate::plan_file::{call, fits, kept, new_tokens, sign_in, stand_in, text};

fn entry(data: &Path) -> Value {
    json!({"providerId": "chatgpt-1", "label": "ChatGPT plan", "plan": "chatgpt",
    "planDataHome": data, "models": [
        {"id": "gpt-6.2-sol", "label": "Sol 6.2", "format": "openai-responses",
         "efforts": ["low", "medium", "high"]},
        {"id": "old", "format": "openai-chat-completions"},
    ]})
}

fn kaidera(turn: &Turn) -> &Value {
    &turn.result["error"]["data"]["kaidera"]
}

#[test]
fn an_app_gives_the_folder_of_the_account_and_every_answer_names_the_plan() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    fs::write(project.path().join("a.txt"), "contents").unwrap();
    let (address, seen) = model(vec![
        Say::Error(200, new_tokens()),
        Say::Closed(call("read", &json!({"path": "a.txt"}))),
        Say::Closed(text("Read.")),
    ]);
    sign_in(data.path(), &address, 60);
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    assert_eq!(
        set_account(&mut host, &entry(data.path()))["result"],
        json!({"skipped": ["old"]})
    );
    let listed = host.request("_kaidera/providers/list", json!({}), "no");
    let listed = &listed.result["result"]["providers"][0];
    assert_eq!(
        (&listed["plan"], &listed["models"]),
        (&json!("chatgpt"), &json!(["gpt-6.2-sol"]))
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read a.txt", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Read.");
    assert_eq!(
        turn.result["result"]["_meta"]["kaidera"],
        json!({"model": "chatgpt-1/gpt-6.2-sol", "effort": "medium",
            "providerModel": "gpt-6.2-sol", "plan": "chatgpt"})
    );
    let wire = host.stop();
    assert!(!wire.contains("of-the-plan"), "{wire}");
    let seen: Vec<_> = seen.try_iter().collect();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].0.starts_with("POST /api/accounts/oauth/token "));
    for (head, _) in &seen[1..] {
        assert!(head.contains("Bearer second-access-of-the-plan"), "{head}");
    }
    assert_eq!(
        kept(data.path())["refresh_token"],
        "second-refresh-of-the-plan"
    );
    // The chats of NUVO hold nothing of the sign-in.
    for file in fs::read_dir(home.path()).unwrap() {
        let file = file.unwrap().path();
        if file.is_file() {
            let text = String::from_utf8_lossy(&fs::read(&file).unwrap()).into_owned();
            assert!(!text.contains("of-the-plan"), "{}", file.display());
        }
    }
}

#[test]
fn a_chat_says_when_the_sign_in_is_missing_and_when_the_limit_is_reached() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let code = "subscription_sharing_usage_limit_exceeded";
    let (address, seen) = model(vec![
        Say::RetryAfter(
            429,
            json!({"error": {"code": code, "message": "Limit."}}),
            60,
        ),
        Say::Error(
            403,
            json!({"error": {"code": "chatpass_v2_scope_not_authorized", "message": "No."}}),
        ),
        Say::Closed(text("Again.")),
    ]);
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    set_account(&mut host, &entry(data.path()));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(
        kaidera(&turn),
        &json!({"kind": "access_refused", "providerId": "chatgpt-1",
            "model": "chatgpt-1/gpt-6.2-sol", "status": 401,
            "providerCode": "plan_signed_out", "plan": "chatgpt"})
    );
    // The person signs in meanwhile; the app sets the entry again, as after every sign-in.
    sign_in(data.path(), &address, 3000);
    set_account(&mut host, &entry(data.path()));
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(kaidera(&turn)["kind"], "limit_reached", "{:?}", turn.result);
    assert_eq!(kaidera(&turn)["providerCode"], code);
    assert_eq!(seen.try_iter().count(), 1);
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(
        kaidera(&turn)["kind"],
        "access_refused",
        "{:?}",
        turn.result
    );
    let words = turn.result["error"]["message"].as_str().unwrap();
    assert!(words.contains("does not allow NUVO"), "{words}");
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Again.");
    host.stop();
}

/// The person signs in with another account while the chat is open.
#[test]
fn what_one_account_sealed_is_not_sent_to_another() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let sealed = json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "sealed-by-one",
        "summary": []});
    let mut first = text("One.");
    first.insert(
        0,
        json!({"type": "response.output_item.done", "item": sealed}),
    );
    let (address, seen) = model(vec![
        Say::Closed(first),
        Say::Closed(text("Two.")),
        Say::Closed(text("Three.")),
    ]);
    sign_in(data.path(), &address, 3000);
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    set_account(&mut host, &entry(data.path()));
    let session = host.open(project.path());
    host.prompt(&session, "Hello", "no");
    host.prompt(&session, "Again", "no");
    let mut other = kept(data.path());
    other["client_id"] = json!("oaiapp_other");
    other["access_token"] = json!("other-access-of-the-plan");
    let file = data.path().join("nuvo/credentials-chatgpt.json");
    fs::write(file, other.to_string()).unwrap();
    let turn = host.prompt(&session, "And now", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Three.");
    host.stop();
    let asked: Vec<_> = seen.try_iter().collect();
    let holds = |at: usize| asked[at].1.to_string().contains("sealed-by-one");
    assert!(holds(1) && !holds(2), "{}", asked[2].1);
    assert!(asked[2].0.contains("Bearer other-access-of-the-plan"));
}

/// It changes while a request is under way, whose token is then too old. The request was written
/// for the first account and does not go out again for the second.
#[test]
fn a_request_for_one_account_is_not_repeated_with_another() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let folder = data.path().to_owned();
    let script = vec![
        Say::Error(
            401,
            json!({"error": {"code": "token_expired", "message": "Old."}}),
        ),
        Say::Closed(text("For the second.")),
    ];
    let mut first = true;
    let (address, seen) = scripted::model_with(script, move |_, _, say| {
        if std::mem::take(&mut first) {
            let mut other = kept(&folder);
            other["client_id"] = json!("oaiapp_other");
            other["access_token"] = json!("other-access-of-the-plan");
            let file = folder.join("nuvo/credentials-chatgpt.json");
            fs::write(file, other.to_string()).unwrap();
        }
        say
    });
    sign_in(data.path(), &address, 3000);
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    set_account(&mut host, &entry(data.path()));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Hello", "no");
    let words = turn.result["error"]["message"].as_str().unwrap();
    assert!(
        words.contains("The ChatGPT account changed just now. Send the message again."),
        "{words}"
    );
    assert_eq!(seen.try_iter().count(), 1);
    let turn = host.prompt(&session, "Hello", "no");
    assert_eq!(turn.text("agent_message_chunk"), "For the second.");
    let (head, _) = seen.recv().unwrap();
    assert!(head.contains("Bearer other-access-of-the-plan"), "{head}");
    host.stop();
}

/// A long chat gets shorter with a question to the same model, and pictures go along.
#[test]
fn a_long_chat_with_a_picture_is_shortened_on_the_plan() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let (address, seen) = model(vec![
        Say::Closed(text("Summary of the goal.")),
        Say::Closed(text("Seen.")),
    ]);
    sign_in(data.path(), &address, 3000);
    saved_chat(
        home.path(),
        &[
            json!({"kind": "user", "text": format!("old goal {}", "a".repeat(26_000))}),
            json!({"kind": "assistant", "text": "Old answer."}),
        ],
    );
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    let mut entry = entry(data.path());
    entry["models"][0]["contextWindow"] = json!(8192);
    set_account(&mut host, &entry);
    load(&mut host, "chat", project.path());
    choose_model(&mut host, "chat", "chatgpt-1/gpt-6.2-sol");
    let turn = host.request(
        "session/prompt",
        json!({"sessionId": "chat", "prompt": [
            {"type": "text", "text": "What is in the picture?"},
            {"type": "image", "mimeType": "image/gif", "data": crate::scripted::GIF_DATA},
        ]}),
        "no",
    );
    assert!(
        turn.text("agent_message_chunk").ends_with("Seen."),
        "{:?}",
        turn.result
    );
    host.stop();
    let [summary, answer] = [0; 2].map(|_| seen.recv().unwrap().1);
    fits(&summary);
    fits(&answer);
    assert!(answer.to_string().contains("Summary of the goal."));
    assert!(answer.to_string().contains("input_image"), "{answer}");
}

#[test]
fn an_entry_that_mixes_a_plan_with_a_key_is_refused() {
    let home = tempfile::tempdir().unwrap();
    let mut host = Host::kos(home.path());
    for (name, value) in [
        ("baseUrl", json!("https://example.com/v1")),
        ("headers", json!({"authorization": "Bearer a-key"})),
        ("plan", json!("claude")),
        ("planDataHome", json!("not/whole")),
    ] {
        let mut entry = entry(home.path());
        entry[name] = value;
        let answer = set_account(&mut host, &entry);
        assert!(answer["error"].is_object(), "{name}: {answer}");
    }
    host.stop();
}

/// A person's file is asked about, also when the whole computer is open to a chat.
#[test]
fn a_chat_does_not_open_the_file_of_the_sign_in_by_itself() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let file = data.path().join("nuvo/credentials-chatgpt.json");
    let (address, seen) = model(vec![
        Say::Closed(call("read", &json!({"path": file}))),
        Say::Closed(text("Not read.")),
    ]);
    sign_in(data.path(), &address, 3000);
    let mut host = Host::launch(home.path(), None, &[stand_in(&address)]);
    set_account(&mut host, &entry(data.path()));
    let session = host.open(project.path());
    let turn = host.prompt(&session, "Read it", "no");
    assert_eq!(turn.text("agent_message_chunk"), "Not read.");
    host.stop();
    let (_, second) = seen.try_iter().nth(1).unwrap();
    let second = second.to_string();
    for secret in ["of-the-plan", "user-invented"] {
        assert!(!second.contains(secret), "{second}");
    }
}
