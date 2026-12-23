// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::RefCell,
    collections::BTreeSet,
    time::{Duration, Instant},
};

use nuvo_guard::WorkspaceGuard;
use nuvo_journal::{JournalError, Writer};
use nuvo_provider::{ModelResponse, Provider, Refusal, WireFormat};
use nuvo_receipt::{FinishOutcome, ReceiptError, SealedReceipt, finish_in_window};
use nuvo_secrets::Sink;
use nuvo_skills::{LoadedSkill, SkillRoot, SkillSource};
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
    Stopped(SealedReceipt),
    Parked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StopReason {
    Operator,
    SecurityRevoke,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::SecurityRevoke => "security_revoke",
        }
    }
}

pub struct StopRequest {
    pub reason: StopReason,
    pub command_sha256: Option<String>,
}

/// Control for the currently owned turn. Closing the control and reading its
/// last request must be one operation, so a stop cannot race normal settlement.
pub trait RunStop {
    fn start(&self, writer: &Writer, turn: &str) -> Result<(), EngineError>;
    fn record_start(&self, writer: &mut Writer, turn: &str) -> Result<(), EngineError> {
        self.start(writer, turn)
    }
    fn before_model(
        &self,
        _writer: &mut Writer,
        _turn: &str,
        _call: &str,
    ) -> Result<bool, EngineError> {
        Ok(true)
    }
    fn take_pending(&self, _writer: &Writer) -> Result<Option<StopRequest>, EngineError> {
        Ok(None)
    }
    fn allows_dispatch(&self) -> bool;
    fn finish(&self, writer: &Writer) -> Result<Option<StopRequest>, EngineError>;
    fn acknowledge(&self, _sequence: u64) -> Result<(), EngineError> {
        Ok(())
    }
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
        self.run_task(writer, input, None, remaining, None)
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
        self.run_with_skill_source_in_window(
            writer,
            input,
            SkillSource::Legacy(trusted_root),
            slug,
            &|| Some(Duration::MAX),
        )
    }

    pub fn run_with_skill_source_in_window(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        source: SkillSource<'_>,
        slug: &str,
        remaining: &dyn Fn() -> Option<Duration>,
    ) -> Result<RunOutcome, EngineError> {
        self.run_task(writer, input, Some((source, slug)), remaining, None)
    }

    pub fn run_controlled(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        skill: Option<(SkillSource<'_>, &str)>,
        remaining: &dyn Fn() -> Option<Duration>,
        stop: &dyn RunStop,
    ) -> Result<RunOutcome, EngineError> {
        self.run_task(writer, input, skill, remaining, Some(stop))
    }

    fn run_task(
        &mut self,
        writer: &mut Writer,
        input: RunInput<'_>,
        skill: Option<(SkillSource<'_>, &str)>,
        remaining: &dyn Fn() -> Option<Duration>,
        stop: Option<&dyn RunStop>,
    ) -> Result<RunOutcome, EngineError> {
        let within_window = || remaining().is_some();
        let run_started = Instant::now();
        if !within_window() || !prepare(writer, &input, &within_window)? {
            return hold(writer, json!({"code":"work_held","stage":"turn"}));
        }
        if let Some(stop) = stop {
            stop.record_start(writer, input.turn_id)?;
        }
        let dispatch_window = || remaining().filter(|_| stop.is_none_or(RunStop::allows_dispatch));
        let (pin, body, verified_bundle) = if let Some((root, slug)) = skill {
            let bundle_pin = match &root {
                SkillSource::Managed(source) => Some(source.bundle_sha256),
                SkillSource::Legacy(_) => None,
            };
            match nuvo_skills::load_from(self.gateway.guard(), root, slug, writer.filter()) {
                Ok((LoadedSkill { sha256, body }, verified_bundle)) => {
                    record(
                        writer,
                        "input_recorded",
                        json!({"kind":"skill","input_id":Uuid::now_v7().to_string(),"sha256":sha256}),
                    )?;
                    let sha256 = bundle_pin.map_or(sha256, str::to_owned);
                    record(
                        writer,
                        "skill_loaded",
                        json!({"task_id":input.task_id,"slug":slug,"sha256":sha256}),
                    )?;
                    (Some((slug, sha256)), Some(body), verified_bundle)
                }
                Err(refusal) => {
                    if let Some((control, request)) = finish_stop(stop, writer)? {
                        return stopped(writer, input.turn_id, control, request, run_started);
                    }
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
            (None, None, None)
        };

        let early_stop = RefCell::new(None);
        let outcome = {
            let guard = verified_bundle
                .map(|bundle| self.gateway.guard().clone().with_verified_bundle(bundle));
            let mut conversation = Conversation::new(input.wire, input.task, body);
            self.drive(
                writer,
                &input,
                &mut conversation,
                guard.as_ref(),
                &dispatch_window,
                &within_window,
                stop,
                &early_stop,
            )
        };
        let early_stop = early_stop.into_inner();
        let stop_request = if early_stop.is_some() {
            None
        } else {
            finish_stop(stop, writer)?
        };
        if let Some((slug, sha256)) = pin {
            let reason = match (&stop_request, &early_stop, &outcome) {
                (None, None, Ok(TurnResult::Completed)) => "task_completed",
                (None, None, Ok(TurnResult::Failed(_, _))) => "task_failed",
                _ => "interrupted",
            };
            record_skill_drop(writer, input.task_id, slug, &sha256, reason)?;
        }

        if let Some(result) = early_stop {
            result?;
            outcome?;
            return finish_interrupted(writer, input.turn_id, run_started);
        }
        let outcome = outcome?;
        if let Some((control, request)) = stop_request {
            return stopped(writer, input.turn_id, control, request, run_started);
        }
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
        managed_guard: Option<&WorkspaceGuard>,
        remaining: &dyn Fn() -> Option<Duration>,
        effects_authorized: &dyn Fn() -> bool,
        stop: Option<&dyn RunStop>,
        early_stop: &RefCell<Option<Result<(), EngineError>>>,
    ) -> Result<TurnResult, EngineError> {
        let within_window = || remaining().is_some();
        let mut call_no = 0;
        for index in 1..=MAX_MODEL_CALLS {
            let model_call_id = format!("model-{index}");
            if let Some(stop) = stop
                && !stop.before_model(writer, input.turn_id, &model_call_id)?
            {
                return Ok(TurnResult::Parked("work_held", "provider"));
            }
            writer.ensure_healthy()?;
            let bytes = match writer
                .filter()
                .encode(Sink::Journal, &conversation.request())
            {
                Ok(bytes) => bytes,
                Err(_) => return Ok(TurnResult::Parked("provider_protocol", "provider")),
            };
            let integrated = writer.identity()["mode"] == "kos-integrated";
            let admitted_window = if integrated { remaining() } else { None };
            let call_started = Instant::now();
            let response = {
                let writer = RefCell::new(&mut *writer);
                let observe = || {
                    if !integrated {
                        return remaining();
                    }
                    if let Some(accepted) = early_stop.borrow().as_ref() {
                        return if accepted.is_ok() && effects_authorized() {
                            admitted_window?.checked_sub(call_started.elapsed())
                        } else {
                            None
                        };
                    }
                    if let Some(window) = remaining() {
                        return Some(window);
                    }
                    let stop = stop?;
                    let request = {
                        let writer = writer.borrow();
                        stop.take_pending(&writer)
                    };
                    let acknowledgement = match request {
                        Ok(Some(request)) => {
                            let mut writer = writer.borrow_mut();
                            acknowledge_stop(&mut writer, input.turn_id, stop, request)
                                .and_then(|()| {
                                    record(&mut writer, "run_status_changed", json!({
                                        "phase":"held", "reason":refusal(input.turn_id, "work_held", "provider")
                                    }))
                                })
                        }
                        Ok(None) => return None,
                        Err(error) => Err(error),
                    };
                    let acknowledged = acknowledgement.is_ok();
                    early_stop.replace(Some(acknowledgement));
                    if acknowledged {
                        admitted_window?.checked_sub(call_started.elapsed())
                    } else {
                        None
                    }
                };
                self.gateway.model(input, &bytes, remaining, &observe)
            };
            let Some(response) = response else {
                return Ok(TurnResult::Parked("work_held", "provider"));
            };
            let settlement_only = early_stop.borrow().is_some() || !within_window();
            if settlement_only && (!integrated || response.is_err()) {
                if !integrated && effects_authorized() {
                    record(
                        writer,
                        "model_settled",
                        json!({"turn_id":input.turn_id,"model_call_id":model_call_id,
                            "outcome":"interrupted","elapsed_ms":elapsed_ms(call_started)}),
                    )?;
                }
                return Ok(TurnResult::Parked("work_held", "provider"));
            }
            let elapsed = elapsed_ms(call_started);
            let response = match response {
                Ok(response) => response,
                Err(Refusal::TransportUncertain) if integrated => {
                    return Ok(TurnResult::Parked("work_held", "provider"));
                }
                Err(
                    Refusal::Protocol
                    | Refusal::ResponseUnverified
                    | Refusal::UnrecordableServedModel,
                ) if integrated => {
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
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
                if integrated || settlement_only {
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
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
                if integrated || settlement_only {
                    return Ok(TurnResult::Parked("provider_protocol", "provider"));
                }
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
                    if integrated || settlement_only {
                        return Ok(TurnResult::Parked("provider_protocol", "provider"));
                    }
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

            if settlement_only {
                return Ok(TurnResult::Parked("work_held", "provider"));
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
                    managed_guard,
                    writer,
                    input.turn_id,
                    call_no,
                    &utc_now()?,
                    call,
                    (&within_window, effects_authorized),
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

fn finish_stop<'a>(
    stop: Option<&'a dyn RunStop>,
    writer: &Writer,
) -> Result<Option<(&'a dyn RunStop, StopRequest)>, EngineError> {
    match stop {
        Some(stop) => Ok(stop.finish(writer)?.map(|request| (stop, request))),
        None => Ok(None),
    }
}

fn stopped(
    writer: &mut Writer,
    turn: &str,
    control: &dyn RunStop,
    request: StopRequest,
    start: Instant,
) -> Result<RunOutcome, EngineError> {
    acknowledge_stop(writer, turn, control, request)?;
    finish_interrupted(writer, turn, start)
}

fn acknowledge_stop(
    writer: &mut Writer,
    turn: &str,
    control: &dyn RunStop,
    request: StopRequest,
) -> Result<(), EngineError> {
    let mut data = json!({"turn_id":turn,"reason":request.reason.as_str()});
    if let Some(digest) = request.command_sha256 {
        data["command_sha256"] = json!(digest);
    }
    let sequence = writer.append_fact("nuvo", "run_stopped", &utc_now()?, data)?;
    control.acknowledge(sequence)
}

/// Complete an already stopped integrated turn from its committed settlement facts.
pub fn recover_stopped_integrated(writer: &mut Writer) -> Result<(), EngineError> {
    if writer.identity()["mode"] != "kos-integrated"
        || !writer
            .events()
            .iter()
            .any(|event| event["event"] == "run_stopped")
        || nuvo_receipt::has_unsettled_model_dispatch(writer.events())
    {
        return Ok(());
    }
    let now = utc_now()?;
    if writer
        .events()
        .iter()
        .any(|event| event["event"] == "run_terminal")
    {
        nuvo_receipt::recover_integrated(writer, &now).map_err(|_| EngineError::Authority)?;
        return Ok(());
    }
    let accepted = writer
        .events()
        .iter()
        .find(|event| event["event"] == "accepted")
        .and_then(|event| event["timestamp"].as_str())
        .ok_or(EngineError::Authority)?;
    let started = OffsetDateTime::parse(accepted, &Rfc3339).map_err(|_| EngineError::Clock)?;
    let ended = OffsetDateTime::parse(&now, &Rfc3339).map_err(|_| EngineError::Clock)?;
    let elapsed = (ended - started)
        .whole_milliseconds()
        .clamp(0, i128::from(MAX_SAFE_INTEGER)) as u64;
    reconcile_skill_drops(writer)?;
    nuvo_receipt::finish(writer, &now, "interrupted", elapsed)?;
    Ok(())
}

fn finish_interrupted(
    writer: &mut Writer,
    turn: &str,
    start: Instant,
) -> Result<RunOutcome, EngineError> {
    if writer.identity()["mode"] == "kos-integrated"
        && nuvo_receipt::has_unsettled_model_dispatch(writer.events())
    {
        if writer.events().last().is_some_and(|event| {
            event["event"] == "run_status_changed" && event["data"]["phase"] == "held"
        }) {
            return Ok(RunOutcome::Parked);
        }
        return park(writer, turn, "work_held", "provider");
    }
    // Settlement uses the current journal lease and cannot authorize any effects.
    Ok(RunOutcome::Stopped(nuvo_receipt::finish(
        writer,
        &utc_now()?,
        "interrupted",
        elapsed_ms(start),
    )?))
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
