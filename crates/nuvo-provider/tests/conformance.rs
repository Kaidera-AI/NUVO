// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{cell::Cell, io::ErrorKind, net::TcpListener, rc::Rc, time::Duration};

use nuvo_provider::{
    Catalogue, CredentialResolver, HttpRequest, HttpResponse, HttpTransport, ModelRequest,
    ModelResponse, Provider, ProviderClient, Refusal, Transport, WireFormat,
};
use reqwest::Url;
use serde_json::{Value, json};

const MODEL: &str = "requested-model";
const RESPONSES_INPUT: &[u8] = br#"{"input":"synthetic prompt"}"#;
const CHAT_INPUT: &[u8] = br#"{"messages":[{"role":"user","content":"synthetic prompt"}]}"#;
const MESSAGES_INPUT: &[u8] =
    br#"{"max_tokens":32,"messages":[{"role":"user","content":"synthetic prompt"}]}"#;

struct NoCredentials;

impl CredentialResolver for NoCredentials {
    fn resolve(&mut self, _: &str, _: &str, _: &Url) -> Option<String> {
        panic!("the keyless fixture must not resolve credentials");
    }
}

struct FixtureTransport {
    calls: Rc<Cell<u32>>,
    wire: WireFormat,
    destination: &'static str,
    request: Value,
    response: Option<HttpResponse>,
}

impl Transport for FixtureTransport {
    fn post(&mut self, request: HttpRequest<'_>) -> Result<HttpResponse, Refusal> {
        self.calls.set(self.calls.get() + 1);
        assert_eq!(request.wire, self.wire);
        assert_eq!(request.destination.as_str(), self.destination);
        assert!(request.credential.is_none());
        assert_eq!(
            serde_json::from_slice::<Value>(request.body).unwrap(),
            self.request
        );
        Ok(self.response.take().expect("the client must not retry"))
    }
}

fn catalogue() -> Catalogue {
    Catalogue::from_json(include_bytes!("fixtures/catalogue.json")).unwrap()
}

fn run_fixture(
    slot: &str,
    wire: WireFormat,
    destination: &'static str,
    input: &[u8],
    expected: Value,
    response: &[u8],
    served_model: &str,
) {
    let catalogue = catalogue();
    let calls = Rc::new(Cell::new(0));
    let transport = FixtureTransport {
        calls: Rc::clone(&calls),
        wire,
        destination,
        request: expected,
        response: Some(HttpResponse {
            status: 200,
            body: response.to_vec(),
        }),
    };
    let mut client =
        ProviderClient::bind(&catalogue, slot, MODEL, None, transport, NoCredentials).unwrap();
    let response = client
        .respond(ModelRequest {
            wire,
            model: MODEL,
            input,
            remaining: &|| Some(Duration::MAX),
        })
        .unwrap();
    assert_eq!(response.wire, wire);
    assert_eq!(
        response.disposition,
        nuvo_provider::ResponseDisposition::Final
    );
    assert_eq!(response.served_model, served_model);
    assert_eq!(response.receipt_model(), Some(served_model));
    assert_eq!(response.usage.input_tokens, 11);
    assert_eq!(response.usage.output_tokens, 3);
    assert_eq!(response.output.as_array().unwrap().len(), 1);
    assert_eq!(calls.get(), 1);
}

#[test]
fn openai_responses_uses_input_and_returns_the_observed_model() {
    run_fixture(
        "responses-fixture",
        WireFormat::OpenAiResponses,
        "http://127.0.0.1:9/v1/responses",
        RESPONSES_INPUT,
        json!({"model":MODEL,"input":"synthetic prompt","stream":false,"store":false}),
        include_bytes!("fixtures/responses.json"),
        "served-responses-v1",
    );
}

#[test]
fn chat_completions_keeps_the_compatible_provider_prefix() {
    run_fixture(
        "chat-fixture",
        WireFormat::OpenAiChatCompletions,
        "http://127.0.0.1:9/gateway/v1/chat/completions",
        CHAT_INPUT,
        json!({"model":MODEL,"messages":[{"role":"user","content":"synthetic prompt"}],"stream":false}),
        include_bytes!("fixtures/chat-completions.json"),
        "served-chat-v1",
    );
}

