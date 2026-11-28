// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::time::Instant;

use nuvo_guard::WorkspaceGuard;
use nuvo_journal::{JournalError, Writer};
use nuvo_provider::{ModelResponse, Provider, Refusal, WireFormat};
use nuvo_receipt::{ReceiptError, SealedReceipt, finish};
use nuvo_secrets::Sink;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::{
    conversation::Conversation,
    gateway::{self, Gateway, ToolStep},
};

const MAX_TASK_BYTES: usize = 1024 * 1024;
const MAX_MODEL_CALLS: usize = 12;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub struct RunInput<'a> {
    pub task_id: &'a str,
    pub task: &'a str,
    pub turn_id: &'a str,
    pub wire: WireFormat,
    pub provider: &'a str,
    pub requested_model: &'a str,
    pub profile_sha256: Option<[u8; 32]>,
}

pub enum RunOutcome {
    Completed(SealedReceipt),
    Failed(SealedReceipt),
    Parked,
}

#[derive(Debug)]
pub enum EngineError {
    Authority,
    ExistingRun,
    UnsafeInput,
    Clock,
    Journal(JournalError),
    Receipt(ReceiptError),
}

impl From<JournalError> for EngineError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}
impl From<ReceiptError> for EngineError {
    fn from(error: ReceiptError) -> Self {
        Self::Receipt(error)
    }
}

/// One engine owns a bound provider and a guard for an admitted workspace.
pub struct NativeEngine<P> {
    gateway: Gateway<P>,
}

impl<P: Provider<Response = ModelResponse, Error = Refusal>> NativeEngine<P> {
    pub fn new(provider: P, guard: WorkspaceGuard) -> Self {
        Self {
            gateway: Gateway::new(provider, guard),
        }
    }

    pub fn run(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
    ) -> Result<RunOutcome, EngineError> {
        let run_started = Instant::now();
        prepare(writer, &input)?;
        let mut conversation = Conversation::new(input.wire, input.task);
        let mut call_no = 0;
        for index in 1..=MAX_MODEL_CALLS {
            let model_call_id = format!("model-{index}");
            let req = conversation.request();
            let call_started = Instant::now();
            let response = match self.gateway.model(writer, &input, &req) {
                Ok(response) => response,
                Err(JournalError::Filter(_)) => {
                    return park(writer, input.turn_id, "provider_protocol", "provider");
                }
                Err(error) => return Err(error.into()),
            };
            let elapsed = elapsed_ms(call_started);
            let response = match response {
                Ok(response) => response,
                Err(Refusal::UnrecordableServedModel) => {
                    fail_model(
                        writer,
                        input.turn_id,
                        &model_call_id,
                        elapsed,
                        "provider_protocol",
                    )?;
                    return park(writer, input.turn_id, "provider_protocol", "provider");
                }
                Err(error) => {
                    fail_model(
                        writer,
                        input.turn_id,
                        &model_call_id,
                        elapsed,
                        error.contract_code(),
                    )?;
                    return failed(
                        writer,
                        input.turn_id,
                        error.contract_code(),
                        "provider",
                        run_started,
                    );
                }
            };

            if response.wire != input.wire || response.provider != input.provider {
                fail_model(
                    writer,
                    input.turn_id,
                    &model_call_id,
                    elapsed,
                    "provider_protocol",
                )?;
                return park(writer, input.turn_id, "provider_protocol", "provider");
            }
            let Some(served) = response.receipt_model() else {
                fail_model(
                    writer,
                    input.turn_id,
                    &model_call_id,
                    elapsed,
                    "provider_protocol",
                )?;
                return park(writer, input.turn_id, "provider_protocol", "provider");
            };
            let data = json!({
                "turn_id":input.turn_id, "model_call_id":model_call_id,"outcome":"completed",
                "elapsed_ms":elapsed,
                "served_model":{"wire":response.wire.as_str(),"provider":response.provider,"model":served},
                "usage":{"input_tokens":response.usage.input_tokens,"output_tokens":response.usage.output_tokens},
            });
            match writer.append_fact("nuvo", "model_settled", &utc_now()?, data) {
                Ok(_) => {}
                Err(JournalError::Filter(_) | JournalError::InvalidEvent) => {
                    fail_model(
                        writer,
                        input.turn_id,
                        &model_call_id,
                        elapsed,
                        "provider_protocol",
                    )?;
                    return park(writer, input.turn_id, "provider_protocol", "provider");
                }
                Err(error) => return Err(error.into()),
            }

            if writer
                .filter()
                .check_value(Sink::Journal, &response.output)
                .is_err()
            {
                return park(writer, input.turn_id, "provider_protocol", "provider");
            }
            let calls = match conversation.observe(response.output) {
                Ok(calls) => calls,
                Err(code) => return failed(writer, input.turn_id, code, "tool", run_started),
            };
            if calls.is_empty() {
                return Ok(RunOutcome::Completed(finish(
                    writer,
                    &utc_now()?,
                    "completed",
                    elapsed_ms(run_started),
                )?));
            }

            for call in calls {
                call_no += 1;
                match self
                    .gateway
                    .tool(writer, input.turn_id, call_no, &utc_now()?, call)?
                {
                    ToolStep::Uncertain => {
                        return park(writer, input.turn_id, "effect_uncertain", "tool");
                    }
                    ToolStep::Reply { id, value, refused } => {
                        let bytes = match writer.filter().encode(Sink::Journal, &value) {
                            Ok(output) => output,
                            Err(_) => {
                                return park(writer, input.turn_id, "input_unavailable", "tool");
                            }
                        };
                        let text =
                            String::from_utf8(bytes).map_err(|_| EngineError::UnsafeInput)?;
                        conversation.tool_result(&id, text, refused);
                    }
                }
            }
        }
        failed(
            writer,
            input.turn_id,
            "provider_unavailable",
            "provider",
            run_started,
        )
    }
}

