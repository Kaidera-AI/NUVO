// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod authority;
mod projection;
mod stage;
mod turn;

use std::{
    fs::File,
    io::{self, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
};

use nuvo_cli::rpc::{self, Ack, Admission, Backend, Record, Refusal, Stage, StoreError};
use nuvo_engine::{NativeEngine, utc_now};
use nuvo_guard::WorkspaceGuard;
#[cfg(feature = "engine-fixture")]
use nuvo_journal::read_run_records;
use nuvo_journal::{JournalError, Writer, read_receipt_evidence};
use nuvo_provider::{ModelResponse, Provider, Refusal as ProviderRefusal};
use nuvo_receipt::verify_sealed_prefix;
use nuvo_secrets::{ExclusionFilter, Sink};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{RunError, Selection};
pub(crate) use authority::Channel;
#[cfg(feature = "engine-fixture")]
use authority::StoppedSettlement;
use authority::{Binding, Observation, missing};

type SharedChannel = Arc<Mutex<Channel>>;

pub(super) struct ProfileBinding {
    pub sha256: String,
    pub read_set: Vec<String>,
    pub slot: String,
    pub credential_ref: &'static str,
    pub skill: Value,
    pub chosen_model: Value,
}

impl ProfileBinding {
    fn admits(&self, binding: &Binding, filter: &ExclusionFilter) -> bool {
        let scope = &binding.scope;
        let effective = &binding.effective;
        let identity = &binding.identity;
        let mut read_set = scope["read_set"].as_array().cloned().unwrap_or_default();
        read_set.sort_by_cached_key(Value::to_string);
        let scope_digest = rpc::scope_digest(scope).ok();
        identity["mode"] == "kos-integrated"
            && identity["worker"]
                .as_str()
                .and_then(|worker| worker.rsplit_once('@'))
                .is_some_and(|(_, project)| identity["project_id"] == project)
            && identity["worker"] == binding.claim["claimant"]
            && binding.build["version"] == env!("CARGO_PKG_VERSION")
            && scope["profile_sha256"] == self.sha256
            && scope["provider_slot"] == self.slot
            && scope["provider_credential_ref"] == self.credential_ref
            && scope["write_set"].as_array().is_some_and(Vec::is_empty)
            && read_set
                == self
                    .read_set
                    .iter()
                    .map(|path| json!(path))
                    .collect::<Vec<_>>()
            && effective["profile_sha256"] == self.sha256
            && scope_digest
                .as_deref()
                .is_some_and(|digest| effective["scope_sha256"] == digest)
            && effective["skill_digests"] == json!([self.skill])
            && binding.input_sha256.len() == 64
            && binding
                .input_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            && [
                &binding.identity,
                &binding.claim,
                scope,
                effective,
                &binding.build,
            ]
            .into_iter()
            .all(|value| filter.check_value(Sink::Rpc, value).is_ok())
    }
}

struct Job {
    writer: Writer,
    binding: Binding,
    record: Record,
    payload: Value,
}

struct Integrated<'a> {
    root: &'a File,
    filter: &'a ExclusionFilter,
    profile: ProfileBinding,
    channel: SharedChannel,
    binding: Option<Binding>,
    launch_capability: Option<String>,
    start_check: Option<Value>,
    writer: Option<Writer>,
    read_events: Vec<Value>,
    pending: Option<Job>,
    running: bool,
    jobs: SyncSender<Job>,
    finished: Receiver<Writer>,
}

