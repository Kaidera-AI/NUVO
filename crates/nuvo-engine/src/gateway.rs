// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nuvo_guard::{Effect, EffectGate, FileOperation, WorkspaceGuard};
use nuvo_journal::{JournalError, Writer};
use nuvo_provider::{ModelRequest, ModelResponse, Provider, Refusal};
use nuvo_secrets::{SecretFilter, Sink};
use nuvo_tools::{Evidence, EvidenceRefusal, FileToolError, Output, Tool, Tools};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{RunInput, conversation::Call};

pub(super) struct Gateway<P> {
    provider: P,
    guard: WorkspaceGuard,
}

impl<P: Provider<Response = ModelResponse, Error = Refusal>> Gateway<P> {
    pub fn new(provider: P, guard: WorkspaceGuard) -> Self {
        Self { provider, guard }
    }

    pub fn guard(&self) -> &WorkspaceGuard {
        &self.guard
    }

    pub fn model(
        &mut self,
        input: &RunInput<'_>,
        bytes: &[u8],
        remaining: &dyn Fn() -> Option<Duration>,
        observe: &dyn Fn() -> Option<Duration>,
    ) -> Option<Result<ModelResponse, Refusal>> {
        remaining()?;
        Some(self.provider.respond_observed(
            ModelRequest {
                wire: input.wire,
                model: input.requested_model,
                input: bytes,
                remaining,
            },
            observe,
        ))
    }

    pub fn tool(
        &self,
        managed_guard: Option<&WorkspaceGuard>,
        writer: &mut Writer,
        turn: &str,
        call_no: usize,
        timestamp: &str,
        call: Call,
        window: (&dyn Fn() -> bool, &dyn Fn() -> bool),
    ) -> Result<ToolStep, JournalError> {
        invoke(
            writer,
            managed_guard.unwrap_or(&self.guard),
            turn,
            call_no,
            timestamp,
            call,
            window,
        )
    }
}

pub(super) enum ToolStep {
    Reply {
        id: String,
        value: Value,
        refused: bool,
    },
    Uncertain,
    WindowClosed,
}

fn invoke(
    writer: &mut Writer,
    guard: &WorkspaceGuard,
    turn: &str,
    call_no: usize,
    timestamp: &str,
    call: Call,
    (within_window, effects_authorized): (&dyn Fn() -> bool, &dyn Fn() -> bool),
) -> Result<ToolStep, JournalError> {
    let id = format!("tool-{call_no}");
    let operation = name(call.tool.operation());
    let filter = writer.filter();
    let permitted = filter
        .check_bytes(Sink::Journal, call.path.as_bytes())
        .is_ok()
        && match &call.tool {
            Tool::Read | Tool::List => true,
            Tool::Grep { needle } => filter.check_bytes(Sink::Journal, needle.as_bytes()).is_ok(),
            Tool::Write { bytes } => filter.check_bytes(Sink::Journal, bytes).is_ok(),
            Tool::Edit { old, new } => [old, new]
                .into_iter()
                .all(|value| filter.check_bytes(Sink::Journal, value.as_bytes()).is_ok()),
        };
    let mut tools = Tools::new(CallEvidence {
        writer,
        turn,
        call: &id,
        timestamp,
        // A stop prevents the next dispatch. An already dispatched tool can
        // finish and confirm its own effect while its writer lease is valid.
        within_window: effects_authorized,
        inputs: Vec::new(),
        effect: None,
        journal_error: None,
    });
    if !within_window() {
        return Ok(ToolStep::WindowClosed);
    }
    let output = if permitted {
        tools.run(guard, &call.path, call.tool)
    } else {
        Err(FileToolError::Evidence)
    };
    let evidence = tools.into_evidence();
    if let Some(error) = evidence.journal_error {
        return Err(error);
    }
    let uncertain = evidence
        .effect
        .as_ref()
        .is_some_and(|effect| !effect.confirmed)
        || output
            .as_ref()
            .is_err_and(|error| error.contract_code() == "effect_uncertain");
    let mut data =
        json!({"turn_id":turn,"call_id":id,"tool":operation,"file_inputs":evidence.inputs});
    if let Some(effect) = &evidence.effect {
        data["effect_id"] = json!(effect.id);
    }
    let (value, refused) = if uncertain {
        let refusal = tool_refusal("effect_uncertain", turn, operation);
        data["outcome"] = json!("uncertain");
        data["refusal"] = refusal;
        (Value::Null, true)
    } else {
        match output {
            Ok(output) => {
                data["outcome"] = json!("succeeded");
                (tool_output(output), false)
            }
            Err(error) => {
                let code = error.contract_code();
                let refusal = tool_refusal(code, turn, operation);
                data["outcome"] = json!("refused");
                data["refusal"] = refusal.clone();
                evidence
                    .writer
                    .append_fact("nuvo", "refused", timestamp, refusal)?;
                (json!({"refusal":code}), true)
            }
        }
    };
    evidence
        .writer
        .append_fact("nuvo", "tool_result", timestamp, data)?;
    if uncertain {
        Ok(ToolStep::Uncertain)
    } else if !within_window() {
        Ok(ToolStep::WindowClosed)
    } else {
        Ok(ToolStep::Reply {
            id: call.id,
            value,
            refused,
        })
    }
}

