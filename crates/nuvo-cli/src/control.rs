// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Owner-only control mailbox for the active journal writer.

use std::{
    cell::OnceCell,
    fs::{File, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::MetadataExt,
    thread,
    time::{Duration, Instant},
};

use nuvo_cli::rpc::{self, Refusal};
use nuvo_cortex::MutationGate;
use nuvo_engine::{EngineError, RunStop, StopReason, StopRequest};
use nuvo_journal::{JournalError, Writer, parse_unique, read_run_records, read_synced_run_records};
use nuvo_secrets::ExclusionFilter;
use rustix::{
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const FLAGS: OFlags = OFlags::CLOEXEC
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);
const PRIVATE: Mode = Mode::RUSR.union(Mode::WUSR);
const STATE: &str = "turn-control.json";
const LOCK: &str = "turn-control.lock";
const ACTIVE: &str = "turn-control.active";
const LIMIT: u64 = 8192;

#[derive(Default)]
pub struct ActiveTurn(OnceCell<OpenTurn>);

/// The same mailbox lock also serializes direct Cortex POST admission. Reads
/// and post-commit confirmation stay outside the lock.
pub(crate) struct CortexMutation {
    binding: Option<(File, Value)>,
    turn: &'static str,
    active: bool,
}

impl CortexMutation {
    pub(crate) fn new(writer: Option<&Writer>, turn: &'static str, active: bool) -> Self {
        let binding = writer
            .and_then(|writer| Some((writer.run_directory().ok()?, writer.identity().clone())));
        Self {
            binding,
            turn,
            active,
        }
    }
}

impl MutationGate for CortexMutation {
    type Permit = File;

    fn acquire(&self) -> Option<File> {
        let (directory, identity) = self.binding.as_ref()?;
        let permit = lock(directory).ok()?;
        let state = load(directory).ok()?;
        (state.identity == *identity
            && state.turn == self.turn
            && state.active == self.active
            && state.request.is_none()
            && state.ack.is_none())
        .then_some(permit)
    }
}

impl ActiveTurn {
    /// Reopen a direct stop mailbox before a turn has started, preserving any
    /// pending revoke across the writer change. The caller holds the journal lease.
    pub(crate) fn reopen_before_start(writer: &Writer, turn: &str) -> Result<Self, EngineError> {
        let control = Self::default();
        let dir = writer.run_directory()?;
        let state_present = match fs::statat(&dir, STATE, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => true,
            Err(Errno::NOENT) => false,
            Err(error) => return Err(authority(error)),
        };
        if !state_present {
            control.start(writer, turn)?;
            return Ok(control);
        }
        let _lock = lock(&dir).map_err(authority)?;
        let state = load(&dir).map_err(authority)?;
        if !state.active || state.identity != *writer.identity() || state.turn != turn {
            return Err(EngineError::Authority);
        }
        let active = file(&dir, ACTIVE, OFlags::RDWR).map_err(authority)?;
        active.try_lock().map_err(|_| EngineError::Authority)?;
        control
            .0
            .set(OpenTurn {
                directory: dir,
                _active: active,
            })
            .map_err(|_| EngineError::Authority)?;
        Ok(control)
    }
}

struct OpenTurn {
    directory: File,
    _active: File,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    identity: Value,
    turn: String,
    active: bool,
    request: Option<Request>,
    ack: Option<u64>,
}

#[derive(Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Request {
    reason: String,
    command_sha256: Option<String>,
}

fn unavailable() -> io::Error {
    io::Error::other("turn control unavailable")
}

fn file(dir: &File, name: &str, flags: OFlags) -> io::Result<File> {
    let handle = File::from(fs::openat(dir, name, flags | FLAGS, PRIVATE)?);
    let meta = handle.metadata()?;
    if !meta.is_file()
        || meta.uid() != geteuid().as_raw()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
    {
        return Err(unavailable());
    }
    Ok(handle)
}

fn lock(dir: &File) -> io::Result<File> {
    let lock = file(dir, LOCK, OFlags::RDWR)?;
    lock.lock()?;
    Ok(lock)
}

fn load(dir: &File) -> io::Result<State> {
    let mut bytes = Vec::new();
    file(dir, STATE, OFlags::RDONLY)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(unavailable());
    }
    serde_json::from_value(parse_unique(&bytes).ok_or_else(unavailable)?).map_err(|_| unavailable())
}

