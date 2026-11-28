// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::SystemTime,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nuvo_cortex::{
    Claim, CortexHttp, EvidenceArtifact, EvidenceLocation, ReceiptProof, Scope, ScopedCortex,
    ScopedRow,
};
use nuvo_engine::{NativeEngine, RunInput, RunOutcome, utc_now};
use nuvo_guard::WorkspaceGuard;
use nuvo_journal::Writer;
use nuvo_loop::{
    DirectLoop, DirectRequest, LoopOutcome, PreparedClaim, PreparedReturn, RunDriver, RunMode,
    WorkLoop,
};
use nuvo_provider::{ModelResponse, Provider, Refusal};
use nuvo_receipt::{
    CommittedEvidence, EvidenceReader, RecoveryError, SealedReceipt, recover_direct_in_window, seal,
};
use nuvo_secrets::{ExclusionFilter, Sink};
use rustix::{
    fs::{self, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{RunError, Selection, output, task_text};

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
    current: Option<(Writer, String)>,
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
        &self,
        row: &str,
        client: &CortexHttp,
    ) -> Result<Option<(SealedReceipt, bool)>, RunError> {
        check_window(self.deadline)?;
        let Some(run) = self.run_for(row)? else {
            return Ok(None);
        };
        let mut writer = self.writer(row, &run)?;
        let accepted = writer
            .events()
            .iter()
            .find(|event| event["event"] == "accepted")
            .ok_or(RunError::Held)?;
        if accepted["data"]["profile_sha256"] != self.profile()? {
            return Err(RunError::Held);
        }
        let fact = writer
            .events()
            .iter()
            .find(|e| e["event"] == "claimed")
            .ok_or(RunError::Held)?;
        let claim = Claim {
            row_id: row.into(),
            run_id: run,
            round: fact["data"]["cortex_round"]
                .as_u64()
                .and_then(|round| u32::try_from(round).ok())
                .ok_or(RunError::Held)?,
            incarnation: fact["data"]["claim_incarnation"]
                .as_u64()
                .ok_or(RunError::Held)?,
        };
        let recorded = writer.events().iter().any(|e| e["event"] == "returned");
        let receipt = recover_direct_in_window(
            &mut writer,
            &now()?,
            &mut Readback { client, claim },
            &|| SystemTime::now() < self.deadline,
        )
        .map_err(|_| RunError::Held)?;
        Ok(Some((receipt, recorded)))
    }
}

impl<P: Provider<Response = ModelResponse, Error = Refusal>> RunDriver for Driver<'_, P> {
    type Error = RunError;

    fn prepare_claim(&mut self, row: &ScopedRow) -> Result<PreparedClaim, RunError> {
        self.current.take();
        check_window(self.deadline)?;
        let row = &row.row.id;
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
        record(&mut writer, "claim_intent", json!({"idempotency_key":key}))?;
        self.current = Some((writer, text));
        Ok(PreparedClaim { run_id, key })
    }

    fn execute_claimed(&mut self, claim: &Claim) -> Result<PreparedReturn, RunError> {
        let (writer, task) = self.current.as_mut().ok_or(RunError::Held)?;
        if writer.identity()["run_id"] != claim.run_id
            || writer.identity()["row_id"] != claim.row_id
        {
            return Err(RunError::Held);
        }
        let proof = json!({"cortex_round":claim.round,"claim_incarnation":claim.incarnation,
                           "claimant":self.admission.worker});
        record(writer, "claimed", proof.clone())?;
        let deadline = self.deadline;
        let result = self
            .engine
            .run_in_window(
                writer,
                RunInput {
                    task_id: "task-1",
                    task,
                    turn_id: "turn-1",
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
            )
            .map_err(|_| RunError::Held)?;
        let RunOutcome::Completed(receipt) = result else {
            return Err(RunError::Held);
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
            artifact: EvidenceArtifact {
                location: EvidenceLocation::InlineBase64(STANDARD.encode(&receipt.canonical_json)),
                sha256: receipt.sha256,
            },
            size: receipt.canonical_json.len() as u64,
            key,
        })
    }

    fn record_confirmed(&mut self, claim: &Claim, proof: &ReceiptProof) -> Result<(), RunError> {
        check_window(self.deadline)?;
        let (writer, _) = self.current.as_mut().ok_or(RunError::Held)?;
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
}

fn row_flags() -> OFlags {
    OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY
}

struct Readback<'a> {
    client: &'a CortexHttp,
    claim: Claim,
}

impl EvidenceReader for Readback<'_> {
    fn read_committed(&mut self, row: &str) -> Result<Option<CommittedEvidence>, RecoveryError> {
        if row != self.claim.row_id {
            return Err(RecoveryError::ClaimMismatch);
        }
        Ok(self
            .client
            .read_committed(&self.claim)
            .map_err(|_| RecoveryError::ReadUnavailable)?
            .map(|proof| CommittedEvidence {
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
    let exact = match &request {
        DirectRequest::Exact(row) => {
            if !driver.admission.act_tasks.contains_key(row) {
                return Err(RunError::Authority);
            }
            if let Some((receipt, _)) = driver.recover(row, &client)? {
                check_window(driver.deadline)?;
                output(&receipt, false)?;
                check_window(driver.deadline)?;
                return Ok(0);
            }
            Some(row.clone())
        }
        DirectRequest::Next => {
            for row in driver.admission.act_tasks.keys() {
                if let Some((receipt, false)) = driver.recover(row, &client)? {
                    check_window(driver.deadline)?;
                    output(&receipt, true)?;
                }
            }
            None
        }
    };
    driver.newline = exact.is_none();
    let deadline = driver.deadline;
    let mut direct = DirectLoop::new(ScopedCortex::new(scope, client), driver);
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