pub(super) fn serve<P>(
    provider: P,
    guard: WorkspaceGuard,
    root: File,
    filter: ExclusionFilter,
    selection: Selection<'_>,
    profile: ProfileBinding,
    channel: Channel,
) -> Result<u8, RunError>
where
    P: Provider<Response = ModelResponse, Error = ProviderRefusal> + Send,
{
    let channel = Arc::new(Mutex::new(channel));
    let connected = AtomicBool::new(true);
    let (jobs, work) = mpsc::sync_channel::<Job>(1);
    let (done, finished) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        let worker_channel = Arc::clone(&channel);
        let connected = &connected;
        let worker = scope.spawn(move || {
            let mut engine = NativeEngine::new(provider, guard);
            if let Ok(job) = work.recv() {
                let writer = turn::run(&mut engine, job, selection, worker_channel, connected);
                let _ = done.send(writer);
            }
        });
        let mut backend = Integrated {
            root: &root,
            filter: &filter,
            profile,
            channel,
            binding: None,
            launch_capability: None,
            start_check: None,
            writer: None,
            read_events: Vec::new(),
            pending: None,
            running: false,
            jobs,
            finished,
        };
        let served = rpc::serve(
            &mut backend,
            &filter,
            io::stdin().lock(),
            FrameOutput::default(),
        );
        connected.store(false, Ordering::Release);
        drop(backend);
        worker.join().map_err(|_| RunError::Execution)?;
        served.map(|()| 0).map_err(|_| RunError::Execution)
    })
}

fn held() -> Refusal {
    Refusal::new("work_held", "turn")
}

fn scope_mismatch() -> Refusal {
    Refusal::new("scope_mismatch", "admission")
}

