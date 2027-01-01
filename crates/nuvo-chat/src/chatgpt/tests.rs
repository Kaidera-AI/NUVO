// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

use super::*;
use crate::{
    stand_in::{Asked, stand_in},
    transport::runtime,
};

pub(super) const RENEW: &str = "POST /api/accounts/oauth/token HTTP/1.1";

/// A sign-in as it stands after an hour or a day.
pub(super) fn record(issuer: &str, lives: i64) -> Record {
    Record {
        issuer: issuer.into(),
        client_id: "oaiapp_invented".into(),
        subject: "user-invented".into(),
        email: Some("person@example.com".into()),
        scopes: vec!["openid".into(), USE_PLAN.into()],
        access_token: "first-access".into(),
        refresh_token: "first-refresh".into(),
        expires_at: now().saturating_add_signed(lives),
        refresh_from: 0,
    }
}

/// A folder of an app with this sign-in in it.
pub(super) fn kept(record: &Record) -> (tempfile::TempDir, Place) {
    let data = tempfile::tempdir().unwrap();
    let place = Place::new(Some(data.path())).unwrap();
    let _lock = place.lock().unwrap();
    place.write(record).unwrap();
    (data, place)
}

pub(super) fn field(asked: &Asked, name: &str) -> String {
    let form = Url::parse(&format!("http://form?{}", asked.body)).unwrap();
    let mut found = form.query_pairs().filter(|(key, _)| key == name);
    found.next().unwrap().1.into_owned()
}

fn second() -> (u16, String) {
    let body = json!({"access_token": "second-access", "refresh_token": "second-refresh",
        "expires_in": 3600, "token_type": "Bearer"});
    (200, body.to_string())
}

fn refuse(status: u16, code: &str) -> (u16, String) {
    (status, json!({"error": code}).to_string())
}

fn kind(event: Event) -> (Option<&'static str>, String) {
    match event {
        Event::Refused { status, body, .. } => {
            let body: Value = serde_json::from_str(&body).unwrap();
            let code = code(&body).unwrap();
            (sentence(Some(status), Some(code)).map(|s| s.0), code.into())
        }
        Event::Broken(why) => (None, why.into()),
        _ => panic!("another event"),
    }
}

#[test]
fn a_token_is_renewed_before_its_end_and_the_file_keeps_the_new_pair() {
    let (address, asked) = stand_in(|_, _| second());
    let (data, place) = kept(&record(&address, 60));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let runtime = runtime().unwrap();
    for _ in 0..2 {
        assert_eq!(
            runtime.block_on(plan.token()).ok().unwrap(),
            "second-access"
        );
    }
    // Another program finds the new token in the file.
    let other = ChatGpt::new(Some(data.path())).unwrap();
    assert_eq!(
        runtime.block_on(other.token()).ok().unwrap(),
        "second-access"
    );
    let asked = lock(&asked);
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].line, RENEW);
    for (name, value) in [
        ("grant_type", "refresh_token"),
        ("client_id", "oaiapp_invented"),
        ("refresh_token", "first-refresh"),
        ("resource", &format!("{address}/v1")),
    ] {
        assert_eq!(field(&asked[0], name), value);
    }
    let kept = place.read().unwrap().unwrap();
    assert_eq!(kept.refresh_token, "second-refresh");
    // OpenAI names the rights only when they change.
    assert!(kept.allows(USE_PLAN) && kept.expires_at > now() + 3000);
    for (name, mode) in [("credentials-chatgpt.json", 0o600), ("", 0o700)] {
        let file = fs::metadata(place.folder().join(name)).unwrap();
        assert_eq!(file.permissions().mode() & 0o777, mode, "{name}");
    }
    assert_eq!(plan.token_texts(), ["second-access", "second-refresh"]);
}

