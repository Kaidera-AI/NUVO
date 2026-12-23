// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::PathBuf,
    time::SystemTime,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nuvo_cortex::{
    Claim, CortexHttp, EvidenceArtifact, EvidenceLocation, MutationGate, ReceiptProof, Scope,
    ScopedCortex, ScopedRow,
};
use nuvo_engine::{NativeEngine, RunInput, RunOutcome, RunStop, utc_now};
use nuvo_guard::WorkspaceGuard;
use nuvo_journal::Writer;
use nuvo_loop::{
    DirectLoop, DirectRequest, LoopOutcome, PreparedClaim, PreparedReturn, RunDriver, RunMode,
    WorkLoop,
};
use nuvo_provider::{ModelResponse, Provider, Refusal};
use nuvo_receipt::{
    CommittedEvidence, PendingReturn, RecoveryError, SealedReceipt, reconcile_direct_return, seal,
};
use nuvo_secrets::{ExclusionFilter, Sink};
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{RunError, Selection, output, task_text};
use crate::control::{ActiveTurn, CortexMutation};

const TURN_ID: &str = "turn-1";
const TASK_ID: &str = "task-1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Admission {
    pub endpoint: String,
    pub project: String,
    pub role: String,
    pub worker: String,
    pub worker_id: String,
    pub admission_id: String,
    pub binding_generation: u64,
    pub expires_utc: String,
    pub exclusive_round: bool,
    pub token_file: PathBuf,
    pub act_tasks: BTreeMap<String, PathBuf>,
}

pub(super) struct Driver<'a, P> {
    engine: NativeEngine<P>,
    guard: WorkspaceGuard,
    root: File,
    admission: &'a Admission,
    filter: ExclusionFilter,
    selection: Selection<'a>,
    deadline: SystemTime,
    current: Option<(Writer, String, ActiveTurn)>,
    newline: bool,
}

impl<'a, P: Provider<Response = ModelResponse, Error = Refusal>> Driver<'a, P> {
    pub(super) fn new(
        provider: P,
        guard: WorkspaceGuard,
        root: File,
        admission: &'a Admission,
        filter: ExclusionFilter,
        selection: Selection<'a>,
        deadline: SystemTime,
    ) -> Self {
        Self {
            engine: NativeEngine::new(provider, guard.clone()),
            guard,
            root,
            admission,
            filter,
            selection,
            deadline,
            current: None,
            newline: false,
        }
    }

    fn identity(&self, row: &str, run_id: &str) -> Value {
        json!({
            "mode":"direct-cortex","run_id":run_id,"project_id":self.admission.project,
            "worker":self.admission.worker,"row_id":row,
            "admission_id":self.admission.admission_id,"binding_generation":self.admission.binding_generation,
        })
    }

    fn writer(&self, row: &str, run_id: &str) -> Result<Writer, RunError> {
        Writer::acquire_at(
            self.root.try_clone().map_err(|_| RunError::Held)?,
            self.identity(row, run_id),
            &now()?,
            self.filter.clone(),
        )
        .map_err(|_| RunError::Held)
    }

    fn profile(&self) -> Result<String, RunError> {
        self.selection.profile.map(hex).ok_or(RunError::Authority)
    }