impl Integrated<'_> {
    fn refresh(&self, phase: &str) -> Result<Observation, Refusal> {
        let observed = self.channel.lock().map_err(|_| missing())?.observe(phase)?;
        if !self.profile.admits(&observed.binding, self.filter) {
            return Err(scope_mismatch());
        }
        Ok(observed)
    }

    fn read_terminal(
        &mut self,
        observed: &Observation,
        export_receipt: bool,
    ) -> Result<Option<Admission>, Refusal> {
        let binding = &observed.binding;
        let (events, receipt) = match read_receipt_evidence(
            self.root.try_clone().map_err(|_| held())?,
            &binding.identity,
            self.filter,
        ) {
            Ok(evidence) => evidence,
            Err(JournalError::Io(io::ErrorKind::NotFound) | JournalError::ReceiptConflict)
                if observed.receipt_ref.is_none() =>
            {
                return Ok(None);
            }
            Err(_) => return Err(held()),
        };
        if events
            .iter()
            .any(|event| matches!(event["event"].as_str(), Some("return_intent" | "returned")))
        {
            return Err(held());
        }
        let seal = verify_sealed_prefix(&events, &receipt, self.filter).map_err(|_| held())?;
        if export_receipt {
            let grant = observed.receipt_ref.as_ref().ok_or_else(missing)?;
            let reference =
                json!({"receipt_sha256":seal.digest_hex(),"through_seq":seal.through_seq()});
            if grant != &reference {
                return Err(scope_mismatch());
            }
        }
        let admission = projection::admission(binding, &events, export_receipt.then_some(receipt))
            .map_err(|_| held())?;
        self.read_events = events;
        Ok(Some(admission))
    }

    #[cfg(feature = "engine-fixture")]
    fn settle_stopped(
        &mut self,
        binding: &Binding,
        grant: &StoppedSettlement,
    ) -> Result<(), Refusal> {
        if grant.settlement.served_model["wire"] != self.profile.chosen_model["wire"]
            || grant.settlement.served_model["provider"] != self.profile.chosen_model["provider"]
        {
            return Err(scope_mismatch());
        }
        let data = json!({
            "turn_id":grant.turn_id,"model_call_id":grant.model_call_id,"outcome":"completed",
            "elapsed_ms":grant.settlement.elapsed_ms,"served_model":grant.settlement.served_model,
            "usage":grant.settlement.usage
        });
        let snapshot = read_run_records(
            self.root.try_clone().map_err(|_| held())?,
            &binding.identity,
            self.filter,
        )
        .map_err(|_| held())?;
        check_settlement_scope(&snapshot, grant)?;
        if already_settled(&snapshot, &data)?
            && snapshot
                .iter()
                .any(|event| event["event"] == "receipt_sealed")
        {
            return Ok(());
        }
        self.ensure_writer(binding)?;
        let renewed = self.refresh("settle_stopped")?;
        if renewed.binding != *binding || renewed.settle_stopped.as_ref() != Some(grant) {
            return Err(missing());
        }
        let writer = self.writable().map_err(|_| held())?;
        check_settlement_scope(writer.events(), grant)?;
        if !already_settled(writer.events(), &data)? {
            if writer
                .events()
                .iter()
                .any(|event| event["event"] == "run_terminal")
            {
                return Err(held());
            }
            append(writer, "nuvo", "model_settled", data).map_err(|_| held())?;
        }
        nuvo_engine::recover_stopped_integrated(writer).map_err(|_| held())
    }

    fn ensure_writer(&mut self, binding: &Binding) -> Result<(), Refusal> {
        if self.writer.is_some() {
            return Ok(());
        }
        let mut writer = Writer::acquire_at(
            self.root.try_clone().map_err(|_| held())?,
            binding.identity.clone(),
            &utc_now().map_err(|_| held())?,
            self.filter.clone(),
        )
        .map_err(|_| held())?;
        let existing = |kind: &str| writer.events().iter().any(|event| event["event"] == kind);
        let accepted = existing("accepted");
        let claimed = existing("claimed");
        let started = existing("turn_started");
        let terminal = existing("run_terminal");
        let has_held = existing("run_status_changed");
        if !accepted {
            if claimed || started {
                return Err(held());
            }
            append(
                &mut writer,
                "nuvo",
                "accepted",
                json!({"source":"kos","profile_sha256":binding.scope["profile_sha256"]}),
            )
            .map_err(|_| held())?;
        }
        if !claimed {
            if started {
                return Err(held());
            }
            append(&mut writer, "kos", "claimed", binding.claim.clone()).map_err(|_| held())?;
        }
        projection::admission(binding, writer.events(), None).map_err(|_| held())?;
        // An observed start cannot be executed twice. A run with an external
        // dispatch may have completed remotely and needs reconciliation.
        if started && !terminal && !has_held {
            park(&mut writer).map_err(|_| held())?;
        }
        self.writer = Some(writer);
        Ok(())
    }

    fn events(&self) -> &[Value] {
        if !self.read_events.is_empty() {
            &self.read_events
        } else {
            self.writer.as_ref().map(Writer::events).unwrap_or_default()
        }
    }

    fn writable(&mut self) -> Result<&mut Writer, StoreError> {
        self.writer.as_mut().ok_or(StoreError)
    }

    fn start_capabilities(&self, params: &Value) -> Option<Value> {
        let current = self.launch_capability.as_deref()?;
        let requested = params["capabilities_sha256"].as_str()?;
        let events = self.events();
        let decision = |digest: &str| {
            events.iter().find(|event| {
                event["event"] == "capabilities_negotiated"
                    && event["data"]["result"]["status"] == "ready"
                    && event["data"]["result"]["capabilities_sha256"] == digest
            })
        };
        let current = decision(current)?;
        if current["data"]["result"]["capabilities_sha256"] == requested {
            return Some(current["data"]["result"].clone());
        }
        // Only an existing command may retain its original decision after a
        // fresh launch has revalidated the same build and requirements.
        let recorded = events.iter().find(|event| {
            event["event"] == "rpc_command_recorded"
                && event["data"]["command"]["method"] == "turn/start"
                && event["data"]["command"]["command_id"] == params["command_id"]
        })?;
        let original = decision(requested)?;
        if original["seq"].as_u64()? >= recorded["seq"].as_u64()? {
            return None;
        }
        let original_proof = events.iter().any(|event| {
            event["data"]["command"] == recorded["data"]["command"]
                && (event["event"] == "rpc_start_validated"
                    && event["data"]["capabilities_sha256"] == requested
                    || event["event"] == "rpc_command_acknowledged"
                        && event["data"]["disposition"] == "accepted")
        });
        if !original_proof {
            return None;
        }
        let equivalent = ["required", "expected_build"]
            .iter()
            .all(|field| original["data"][*field] == current["data"][*field])
            && ["effective", "build", "selected_protocol"]
                .iter()
                .all(|field| {
                    original["data"]["result"][*field] == current["data"]["result"][*field]
                });
        equivalent.then(|| original["data"]["result"].clone())
    }

    fn reuse_worker(&mut self) {
        if let Ok(writer) = self.finished.try_recv() {
            self.writer = Some(writer);
            self.running = false;
        }
    }
}