#[test]
fn anthropic_messages_keeps_the_required_token_limit() {
    run_fixture(
        "messages-fixture",
        WireFormat::AnthropicMessages,
        "http://[::1]:9/v1/messages",
        MESSAGES_INPUT,
        json!({"model":MODEL,"messages":[{"role":"user","content":"synthetic prompt"}],"max_tokens":32,"stream":false}),
        include_bytes!("fixtures/messages.json"),
        "served-messages-v1",
    );
}

struct NoTransport;

impl Transport for NoTransport {
    fn post(&mut self, _: HttpRequest<'_>) -> Result<HttpResponse, Refusal> {
        panic!("a refused request must not reach the transport");
    }
}

#[test]
fn missing_slot_or_wrong_authority_refuses_before_dispatch() {
    let catalogue = catalogue();
    let missing = ProviderClient::bind(
        &catalogue,
        "missing",
        MODEL,
        None,
        NoTransport,
        NoCredentials,
    );
    assert!(matches!(missing, Err(Refusal::MissingSlot)));
    assert_eq!(Refusal::MissingSlot.contract_code(), "missing_provider");
    let wrong_model = ProviderClient::bind(
        &catalogue,
        "responses-fixture",
        "other",
        None,
        NoTransport,
        NoCredentials,
    );
    assert!(matches!(wrong_model, Err(Refusal::AuthorityMismatch)));

    let mut client = ProviderClient::bind(
        &catalogue,
        "responses-fixture",
        MODEL,
        None,
        NoTransport,
        NoCredentials,
    )
    .unwrap();
    assert!(matches!(
        client.respond(ModelRequest {
            wire: WireFormat::AnthropicMessages,
            model: MODEL,
            input: MESSAGES_INPUT,
            remaining: &|| Some(Duration::MAX),
        }),
        Err(Refusal::AuthorityMismatch)
    ));
    assert!(matches!(
        client.respond(ModelRequest {
            wire: WireFormat::OpenAiResponses,
            model: MODEL,
            input: br#"{"input":"synthetic","store":true}"#,
            remaining: &|| Some(Duration::MAX),
        }),
        Err(Refusal::InvalidInput)
    ));
    assert!(matches!(
        client.respond(ModelRequest {
            wire: WireFormat::OpenAiResponses,
            model: MODEL,
            input: br#"{"input":"synthetic","tools":[{"type":"web_search"}]}"#,
            remaining: &|| Some(Duration::MAX),
        }),
        Err(Refusal::InvalidInput)
    ));
}

struct MissingCredential;

impl CredentialResolver for MissingCredential {
    fn resolve(&mut self, reference: &str, slot: &str, destination: &Url) -> Option<String> {
        assert_eq!(reference, "fixture-reference");
        assert_eq!(slot, "credential-fixture");
        assert_eq!(
            destination.as_str(),
            "https://provider.invalid/v1/responses"
        );
        None
    }
}

#[test]
fn unresolved_credential_checks_the_exact_destination_and_dispatches_nothing() {
    let catalogue = catalogue();
    let mut client = ProviderClient::bind(
        &catalogue,
        "credential-fixture",
        MODEL,
        Some("fixture-reference"),
        NoTransport,
        MissingCredential,
    )
    .unwrap();
    assert!(matches!(
        client.respond(ModelRequest {
            wire: WireFormat::OpenAiResponses,
            model: MODEL,
            input: RESPONSES_INPUT,
            remaining: &|| Some(Duration::MAX),
        }),
        Err(Refusal::CredentialUnavailable)
    ));
}

#[test]
fn catalogue_refuses_cleartext_auth_and_nonloopback_keyless_routes() {
    let fixture = include_str!("fixtures/catalogue.json");
    for invalid in [
        fixture.replace("https://provider.invalid", "http://provider.invalid"),
        fixture.replace("127.0.0.1", "provider.invalid"),
        fixture.replace("provider.invalid/v1", "provider.invalid/v1?mode=other"),
    ] {
        assert!(matches!(
            Catalogue::from_json(invalid.as_bytes()),
            Err(Refusal::InvalidCatalogue)
        ));
    }
}