#[test]
fn a_token_that_still_lives_asks_nobody() {
    let (address, asked) = stand_in(|_, _| second());
    let mut early = record(&address, 200);
    // OpenAI may name a time before which no renewal is given.
    early.refresh_from = now() + 100;
    for record in [record(&address, 3000), early] {
        let (data, _) = kept(&record);
        let plan = ChatGpt::new(Some(data.path())).unwrap();
        let token = runtime().unwrap().block_on(plan.token());
        assert_eq!(token.ok().unwrap(), "first-access");
    }
    assert!(lock(&asked).is_empty());
}

/// Each renewal token works once: a second use would end the sign-in of the first program too.
#[test]
fn of_several_programs_one_renews() {
    let (address, asked) = stand_in(|count, _| {
        std::thread::sleep(Duration::from_millis(200));
        if count == 0 {
            second()
        } else {
            refuse(400, "refresh_token_reused")
        }
    });
    let (data, _) = kept(&record(&address, -5));
    let programs: Vec<_> = (0..4)
        .map(|_| {
            let plan = ChatGpt::new(Some(data.path())).unwrap();
            std::thread::spawn(move || runtime().unwrap().block_on(plan.token()).ok())
        })
        .collect();
    for program in programs {
        assert_eq!(program.join().unwrap().unwrap(), "second-access");
    }
    assert_eq!(lock(&asked).len(), 1);
}

#[test]
fn a_stop_during_a_renewal_does_not_lose_the_new_token() {
    let (address, asked) = stand_in(|_, _| {
        std::thread::sleep(Duration::from_millis(400));
        second()
    });
    let (data, place) = kept(&record(&address, -5));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let runtime = runtime().unwrap();
    let stopped = runtime
        .block_on(async { tokio::time::timeout(Duration::from_millis(100), plan.token()).await });
    assert!(stopped.is_err());
    finish_renewals();
    assert_eq!(
        place.read().unwrap().unwrap().refresh_token,
        "second-refresh"
    );
    let token = runtime.block_on(plan.token()).ok().unwrap();
    assert_eq!((token.as_str(), lock(&asked).len()), ("second-access", 1));
}

#[test]
fn a_token_that_openai_refuses_is_replaced_whatever_its_time_says() {
    let (address, asked) = stand_in(|_, _| second());
    let (data, _) = kept(&record(&address, 3000));
    let [first, late] = [0; 2].map(|_| ChatGpt::new(Some(data.path())).unwrap());
    let runtime = runtime().unwrap();
    for plan in [&first, &late] {
        let token = runtime.block_on(plan.token()).ok().unwrap();
        assert_eq!(token, "first-access");
    }
    for plan in [&first, &late] {
        plan.refuse_token("first-access".into());
        let token = runtime.block_on(plan.token()).ok().unwrap();
        assert_eq!(token, "second-access");
    }
    // The second program found the new token in the file.
    assert_eq!(lock(&asked).len(), 1);
}