impl Backend for Integrated<'_> {
    fn observe(&mut self) -> Result<Admission, Refusal> {
        Err(missing())
    }

    fn observe_for(&mut self, method: &str, params: &Value) -> Result<Admission, Refusal> {
        let thread_start = method == "thread/start";
        let resume = thread_start && params["operation"] == "resume";
        let observed = self.refresh(if resume { "resume" } else { "observe" })?;
        let binding = &observed.binding;
        let identity = &binding.identity;
        if method == "turn/steer" {
            return Err(Refusal::new("not_eligible", "turn"));
        }
        let incoming_generation = if thread_start {
            &params["identity"]["binding_generation"]
        } else {
            &params["binding_generation"]
        };
        if incoming_generation != &identity["binding_generation"] {
            return Err(Refusal::new("stale_binding", "admission"));
        }
        if (thread_start
            && (params["identity"] != *identity
                || params["claim"] != binding.claim
                || !rpc::matching_scope(&params["scope"], &binding.scope)))
            || (!thread_start && params["run_id"] != identity["run_id"])
        {
            return Err(scope_mismatch());
        }
        if resume && let Some(settlement) = &observed.settle_stopped {
            #[cfg(not(feature = "engine-fixture"))]
            {
                // An issuer attestation cannot establish the provider outcome.
                let _ = settlement;
                return Err(Refusal::new("settlement_evidence_missing", "recovery"));
            }
            #[cfg(feature = "engine-fixture")]
            {
                self.reuse_worker();
                if self.running || self.pending.is_some() {
                    return Err(held());
                }
                self.settle_stopped(binding, settlement)?;
                // Receipt export requires a separate exact read grant.
                return Err(held());
            }
        }
        if (resume && !observed.read_seal) || (!resume && !observed.start) {
            return Err(missing());
        }
        self.reuse_worker();
        self.binding = Some(binding.clone());
        self.read_events.clear();
        if resume || !thread_start {
            if let Some(terminal) = self.read_terminal(&observed, resume)? {
                return Ok(terminal);
            }
            if !observed.start {
                return Err(held());
            }
        }
        if self.running || self.pending.is_some() {
            return Err(held());
        }
        self.ensure_writer(binding)?;
        if self
            .events()
            .iter()
            .any(|event| event["event"] == "run_stopped")
        {
            return Err(held());
        }
        let mut admission =
            projection::admission(binding, self.events(), None).map_err(|_| held())?;
        if matches!(
            admission.state["phase"].as_str(),
            Some("terminal" | "sealing")
        ) {
            return Err(held());
        }
        if method == "turn/start"
            && self
                .lookup(params["command_id"].as_str().ok_or_else(missing)?)
                .map_err(|_| held())?
                .is_none()
            && (params["input"]
                .as_str()
                .is_none_or(|input| rpc::digest(input.as_bytes()) != binding.input_sha256)
                || params["skills"] != json!([self.profile.skill["slug"]])
                || params["chosen_model"] != self.profile.chosen_model)
        {
            return Err(Refusal::new("invalid_input", "turn"));
        }
        if method == "turn/start" {
            let capabilities = self.start_capabilities(params);
            admission.capability_digest = capabilities
                .as_ref()
                .and_then(|result| result["capabilities_sha256"].as_str())
                .map(str::to_owned)
                .or_else(|| self.launch_capability.clone());
            self.start_check = capabilities
                .as_ref()
                .map(|result| result["capabilities_sha256"].clone());
            if let Some(capabilities) = capabilities {
                admission.state["capabilities"] = capabilities;
            }
        }
        Ok(admission)
    }

    fn defer_start_ack(&self) -> bool {
        self.launch_capability.is_none()
    }

    fn capability_launch(&self) -> Option<&str> {
        self.binding
            .as_ref()
            .map(|binding| binding.launch_id.as_str())
    }

    fn lookup(&mut self, id: &str) -> Result<Option<Record>, StoreError> {
        let binding = self.binding.as_ref().ok_or(StoreError)?;
        projection::lookup(binding, self.events(), id)
    }

    fn stage(&mut self, _kind: &'static str, payload: &Value) -> Result<String, StoreError> {
        stage::store(self.writable()?, payload)
    }

    fn check_stage(&mut self, reference: &Stage, payload: &Value) -> Result<bool, StoreError> {
        Ok(stage::load(self.writable()?, reference).is_ok_and(|staged| &staged == payload))
    }

    fn append(&mut self, kind: &'static str, data: Value) -> Result<u64, StoreError> {
        append(self.writable()?, "nuvo", kind, data)
    }

    fn record(&mut self, record: Record) -> Result<(), StoreError> {
        self.append("rpc_command_recorded", record.event())
            .map(|_| ())
    }

    fn acknowledge(&mut self, command: &Value, ack: &Ack) -> Result<u64, StoreError> {
        if command["method"] == "turn/start" && matches!(ack, Ack::Accepted(_)) {
            let capabilities = self.start_check.clone().ok_or(StoreError)?;
            if !self.events().iter().any(|event| {
                event["event"] == "rpc_start_validated"
                    && event["data"]["command"] == *command
                    && event["data"]["capabilities_sha256"] == capabilities
            }) {
                self.append(
                    "rpc_start_validated",
                    json!({
                        "command":command,"capabilities_sha256":capabilities
                    }),
                )?;
            }
            if !self
                .refresh("acknowledge_start")
                .is_ok_and(|authority| authority.start)
            {
                return Err(StoreError);
            }
        }
        self.append("rpc_command_acknowledged", ack.event(command))
    }

    fn apply(&mut self, record: &Record, params: &Value, result: &Value) -> Result<(), StoreError> {
        if record.command["method"] == "thread/start" {
            disposition(self.writable()?, record, None)?;
            self.launch_capability = result["capabilities"]["capabilities_sha256"]
                .as_str()
                .filter(|_| result["capabilities"]["status"] == "ready")
                .map(str::to_owned);
            return Ok(());
        }
        let observed = self.refresh("apply_start");
        if !observed.as_ref().is_ok_and(|authority| authority.start) {
            let writer = self.writable()?;
            park(writer)?;
            return disposition(writer, record, Some("authority_missing"));
        }
        let binding = observed.map_err(|_| StoreError)?.binding;
        let current = self.start_capabilities(params);
        let writer = self.writable()?;
        if writer.events().iter().any(|event| {
            event["event"] == "turn_started"
                || (event["event"] == "run_status_changed" && event["data"]["phase"] == "held")
        }) {
            return disposition(writer, record, Some("work_held"));
        }
        let payload = stage::load(writer, record.pending.as_ref().ok_or(StoreError)?)?;
        if payload["params"]["input_sha256"] != binding.input_sha256 {
            return Err(StoreError);
        }
        if !current.is_some_and(|decision| {
            decision["capabilities_sha256"] == payload["params"]["capabilities_sha256"]
        }) {
            return disposition(writer, record, Some("capability_mismatch"));
        }
        let writer = self.writer.take().ok_or(StoreError)?;
        self.pending = Some(Job {
            writer,
            binding,
            record: record.clone(),
            payload,
        });
        Ok(())
    }

    fn recover_pending(
        &mut self,
        record: &Record,
        params: &Value,
        result: &Value,
    ) -> Result<(), StoreError> {
        if record.command["method"] == "turn/start" && self.start_capabilities(params).is_some() {
            self.apply(record, params, result)?;
        }
        Ok(())
    }

    fn replay_id(&mut self) -> Result<String, StoreError> {
        Ok(Uuid::now_v7().to_string())
    }

    fn interrupt(&mut self, params: &Value) -> Option<Result<u64, Refusal>> {
        Some((|| {
            let observed = self.refresh("interrupt")?;
            if (!observed.start && !observed.may_read_stop)
                || params["run_id"] != observed.binding.identity["run_id"]
            {
                return Err(missing());
            }
            self.reuse_worker();
            crate::control::interrupt_kos(
                self.root,
                params,
                &observed.binding.identity,
                self.filter,
                observed.start,
                self.writer.as_mut(),
            )
        })())
    }

    fn after_reply(&mut self) -> io::Result<()> {
        if let Some(job) = self.pending.take() {
            self.jobs.send(job).map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.running = true;
        }
        Ok(())
    }
}

