// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::AtomicBool;

use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

use super::*;
use crate::{
    model::{Access, Reply, RequestError, Role},
    options::Accounts,
    stand_in::{Asked, KEY, stand_in as google},
};

const TOKEN_TEXT: &str = "ya29.invented-token-of-the-stand-in";
const PLACE: &str = "/v1/projects/invented-project/locations/global";

fn file(sign_in: &str) -> Value {
    let edge = |word: &str| format!("-----{word} {} KEY-----\n", "PRIVATE");
    json!({
        "type": "service_account", "project_id": "invented-project",
        "private_key_id": "1", "client_email": "nuvo@invented-project.iam.gserviceaccount.com",
        "private_key": format!("{}{KEY}{}", edge("BEGIN"), edge("END")),
        "token_uri": sign_in,
    })
}

fn token(seconds: u64) -> (u16, String) {
    let body = json!({"access_token": TOKEN_TEXT, "expires_in": seconds, "token_type": "Bearer"});
    (200, body.to_string())
}

fn hello() -> (u16, String) {
    let event = json!({"choices": [{"delta": {"content": "Hello"}, "finish_reason": "stop"}]});
    (200, format!("data: {event}\n\ndata: [DONE]\n\n"))
}

fn claude_says(text: &str) -> String {
    [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

fn accounts(address: &str) -> Accounts {
    let accounts = Accounts::for_host();
    accounts
        .read()
        .set(&json!({
            "providerId": "g", "label": "Google Cloud", "baseUrl": format!("{address}{PLACE}"),
            "googleServiceAccount": file(&format!("{address}/token")),
            "models": [
                {"id": "google/gemini-3.8-flash", "format": "openai-chat-completions"},
                {"id": "claude-sonnet-5-6", "format": "anthropic-messages"},
            ],
        }))
        .unwrap();
    accounts
}

fn ask(accounts: &Accounts, model: &str) -> Result<Reply, RequestError> {
    let selection = serde_json::from_value(json!({"model": model, "effort": null})).unwrap();
    let access = Access {
        accounts,
        selection: Some(&selection),
        host: None,
        role: Role::Worker,
        gate: None,
        step: "",
    };
    crate::model::stream(
        &access,
        |provider| {
            let system = "Be brief.";
            Ok(match provider.format {
                Format::Messages => (
                    messages::request(provider, system, &[], &json!([]), None),
                    false,
                ),
                _ => (
                    json!({"model": provider.model, "stream": true, "messages": []}),
                    false,
                ),
            })
        },
        &AtomicBool::new(false),
        "answer",
        |_| {},
    )
    .map(|(_, reply)| reply)
}

#[test]
fn signs_in_with_the_file_and_keeps_the_token_for_the_hour() {
    let (address, asked) = google(|_, asked| match asked.line.as_str() {
        "POST /token HTTP/1.1" => token(3600),
        _ => hello(),
    });
    let accounts = accounts(&address);
    for _ in 0..2 {
        assert_eq!(
            ask(&accounts, "g/google/gemini-3.8-flash").unwrap().text,
            "Hello"
        );
    }
    let asked = lock(&asked);
    let lines: Vec<_> = asked.iter().map(|asked| asked.line.as_str()).collect();
    let chat = format!("POST {PLACE}/endpoints/openapi/chat/completions HTTP/1.1");
    assert_eq!(lines, ["POST /token HTTP/1.1", &chat, &chat]);

    let note = asked[0].body.strip_prefix(
        "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion=",
    );
    let (text, signature) = note.unwrap().rsplit_once('.').unwrap();
    let account = Google::new(&file(&format!("{address}/token"))).unwrap();
    UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, account.key.public())
        .verify(text.as_bytes(), &URL_SAFE_NO_PAD.decode(signature).unwrap())
        .unwrap();
    let (head, claims) = text.split_once('.').unwrap();
    let read = |part: &str| -> Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
    };
    assert_eq!(read(head), json!({"alg": "RS256", "typ": "JWT"}));
    let claims = read(claims);
    assert_eq!(
        claims["iss"],
        "nuvo@invented-project.iam.gserviceaccount.com"
    );
    assert_eq!(claims["scope"], SCOPE);
    assert_eq!(claims["aud"], format!("{address}/token"));
    let hour = claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap();
    assert_eq!(hour, 3600);

    for asked in &asked[1..] {
        assert!(
            asked
                .headers
                .contains(&format!("authorization: Bearer {TOKEN_TEXT}\r\n"))
        );
        let body: Value = serde_json::from_str(&asked.body).unwrap();
        assert_eq!(body["model"], "google/gemini-3.8-flash");
    }
    assert!(
        asked
            .iter()
            .all(|asked| asked.headers.contains("user-agent: NUVO/"))
    );
}