    fn run_for(&self, row: &str) -> Result<Option<String>, RunError> {
        let name = format!("row-{row}.run");
        let file = match fs::openat(
            &self.root,
            name.as_str(),
            row_flags() | OFlags::RDONLY,
            Mode::empty(),
        ) {
            Ok(fd) => File::from(fd),
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(RunError::Held),
        };
        let metadata = file.metadata().map_err(|_| RunError::Held)?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(RunError::Held);
        }
        let mut run = String::new();
        file.take(37)
            .read_to_string(&mut run)
            .map_err(|_| RunError::Held)?;
        let id = Uuid::parse_str(&run).map_err(|_| RunError::Held)?;
        if id.get_version_num() != 7 || id.hyphenated().to_string() != run {
            return Err(RunError::Held);
        }
        Ok(Some(run))
    }

    fn reserve(&self, row: &str, run_id: &str) -> Result<(), RunError> {
        let name = format!("row-{row}.run");
        check_window(self.deadline)?;
        let fd = fs::openat(
            &self.root,
            name.as_str(),
            row_flags() | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| RunError::Held)?;
        let mut file = File::from(fd);
        file.write_all(run_id.as_bytes())
            .and_then(|()| file.sync_all())
            .and_then(|()| self.root.sync_all())
            .map_err(|_| RunError::Held)
    }

    fn recover(
        &mut self,
        row: &str,
        port: &mut impl RecoveryPort,
    ) -> Result<Option<(SealedReceipt, bool)>, RunError> {
        check_window(self.deadline)?;
        let Some(run) = self.run_for(row)? else {
            return Ok(None);
        };
        let writer = self.writer(row, &run)?;
        let receipt = self.recover_writer(row, run, writer, port)?;
        Ok(Some(receipt))
    }

    fn recover_writer(
        &mut self,
        row: &str,
        run: String,
        mut writer: Writer,
        port: &mut impl RecoveryPort,
    ) -> Result<(SealedReceipt, bool), RunError> {
        check_window(self.deadline)?;
        let accepted = unique_fact(&writer, "accepted")?.ok_or(RunError::Held)?;
        if !self.admission.exclusive_round
            || accepted["actor"] != "nuvo"
            || accepted["data"]["profile_sha256"] != self.profile()?
        {
            return Err(RunError::Held);
        }
        let claim = if writer
            .events()
            .iter()
            .any(|event| event["event"] == "turn_started")
        {
            let fact = unique_fact(&writer, "claimed")?.ok_or(RunError::Held)?;
            claim_for(row, run, &fact["data"])?
        } else {
            let (claim, recovered) = self.recover_before_start(row, run, writer, port)?;
            writer = recovered;
            claim
        };
        let recorded = unique_fact(&writer, "returned")?.is_some();
        if let (Some(claim_intent), Some(return_intent)) = (
            unique_fact(&writer, "claim_intent")?,
            unique_fact(&writer, "return_intent")?,
        ) && claim_intent["data"]["idempotency_key"] == return_intent["data"]["idempotency_key"]
        {
            return Err(RunError::Held);
        }
        let gate = CortexMutation::new(Some(&writer), TURN_ID, false);
        let receipt = reconcile_direct_return(
            &mut writer,
            &now()?,
            &|| SystemTime::now() < self.deadline,
            |intent| port.reconcile_return(&claim, intent, &gate),
        )
        .map_err(|_| RunError::Held)?;
        Ok((receipt, recorded))
    }

    fn recover_before_start(
        &mut self,
        row: &str,
        run: String,
        writer: Writer,
        port: &mut impl RecoveryPort,
    ) -> Result<(Claim, Writer), RunError> {
        if writer.events().iter().any(|event| {
            !matches!(
                event["event"].as_str(),
                Some("lease_acquired" | "accepted" | "input_recorded" | "claim_intent" | "claimed")
            )
        }) {
            return Err(RunError::Held);
        }
        let intent = unique_fact(&writer, "claim_intent")?.ok_or(RunError::Held)?;
        let (key, timestamp) = intent_fields(intent)?;
        let claim = claim_for(row, run, &intent["data"])?;
        let task = self.read_task(row)?;
        let input = unique_fact(&writer, "input_recorded")?.ok_or(RunError::Held)?;
        if input["actor"] != "nuvo"
            || input["data"] != task_fact(&task)
            || input["seq"].as_u64() >= intent["seq"].as_u64()
            || key == claim.run_id
        {
            return Err(RunError::Held);
        }
        let recorded_claim = unique_fact(&writer, "claimed")?;
        if recorded_claim.is_some_and(|event| {
            event["actor"] != "nuvo"
                || event["seq"].as_u64() <= intent["seq"].as_u64()
                || event["data"] != self.claim_fact(&claim)
        }) {
            return Err(RunError::Held);
        }
        let stop = ActiveTurn::reopen_before_start(&writer, TURN_ID).map_err(|_| RunError::Held)?;
        check_window(self.deadline)?;
        if !stop.allows_dispatch() {
            return Err(RunError::Held);
        }
        let gate = CortexMutation::new(Some(&writer), TURN_ID, true);
        port.recover_claim(
            &claim,
            recorded_claim.is_none().then_some(key),
            timestamp,
            &gate,
        )?;
        check_window(self.deadline)?;
        self.current = Some((writer, task, stop));
        self.execute_claimed(&claim)?;
        let (writer, _, _) = self.current.take().ok_or(RunError::Held)?;
        Ok((claim, writer))
    }

    fn read_task(&self, row: &str) -> Result<String, RunError> {
        let path = self
            .admission
            .act_tasks
            .get(row)
            .ok_or(RunError::Authority)?;
        let text = task_text(&self.guard, path)?;
        if text.trim().is_empty()
            || self
                .filter
                .check_bytes(Sink::Journal, text.as_bytes())
                .is_err()
        {
            return Err(RunError::Authority);
        }
        Ok(text)
    }

    fn claim_fact(&self, claim: &Claim) -> Value {
        json!({"cortex_round":claim.round,"claim_incarnation":claim.incarnation,
               "claimant":self.admission.worker})
    }
}