#[cfg(feature = "engine-fixture")]
fn check_settlement_scope(events: &[Value], grant: &StoppedSettlement) -> Result<(), Refusal> {
    let mut stops = events
        .iter()
        .filter(|event| event["event"] == "run_stopped");
    let stop = stops.next().ok_or_else(scope_mismatch)?;
    if stops.next().is_some()
        || stop["seq"] != grant.stop_seq
        || stop["data"]["turn_id"] != grant.turn_id
        || stop["data"]["command_sha256"] != grant.command_sha256
    {
        return Err(scope_mismatch());
    }
    let count = events
        .iter()
        .filter(|event| {
            event["event"] == "model_dispatch_intent"
                && event["data"]["turn_id"] == grant.turn_id
                && event["data"]["model_call_id"] == grant.model_call_id
                && event["seq"]
                    .as_u64()
                    .is_some_and(|seq| seq < grant.stop_seq)
        })
        .count();
    if count != 1 {
        return Err(scope_mismatch());
    }
    Ok(())
}

#[cfg(feature = "engine-fixture")]
fn already_settled(events: &[Value], data: &Value) -> Result<bool, Refusal> {
    let mut settled = events.iter().filter(|event| {
        event["event"] == "model_settled"
            && event["data"]["turn_id"] == data["turn_id"]
            && event["data"]["model_call_id"] == data["model_call_id"]
    });
    let Some(existing) = settled.next() else {
        return Ok(false);
    };
    if settled.next().is_some() || &existing["data"] != data {
        return Err(scope_mismatch());
    }
    Ok(true)
}