fn store(dir: &File, state: &State) -> io::Result<()> {
    let name = Uuid::now_v7().to_string();
    let bytes = serde_json::to_vec(state).map_err(|_| unavailable())?;
    let mut pending = file(dir, &name, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL)?;
    let result = (|| {
        pending.write_all(&bytes)?;
        pending.sync_all()?;
        fs::renameat(dir, name.as_str(), dir, STATE)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::unlinkat(dir, name.as_str(), AtFlags::empty());
    }
    result
}

fn reason(value: &str) -> Option<StopReason> {
    match value {
        "operator" => Some(StopReason::Operator),
        "security_revoke" => Some(StopReason::SecurityRevoke),
        _ => None,
    }
}

fn authority(error: impl Into<io::Error>) -> EngineError {
    EngineError::Journal(error.into().into())
}

impl RunStop for ActiveTurn {
    fn start(&self, writer: &Writer, turn: &str) -> Result<(), EngineError> {
        if let Some(open) = self.0.get() {
            let state = load(&open.directory).map_err(authority)?;
            if state.active && state.identity == *writer.identity() && state.turn == turn {
                return Ok(());
            }
            return Err(EngineError::Authority);
        }
        let dir = writer.run_directory()?;
        file(&dir, LOCK, OFlags::RDWR | OFlags::CREATE).map_err(authority)?;
        let _lock = lock(&dir).map_err(authority)?;
        match fs::statat(&dir, STATE, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => {}
            _ => return Err(EngineError::ExistingRun),
        }
        let active =
            file(&dir, ACTIVE, OFlags::RDWR | OFlags::CREATE | OFlags::EXCL).map_err(authority)?;
        active.lock().map_err(authority)?;
        store(
            &dir,
            &State {
                identity: writer.identity().clone(),
                turn: turn.to_owned(),
                active: true,
                request: None,
                ack: None,
            },
        )
        .map_err(authority)?;
        self.0
            .set(OpenTurn {
                directory: dir,
                _active: active,
            })
            .map_err(|_| EngineError::Authority)
    }

    fn allows_dispatch(&self) -> bool {
        self.0
            .get()
            .and_then(|turn| load(&turn.directory).ok())
            .is_some_and(|state| state.active && state.request.is_none())
    }

    fn take_pending(&self, writer: &Writer) -> Result<Option<StopRequest>, EngineError> {
        self.close(writer, true)
    }

    fn finish(&self, writer: &Writer) -> Result<Option<StopRequest>, EngineError> {
        self.close(writer, false)
    }

    fn acknowledge(&self, sequence: u64) -> Result<(), EngineError> {
        let dir = &self.0.get().ok_or(EngineError::Authority)?.directory;
        let _lock = lock(dir).map_err(authority)?;
        let mut state = load(dir).map_err(authority)?;
        if state.active || state.ack.is_some() {
            return Err(EngineError::Authority);
        }
        if state
            .request
            .as_ref()
            .ok_or(EngineError::Authority)?
            .command_sha256
            .is_some()
        {
            // The sequence identifies the durable stop fact, never just the
            // mailbox write or a provider's transport acknowledgement.
            state.ack = Some(sequence);
            store(dir, &state).map_err(authority)?;
        }
        Ok(())
    }
}

impl ActiveTurn {
    fn close(
        &self,
        writer: &Writer,
        only_pending: bool,
    ) -> Result<Option<StopRequest>, EngineError> {
        let dir = &self.0.get().ok_or(EngineError::Authority)?.directory;
        let _lock = lock(dir).map_err(authority)?;
        let mut state = load(dir).map_err(authority)?;
        if !state.active || state.identity != *writer.identity() {
            return Err(EngineError::Authority);
        }
        if only_pending && state.request.is_none() {
            return Ok(None);
        }
        state.active = false;
        let request = if let Some(request) = &state.request {
            Some(StopRequest {
                reason: reason(&request.reason).ok_or(EngineError::Authority)?,
                command_sha256: request.command_sha256.clone(),
            })
        } else {
            None
        };
        store(dir, &state).map_err(authority)?;
        Ok(request)
    }
}

fn directory(root: &File, run: &str) -> io::Result<File> {
    if !rpc::contract_id(run) {
        return Err(unavailable());
    }
    let dir = File::from(fs::openat(
        root,
        format!("run-{run}").as_str(),
        FLAGS | OFlags::RDONLY | OFlags::DIRECTORY,
        Mode::empty(),
    )?);
    let info = dir.metadata()?;
    if info.uid() != geteuid().as_raw() || info.mode() & 0o7777 != 0o700 {
        return Err(unavailable());
    }
    Ok(dir)
}

fn ensure_active(dir: &File, state: &State) -> Result<(), Refusal> {
    let lease = file(dir, ACTIVE, OFlags::RDWR).map_err(|_| missing())?;
    if !state.active || !matches!(lease.try_lock(), Err(TryLockError::WouldBlock)) {
        return Err(Refusal::new("not_eligible", "turn"));
    }
    Ok(())
}

fn missing() -> Refusal {
    Refusal::new("authority_missing", "admission")
}

pub fn stop(root: &File, run: &str, why: &str) -> Result<(), Refusal> {
    reason(why).ok_or_else(|| Refusal::new("invalid_input", "turn"))?;
    let dir = directory(root, run).map_err(|_| missing())?;
    let _lock = lock(&dir).map_err(|_| missing())?;
    let mut state = load(&dir).map_err(|_| missing())?;
    if state.identity["run_id"] != run {
        return Err(missing());
    }
    ensure_active(&dir, &state)?;
    match &state.request {
        Some(prior) if prior.reason == why => {}
        Some(_) => return Err(Refusal::new("command_conflict", "turn")),
        None => {
            state.request = Some(Request {
                reason: why.to_owned(),
                command_sha256: None,
            });
            store(&dir, &state).map_err(|_| missing())?;
        }
    }
    Ok(())
}

pub fn interrupt(root: &File, params: &Value) -> Result<u64, Refusal> {
    interrupt_owned(root, params, None)
}

pub(crate) fn interrupt_kos(
    root: &File,
    params: &Value,
    identity: &Value,
    filter: &ExclusionFilter,
    allow_new: bool,
    writer: Option<&mut Writer>,
) -> Result<u64, Refusal> {
    interrupt_owned(
        root,
        params,
        Some(KosInterrupt {
            identity,
            filter,
            allow_new,
            writer,
        }),
    )
}

struct KosInterrupt<'a> {
    identity: &'a Value,
    filter: &'a ExclusionFilter,
    allow_new: bool,
    writer: Option<&'a mut Writer>,
}

