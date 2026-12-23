// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Stdio RPC for a single authenticated KOS binding. Durable storage and the
//! engine are supplied by the integrated runtime.

mod bootstrap;

use std::{
    fmt::Write as _,
    io::{self, BufRead, Read, Write},
};

use nuvo_journal::{Writer, parse_unique, valid_receipt, valid_rpc};
use nuvo_receipt::IntegratedTerminal;
use nuvo_secrets::{ExclusionFilter, Sink};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const MAX_FRAME: usize = 1024 * 1024;

#[derive(Clone)]
pub struct Admission {
    pub identity: Value,
    pub scope: Value,
    pub claim: Value,
    pub effective: Value,
    pub build: Value,
    pub state: Value,
    /// Original, sealed canonical receipt bytes when terminal.
    pub receipt: Option<Vec<u8>>,
    /// Digest of a ready negotiation that is still current for this binding.
    pub capability_digest: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Refusal {
    pub code: &'static str,
    pub stage: &'static str,
}

impl Refusal {
    pub const fn new(code: &'static str, stage: &'static str) -> Self {
        Self { code, stage }
    }

    fn value(self) -> Value {
        json!({"code":self.code, "stage":self.stage})
    }
}

#[derive(Clone)]
pub enum Ack {
    Accepted(Value),
    Refused(Refusal),
}

impl Ack {
    pub fn event(&self, command: &Value) -> Value {
        match self {
            Self::Accepted(_) => json!({"command":command,"disposition":"accepted"}),
            Self::Refused(reason) => json!({
                "command":command,"disposition":"refused","refusal":reason.value()
            }),
        }
    }