fn tool_refusal(code: &str, turn: &str, operation: &str) -> Value {
    json!({"code":code,"stage":"tool","tool":operation,"turn_id":turn})
}

fn tool_output(output: Output) -> Value {
    match output {
        Output::Read(bytes) => match String::from_utf8(bytes) {
            Ok(text) => json!({"text":text}),
            Err(error) => json!({"base64":STANDARD.encode(error.into_bytes())}),
        },
        Output::List(entries) => {
            json!({"entries":entries.iter().map(|entry| entry.path()).collect::<Vec<_>>()})
        }
        Output::Grep(matches) => {
            json!({"matches":matches.into_iter().map(|hit| json!({"line":hit.line,"text":hit.text})).collect::<Vec<_>>()})
        }
        Output::Write(effect) => json!({"changed":effect.changed()}),
    }
}

struct PendingEffect {
    id: String,
    key: String,
    digest: String,
    confirmed: bool,
}

struct CallEvidence<'a> {
    writer: &'a mut Writer,
    turn: &'a str,
    call: &'a str,
    timestamp: &'a str,
    within_window: &'a dyn Fn() -> bool,
    inputs: Vec<Value>,
    effect: Option<PendingEffect>,
    journal_error: Option<JournalError>,
}

impl CallEvidence<'_> {
    fn append(&mut self, kind: &str, data: Value) -> Result<u64, EvidenceRefusal> {
        self.writer
            .append_fact("nuvo", kind, self.timestamp, data)
            .map_err(|error| {
                self.journal_error = Some(error);
                EvidenceRefusal
            })
    }
}

impl Evidence for CallEvidence<'_> {
    fn verify_path(&mut self, path: &str) -> Result<(), EvidenceRefusal> {
        self.writer
            .filter()
            .check_bytes(Sink::Journal, path.as_bytes())
            .map_err(|_| EvidenceRefusal)
    }

    fn filter_and_admit(
        &mut self,
        path: &str,
        contents: &[u8],
    ) -> Result<Vec<u8>, EvidenceRefusal> {
        self.verify_path(path)?;
        let filtered = self
            .writer
            .filter()
            .filter(Sink::Journal, contents)
            .map_err(|_| EvidenceRefusal)?;
        let id = format!("input-{}-{}", self.call, self.inputs.len() + 1);
        let seq = self.append(
            "input_recorded",
            json!({
                "kind":"file","input_id":id,"turn_id":self.turn,"call_id":self.call,
                "sha256":hex(Sha256::digest(&filtered).into()),
            }),
        )?;
        let admitted = self.append(
            "file_input_admitted",
            json!({
                "input_id":id,"turn_id":self.turn,"call_id":self.call,"recorded_seq":seq,
            }),
        )?;
        self.inputs
            .push(json!({"input_id":id,"admitted_seq":admitted}));
        Ok(filtered)
    }
}

impl EffectGate for CallEvidence<'_> {
    fn effect_allowed(&self) -> bool {
        (self.within_window)()
    }

    fn screen_write(&mut self, previous: Option<&[u8]>, next: &[u8]) -> bool {
        let filter = self.writer.filter();
        previous
            .into_iter()
            .chain(std::iter::once(next))
            .all(|bytes| filter.filter(Sink::Journal, bytes).is_ok())
    }

    fn commit_effect(&mut self, effect: &Effect) -> bool {
        if self.effect.is_some()
            || !effect.changed()
            || self.verify_path(&effect.path).is_err()
            || !self.effect_allowed()
        {
            return false;
        }
        let pending = PendingEffect {
            id: format!("effect-{}", self.call),
            key: Uuid::now_v7().to_string(),
            digest: hex(effect.intended),
            confirmed: false,
        };
        if self
            .append(
                "effect_intent",
                json!({
                    "effect_id":pending.id,"idempotency_key":pending.key,"turn_id":self.turn,
                    "call_id":self.call,"tool":name(effect.operation),"path":effect.path,
                    "before_sha256":effect.previous.map(hex),"intended_sha256":pending.digest,
                }),
            )
            .is_err()
        {
            return false;
        }
        self.effect = Some(pending);
        true
    }

    fn confirm_effect(&mut self, effect: &Effect) -> bool {
        let Some(pending) = &self.effect else {
            return false;
        };
        if pending.confirmed || pending.digest != hex(effect.intended) {
            return false;
        }
        let data = json!({"effect_id":pending.id,"idempotency_key":pending.key,
                          "observed_sha256":pending.digest,"source":"operation"});
        if !self.effect_allowed() || self.append("effect_confirmed", data).is_err() {
            return false;
        }
        if let Some(pending) = &mut self.effect {
            pending.confirmed = true;
        }
        true
    }
}

pub(super) fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut value = String::with_capacity(64);
    for byte in bytes {
        write!(value, "{byte:02x}").expect("writing to String");
    }
    value
}

fn name(operation: FileOperation) -> &'static str {
    match operation {
        FileOperation::Read => "read",
        FileOperation::List => "list",
        FileOperation::Grep => "grep",
        FileOperation::Write => "write",
        FileOperation::Edit => "edit",
    }
}