impl<P: Provider<Response = ModelResponse, Error = Refusal>> RunDriver for Driver<'_, P> {
    type Error = RunError;

    fn prepare_claim(&mut self, row: &ScopedRow) -> Result<PreparedClaim, RunError> {
        self.current.take();
        check_window(self.deadline)?;
        let round = row.row.round;
        let row = &row.row.id;
        let text = self.read_task(row)?;
        let run_id = Uuid::now_v7().to_string();
        let key = Uuid::now_v7().to_string();
        self.reserve(row, &run_id)?;
        let mut writer = self.writer(row, &run_id)?;
        if writer.generation() != 1 {
            return Err(RunError::Held);
        }
        record(
            &mut writer,
            "accepted",
            json!({"source":"operator","profile_sha256":self.profile()?}),
        )?;
        record(&mut writer, "input_recorded", task_fact(&text))?;
        record(
            &mut writer,
            "claim_intent",
            json!({"idempotency_key":key,"cortex_round":round}),
        )?;
        // The claim exposes the run ID to callers who can revoke it.
        let stop = ActiveTurn::default();
        stop.start(&writer, TURN_ID).map_err(|_| RunError::Held)?;
        self.current = Some((writer, text, stop));
        Ok(PreparedClaim { run_id, key })
    }

    fn claim_gate(&self) -> impl MutationGate {
        CortexMutation::new(
            self.current.as_ref().map(|(writer, _, _)| writer),
            TURN_ID,
            true,
        )
    }

    fn execute_claimed(&mut self, claim: &Claim) -> Result<PreparedReturn, RunError> {
        let proof = self.claim_fact(claim);
        let (writer, task, stop) = self.current.as_mut().ok_or(RunError::Held)?;
        if writer.identity()["run_id"] != claim.run_id
            || writer.identity()["row_id"] != claim.row_id
        {
            return Err(RunError::Held);
        }
        match unique_fact(writer, "claimed")? {
            Some(existing) if existing["actor"] == "nuvo" && existing["data"] == proof => {}
            Some(_) => return Err(RunError::Held),
            None => record(writer, "claimed", proof.clone())?,
        }
        let deadline = self.deadline;
        let result = self
            .selection
            .run(
                &mut self.engine,
                writer,
                RunInput {
                    task_id: TASK_ID,
                    task,
                    turn_id: TURN_ID,
                    wire: self.selection.wire,
                    provider: self.selection.provider,
                    requested_model: self.selection.model,
                    profile_sha256: self.selection.profile,
                },
                &|| {
                    deadline
                        .duration_since(SystemTime::now())
                        .ok()
                        .filter(|left| !left.is_zero())
                },
                stop,
            )
            .map_err(|_| RunError::Held)?;
        let receipt = match result {
            RunOutcome::Completed(receipt) => receipt,
            RunOutcome::Stopped(receipt) => {
                output(&receipt, self.newline)?;
                return Err(RunError::Held);
            }
            _ => return Err(RunError::Held),
        };
        let key = Uuid::now_v7().to_string();
        check_window(self.deadline)?;
        record(
            writer,
            "return_intent",
            json!({
                "idempotency_key":key,"claim":proof,
                "receipt":{"receipt_sha256":receipt.digest_hex(),"through_seq":receipt.through_seq()},
            }),
        )?;
        Ok(PreparedReturn {
            artifact: inline_receipt(&receipt),
            size: receipt.canonical_json.len() as u64,
            key,
        })
    }

    fn record_confirmed(&mut self, claim: &Claim, proof: &ReceiptProof) -> Result<(), RunError> {
        check_window(self.deadline)?;
        let (writer, _, _) = self.current.as_mut().ok_or(RunError::Held)?;
        record(
            writer,
            "returned",
            json!({
                "cortex_round":claim.round,"claim_incarnation":claim.incarnation,"receipt_sha256":hex(proof.sha256),
            }),
        )?;
        check_window(self.deadline)?;
        let receipt = seal(writer, &now()?).map_err(|_| RunError::Held)?;
        check_window(self.deadline)?;
        output(&receipt, self.newline)
    }

    fn return_gate(&self) -> impl MutationGate {
        CortexMutation::new(
            self.current.as_ref().map(|(writer, _, _)| writer),
            TURN_ID,
            false,
        )
    }
}

