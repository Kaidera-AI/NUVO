// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::fs::PermissionsExt,
    time::Duration,
};

use nuvo_engine::{
    EngineError, NativeEngine, RunInput, RunOutcome, RunStop, StopReason, StopRequest, utc_now,
};
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_provider::{
    ModelRequest, ModelResponse, Provider, Refusal, ResponseDisposition, Usage, WireFormat,
};
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

const RUN: &str = "01890abc-def0-7123-8abc-1234567890a9";

#[derive(Clone, Copy, PartialEq)]
enum RevokeAt {
    ModelResponse,
    QueuedTool,
    ActiveWrite,
}

struct FakeClock {
    seconds: Cell<u64>,
    revoked: Cell<bool>,
}

impl FakeClock {
    fn revoke(&self) {
        self.seconds.set(60);
        self.revoked.set(true);
    }
}

impl RunStop for FakeClock {
    fn start(&self, _: &Writer, _: &str) -> Result<(), EngineError> {
        Ok(())
    }

    fn allows_dispatch(&self) -> bool {
        !self.revoked.get()
    }

    fn finish(&self, _: &Writer) -> Result<Option<StopRequest>, EngineError> {
        Ok(self.revoked.get().then_some(StopRequest {
            reason: StopReason::SecurityRevoke,
            command_sha256: None,
        }))
    }
}

struct Stub<'a> {
    clock: &'a FakeClock,
    starts: &'a RefCell<Vec<u64>>,
    revoke_during_request: bool,
}

impl Provider for Stub<'_> {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<Self::Response, Self::Error> {
        self.starts.borrow_mut().push(self.clock.seconds.get());
        assert!((request.remaining)().is_some());
        if self.revoke_during_request {
            self.clock.revoke();
            assert!((request.remaining)().is_none());
            self.clock.seconds.set(65);
        }
        Ok(ModelResponse {
            disposition: ResponseDisposition::Continue,
            wire: request.wire,
            provider: "fixture".into(),
            served_model: "fixture".into(),
            output: json!(["first.txt", "second.txt"].map(|path| json!({
                "type":"function_call","call_id":path,"name":"write",
                "arguments":json!({"path":path,"text":"synthetic"}).to_string(),
            }))),
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        })
    }
}