    fn frame(&self, id: Value, command_id: &str, seq: u64) -> Value {
        match self {
            Self::Accepted(result) => {
                let mut result = result.clone();
                result["command_id"] = json!(command_id);
                result["ack_seq"] = json!(seq);
                json!({"jsonrpc":"2.0","id":id,"result":result})
            }
            Self::Refused(refusal) => refuse(id, *refusal, Some((command_id, seq))),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Pending,
    Applied,
    Refused,
}

impl Disposition {
    fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Applied => "applied",
            Self::Refused => "refused",
        }
    }
}

#[derive(Clone)]
pub struct Stage {
    pub kind: &'static str,
    pub input_ref: String,
    pub input_sha256: String,
}

impl Stage {
    fn value(&self) -> Value {
        json!({"kind":self.kind,"input_ref":self.input_ref,"input_sha256":self.input_sha256})
    }
}

#[derive(Clone)]
pub struct Record {
    pub command: Value,
    pub pending: Option<Stage>,
    /// The original durable reply projection, without the transport ID.
    pub ack: Option<(u64, Ack)>,
    pub disposition: Disposition,
    /// An already committed pre-ACK capability result, if recovery needs it.
    pub negotiation: Option<(u64, Value)>,
}

impl Record {
    pub fn event(&self) -> Value {
        let mut value = json!({"command":self.command});
        if let Some(stage) = &self.pending {
            value["pending_input"] = stage.value();
        }
        value
    }
}

#[derive(Clone, Copy, Debug)]
pub struct StoreError;

/// Operations bind to the observed authenticated identity and live writer
/// lease. Neither the RPC message nor an opaque credential reference grants
/// authority. A backend must independently fence every durable action.
pub trait Backend {
    fn observe(&mut self) -> Result<Admission, Refusal>;
    fn observe_for(&mut self, _method: &str, _params: &Value) -> Result<Admission, Refusal> {
        self.observe()
    }
    fn defer_start_ack(&self) -> bool {
        false
    }
    fn capability_launch(&self) -> Option<&str> {
        None
    }
    fn lookup(&mut self, id: &str) -> Result<Option<Record>, StoreError>;
    /// Persist the private payload and return its stable opaque locator.
    fn stage(&mut self, kind: &'static str, payload: &Value) -> Result<String, StoreError>;
    /// Verify the reference and the exact private payload against its digest.
    fn check_stage(&mut self, stage: &Stage, payload: &Value) -> Result<bool, StoreError>;
    /// Append under the active lease and expose any committed capability
    /// result in its command projection before ACK or recovery.
    fn append(&mut self, kind: &'static str, data: Value) -> Result<u64, StoreError>;
    /// Commit `rpc_command_recorded` with the optional staged reference.
    fn record(&mut self, record: Record) -> Result<(), StoreError>;
    /// Commit `rpc_command_acknowledged` and retain/reconstruct its original reply.
    fn acknowledge(&mut self, command: &Value, ack: &Ack) -> Result<u64, StoreError>;
    /// Apply (or defer) one accepted command. The effect and its
    /// `rpc_command_disposition` commit together at the eligible boundary.
    /// Return an error only with the durable command still recoverable.
    /// The runtime rechecks the binding, hold, target and allowed provider at
    /// application. It reads task or steer text through the verified stage.
    fn apply(&mut self, record: &Record, params: &Value, result: &Value) -> Result<(), StoreError>;
    fn recover_pending(
        &mut self,
        _record: &Record,
        _params: &Value,
        _result: &Value,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    fn interrupt(&mut self, _params: &Value) -> Option<Result<u64, Refusal>> {
        None
    }

    fn after_reply(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn replay_id(&mut self) -> Result<String, StoreError>;
}

/// Safe fallback for the bare binary until the authenticated KOS bridge is wired.
pub struct ClosedAdmission;

impl Backend for ClosedAdmission {
    fn observe(&mut self) -> Result<Admission, Refusal> {
        Err(Refusal::new("authority_missing", "admission"))
    }
    fn lookup(&mut self, _: &str) -> Result<Option<Record>, StoreError> {
        Err(StoreError)
    }
    fn stage(&mut self, _: &'static str, _: &Value) -> Result<String, StoreError> {
        Err(StoreError)
    }
    fn check_stage(&mut self, _: &Stage, _: &Value) -> Result<bool, StoreError> {
        Err(StoreError)
    }
    fn append(&mut self, _: &'static str, _: Value) -> Result<u64, StoreError> {
        Err(StoreError)
    }
    fn record(&mut self, _: Record) -> Result<(), StoreError> {
        Err(StoreError)
    }
    fn acknowledge(&mut self, _: &Value, _: &Ack) -> Result<u64, StoreError> {
        Err(StoreError)
    }
    fn apply(&mut self, _: &Record, _: &Value, _: &Value) -> Result<(), StoreError> {
        Err(StoreError)
    }
    fn replay_id(&mut self) -> Result<String, StoreError> {
        Err(StoreError)
    }
}

pub fn digest(bytes: &[u8]) -> String {
    let mut value = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(value, "{byte:02x}");
    }
    value
}

fn canonical(value: &Value) -> Result<Vec<u8>, StoreError> {
    serde_json_canonicalizer::to_vec(value).map_err(|_| StoreError)
}

fn rigid(id: Value, code: i64, message: &'static str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn refuse(id: Value, refusal: Refusal, ack: Option<(&str, u64)>) -> Value {
    let mut data = refusal.value();
    if let Some((command_id, seq)) = ack {
        data["command_id"] = json!(command_id);
        data["ack_seq"] = json!(seq);
    }
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32010,"message":"NUVO refusal","data":data}})
}

fn encode(frame: &Value, filter: &ExclusionFilter) -> Result<Vec<u8>, StoreError> {
    filter
        .check_value(Sink::Rpc, frame)
        .map_err(|_| StoreError)?;
    if !valid_rpc(frame) {
        return Err(StoreError);
    }
    let bytes = canonical(frame)?;
    if bytes.len() >= MAX_FRAME {
        return Err(StoreError);
    }
    filter
        .check_bytes(Sink::Rpc, &bytes)
        .map_err(|_| StoreError)?;
    Ok(bytes)
}

fn id_of(frame: &Value) -> Value {
    let id = &frame["id"];
    if id.as_str().is_some_and(contract_id)
        || id.as_u64().is_some_and(|n| n <= 9_007_199_254_740_991)
    {
        id.clone()
    } else {
        Value::Null
    }
}

pub fn contract_id(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

pub fn dispatch(backend: &mut impl Backend, filter: &ExclusionFilter, line: &[u8]) -> Vec<u8> {
    dispatch_frame(backend, filter, line, None)
}

type Interrupt<'a> = dyn FnMut(&Value) -> Result<u64, Refusal> + 'a;

fn dispatch_frame(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    line: &[u8],
    interrupt: Option<&mut Interrupt<'_>>,
) -> Vec<u8> {
    let frame = if line.len() >= MAX_FRAME {
        rigid(Value::Null, -32600, "Invalid Request")
    } else if let Some(message) = parse_unique(line) {
        if filter.check_value(Sink::Rpc, &message).is_err() {
            refuse(
                Value::Null,
                Refusal::new("invalid_input", "admission"),
                None,
            )
        } else {
            let id = id_of(&message);
            let method = message["method"].as_str();
            if message["jsonrpc"] != "2.0" || id.is_null() || method.is_none() {
                rigid(id, -32600, "Invalid Request")
            } else if !matches!(
                method,
                Some("thread/start" | "turn/start" | "turn/steer" | "turn/interrupt")
            ) {
                rigid(id, -32601, "Method not found")
            } else if !valid_rpc(&message) {
                rigid(id, -32602, "Invalid params")
            } else if method == Some("turn/interrupt") {
                let params = &message["params"];
                let decision = match interrupt {
                    Some(interrupt) => Some(interrupt(params)),
                    None => backend.interrupt(params),
                };
                match decision {
                    Some(Ok(sequence)) => Ack::Accepted(json!({
                        "method":"turn/interrupt","run_id":params["run_id"],
                        "turn_id":params["turn_id"],"disposition":"accepted"
                    }))
                    .frame(
                        id,
                        params["command_id"].as_str().unwrap_or_default(),
                        sequence,
                    ),
                    Some(Err(reason)) => refuse(id, reason, None),
                    None => process(backend, filter, id.clone(), &message)
                        .unwrap_or_else(|_| rigid(id, -32603, "Internal error")),
                }
            } else {
                process(backend, filter, id.clone(), &message)
                    .unwrap_or_else(|_| rigid(id, -32603, "Internal error"))
            }
        }
    } else {
        rigid(Value::Null, -32700, "Parse error")
    };
    encode(&frame, filter)
        .or_else(|_| encode(&rigid(Value::Null, -32603, "Internal error"), filter))
        .unwrap_or_default()
}

pub fn serve(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    input: impl BufRead,
    output: impl Write,
) -> io::Result<()> {
    serve_frames(input, output, filter, |line, output| {
        write_frame(output, &dispatch(backend, filter, line))?;
        backend.after_reply()
    })
}

/// The local process enables only interrupt, using the active run's authority.
/// Admission and execution of new work still require the integrated backend.
pub fn serve_with_interrupt(
    filter: &ExclusionFilter,
    input: impl BufRead,
    output: impl Write,
    mut interrupt: impl FnMut(&Value) -> Result<u64, Refusal>,
) -> io::Result<()> {
    serve_frames(input, output, filter, |line, output| {
        write_frame(
            output,
            &dispatch_frame(&mut ClosedAdmission, filter, line, Some(&mut interrupt)),
        )
    })
}

fn serve_frames(
    mut input: impl BufRead,
    mut output: impl Write,
    filter: &ExclusionFilter,
    mut dispatch: impl FnMut(&[u8], &mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    loop {
        let mut frame = Vec::new();
        if input
            .by_ref()
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut frame)?
            == 0
        {
            return Ok(());
        }
        if frame.pop() != Some(b'\n') || frame.len() >= MAX_FRAME {
            if let Ok(reply) = encode(&rigid(Value::Null, -32600, "Invalid Request"), filter) {
                output.write_all(&reply)?;
                output.write_all(b"\n")?;
            }
            output.flush()?;
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        dispatch(&frame, &mut output)?;
    }
}

fn write_frame(output: &mut dyn Write, reply: &[u8]) -> io::Result<()> {
    if reply.is_empty() {
        return Err(io::Error::from(io::ErrorKind::InvalidData));
    }
    output.write_all(reply)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub fn matching_scope(left: &Value, right: &Value) -> bool {
    bootstrap::normalized_scope(left, false) == bootstrap::normalized_scope(right, false)
}

pub fn scope_digest(scope: &Value) -> Result<String, StoreError> {
    canonical(&bootstrap::normalized_scope(scope, false)).map(|bytes| digest(&bytes))
}

fn authorized(admission: &Admission, method: &str, params: &Value) -> Result<(), Refusal> {
    let identity = &admission.identity;
    if identity["mode"] != "kos-integrated"
        || admission.state["identity"] != *identity
        || admission.state["claim_state"] != "claimed"
        || admission.state["return"]["owner"] != "kos"
        || !identity["worker"]
            .as_str()
            .and_then(|worker| worker.rsplit_once('@'))
            .is_some_and(|(_, project)| identity["project_id"] == project)
        || admission.claim["claimant"] != identity["worker"]
        || admission.state["claim"] != admission.claim
        || admission.state["profile_sha256"] != admission.scope["profile_sha256"]
    {
        return Err(Refusal::new("authority_missing", "admission"));
    }
    if method == "thread/start" {
        if params["identity"]["binding_generation"] != identity["binding_generation"] {
            return Err(Refusal::new("stale_binding", "admission"));
        }
        if params["identity"] != *identity
            || params["claim"] != admission.claim
            || !matching_scope(&params["scope"], &admission.scope)
        {
            return Err(Refusal::new("scope_mismatch", "admission"));
        }
    } else {
        if params["run_id"] != identity["run_id"] {
            return Err(Refusal::new("scope_mismatch", "admission"));
        }
        if params["binding_generation"] != identity["binding_generation"] {
            return Err(Refusal::new("stale_binding", "admission"));
        }
    }
    Ok(())
}

struct Prepared {
    command: Value,
    safe: Value,
    private: Option<(&'static str, Value)>,
}

fn prepare(method: &str, identity: &Value, params: &Value) -> Result<Prepared, StoreError> {
    let mut safe = params.clone();
    let mut command = json!({"command_id":params["command_id"],"method":method});
    let mut private = None;
    let fields = safe.as_object_mut().ok_or(StoreError)?;
    match method {
        "thread/start" => {
            command["thread_operation"] = params["operation"].clone();
            fields.insert(
                "scope".into(),
                bootstrap::normalized_scope(&params["scope"], true),
            );
            let mut capabilities = params["capabilities"].clone();
            capabilities["required"] =
                bootstrap::normalized_capabilities(&capabilities["required"]);
            fields.insert("capabilities".into(), capabilities);
            private = Some(("bootstrap", safe.clone()));
        }
        "turn/start" => {
            command["turn_id"] = params["turn_id"].clone();
            let input = fields.remove("input").ok_or(StoreError)?;
            if let Some(skills) = fields.get_mut("skills") {
                bootstrap::sort_set(skills);
            }
            fields.insert(
                "input_sha256".into(),
                json!(digest(input.as_str().ok_or(StoreError)?.as_bytes())),
            );
            private = Some(("task", json!({"params":safe,"input":input})));
        }
        "turn/steer" => {
            command["action"] = params["action"].clone();
            if let Some(turn) = params.get("turn_id") {
                command["turn_id"] = turn.clone();
            }
            if params["action"] == "steer" {
                let instruction = fields.remove("instruction").ok_or(StoreError)?;
                fields.insert(
                    "input_sha256".into(),
                    json!(digest(instruction.as_str().ok_or(StoreError)?.as_bytes())),
                );
                private = Some(("steer", json!({"params":safe,"instruction":instruction})));
            }
        }
        "turn/interrupt" => command["turn_id"] = params["turn_id"].clone(),
        _ => return Err(StoreError),
    }
    command["command_sha256"] = json!(digest(&canonical(
        &json!({"method":method,"identity":identity,"params":safe})
    )?));
    Ok(Prepared {
        command,
        safe,
        private,
    })
}

pub fn interrupt_digest(identity: &Value, params: &Value) -> Result<String, StoreError> {
    prepare("turn/interrupt", identity, params)?.command["command_sha256"]
        .as_str()
        .map(str::to_owned)
        .ok_or(StoreError)
}

fn journal_safe(filter: &ExclusionFilter, value: &Value) -> Result<(), StoreError> {
    filter
        .check_value(Sink::Journal, value)
        .map_err(|_| StoreError)
}

fn process(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    id: Value,
    message: &Value,
) -> Result<Value, StoreError> {
    let params = &message["params"];
    let command_id = params["command_id"].as_str().ok_or(StoreError)?;
    let method = message["method"].as_str().ok_or(StoreError)?;
    let admission = match backend.observe_for(method, params) {
        Ok(admission) => admission,
        Err(reason) => return Ok(refuse(id, reason, None)),
    };
    if let Err(reason) = authorized(&admission, method, params) {
        return Ok(refuse(id, reason, None));
    }
    // A terminal resume observes the committed seal without taking a writer
    // lease. Its sequence identifies the journal snapshot it observed.
    if admission.state["phase"] == "terminal" && method == "thread/start" {
        let seq = admission.state["last_seq"].as_u64().ok_or(StoreError)?;
        return Ok(
            bootstrap::read_terminal(&admission, params, backend.capability_launch())?
                .frame(id, command_id, seq),
        );
    }
    let prepared = prepare(method, &admission.identity, params)?;
    // Trusted runtime data may contain a credential value in a field such as
    // an ID or build label. Release nothing from a failed check.
    journal_safe(filter, &prepared.command)?;
    journal_safe(filter, &prepared.safe)?;

    if admission.state["phase"] == "terminal" {
        return Ok(match backend.lookup(command_id)? {
            Some(prior)
                if prior.command["command_sha256"] != prepared.command["command_sha256"] =>
            {
                refuse(id, Refusal::new("command_conflict", "turn"), None)
            }
            Some(prior) => {
                let (seq, decision) = prior.ack.ok_or(StoreError)?;
                decision.frame(id, command_id, seq)
            }
            None => refuse(id, Refusal::new("not_eligible", "turn"), None),
        });
    }

    let record = if let Some(prior) = backend.lookup(command_id)? {
        if prior.command["command_sha256"] != prepared.command["command_sha256"] {
            return replay(backend, filter, id, command_id, &prepared, &prior);
        }
        if let Some((_, ack)) = &prior.ack {
            let response = replay(backend, filter, id, command_id, &prepared, &prior)?;
            if prior.disposition == Disposition::Pending
                && let Ack::Accepted(result) = ack
                && stage_matches(backend, &prior, &prepared)?
            {
                let _pending_on_error = backend.recover_pending(&prior, &prepared.safe, result);
            }
            return Ok(response);
        }
        if method == "turn/start" && backend.defer_start_ack() {
            return Ok(refuse(id, Refusal::new("capability_missing", "turn"), None));
        }
        // A crash after recording requires the original verified stage.
        if !stage_matches(backend, &prior, &prepared)? {
            return refused_ack(backend, filter, id, command_id, &prior.command);
        }
        prior
    } else {
        let pending = if let Some((kind, value)) = &prepared.private {
            let kind = *kind;
            let input_ref = backend.stage(kind, value)?;
            if !contract_id(&input_ref) {
                return Err(StoreError);
            }
            Some(Stage {
                kind,
                input_ref,
                input_sha256: digest(&canonical(value)?),
            })
        } else {
            None
        };
        let record = Record {
            command: prepared.command.clone(),
            pending,
            ack: None,
            disposition: Disposition::Pending,
            negotiation: None,
        };
        journal_safe(filter, &record.event())?;
        backend.record(record.clone())?;
        record
    };
    let ack = if method == "thread/start" {
        bootstrap::finish(backend, filter, &admission, &record, &prepared.safe)?
    } else {
        decide(&admission, method, &prepared.safe)
    };
    journal_safe(filter, &ack.event(&record.command))?;
    // Validate the response projection before committing its ACK. The
    // transport ID is never passed to the backend.
    encode(&ack.frame(id.clone(), command_id, 1), filter)?;
    let ack_seq = backend.acknowledge(&record.command, &ack)?;
    if let Ack::Accepted(result) = &ack {
        // An accepted ACK survives a failed or deferred application. The
        // backend fences and reconciles that pending transition on recovery.
        let _pending_on_error = backend.apply(&record, &prepared.safe, result);
    }
    Ok(ack.frame(id, command_id, ack_seq))
}

fn stage_matches(
    backend: &mut impl Backend,
    prior: &Record,
    prepared: &Prepared,
) -> Result<bool, StoreError> {
    let Some((kind, value)) = &prepared.private else {
        return Ok(prior.pending.is_none());
    };
    let Some(stage) = prior.pending.as_ref() else {
        return Ok(false);
    };
    if stage.kind != *kind || stage.input_sha256 != digest(&canonical(value)?) {
        return Ok(false);
    }
    backend.check_stage(stage, value)
}

fn refused_ack(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    id: Value,
    command_id: &str,
    command: &Value,
) -> Result<Value, StoreError> {
    let ack = Ack::Refused(Refusal::new("input_unavailable", "recovery"));
    journal_safe(filter, &ack.event(command))?;
    let sequence = backend.acknowledge(command, &ack)?;
    Ok(ack.frame(id, command_id, sequence))
}

fn replay(
    backend: &mut impl Backend,
    filter: &ExclusionFilter,
    id: Value,
    command_id: &str,
    incoming: &Prepared,
    prior: &Record,
) -> Result<Value, StoreError> {
    let same = prior.command["command_sha256"] == incoming.command["command_sha256"];
    let conflict = Refusal::new("command_conflict", "turn");
    let refusal = if same {
        match &prior.ack {
            Some((_, Ack::Refused(reason))) => Some(*reason),
            Some((_, Ack::Accepted(_))) => None,
            None => return Err(StoreError),
        }
    } else {
        Some(conflict)
    };
    let mut data = json!({
        "command":prior.command,
        "replay_attempt_id":backend.replay_id()?,
        "received_sha256":incoming.command["command_sha256"],
        "match":if same {"identical"} else {"conflict"},
        "reply":if refusal.is_some() {"refused"} else {"accepted"},
        "observed_disposition":prior.disposition.name()
    });
    if let Some(reason) = refusal {
        data["refusal"] = reason.value();
    }
    journal_safe(filter, &data)?;
    let replay_seq = backend.append("rpc_command_replay_checked", data)?;
    if same {
        let (seq, ack) = prior.ack.as_ref().ok_or(StoreError)?;
        Ok(ack.frame(id, command_id, *seq))
    } else {
        Ok(refuse(id, conflict, Some((command_id, replay_seq))))
    }
}

fn decide(admission: &Admission, method: &str, params: &Value) -> Ack {
    let refused = |code| Ack::Refused(Refusal::new(code, "turn"));
    let phase = admission.state["phase"].as_str();
    match phase {
        Some("held" | "reconciling") => return refused("work_held"),
        Some("accepted" | "running" | "paused") => {}
        _ => return refused("not_eligible"),
    }
    if method == "turn/start" {
        if phase == Some("paused") {
            return refused("binding_paused");
        }
        match admission.capability_digest.as_deref() {
            None => return refused("capability_missing"),
            Some(digest)
                if admission.state["capabilities"]["status"] != "ready"
                    || admission.state["capabilities"]["capabilities_sha256"] != digest
                    || params["capabilities_sha256"] != digest =>
            {
                return refused("capability_mismatch");
            }
            _ => {}
        }
        if admission.state.get("active_turn_id").is_some() {
            return refused("not_eligible");
        }
    }
    let action = params["action"].as_str();
    if (method == "turn/interrupt" || action == Some("steer"))
        && admission.state["active_turn_id"] != params["turn_id"]
    {
        return refused("not_eligible");
    }
    let mut result =
        json!({"method":method,"run_id":admission.identity["run_id"],"disposition":"accepted"});
    if method == "turn/steer" {
        result["action"] = params["action"].clone();
    } else {
        result["turn_id"] = params["turn_id"].clone();
    }
    Ack::Accepted(result)
}

fn sealed(admission: &Admission) -> Result<Value, StoreError> {
    let bytes = admission.receipt.as_ref().ok_or(StoreError)?;
    let receipt = parse_unique(bytes).ok_or(StoreError)?;
    let state = &admission.state;
    if state["phase"] != "terminal"
        || state["identity"] != admission.identity
        || state["return"]["owner"] != "kos"
        || !valid_receipt(&receipt)
        || receipt["identity"] != state["identity"]
        || receipt["profile_sha256"] != state["profile_sha256"]
        || receipt["outcome"] != state["outcome"]
        || receipt["through_seq"] != state["terminal_seq"]
        || receipt["through_seq"] != state["receipt"]["through_seq"]
        || state["receipt"]["receipt_sha256"] != digest(bytes)
        || canonical(&receipt)? != *bytes
    {
        return Err(StoreError);
    }
    Ok(receipt)
}

/// Emit the terminal notification from the owned journal and its verified seal.
pub fn terminal_notification(
    admission: &Admission,
    writer: &Writer,
    terminal: &IntegratedTerminal,
) -> Result<Vec<u8>, StoreError> {
    sealed(admission)?;
    if writer.identity() != &admission.identity
        || admission.receipt.as_ref() != Some(&terminal.receipt.canonical_json)
    {
        return Err(StoreError);
    }
    let bytes = terminal
        .encode_notification(writer, &admission.state)
        .map_err(|_| StoreError)?;
    if bytes.len() >= MAX_FRAME {
        return Err(StoreError);
    }
    Ok(bytes)
}

/// Emit a committed lifecycle observation from the currently owned run.
pub fn lifecycle_notification(
    admission: &Admission,
    method: &str,
    params: Value,
    filter: &ExclusionFilter,
) -> Result<Vec<u8>, StoreError> {
    let state = &admission.state;
    let sequence = params["seq"].as_u64().ok_or(StoreError)?;
    let last = state["last_seq"].as_u64().ok_or(StoreError)?;
    if !matches!(method, "turn/started" | "item/started" | "item/completed")
        || admission.identity["mode"] != "kos-integrated"
        || state["identity"] != admission.identity
        || state["return"]["owner"] != "kos"
        || params["run_id"] != admission.identity["run_id"]
        || params["binding_generation"] != admission.identity["binding_generation"]
        || params["turn_id"] != state["active_turn_id"]
        || sequence > last
    {
        return Err(StoreError);
    }
    encode(
        &json!({"jsonrpc":"2.0","method":method,"params":params}),
        filter,
    )
}