fn row_flags() -> OFlags {
    OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY
}

fn unique_fact<'a>(writer: &'a Writer, kind: &str) -> Result<Option<&'a Value>, RunError> {
    let mut events = writer
        .events()
        .iter()
        .filter(|event| event["event"] == kind);
    let fact = events.next();
    if events.next().is_some() {
        return Err(RunError::Held);
    }
    Ok(fact)
}

fn intent_fields(event: &Value) -> Result<(&str, &str), RunError> {
    Ok((
        event["data"]["idempotency_key"]
            .as_str()
            .ok_or(RunError::Held)?,
        event["timestamp"].as_str().ok_or(RunError::Held)?,
    ))
}

fn task_fact(task: &str) -> Value {
    json!({"kind":"task","input_id":TASK_ID,"sha256":hex(Sha256::digest(task.as_bytes()).into())})
}

fn claim_for(row: &str, run_id: String, data: &Value) -> Result<Claim, RunError> {
    let round = data["cortex_round"]
        .as_u64()
        .and_then(|round| u32::try_from(round).ok())
        .ok_or(RunError::Held)?;
    let incarnation = u64::from(round) + 1;
    if data
        .get("claim_incarnation")
        .is_some_and(|value| value.as_u64() != Some(incarnation))
    {
        return Err(RunError::Held);
    }
    Ok(Claim {
        row_id: row.into(),
        run_id,
        round,
        incarnation,
    })
}

fn inline_receipt(receipt: &SealedReceipt) -> EvidenceArtifact {
    EvidenceArtifact {
        location: EvidenceLocation::InlineBase64(STANDARD.encode(&receipt.canonical_json)),
        sha256: receipt.sha256,
    }
}

trait RecoveryPort {
    fn recover_claim(
        &mut self,
        claim: &Claim,
        key: Option<&str>,
        timestamp: &str,
        gate: &impl MutationGate,
    ) -> Result<(), RunError>;
    fn reconcile_return(
        &mut self,
        claim: &Claim,
        intent: PendingReturn<'_>,
        gate: &impl MutationGate,
    ) -> Result<Option<CommittedEvidence>, RecoveryError>;
}

impl RecoveryPort for ScopedCortex<CortexHttp> {
    fn recover_claim(
        &mut self,
        claim: &Claim,
        key: Option<&str>,
        timestamp: &str,
        gate: &impl MutationGate,
    ) -> Result<(), RunError> {
        ScopedCortex::recover_claim(self, claim, key, timestamp, gate).map_err(|_| RunError::Held)
    }

    fn reconcile_return(
        &mut self,
        claim: &Claim,
        intent: PendingReturn<'_>,
        gate: &impl MutationGate,
    ) -> Result<Option<CommittedEvidence>, RecoveryError> {
        if intent.row_id != claim.row_id {
            return Err(RecoveryError::ClaimMismatch);
        }
        let proof = self
            .recover_return(
                claim,
                &inline_receipt(intent.receipt),
                intent.receipt.canonical_json.len() as u64,
                intent.key,
                intent.recorded_at,
                gate,
            )
            .map_err(|_| RecoveryError::Unconfirmed)?;
        Ok(Some(CommittedEvidence {
            row_id: proof.claim.row_id,
            run_id: proof.claim.run_id,
            author: proof.author,
            round: u64::from(proof.claim.round),
            incarnation: proof.claim.incarnation,
            receipt_sha256: hex(proof.receipt.sha256),
            receipt_size: proof.receipt.size,
        }))
    }
}