fn prepare(writer: &mut Writer, input: &RunInput<'_>) -> Result<(), EngineError> {
    writer.ensure_healthy()?;
    if writer.events().iter().any(|record| {
        matches!(
            record["event"].as_str(),
            Some("turn_started" | "run_terminal" | "returned" | "receipt_sealed")
        )
    }) {
        return Err(EngineError::ExistingRun);
    }
    if input.task.trim().is_empty()
        || input.task.len() > MAX_TASK_BYTES
        || writer
            .filter()
            .check_bytes(Sink::Journal, input.task.as_bytes())
            .is_err()
    {
        return Err(EngineError::UnsafeInput);
    }
    let mode = writer.identity()["mode"]
        .as_str()
        .ok_or(EngineError::Authority)?;
    if writer
        .events()
        .iter()
        .rev()
        .find(|event| event["event"] == "run_status_changed")
        .is_some_and(|event| {
            matches!(
                event["data"]["phase"].as_str(),
                Some("held" | "paused" | "reconciling")
            )
        })
    {
        return Err(EngineError::Authority);
    }
    let profile = input.profile_sha256.map(gateway::hex);
    let mut admissions = writer
        .events()
        .iter()
        .filter(|event| event["event"] == "accepted");
    if let Some(admission) = admissions.next() {
        if admissions.next().is_some()
            || admission["data"]["profile_sha256"].as_str() != profile.as_deref()
        {
            return Err(EngineError::Authority);
        }
        if mode != "standalone" {
            let actor = match mode {
                "direct-cortex" => "nuvo",
                "kos-integrated" => "kos",
                _ => return Err(EngineError::Authority),
            };
            let mut claims = writer
                .events()
                .iter()
                .filter(|event| event["event"] == "claimed");
            let claim = claims.next().ok_or(EngineError::Authority)?;
            if profile.is_none()
                || claims.next().is_some()
                || claim["actor"] != actor
                || claim["data"]["claimant"] != writer.identity()["worker"]
            {
                return Err(EngineError::Authority);
            }
        }
    } else if mode == "standalone" {
        let mut data = json!({"source":"operator"});
        if let Some(profile) = profile {
            data["profile_sha256"] = json!(profile);
        }
        record(writer, "accepted", data)?;
    } else {
        return Err(EngineError::Authority);
    }

    let sha = gateway::hex(Sha256::digest(input.task.as_bytes()).into());
    let mut facts = writer.events().iter().filter(|event| {
        event["event"] == "input_recorded" && event["data"]["input_id"] == input.task_id
    });
    if let Some(fact) = facts.next() {
        if facts.next().is_some() || fact["data"]["kind"] != "task" || fact["data"]["sha256"] != sha
        {
            return Err(EngineError::Authority);
        }
    } else {
        record(
            writer,
            "input_recorded",
            json!({"kind":"task","input_id":input.task_id,"sha256":sha}),
        )?;
    }
    record(
        writer,
        "turn_started",
        json!({
            "turn_id":input.turn_id,"turn_index":1,
            "chosen_model":{"wire":input.wire.as_str(),"provider":input.provider,"model":input.requested_model},
        }),
    )?;
    Ok(())
}

fn fail_model(
    writer: &mut Writer,
    turn: &str,
    id: &str,
    elapsed: u64,
    code: &str,
) -> Result<(), EngineError> {
    record(
        writer,
        "model_settled",
        json!({
            "turn_id":turn,"model_call_id":id,"outcome":"failed","elapsed_ms":elapsed,
            "refusal":refusal(turn,code,"provider"),
        }),
    )
}

fn failed(
    writer: &mut Writer,
    turn: &str,
    code: &str,
    stage: &str,
    start: Instant,
) -> Result<RunOutcome, EngineError> {
    record(writer, "refused", refusal(turn, code, stage))?;
    Ok(RunOutcome::Failed(finish(
        writer,
        &utc_now()?,
        "failed",
        elapsed_ms(start),
    )?))
}

fn park(
    writer: &mut Writer,
    turn: &str,
    code: &str,
    stage: &str,
) -> Result<RunOutcome, EngineError> {
    let reason = refusal(turn, code, stage);
    record(writer, "refused", reason.clone())?;
    record(
        writer,
        "run_status_changed",
        json!({"phase":"held","reason":reason}),
    )?;
    Ok(RunOutcome::Parked)
}

fn refusal(turn: &str, code: &str, stage: &str) -> Value {
    json!({"code":code,"stage":stage,"turn_id":turn})
}

fn record(writer: &mut Writer, event: &str, data: Value) -> Result<(), EngineError> {
    writer.append_fact("nuvo", event, &utc_now()?, data)?;
    Ok(())
}

pub fn utc_now() -> Result<String, EngineError> {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .map_err(|_| EngineError::Clock)
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis())
        .unwrap_or(MAX_SAFE_INTEGER)
        .min(MAX_SAFE_INTEGER)
}