#[test]
fn claude_has_a_door_of_its_own() {
    let (address, asked) = google(|_, asked| match asked.line.as_str() {
        "POST /token HTTP/1.1" => token(3600),
        _ => (200, claude_says("Hello")),
    });
    assert_eq!(
        ask(&accounts(&address), "g/claude-sonnet-5-6")
            .unwrap()
            .text,
        "Hello"
    );
    let asked = lock(&asked);
    assert_eq!(
        asked[1].line,
        format!(
            "POST {PLACE}/publishers/anthropic/models/claude-sonnet-5-6:streamRawPredict HTTP/1.1"
        )
    );
    assert!(!asked[1].headers.contains("anthropic-version"));
    let body: Value = serde_json::from_str(&asked[1].body).unwrap();
    assert!(body.get("model").is_none());
    assert_eq!(body["anthropic_version"], messages::VERSION);
    assert_eq!(body["stream"], true);
}

#[test]
fn a_token_that_ran_out_or_was_refused_is_replaced() {
    // Every token of this stand-in has run out at once.
    let (address, asked) = google(|_, asked| match asked.line.as_str() {
        "POST /token HTTP/1.1" => token(0),
        _ => hello(),
    });
    let old = accounts(&address);
    ask(&old, "g/google/gemini-3.8-flash").unwrap();
    ask(&old, "g/google/gemini-3.8-flash").unwrap();
    let tokens = |asked: &Mutex<Vec<Asked>>| {
        lock(asked)
            .iter()
            .filter(|asked| asked.line.contains("/token"))
            .count()
    };
    assert_eq!(tokens(&asked), 2);

    let (address, asked) = google(|count, asked| {
        match (count, asked.line.as_str()) {
        (_, "POST /token HTTP/1.1") => token(3600),
        // Google's own form for all but Gemini: the error in a list.
        (1, _) => (401, json!([{"error": {"code": 401, "message": "Request had invalid authentication credentials.", "status": "UNAUTHENTICATED"}}]).to_string()),
        _ => hello(),
    }
    });
    let refused = accounts(&address);
    let error = ask(&refused, "g/google/gemini-3.8-flash").unwrap_err();
    assert_eq!(error.data.as_ref().unwrap()["status"], 401);
    assert_eq!(
        ask(&refused, "g/google/gemini-3.8-flash").unwrap().text,
        "Hello"
    );
    assert_eq!(tokens(&asked), 2);
}

#[test]
fn a_file_that_google_refuses_is_explained() {
    let (address, _) = google(|_, _| {
        let body = json!({"error": "invalid_grant", "error_description": "Invalid JWT Signature."});
        (400, body.to_string())
    });
    let error = ask(&accounts(&address), "g/google/gemini-3.8-flash").unwrap_err();
    assert_eq!(error.message, NOT_ACCEPTED);
    assert_eq!(error.data.as_ref().unwrap()["kind"], "access_refused");
}

#[test]
fn only_a_whole_file_and_only_google_are_taken() {
    let set = |file: Value, address: &str| {
        let account = json!({"providerId": "g", "label": "G", "baseUrl": address,
            "googleServiceAccount": file, "models": [{"id": "m", "format": "openai-chat-completions"}]});
        Accounts::for_host().read().set(&account)
    };
    let good = file("https://oauth2.googleapis.com/token");
    assert!(set(good.clone(), "").is_ok());
    assert!(set(good.to_string().into(), "").is_ok());
    let eu =
        "https://aiplatform.eu.rep.googleapis.com/v1/projects/p/locations/eu/endpoints/openapi";
    assert!(set(good.clone(), eu).is_ok());
    for elsewhere in [
        "https://example.com/v1",
        "https://googleapis.com.example.com/v1",
        "https://evilgoogleapis.com/v1",
    ] {
        assert!(
            set(good.clone(), elsewhere)
                .unwrap_err()
                .contains("googleapis.com")
        );
    }
    let mut person = good.clone();
    person["type"] = json!("authorized_user");
    let mut torn = good.clone();
    torn["private_key"] = json!(&KEY[..200]);
    for wrong in [person, json!("not JSON"), json!({}), torn] {
        let error = set(wrong, "").unwrap_err();
        assert!(
            error.contains("service account file") && !error.contains(&KEY[..16]),
            "{error}"
        );
    }
    // The note goes to Google, whatever address the file names.
    let mut elsewhere = good;
    elsewhere["token_uri"] = json!("https://example.com/token");
    assert_eq!(Google::new(&elsewhere).unwrap().sign_in.as_str(), TOKEN);
}