fn append(writer: &mut Writer, actor: &str, kind: &str, data: Value) -> Result<u64, StoreError> {
    writer
        .append_fact(actor, kind, &utc_now().map_err(|_| StoreError)?, data)
        .map_err(|_| StoreError)
}

fn park(writer: &mut Writer) -> Result<(), StoreError> {
    append(
        writer,
        "nuvo",
        "run_status_changed",
        json!({"phase":"held","reason":{"code":"work_held","stage":"recovery"}}),
    )
    .map(|_| ())
}

fn disposition(
    writer: &mut Writer,
    record: &Record,
    refusal: Option<&str>,
) -> Result<(), StoreError> {
    let mut data = json!({"command":record.command,"disposition":"applied"});
    if let Some(code) = refusal {
        data["disposition"] = json!("refused");
        data["refusal"] = json!({"code":code,"stage":"turn"});
    } else if let Some(turn) = record.command.get("turn_id") {
        data["applied_turn_id"] = turn.clone();
    }
    append(writer, "nuvo", "rpc_command_disposition", data).map(|_| ())
}

#[derive(Default)]
struct FrameOutput(Vec<u8>);

impl Write for FrameOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut stdout = io::stdout().lock();
        stdout.write_all(&self.0)?;
        self.0.clear();
        stdout.flush()
    }
}

fn emit(bytes: &[u8]) -> io::Result<()> {
    let mut output = FrameOutput::default();
    output.write_all(bytes)?;
    output.write_all(b"\n")?;
    output.flush()
}