fn exercise(revoke_at: RevokeAt) {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("keep.txt"), "workspace retained").unwrap();
    let mut writer = Writer::acquire(
        root.path(),
        json!({"mode":"standalone","run_id":RUN}),
        &utc_now().unwrap(),
        ExclusionFilter::default(),
    )
    .unwrap();
    let clock = FakeClock {
        seconds: Cell::new(59),
        revoked: Cell::new(false),
    };
    let starts = RefCell::new(Vec::new());
    let guard = WorkspaceGuard::open(
        &workspace,
        &[],
        &[Rule::File("first.txt"), Rule::File("second.txt")],
        &[],
    )
    .unwrap();
    let mut engine = NativeEngine::new(
        Stub {
            clock: &clock,
            starts: &starts,
            revoke_during_request: revoke_at == RevokeAt::ModelResponse,
        },
        guard,
    );
    let journal = root.path().join(format!("run-{RUN}/journal.jsonl"));
    let remaining = || {
        if !clock.revoked.get() {
            let trigger = match revoke_at {
                RevokeAt::ModelResponse => None,
                RevokeAt::QueuedTool => Some("model_settled"),
                RevokeAt::ActiveWrite => Some("effect_intent"),
            };
            if trigger.is_some_and(|event| {
                fs::read_to_string(&journal)
                    .unwrap()
                    .contains(&format!("\"event\":\"{event}\""))
            }) {
                clock.revoke();
            }
        }
        Some(Duration::MAX)
    };
    let RunOutcome::Stopped(receipt) = engine
        .run_controlled(
            &mut writer,
            RunInput {
                task_id: "task-1",
                task: "Synthetic stop test",
                turn_id: "turn-1",
                wire: WireFormat::OpenAiResponses,
                provider: "fixture",
                requested_model: "fixture",
                profile_sha256: None,
            },
            None,
            &remaining,
            &clock,
        )
        .unwrap()
    else {
        panic!("expected a stopped receipt")
    };
    let receipt: Value = serde_json::from_slice(&receipt.canonical_json).unwrap();
    assert_eq!(*starts.borrow(), [59]);
    let settled_at = if revoke_at == RevokeAt::ModelResponse {
        65
    } else {
        60
    };
    assert_eq!(clock.seconds.get(), settled_at);
    assert!(!clock.allows_dispatch());
    assert_eq!(receipt["outcome"], "interrupted");
    assert_eq!(receipt["stop_reason"], "security_revoke");
    let stop = writer
        .events()
        .iter()
        .filter(|event| event["event"] == "run_stopped")
        .collect::<Vec<_>>();
    assert_eq!(stop.len(), 1);
    assert_eq!(
        stop[0]["data"],
        json!({"turn_id":"turn-1","reason":"security_revoke"})
    );
    assert_eq!(
        fs::read_to_string(workspace.join("keep.txt")).unwrap(),
        "workspace retained"
    );
    assert!(!workspace.join("second.txt").exists());
    let tool_results = writer
        .events()
        .iter()
        .filter(|event| event["event"] == "tool_result")
        .count();
    assert_eq!(
        tool_results,
        usize::from(revoke_at == RevokeAt::ActiveWrite)
    );
    if revoke_at == RevokeAt::QueuedTool {
        assert!(
            !writer
                .events()
                .iter()
                .any(|event| event["event"] == "effect_intent")
        );
    }
    if revoke_at != RevokeAt::ActiveWrite {
        assert!(!workspace.join("first.txt").exists());
        assert_eq!(receipt["files_written"], json!([]));
    } else {
        assert_eq!(
            fs::read_to_string(workspace.join("first.txt")).unwrap(),
            "synthetic"
        );
        assert_eq!(receipt["files_written"][0]["path"], "first.txt");
    }
}

#[test]
fn model_request_allowed_at_59_seconds_cannot_dispatch_tools_after_revoke_at_60() {
    exercise(RevokeAt::ModelResponse);
}

#[test]
fn revoke_after_model_settlement_never_dispatches_the_queued_tools() {
    exercise(RevokeAt::QueuedTool);
}

#[test]
fn revoke_during_an_active_write_preserves_its_effect_and_starts_no_further_calls() {
    exercise(RevokeAt::ActiveWrite);
}

#[test]
fn integrated_transport_failure_at_revoke_does_not_settle_the_dispatch() {
    exercise_unverified_provider_response(ProviderFault::Truncated);
}

#[test]
fn integrated_oversized_provider_response_at_revoke_remains_unresolved() {
    exercise_unverified_provider_response(ProviderFault::Oversized);
}

#[test]
fn integrated_gateway_error_at_revoke_remains_unresolved() {
    for status in [
        "500 Internal Server Error",
        "502 Bad Gateway",
        "503 Service Unavailable",
        "504 Gateway Timeout",
    ] {
        exercise_unverified_provider_response(ProviderFault::Gateway(status));
    }
}

enum ProviderFault {
    Truncated,
    Oversized,
    Gateway(&'static str),
}

fn exercise_unverified_provider_response(fault: ProviderFault) {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        thread,
    };

    use nuvo_provider::{Catalogue, CredentialResolver, HttpTransport, ProviderClient, Url};

    struct NoCredentials;
    impl CredentialResolver for NoCredentials {
        fn resolve(&mut self, _: &str, _: &str, _: &Url) -> Option<String> {
            None
        }
    }