pub(super) fn run<P: Provider<Response = ModelResponse, Error = Refusal>>(
    request: DirectRequest,
    scope: Scope,
    client: CortexHttp,
    mut driver: Driver<'_, P>,
) -> Result<u8, RunError> {
    let mut cortex = ScopedCortex::new(scope, client);
    let exact = match &request {
        DirectRequest::Exact(row) => {
            if !driver.admission.act_tasks.contains_key(row) {
                return Err(RunError::Authority);
            }
            if let Some((receipt, _)) = driver.recover(row, &mut cortex)? {
                check_window(driver.deadline)?;
                output(&receipt, false)?;
                check_window(driver.deadline)?;
                return Ok(0);
            }
            Some(row.clone())
        }
        DirectRequest::Next => {
            let admission = driver.admission;
            for row in admission.act_tasks.keys() {
                if let Some((receipt, false)) = driver.recover(row, &mut cortex)? {
                    check_window(driver.deadline)?;
                    output(&receipt, true)?;
                }
            }
            None
        }
    };
    driver.newline = exact.is_none();
    let deadline = driver.deadline;
    let mut direct = DirectLoop::new(cortex, driver);
    loop {
        let next = exact
            .as_ref()
            .map_or(DirectRequest::Next, |row| DirectRequest::Exact(row.clone()));
        let result = direct
            .run_once(RunMode::DirectCortex, next)
            .map_err(|_| RunError::Held)?;
        check_window(deadline)?;
        if exact.is_some() || matches!(result, LoopOutcome::Idle) {
            return Ok(0);
        }
    }
}

fn check_window(deadline: SystemTime) -> Result<(), RunError> {
    if SystemTime::now() < deadline {
        Ok(())
    } else {
        Err(RunError::Held)
    }
}

fn now() -> Result<String, RunError> {
    utc_now().map_err(|_| RunError::Execution)
}

fn record(writer: &mut Writer, kind: &str, data: Value) -> Result<(), RunError> {
    writer
        .append_fact("nuvo", kind, &now()?, data)
        .map(|_| ())
        .map_err(|_| RunError::Held)
}

fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to String");
    }
    result
}

#[cfg(test)]
mod tests {
    mod recovery;
    use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

    use nuvo_cortex::{HandoffClass, WorkKind, WorkRow, WorkState};
    use nuvo_guard::Rule;
    use nuvo_provider::{ModelRequest, WireFormat};

    use super::*;

    struct NoDispatch;

    impl Provider for NoDispatch {
        type Response = ModelResponse;
        type Error = Refusal;

        fn respond(&mut self, _: ModelRequest<'_>) -> Result<ModelResponse, Refusal> {
            panic!("a revoked run must not reach the provider");
        }
    }

    #[test]
    fn revoke_after_claim_before_first_dispatch() {
        let workspace = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let root = workspace.path();
        fs::write(root.join("task.md"), "Fixture task").unwrap();
        let row_id = Uuid::now_v7().to_string();
        let admission = Admission {
            endpoint: String::new(),
            project: "fixture".into(),
            role: "worker".into(),
            worker: "worker@fixture".into(),
            worker_id: Uuid::now_v7().to_string(),
            admission_id: Uuid::now_v7().to_string(),
            binding_generation: 1,
            expires_utc: String::new(),
            exclusive_round: true,
            token_file: PathBuf::new(),
            act_tasks: BTreeMap::from([(row_id.clone(), "task.md".into())]),
        };
        let journal = File::open(root).unwrap();
        let mut driver = Driver::new(
            NoDispatch,
            WorkspaceGuard::open(root, &[Rule::File("task.md")], &[], &[]).unwrap(),
            journal.try_clone().unwrap(),
            &admission,
            ExclusionFilter::default(),
            Selection {
                wire: WireFormat::OpenAiResponses,
                provider: "fixture",
                model: "requested",
                profile: Some([0; 32]),
                skill: None,
            },
            SystemTime::now() + Duration::from_secs(60),
        );
        let row = ScopedRow {
            row: WorkRow {
                id: row_id.clone(),
                round: 1,
                kind: WorkKind::Act,
                state: WorkState::Pending,
            },
            class: HandoffClass::Task,
            project: admission.project.clone(),
            role: admission.role.clone(),
            assignee: Some(admission.worker.clone()),
            holder: None,
            claim: None,
            start_authorized: true,
            created_order: 0,
            latest_return: None,
        };
        let prepared = driver.prepare_claim(&row).ok().expect("prepare claim");
        let claim = Claim {
            row_id,
            run_id: prepared.run_id,
            round: 1,
            incarnation: 1,
        };
        assert!(crate::control::stop(&journal, &claim.run_id, "security_revoke").is_ok());
        assert!(matches!(
            driver.execute_claimed(&claim),
            Err(RunError::Held)
        ));
        let (writer, _, _) = driver.current.as_ref().unwrap();
        assert!(writer.events().iter().any(|event| {
            event["event"] == "run_stopped" && event["data"]["reason"] == "security_revoke"
        }));
    }
}