fn interrupt_owned(
    root: &File,
    params: &Value,
    mut kos: Option<KosInterrupt<'_>>,
) -> Result<u64, Refusal> {
    let run = params["run_id"].as_str().ok_or_else(missing)?;
    let dir = directory(root, run).map_err(|_| missing())?;
    let allow_new = kos.as_ref().is_none_or(|grant| grant.allow_new);
    let request = {
        let _lock = lock(&dir).map_err(|_| missing())?;
        let mut state = load(&dir).map_err(|_| missing())?;
        if !kos
            .as_ref()
            .map_or(state.identity["mode"] != "kos-integrated", |grant| {
                grant.identity == &state.identity
            })
        {
            return Err(missing());
        }
        if state.identity["run_id"] != run || state.turn != params["turn_id"] {
            return Err(Refusal::new("not_eligible", "turn"));
        }
        let generation = state.identity["binding_generation"].as_u64().unwrap_or(1);
        if params["binding_generation"].as_u64() != Some(generation) {
            return Err(Refusal::new("stale_binding", "admission"));
        }
        let request = Request {
            reason: params["reason"].as_str().unwrap_or("operator").to_owned(),
            command_sha256: Some(
                rpc::interrupt_digest(&state.identity, params).map_err(|_| missing())?,
            ),
        };
        match &state.request {
            Some(previous) if previous == &request => {}
            Some(_) => return Err(Refusal::new("command_conflict", "turn")),
            None if !allow_new => return Err(missing()),
            None => {
                ensure_active(&dir, &state)?;
                state.request = Some(request);
                store(&dir, &state).map_err(|_| missing())?;
            }
        };
        // Keep the matching request when polling after releasing the send lock.
        state.request.ok_or_else(missing)?
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let state = load(&dir).map_err(|_| missing())?;
        if state.request.as_ref() != Some(&request) {
            return Err(missing());
        }
        if let Some(grant) = kos.as_ref()
            && !allow_new
        {
            return read_committed_stop(root, &state, &request, grant);
        }
        if let Some(seq) = state.ack {
            return Ok(seq);
        }
        if let Some(grant) = kos.as_mut()
            && let Some(sequence) = recover_kos_stop(root, &dir, &state.turn, &request, grant)?
        {
            return Ok(sequence);
        }
        if Instant::now() >= deadline {
            return Err(Refusal::new("work_held", "turn"));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn read_committed_stop(
    root: &File,
    state: &State,
    request: &Request,
    grant: &KosInterrupt<'_>,
) -> Result<u64, Refusal> {
    let root = root.try_clone().map_err(|_| missing())?;
    // A saved ACK is written after the stop fact is synced. Without that
    // evidence, confirm durability while excluding concurrent journal writes.
    let records = if state.ack.is_some() {
        read_run_records(root, grant.identity, grant.filter)
    } else {
        read_synced_run_records(root, grant.identity, grant.filter)
    }
    .map_err(|error| match error {
        JournalError::LeaseUnavailable | JournalError::UncertainTail => {
            Refusal::new("work_held", "turn")
        }
        _ => missing(),
    })?;
    let mut stops = records
        .iter()
        .filter(|event| event["event"] == "run_stopped");
    let Some(stop) = stops.next() else {
        return Err(Refusal::new("work_held", "turn"));
    };
    let seq = stop["seq"].as_u64().ok_or_else(missing)?;
    if stops.next().is_some()
        || stop["data"] != stop_fact(&state.turn, request)
        || state.ack.is_some_and(|cached| cached != seq)
    {
        return Err(missing());
    }
    Ok(seq)
}

fn recover_kos_stop(
    root: &File,
    dir: &File,
    turn: &str,
    request: &Request,
    grant: &mut KosInterrupt<'_>,
) -> Result<Option<u64>, Refusal> {
    let now = nuvo_engine::utc_now().map_err(|_| missing())?;
    if let Some(writer) = grant.writer.as_deref_mut() {
        return recover_stop_under_lease(dir, turn, request, grant.identity, &now, writer)
            .map(Some);
    }
    let mut writer = match Writer::acquire_at(
        root.try_clone().map_err(|_| missing())?,
        grant.identity.clone(),
        &now,
        grant.filter.clone(),
    ) {
        Ok(writer) => writer,
        Err(JournalError::LeaseUnavailable) => return Ok(None),
        Err(_) => return Err(missing()),
    };
    recover_stop_under_lease(dir, turn, request, grant.identity, &now, &mut writer).map(Some)
}

fn stop_fact(turn: &str, request: &Request) -> Value {
    json!({"turn_id":turn,"reason":request.reason,"command_sha256":request.command_sha256})
}

fn recover_stop_under_lease(
    dir: &File,
    turn: &str,
    request: &Request,
    identity: &Value,
    now: &str,
    writer: &mut Writer,
) -> Result<u64, Refusal> {
    if writer.identity() != identity {
        return Err(missing());
    }
    let _lock = lock(dir).map_err(|_| missing())?;
    let mut state = load(dir).map_err(|_| missing())?;
    if state.identity != *identity
        || state.turn != turn
        || state.request.as_ref() != Some(request)
        || !writer
            .events()
            .iter()
            .any(|event| event["event"] == "turn_started" && event["data"]["turn_id"] == turn)
    {
        return Err(missing());
    }
    // The durable request belongs to the dead writer even if its mailbox
    // was still marked active. Never take it from a live control lease.
    if state.active {
        let active = file(dir, ACTIVE, OFlags::RDWR).map_err(|_| missing())?;
        active.try_lock().map_err(|_| missing())?;
        state.active = false;
        store(dir, &state).map_err(|_| missing())?;
    }
    let mut stops = writer
        .events()
        .iter()
        .filter(|event| event["event"] == "run_stopped");
    let existing = stops.next();
    if stops.next().is_some() {
        return Err(missing());
    }
    let data = stop_fact(turn, request);
    let sequence = match existing {
        Some(event) if event["data"] == data => event["seq"].as_u64().ok_or_else(missing)?,
        Some(_) => return Err(Refusal::new("command_conflict", "turn")),
        None => {
            if state.ack.is_some()
                || writer
                    .events()
                    .iter()
                    .any(|event| event["event"] == "run_terminal")
            {
                return Err(missing());
            }
            writer
                .append_fact("nuvo", "run_stopped", now, data)
                .map_err(|_| missing())?
        }
    };
    if let Some(ack) = state.ack {
        return (ack == sequence).then_some(ack).ok_or_else(missing);
    }
    state.ack = Some(sequence);
    store(dir, &state).map_err(|_| missing())?;
    Ok(sequence)
}