    struct RevokeAtFinish;
    impl RunStop for RevokeAtFinish {
        fn start(&self, _: &Writer, _: &str) -> Result<(), EngineError> {
            Ok(())
        }
        fn before_model(
            &self,
            writer: &mut Writer,
            turn: &str,
            call: &str,
        ) -> Result<bool, EngineError> {
            writer.append_fact(
                "nuvo",
                "model_dispatch_intent",
                &utc_now()?,
                json!({"turn_id":turn,"model_call_id":call}),
            )?;
            Ok(true)
        }
        fn allows_dispatch(&self) -> bool {
            true
        }
        fn finish(&self, _: &Writer) -> Result<Option<StopRequest>, EngineError> {
            Ok(Some(StopRequest {
                reason: StopReason::SecurityRevoke,
                command_sha256: None,
            }))
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let destination = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        if !matches!(fault, ProviderFault::Truncated) {
            let mut request = BufReader::new(&mut socket);
            let mut content_length = 0;
            loop {
                let mut line = String::new();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; content_length];
            request.read_exact(&mut body).unwrap();
            if let ProviderFault::Gateway(status) = fault {
                write!(
                    socket,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                return;
            }
            let size = 16 * 1024 * 1024 + 1;
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            socket.write_all(&vec![b'x'; size]).unwrap();
        } else {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        }
    });
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let mut writer = Writer::acquire(
        root.path(),
        json!({
            "mode":"kos-integrated","run_id":RUN,"project_id":"fixture","worker":"agent@fixture",
            "row_id":"01890abc-def0-7123-8abc-1234567890a2","admission_id":"fixture",
            "binding_generation":1
        }),
        &utc_now().unwrap(),
        ExclusionFilter::default(),
    )
    .unwrap();
    writer
        .append_fact(
            "nuvo",
            "accepted",
            &utc_now().unwrap(),
            json!({"source":"kos","profile_sha256":"11".repeat(32)}),
        )
        .unwrap();
    writer
        .append_fact(
            "kos",
            "claimed",
            &utc_now().unwrap(),
            json!({
                "cortex_round":1,"claim_incarnation":1,"claimant":"agent@fixture"
            }),
        )
        .unwrap();
    let catalogue = Catalogue::from_json(
        &serde_json::to_vec(&json!({"slots":[{
            "id":"fixture","provider":"fixture","wire":"openai-responses",
            "base_url":destination,"models":["fixture"],"auth":"loopback-without-key"
        }]}))
        .unwrap(),
    )
    .unwrap();
    let provider = ProviderClient::bind(
        &catalogue,
        "fixture",
        "fixture",
        None,
        HttpTransport::new().unwrap(),
        NoCredentials,
    )
    .unwrap();
    let mut engine = NativeEngine::new(
        provider,
        WorkspaceGuard::open(&workspace, &[], &[], &[]).unwrap(),
    );
    let result = engine
        .run_controlled(
            &mut writer,
            RunInput {
                task_id: "task-1",
                task: "Synthetic transport race",
                turn_id: "turn-1",
                wire: WireFormat::OpenAiResponses,
                provider: "fixture",
                requested_model: "fixture",
                profile_sha256: Some([17; 32]),
            },
            None,
            &|| Some(Duration::from_secs(5)),
            &RevokeAtFinish,
        )
        .unwrap();
    server.join().unwrap();
    let count = |kind: &str| {
        writer
            .events()
            .iter()
            .filter(|event| event["event"] == kind)
            .count()
    };
    assert_eq!(count("run_stopped"), 1);
    assert_eq!(count("model_dispatch_intent"), 1);
    for kind in ["file_input_admitted", "tool_result", "effect_intent"] {
        assert_eq!(count(kind), 0);
    }
    assert!(
        matches!(result, RunOutcome::Parked)
            && !writer.events().iter().any(|event| matches!(
                event["event"].as_str(),
                Some("model_settled" | "run_terminal" | "receipt_sealed")
            )),
        "an unverified provider response racing revoke must remain unresolved"
    );
}
