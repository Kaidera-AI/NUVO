// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

use nuvo_guard::WorkspaceGuard;
use nuvo_journal::{JournalError, Writer};
use nuvo_provider::{ModelResponse, Provider, Refusal, WireFormat};
use nuvo_receipt::{FinishOutcome, ReceiptError, SealedReceipt, finish_in_window};
use nuvo_secrets::Sink;
use nuvo_skills::{LoadedSkill, SkillRoot};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use uuid::Uuid;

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
        self.run_in_window(writer, input, &|| Some(Duration::MAX))
    }

    pub fn run_in_window(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        remaining: &dyn Fn() -> Option<Duration>,
    ) -> Result<RunOutcome, EngineError> {
        self.run_task(writer, input, None, remaining)
    }

    /// The admission must supply the trusted root, lock digest and named slug.
    /// The engine will refuse an absent root when a skill is requested.
    pub fn run_with_skill(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        trusted_root: Option<SkillRoot<'_>>,
        slug: &str,
    ) -> Result<RunOutcome, EngineError> {
        self.run_task(writer, input, Some((trusted_root, slug)), &|| {
            Some(Duration::MAX)
        })
    }

    fn run_task(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        skill: Option<(Option<SkillRoot<'_>>, &str)>,
        remaining: &dyn Fn() -> Option<Duration>,
    ) -> Result<RunOutcome, EngineError> {
        let within_window = || remaining().is_some();
        let run_started = Instant::now();
        if !within_window() || !prepare(writer, &input, &within_window)? {
            return hold(writer, json!({"code":"work_held","stage":"turn"}));
        }
        let (pin, body) = if let Some((root, slug)) = skill {
            match nuvo_skills::load(self.gateway.guard(), root, slug, writer.filter()) {
                Ok(LoadedSkill { sha256, body }) => {
                    record(
                        writer,
                        "input_recorded",
                        json!({"kind":"skill","input_id":Uuid::now_v7().to_string(),"sha256":sha256}),
                    )?;
                    record(
                        writer,
                        "skill_loaded",
                        json!({"task_id":input.task_id,"slug":slug,"sha256":sha256}),
                    )?;
                    (Some((slug, sha256)), Some(body))
                }
                Err(refusal) => {
                    return failed(
                        writer,
                        input.turn_id,
                        refusal.contract_code(),
                        "skill",
                        run_started,
                        &within_window,
                    );
                }
            }
        } else {
            (None, None)
        };

        let outcome = {
            let mut conversation = Conversation::new(input.wire, input.task, body);
            self.drive(writer, &input, &mut conversation, remaining)
        };
        if let Some((slug, sha256)) = pin {
            let reason = match &outcome {
                Ok(TurnResult::Completed) => "task_completed",
                Ok(TurnResult::Failed(_, _)) => "task_failed",
                Ok(TurnResult::Parked(_, _)) | Err(_) => "interrupted",
            };
            record_skill_drop(writer, input.task_id, slug, &sha256, reason)?;
        }

        let outcome = outcome?;
        if !within_window() && !matches!(&outcome, TurnResult::Parked(_, _)) {
            return park(writer, input.turn_id, "work_held", "turn");
        }
        match outcome {
            TurnResult::Completed => match finish_in_window(
                writer,
                &utc_now()?,
                "completed",
                elapsed_ms(run_started),
                &within_window,
            )? {
                FinishOutcome::Sealed(receipt) => Ok(RunOutcome::Completed(receipt)),
                FinishOutcome::ExpiredBeforeTerminal => {
                    park(writer, input.turn_id, "work_held", "turn")
                }
                FinishOutcome::ExpiredAfterTerminal => Ok(RunOutcome::Parked),
            },
            TurnResult::Failed(code, stage) => failed(
                writer,
                input.turn_id,
                code,
                stage,
                run_started,
                &within_window,
            ),
            TurnResult::Parked(code, stage) => park(writer, input.turn_id, code, stage),
        }
    }

    fn drive(
        &mut self,
        writer: &mut Writer,
        input: &RunInput<'_>,
        conversation: &mut Conversation,
        remaining: &dyn Fn() -> Option<Duration>,
    ) -> Result<TurnResult, EngineError> {
        let within_window = || remaining().is_some();
        let mut call_no = 0;
        for index in 1..=MAX_MODEL_CALLS {
            let model_call_id = format!("model-{index}");
            let req = conversation.request();
            let call_started = Instant::now();
            let response = match self.gateway.model(writer, input, &req, remaining) {
                Ok(Some(response)) => response,
                Ok(None) => return Ok(TurnResult::Parked("work_held", "provider")),
                Err(JournalError::Filter(_)) => {
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
                Err(error) => return Err(error.into()),
            };
            if !within_window() {
                return Ok(TurnResult::Parked("work_held", "provider"));
            }
            let elapsed = elapsed_ms(call_started);
            let response = match response {
                Ok(response) => response,
                Err(Refusal::WindowExpired) => {
                    return Ok(TurnResult::Parked("work_held", "provider"));
                }
                Err(Refusal::UnrecordableServedModel) => {
                    fail_model(
                        writer,
                        input.turn_id,
                        &model_call_id,
                        elapsed,
                        "provider_protocol",
                    )?;
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
                Err(error) => {
                    fail_model(
                        writer,
                        input.turn_id,
                        &model_call_id,
                        elapsed,
                        error.contract_code(),
                    )?;
                    return Ok(TurnResult::Failed(error.contract_code(), "provider"));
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
                return Ok(TurnResult::Parked("provider_protocol", "provider"));
            }
            let Some(served) = response.receipt_model() else {
                fail_model(
                    writer,
                    input.turn_id,
                    &model_call_id,
                    elapsed,
                    "provider_protocol",
                )?;
                return Ok(TurnResult::Parked("provider_protocol", "provider"));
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
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
                Err(error) => return Err(error.into()),
            }

            if writer
                .filter()
                .check_value(Sink::Journal, &response.output)
                .is_err()
            {
                return Ok(TurnResult::Parked("provider_protocol", "provider"));
            }
            let calls = match conversation.observe(response.disposition, response.output) {
                Ok(calls) => calls,
                Err(code) => return Ok(TurnResult::Failed(code, "tool")),
            };
            if calls.is_empty() {
                return Ok(TurnResult::Completed);
            }

            for call in calls {
                call_no += 1;
                match self.gateway.tool(
                    writer,
                    input.turn_id,
                    call_no,
                    &utc_now()?,
                    call,
                    &within_window,
                )? {
                    ToolStep::WindowClosed => return Ok(TurnResult::Parked("work_held", "tool")),
                    ToolStep::Uncertain => {
                        return Ok(TurnResult::Parked("effect_uncertain", "tool"));
                    }
                    ToolStep::Reply { id, value, refused } => {
                        let bytes = match writer.filter().encode(Sink::Journal, &value) {
                            Ok(output) => output,
                            Err(_) => {
                                return Ok(TurnResult::Parked("input_unavailable", "tool"));
                            }
                        };
                        let text =
                            String::from_utf8(bytes).map_err(|_| EngineError::UnsafeInput)?;
                        conversation.tool_result(&id, text, refused);
                    }
                }
            }
        }
        Ok(TurnResult::Failed("provider_unavailable", "provider"))
    }
}

enum TurnResult {
    Completed,
    Failed(&'static str, &'static str),
    Parked(&'static str, &'static str),
}

fn prepare(
    writer: &mut Writer,
    input: &RunInput<'_>,
    within_window: &dyn Fn() -> bool,
) -> Result<bool, EngineError> {
    writer.ensure_healthy()?;
    if writer.events().iter().any(|record| {
        matches!(
            record["event"].as_str(),
            Some("run_terminal" | "returned" | "receipt_sealed")
        )
    }) {
        return Err(EngineError::ExistingRun);
    }
    let existing_turn = writer
        .events()
        .iter()
        .any(|event| event["event"] == "turn_started");
    if !nuvo_provider::is_chosen_model_id(input.requested_model) {
        return Err(EngineError::Authority);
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
    if !existing_turn
        && writer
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
    } else if mode == "standalone" && !existing_turn {
        let mut data = json!({"source":"operator"});
        if let Some(profile) = profile {
            data["profile_sha256"] = json!(profile);
        }
        record(writer, "accepted", data)?;
    } else {
        return Err(EngineError::Authority);
    }

    reconcile_skill_drops(writer)?;
    if existing_turn {
        return Err(EngineError::ExistingRun);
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
    if !within_window() {
        return Ok(false);
    }
    record(
        writer,
        "turn_started",
        json!({
            "turn_id":input.turn_id,"turn_index":1,
            "chosen_model":{"wire":input.wire.as_str(),"provider":input.provider,"model":input.requested_model},
        }),
    )?;
    Ok(true)
}

fn reconcile_skill_drops(writer: &mut Writer) -> Result<(), EngineError> {
    let mut active = BTreeSet::new();
    for event in writer.events().iter().filter(|event| {
        matches!(
            event["event"].as_str(),
            Some("skill_loaded" | "skill_dropped")
        )
    }) {
        let data = &event["data"];
        let field = |key: &str| {
            data[key]
                .as_str()
                .map(str::to_owned)
                .ok_or(EngineError::Authority)
        };
        let key = (field("task_id")?, field("slug")?, field("sha256")?);
        let valid = if event["event"] == "skill_loaded" {
            active.insert(key)
        } else {
            active.remove(&key)
        };
        if !valid {
            return Err(EngineError::Authority);
        }
    }
    for (task, slug, sha) in active {
        record_skill_drop(writer, &task, &slug, &sha, "reconciled_on_restart")?;
    }
    Ok(())
}

fn record_skill_drop(
    writer: &mut Writer,
    task: &str,
    slug: &str,
    sha: &str,
    reason: &str,
) -> Result<(), EngineError> {
    record(
        writer,
        "skill_dropped",
        json!({"task_id":task,"slug":slug,"sha256":sha,"reason":reason}),
    )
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
    within_window: &dyn Fn() -> bool,
) -> Result<RunOutcome, EngineError> {
    record(writer, "refused", refusal(turn, code, stage))?;
    match finish_in_window(
        writer,
        &utc_now()?,
        "failed",
        elapsed_ms(start),
        within_window,
    )? {
        FinishOutcome::Sealed(receipt) => Ok(RunOutcome::Failed(receipt)),
        FinishOutcome::ExpiredBeforeTerminal => park(writer, turn, "work_held", "turn"),
        FinishOutcome::ExpiredAfterTerminal => Ok(RunOutcome::Parked),
    }
}

fn park(
    writer: &mut Writer,
    turn: &str,
    code: &str,
    stage: &str,
) -> Result<RunOutcome, EngineError> {
    hold(writer, refusal(turn, code, stage))
}

fn hold(writer: &mut Writer, reason: Value) -> Result<RunOutcome, EngineError> {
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
