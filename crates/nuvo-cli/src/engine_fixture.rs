// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Synthetic, in-process provider for the feature-gated binary integration test.

use std::{
    fs::DirBuilder,
    io::{self, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

use nuvo_engine::{NativeEngine, RunInput, RunOutcome, utc_now};
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_provider::{ModelRequest, ModelResponse, Provider, Refusal, Usage, WireFormat};
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

const READ_FIXTURE: &str = "guarded-fixture.txt";
const OUTPUT_FIXTURE: &str = "guarded-output.txt";
const READ_BYTES: &str = "a synthetic authorized snapshot";
const FILTERED: &str = "synthetic-blocked-model";

#[derive(Clone, Copy)]
enum Scenario {
    Read,
    Denied,
    Write,
    BadModel,
    FilteredModel,
}

pub(super) fn dispatch(mut args: impl Iterator<Item = std::ffi::OsString>) -> ExitCode {
    let scenario = match args.next().as_deref().and_then(|s| s.to_str()) {
        Some("read") => Scenario::Read,
        Some("denied") => Scenario::Denied,
        Some("write") => Scenario::Write,
        Some("bad-model") => Scenario::BadModel,
        Some("filtered-model") => Scenario::FilteredModel,
        _ => return ExitCode::from(2),
    };
    let Some(root) = args.next().map(PathBuf::from) else {
        return ExitCode::from(2);
    };
    if args.next().is_some() {
        return ExitCode::from(2);
    }
    match execute(&root, scenario) {
        Ok(RunOutcome::Completed(receipt)) => {
            if io::stdout()
                .lock()
                .write_all(&receipt.canonical_json)
                .is_ok()
            {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(3)
            }
        }
        Ok(RunOutcome::Parked | RunOutcome::Stopped(_)) => ExitCode::from(4),
        _ => ExitCode::from(3),
    }
}

fn execute(root: &Path, scenario: Scenario) -> Result<RunOutcome, ()> {
    WorkspaceGuard::open_workspace_directory(root).map_err(|_| ())?;
    let state = root.join("state");
    DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .map_err(|_| ())?;
    let guard = WorkspaceGuard::open(
        root,
        &[Rule::File(READ_FIXTURE)],
        &[Rule::File(OUTPUT_FIXTURE)],
        &[Rule::Tree("state")],
    )
    .map_err(|_| ())?;
    let filter = ExclusionFilter::new([FILTERED]).map_err(|_| ())?;
    let mut writer = Writer::acquire(
        &state,
        json!({
            "mode":"standalone","run_id":"01890abc-def0-7123-8abc-1234567890a1"
        }),
        &utc_now().map_err(|_| ())?,
        filter,
    )
    .map_err(|_| ())?;
    let provider = Stub { scenario, calls: 0 };
    NativeEngine::new(provider, guard)
        .run(
            &mut writer,
            RunInput {
                task_id: "fixture-task",
                task: "Read the admitted synthetic fixture.",
                turn_id: "turn-1",
                wire: WireFormat::OpenAiResponses,
                provider: "fixture",
                requested_model: "requested",
                profile_sha256: None,
            },
        )
        .map_err(|_| ())
}

struct Stub {
    scenario: Scenario,
    calls: usize,
}

impl Provider for Stub {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<ModelResponse, Refusal> {
        if request.wire != WireFormat::OpenAiResponses || request.model != "requested" {
            return Err(Refusal::AuthorityMismatch);
        }
        if matches!(self.scenario, Scenario::BadModel) {
            return Err(Refusal::UnrecordableServedModel);
        }
        let body: Value =
            serde_json::from_slice(request.input).map_err(|_| Refusal::InvalidInput)?;
        if !body["tools"]
            .as_array()
            .is_some_and(|items| items.len() == 5)
        {
            return Err(Refusal::Protocol);
        }
        self.calls += 1;
        let denied = matches!(self.scenario, Scenario::Denied);
        let writes = matches!(self.scenario, Scenario::Write);
        let output = match self.calls {
            1 => {
                let path = if denied {
                    "out-of-scope.txt"
                } else {
                    READ_FIXTURE
                };
                let (name, arguments) = if writes {
                    (
                        "write",
                        json!({"path":OUTPUT_FIXTURE,"text":"synthetic guarded effect"}),
                    )
                } else {
                    ("read", json!({"path":path}))
                };
                let arguments = arguments.to_string();
                json!([{"type":"function_call","call_id":"fixture-call","name":name,"arguments":arguments}])
            }
            2 => {
                let item = body["input"]
                    .as_array()
                    .and_then(|items| items.last())
                    .ok_or(Refusal::Protocol)?;
                if item["type"] != "function_call_output" || item["call_id"] != "fixture-call" {
                    return Err(Refusal::Protocol);
                }
                let content: Value =
                    serde_json::from_str(item["output"].as_str().ok_or(Refusal::Protocol)?)
                        .map_err(|_| Refusal::Protocol)?;
                let valid = if writes {
                    content["changed"] == true
                } else if denied {
                    content["refusal"] == "path_out_of_scope"
                } else {
                    content["text"] == READ_BYTES
                };
                if !valid {
                    return Err(Refusal::Protocol);
                }
                json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Synthetic fixture settled."}]}])
            }
            _ => return Err(Refusal::Protocol),
        };
        let served = if matches!(self.scenario, Scenario::FilteredModel) {
            format!("gateway/{FILTERED}")
        } else {
            "gateway/Exact-Model".into()
        };
        Ok(ModelResponse {
            disposition: if self.calls == 1 {
                nuvo_provider::ResponseDisposition::Continue
            } else {
                nuvo_provider::ResponseDisposition::Final
            },
            wire: request.wire,
            provider: "fixture".into(),
            served_model: served,
            usage: Usage {
                input_tokens: 3,
                output_tokens: 2,
            },
            output,
        })
    }
}