#[test]
fn service_account_requires_https_except_on_this_computer() {
    let set = |address: &str| {
        Accounts::for_host().read().set(&json!({
            "providerId": "g", "label": "G", "baseUrl": address,
            "googleServiceAccount": file(""),
            "models": [{"id": "m", "format": "openai-chat-completions"}]
        }))
    };
    for address in [
        "http://192.168.1.2",
        "http://example.googleapis.com",
        "http://intranet",
    ] {
        let error = set(address).unwrap_err();
        assert!(error.contains("baseUrl") && error.contains("HTTPS"));
    }
    for address in ["http://127.0.0.1", "http://[::1]", "http://localhost"] {
        assert!(set(address).is_ok());
    }
    for address in [
        "http://192.168.1.2/token",
        "http://example.googleapis.com/token",
        "http://intranet/token",
    ] {
        let error = Google::new(&file(address)).err().unwrap();
        assert!(error.contains("token_uri") && error.contains("HTTPS"));
    }
    for address in [
        "http://127.0.0.1/token",
        "http://[::1]/token",
        "http://localhost/token",
    ] {
        assert_eq!(
            Google::new(&file(address)).unwrap().sign_in.as_str(),
            address
        );
    }
    let error = crate::config::Provider::new(
        Some("http://192.168.1.2".into()),
        Some(file("").to_string()),
        None,
        Some("m".into()),
        None,
    )
    .err()
    .unwrap();
    assert!(error.contains("NUVO_PROVIDER_URL") && error.contains("HTTPS"));
}

#[test]
fn neither_the_key_nor_the_token_reaches_a_text() {
    let (address, _) = google(|_, asked| match asked.line.as_str() {
        "POST /token HTTP/1.1" => token(3600),
        _ => hello(),
    });
    let accounts = accounts(&address);
    ask(&accounts, "g/google/gemini-3.8-flash").unwrap();
    let text = format!("{}\n{TOKEN_TEXT}", file(""));
    let clean = accounts.redact(text);
    assert!(clean.contains("invented-project"));
    assert!(!clean.contains(TOKEN_TEXT));
    for line in KEY.lines().filter(|line| line.len() >= SHORTEST_LINE) {
        assert!(!clean.contains(line));
    }
}

#[test]
fn the_app_names_the_place_in_any_of_its_forms() {
    let place = "https://aiplatform.googleapis.com/v1/projects/p/locations/global";
    for given in [
        "",
        "/",
        "/endpoints/openapi",
        "/endpoints/openapi/chat/completions",
    ] {
        for (format, end) in [
            (
                Format::ChatCompletions,
                "/endpoints/openapi/chat/completions",
            ),
            (
                Format::Messages,
                "/publishers/anthropic/models/claude-x@1:streamRawPredict",
            ),
        ] {
            let mut url = Url::parse(&format!("{place}{given}")).unwrap();
            complete(&mut url, format, "claude-x@1");
            assert_eq!(url.as_str(), format!("{place}{end}"));
        }
    }
}

#[test]
fn a_missing_right_names_the_role() {
    let (address, _) = google(|_, asked| match asked.line.as_str() {
        "POST /token HTTP/1.1" => token(3600),
        _ => {
            let why = "Permission 'aiplatform.endpoints.predict' denied";
            let error =
                json!([{"error": {"code": 403, "message": why, "status": "PERMISSION_DENIED"}}]);
            (403, error.to_string())
        }
    });
    let error = ask(&accounts(&address), "g/google/gemini-3.8-flash").unwrap_err();
    assert_eq!(error.message, NO_RIGHT);
}

#[test]
fn a_file_can_stand_where_a_key_stands() {
    let start = |file: String, format: &str| {
        let (key, model) = (Some(file), Some("google/gemini-3.8-flash".into()));
        crate::config::Provider::new(None, key, Some(format.into()), model, None)
    };
    let provider = start(file("").to_string(), "chat_completions").unwrap();
    let accounts = Accounts::from_start(Ok(provider), "");
    let selection = accounts.read().initial();
    let registry = accounts.read();
    let (provider, headers, _) = registry.resolve(selection.as_ref()).unwrap();
    let place = "https://aiplatform.googleapis.com/v1/projects/invented-project/locations/global";
    let whole = format!("{place}/endpoints/openapi/chat/completions");
    assert_eq!(provider.url.as_str(), whole);
    assert!(headers.google().is_some());
    assert!(start(file("").to_string(), "responses").is_err());
}