#[test]
fn provider_errors_and_nonterminal_responses_never_supply_success_metadata() {
    let catalogue = catalogue();
    let wire = WireFormat::OpenAiResponses;
    for (status, body, expected) in [
        (401, &b"private diagnostic"[..], Refusal::ProviderAuth),
        (429, &b"private diagnostic"[..], Refusal::RateLimited),
        (302, &b"redirect"[..], Refusal::Protocol),
        (200, &b"{}"[..], Refusal::UnrecordableServedModel),
        (200, &br#"{"model":"fixture","status":"in_progress"}"#[..], Refusal::Protocol),
        (200, &br#"{"model":"fixture","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}"#[..], Refusal::Exhausted),
    ] {
        let transport = FixtureTransport {
            calls: Rc::new(Cell::new(0)),
            wire,
            destination: "http://127.0.0.1:9/v1/responses",
            request: json!({"model":MODEL,"input":"synthetic prompt","stream":false,"store":false}),
            response: Some(HttpResponse { status, body: body.to_vec() }),
        };
        let mut client = ProviderClient::bind(
            &catalogue, "responses-fixture", MODEL, None, transport, NoCredentials,
        ).unwrap();
        let result = client.respond(ModelRequest {
            wire,
            model: MODEL,
            input: RESPONSES_INPUT,
            remaining: &|| Some(Duration::MAX),
        });
        assert!(matches!(result, Err(refusal) if refusal == expected));
        assert!(!expected.to_string().contains("private diagnostic"));
    }
}

fn chat_with_served_model(model: Option<Value>) -> Result<ModelResponse, Refusal> {
    let catalogue = catalogue();
    let wire = WireFormat::OpenAiChatCompletions;
    let mut response: Value =
        serde_json::from_slice(include_bytes!("fixtures/chat-completions.json")).unwrap();
    let response_fields = response.as_object_mut().unwrap();
    if let Some(model) = model {
        response_fields.insert("model".into(), model);
    } else {
        response_fields.remove("model");
    }
    let calls = Rc::new(Cell::new(0));
    let transport = FixtureTransport {
        calls: Rc::clone(&calls),
        wire,
        destination: "http://127.0.0.1:9/gateway/v1/chat/completions",
        request: json!({"model":MODEL,"messages":[{"role":"user","content":"synthetic prompt"}],"stream":false}),
        response: Some(HttpResponse {
            status: 200,
            body: serde_json::to_vec(&response).unwrap(),
        }),
    };
    let mut client = ProviderClient::bind(
        &catalogue,
        "chat-fixture",
        MODEL,
        None,
        transport,
        NoCredentials,
    )
    .unwrap();
    let outcome = client.respond(ModelRequest {
        wire,
        model: MODEL,
        input: CHAT_INPUT,
        remaining: &|| Some(Duration::MAX),
    });
    assert_eq!(calls.get(), 1);
    outcome
}

fn served_model_cases() -> Value {
    serde_json::from_slice(include_bytes!("fixtures/served-model-cases.json")).unwrap()
}

#[test]
fn receipt_uses_the_exact_amended_served_name() {
    let mut cases = served_model_cases()["accepted"].as_array().unwrap().clone();
    cases.push(json!(format!("p/{}", "m".repeat(254))));
    for served in cases {
        let response = chat_with_served_model(Some(served.clone())).unwrap();
        let observed = served.as_str().unwrap();
        assert_ne!(observed, MODEL);
        assert_eq!(response.served_model.as_str(), observed);
        assert_eq!(response.receipt_model(), Some(observed));
    }
}

#[test]
fn invalid_or_missing_served_name_has_no_fallback_or_success_metadata() {
    let mut cases = served_model_cases()["refused"].as_array().unwrap().clone();
    cases.push(json!(format!("p/{}", "m".repeat(255))));
    let mut response = chat_with_served_model(Some(json!("served-v1"))).unwrap();
    for served in cases.into_iter().map(Some).chain(std::iter::once(None)) {
        if let Some(name) = served.as_ref().and_then(Value::as_str) {
            response.served_model = name.to_owned();
            assert_eq!(response.receipt_model(), None);
        }
        assert!(matches!(
            chat_with_served_model(served),
            Err(Refusal::UnrecordableServedModel)
        ));
    }
    assert_eq!(
        Refusal::UnrecordableServedModel.contract_code(),
        "provider_protocol"
    );
}

#[test]
fn chosen_model_accepts_qualified_ids_and_keeps_its_length_limit() {
    assert!(nuvo_provider::is_chosen_model_id("requested.v1:rev"));
    assert!(nuvo_provider::is_chosen_model_id("gateway/Qualified"));
    assert!(nuvo_provider::is_chosen_model_id(
        "gateway/vendor/model:rev"
    ));
    assert!(nuvo_provider::is_chosen_model_id(&"m".repeat(128)));
    assert!(!nuvo_provider::is_chosen_model_id(&"m".repeat(129)));
    let reply = chat_with_served_model(Some(json!("gateway/Qualified"))).unwrap();
    assert_eq!(reply.receipt_model(), Some("gateway/Qualified"));
}

#[test]
fn catalogue_and_chosen_model_reject_malformed_segments() {
    for model in [
        "vendor/../model",
        "vendor/./model",
        "vendor//model",
        "vendor/",
    ] {
        let data = json!({"slots":[{
            "id":"fixture", "provider":"fixture", "wire":"openai-chat-completions",
            "base_url":"http://127.0.0.1:9/v1", "models":[model], "auth":"loopback-without-key"
        }]});
        assert!(!nuvo_provider::is_chosen_model_id(model), "{model:?}");
        assert!(
            matches!(
                Catalogue::from_json(data.to_string().as_bytes()),
                Err(Refusal::InvalidCatalogue)
            ),
            "{model:?}"
        );
    }
}

#[test]
fn ambiguous_provider_response_is_refused_before_model_is_selected() {
    let catalogue = catalogue();
    for body in [
        br#"{"model":"first","model":"second","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixture"}]}],"usage":{"input_tokens":1,"output_tokens":1}}"#.as_slice(),
        br#"{"model":"second","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixture"}]}],"usage":{"input_tokens":1,"input_tokens":2,"output_tokens":1}}"#.as_slice(),
    ] {
        let transport = FixtureTransport {
            calls: Rc::new(Cell::new(0)),
            wire: WireFormat::OpenAiResponses,
            destination: "http://127.0.0.1:9/v1/responses",
            request: json!({"model":MODEL,"input":"synthetic prompt","stream":false,"store":false}),
            response: Some(HttpResponse {
                status: 200,
                body: body.to_vec(),
            }),
        };
        let mut client = ProviderClient::bind(
            &catalogue, "responses-fixture", MODEL, None, transport, NoCredentials
        ).unwrap();
        assert!(matches!(
            client.respond(ModelRequest {
                wire: WireFormat::OpenAiResponses,
                model: MODEL,
                input: RESPONSES_INPUT,
                remaining: &|| Some(Duration::MAX),
            }),
            Err(Refusal::Protocol)
        ));
    }
}

#[test]
fn provider_response_preserves_unambiguous_decimal_output() {
    run_fixture(
        "responses-fixture",
        WireFormat::OpenAiResponses,
        "http://127.0.0.1:9/v1/responses",
        RESPONSES_INPUT,
        json!({"model":MODEL,"input":"synthetic prompt","stream":false,"store":false}),
        br#"{"model":"served-fixture","status":"completed","output":[{"type":"message","role":"assistant","score":0.5,"content":[{"type":"output_text","text":"Fixture"}]}],"usage":{"input_tokens":11,"output_tokens":3}}"#,
        "served-fixture",
    );
}

#[test]
fn closed_window_refuses_at_http_dispatch_without_opening_a_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let config = json!({"slots":[{"id":"window-fixture","provider":"synthetic",
        "wire":"openai-responses","base_url":format!("http://{addr}/v1"),
        "models":[MODEL],"auth":"loopback-without-key"}]});
    let catalogue = Catalogue::from_json(config.to_string().as_bytes()).unwrap();
    let mut client = ProviderClient::bind(
        &catalogue,
        "window-fixture",
        MODEL,
        None,
        HttpTransport::new().unwrap(),
        NoCredentials,
    )
    .unwrap();
    let reads = Cell::new(0);
    let attempt = client.respond(ModelRequest {
        wire: WireFormat::OpenAiResponses,
        model: MODEL,
        input: RESPONSES_INPUT,
        remaining: &|| {
            reads.set(reads.get() + 1);
            None
        },
    });
    assert!(matches!(attempt, Err(Refusal::WindowExpired)));
    assert_eq!(reads.get(), 1);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}