/// Chats and the two models of Fusion share one account: both had sent the old token.
#[test]
fn two_requests_that_were_refused_together_renew_once() {
    let (address, asked) = stand_in(|count, _| {
        if count == 0 {
            second()
        } else {
            refuse(400, "refresh_token_reused")
        }
    });
    let (data, _) = kept(&record(&address, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let runtime = runtime().unwrap();
    let old = runtime.block_on(plan.token()).ok().unwrap();
    // The second one comes back before the renewal, and after it.
    for late in [false, true] {
        plan.refuse_token(old.clone());
        if !late {
            plan.refuse_token(old.clone());
        }
        let token = runtime.block_on(plan.token()).ok().unwrap();
        assert_eq!(token, "second-access");
    }
    assert_eq!(lock(&asked).len(), 1);
    // What OpenAI answers is still cleaned of the token that went with the question.
    plan.refuse_token("second-access".into());
    assert!(plan.token_texts().contains(&"second-access".to_owned()));
}

/// The person signs out, or takes another account, while a chat is open.
#[test]
fn an_open_chat_follows_the_sign_in() {
    let (address, asked) = stand_in(|_, _| second());
    let (data, place) = kept(&record(&address, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let runtime = runtime().unwrap();
    let token = || runtime.block_on(plan.token());
    assert_eq!(token().ok().unwrap(), "first-access");
    assert_eq!(plan.account(), "oaiapp_invented");

    let mut gone = record(&address, 3000);
    gone.forget_tokens();
    place.write(&gone).unwrap();
    let event = token().unwrap_err();
    assert_eq!(kind(event), (Some("access_refused"), SIGNED_OUT.into()));

    let mut other = record(&address, 3000);
    (other.client_id, other.access_token) = ("oaiapp_two".into(), "access-of-two".into());
    place.write(&other).unwrap();
    assert_eq!(token().ok().unwrap(), "access-of-two");
    assert_eq!(plan.account(), "oaiapp_two");
    assert!(lock(&asked).is_empty());
}

/// The request was written for the account from before.
#[test]
fn a_request_does_not_go_out_with_the_token_of_another_account() {
    let (data, _) = kept(&record(OPENAI, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let token = |account| runtime().unwrap().block_on(plan.token_of(account));
    assert_eq!(token("oaiapp_invented").ok().unwrap(), "first-access");
    let Err(Event::Refused { body, .. }) = token("oaiapp_before") else {
        panic!("a token for another account");
    };
    assert!(body.contains("changed just now"), "{body}");
}

/// What one account sealed is not shown to the other.
#[test]
fn thoughts_belong_to_the_account_that_paid_for_them() {
    let mut provider = crate::config::Provider::new(
        Some(MODELS.into()),
        None,
        Some("responses".into()),
        Some("gpt-6.2-sol".into()),
        None,
    )
    .unwrap();
    let with_a_key = provider.place();
    provider.plan = Some(PLAN);
    provider.account = "oaiapp_one".into();
    let one = provider.place();
    provider.account = "oaiapp_two".into();
    assert!(one != with_a_key && one != provider.place());
}

#[test]
fn without_openai_the_old_token_serves_until_its_end() {
    let (address, _) = stand_in(|_, _| (503, String::new()));
    for (lives, works) in [(200, true), (-5, false)] {
        let (data, place) = kept(&record(&address, lives));
        let plan = ChatGpt::new(Some(data.path())).unwrap();
        match runtime().unwrap().block_on(plan.token()) {
            Ok(token) => assert!(works && token == "first-access"),
            Err(event) => {
                let (kind, why) = kind(event);
                assert!(
                    !works && kind.is_none() && why.contains("Check the network"),
                    "{why}"
                );
            }
        }
        // A fault on the way ends no sign-in.
        assert_eq!(
            place.read().unwrap().unwrap().refresh_token,
            "first-refresh"
        );
    }
}

#[test]
fn a_sign_in_that_openai_ended_is_gone_here_too_but_not_its_registration() {
    for code in ["invalid_grant", "refresh_token_expired"] {
        let (address, asked) = stand_in(move |_, _| refuse(400, code));
        let (data, place) = kept(&record(&address, -5));
        let plan = ChatGpt::new(Some(data.path())).unwrap();
        for _ in 0..2 {
            let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
            assert_eq!(kind(event), (Some("access_refused"), SIGNED_OUT.into()));
        }
        assert_eq!(lock(&asked).len(), 1);
        let kept = place.read().unwrap().unwrap();
        assert!(!kept.signed_in() && kept.refresh_token.is_empty());
        assert_eq!(kept.client_id, "oaiapp_invented");
    }
}

#[test]
fn a_registration_that_openai_no_longer_knows_is_forgotten() {
    let (address, _) = stand_in(|_, _| refuse(401, "invalid_client"));
    let (data, place) = kept(&record(&address, -5));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
    assert_eq!(kind(event), (Some("access_refused"), SIGNED_OUT.into()));
    let kept = place.read().unwrap().unwrap();
    assert!(!kept.signed_in() && kept.client_id.is_empty());
}

#[test]
fn a_file_or_folder_that_others_can_change_is_not_trusted() {
    let (data, place) = kept(&record(OPENAI, 3000));
    let file = place.folder().join("credentials-chatgpt.json");
    let mode = |path: &Path, mode| {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    };
    let token = || {
        let plan = ChatGpt::new(Some(data.path())).unwrap();
        runtime().unwrap().block_on(plan.token())
    };
    mode(&file, 0o644);
    assert_eq!(kind(token().unwrap_err()).1, BROKEN_FILE);
    mode(&file, 0o600);
    assert_eq!(token().ok().unwrap(), "first-access");
    // The file of somebody else under this name.
    let elsewhere = data.path().join("elsewhere");
    fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    assert_eq!(kind(token().unwrap_err()).1, BROKEN_FILE);
    // On many computers a new folder is open to the group of the person.
    mode(place.folder(), 0o775);
    drop(place.lock().unwrap());
    let folder = fs::metadata(place.folder()).unwrap();
    assert_eq!(folder.permissions().mode() & 0o777, 0o755);
}

#[test]
fn without_the_right_to_the_plan_nothing_is_sent() {
    let (address, asked) = stand_in(|_, _| second());
    let mut record = record(&address, 3000);
    record.scopes = vec!["openid".into()];
    let (data, _) = kept(&record);
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
    assert_eq!(kind(event), (Some("access_refused"), NOT_ALLOWED.into()));
    let nobody = tempfile::tempdir().unwrap();
    let plan = ChatGpt::new(Some(nobody.path())).unwrap();
    let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
    assert_eq!(kind(event), (Some("access_refused"), SIGNED_OUT.into()));
    assert_eq!(plan.models().as_str(), "https://api.openai.com/v1");
    assert!(lock(&asked).is_empty());
}

#[test]
fn renewal_without_the_plan_is_saved_but_not_used() {
    let (address, asked) = stand_in(|_, _| {
        (
            200,
            json!({"access_token": "second-access", "refresh_token": "second-refresh",
            "expires_in": 3600, "scope": "openid"})
            .to_string(),
        )
    });
    let (data, place) = kept(&record(&address, -5));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
    assert_eq!(kind(event), (Some("access_refused"), NOT_ALLOWED.into()));
    let saved = place.read().unwrap().unwrap();
    assert_eq!(saved.refresh_token, "second-refresh");
    assert!(!saved.allows(USE_PLAN));
    assert_eq!(lock(&asked).len(), 1);
}

#[test]
fn renewal_waits_until_the_record_can_be_written() {
    let (address, asked) = stand_in(|_, _| second());
    for (lives, refused) in [(200, false), (10, false), (-5, false), (200, true)] {
        let (data, place) = kept(&record(&address, lives));
        fs::create_dir(place.folder().join("credentials-chatgpt.next")).unwrap();
        let plan = ChatGpt::new(Some(data.path())).unwrap();
        if refused {
            plan.refuse_token("first-access".into());
        }
        let result = runtime().unwrap().block_on(plan.token());
        if lives > 0 && !refused {
            assert_eq!(result.ok().unwrap(), "first-access");
        } else {
            assert_eq!(kind(result.unwrap_err()).1, BROKEN_FILE);
        }
        assert_eq!(
            place.read().unwrap().unwrap().refresh_token,
            "first-refresh"
        );
    }
    assert!(lock(&asked).is_empty());
}

#[test]
fn an_unwritable_record_does_not_need_a_network_request() {
    for (lives, works) in [(200, true), (10, true), (-5, false)] {
        let (_data, place) = kept(&record("invalid issuer", lives));
        fs::create_dir(place.folder().join("credentials-chatgpt.next")).unwrap();
        let result = runtime().unwrap().block_on(current(place, None));
        if works {
            assert_eq!(result.ok().unwrap().access_token, "first-access");
        } else {
            let Event::Refused { body, .. } = result.err().unwrap() else {
                panic!("expected a file error")
            };
            assert!(body.contains("could not be kept"));
        }
    }
}

/// The file says where the tokens go. So a file from elsewhere must not lead them away.
#[test]
fn tokens_go_only_to_openai_or_to_this_computer() {
    for issuer in [
        "https://auth.openai.com.example.com",
        "http://auth.openai.com",
        "https://127.0.0.1:1",
        "http://10.0.0.1:1",
        "http://localhost:1",
        "http://127.0.0.1:1/x",
        "http://127.0.0.1:1@example.com",
        "",
    ] {
        assert!(Doors::of(issuer).is_err(), "{issuer}");
        let (data, _) = kept(&record(issuer, 3000));
        assert!(ChatGpt::new(Some(data.path())).is_err(), "{issuer}");
    }
    let openai = Doors::of(OPENAI).unwrap();
    assert!(!openai.stand_in && openai.models() == "https://api.openai.com/v1");
}

#[test]
fn a_broken_file_is_no_sign_in_and_says_so() {
    let (data, place) = kept(&record(OPENAI, 3000));
    fs::write(place.folder().join("credentials-chatgpt.json"), "{\"iss").unwrap();
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let token = || runtime().unwrap().block_on(plan.token());
    assert_eq!(
        kind(token().unwrap_err()),
        (Some("access_refused"), BROKEN_FILE.into())
    );
    // A sign-out takes away whatever stands there. OpenAI could not be told.
    assert!(!sign_in::end(&place).unwrap());
    assert_eq!(kind(token().unwrap_err()).1, SIGNED_OUT);
}

#[test]
fn tools_and_calls_stand_in_one_group_for_this_door() {
    let read = json!({"type": "function", "name": "read"});
    let mut sent = json!({"tools": [read], "input": [
        {"type": "message", "role": "user", "content": "Hello"},
        {"type": "function_call", "name": "read", "call_id": "1", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "1", "output": "x"},
    ]});
    let before = sent.clone();
    body(Format::ChatCompletions, &mut sent);
    assert_eq!(sent, before);
    body(Format::Responses, &mut sent);
    let [group] = sent["tools"].as_array().unwrap().as_slice() else {
        panic!("{sent}");
    };
    assert_eq!(group["type"], "namespace");
    assert_eq!((&group["name"], &group["tools"][0]), (&json!(GROUP), &read));
    assert!(sent["input"][0]["namespace"].is_null() && sent["input"][2]["namespace"].is_null());
    assert_eq!(sent["input"][1]["namespace"], GROUP);
    let mut without = json!({"input": [], "tools": []});
    body(Format::Responses, &mut without);
    assert_eq!(without["tools"], json!([]));
    let mut none = json!({"input": []});
    body(Format::Responses, &mut none);
    assert_eq!(none, json!({"input": []}));
}

#[test]
fn the_new_token_never_stands_in_an_error() {
    let (address, _) = stand_in(|_, _| {
        (
            400,
            json!({"error": {"code": "odd", "message": "refused first-access"}}).to_string(),
        )
    });
    let (data, _) = kept(&record(&address, -5));
    let plan = Arc::new(ChatGpt::new(Some(data.path())).unwrap());
    assert_eq!(format!("{plan:?}"), "");
    let event = runtime().unwrap().block_on(plan.token()).unwrap_err();
    let Event::Refused { status, body, .. } = &event else {
        panic!("expected a refusal")
    };
    let answer: Value = serde_json::from_str(body).unwrap();
    assert!(words(&answer).contains("first-access"));
    let shown = sign_in::refusal(*status, &answer, &plan);
    assert!(!shown.message.contains("first-access"));
    let (kind, code) = kind(event);
    assert_eq!((kind, code.as_str()), (None, "odd"));
}

#[test]
fn a_refusal_sentence_redacts_the_token_in_the_answer() {
    let (data, _) = kept(&record(OPENAI, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let answer = json!({"error": {"code": "odd", "message": "refused first-access"}});
    let shown = sign_in::refusal(400, &answer, &plan);
    assert!(shown.message.contains("refused"));
    assert!(!shown.message.contains("first-access"));
}
