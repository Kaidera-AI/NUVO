// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Feature-gated in-process doubles for the real run command tests.

use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nuvo_cortex::{
    Claim, CommittedProof, CortexV2, EvidenceArtifact, EvidenceLocation, HandoffClass, MINE_PATH,
    MinePage, MoveAck, ReceiptProof, Scope, ScopedCortex, ScopedRow, WorkKind, WorkRow, WorkState,
};
use nuvo_engine::{NativeEngine, RunInput, RunOutcome, utc_now};
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_loop::{
    DirectLoop, DirectRequest, LoopOutcome, PreparedClaim, PreparedReturn, RunDriver, RunMode,
    WorkLoop,
};
use nuvo_provider::{ModelRequest, ModelResponse, Provider, Refusal, Usage, WireFormat};
use nuvo_receipt::{
    CommittedEvidence, EvidenceReader, RecoveryError, SealedReceipt, recover_direct,
};
use nuvo_secrets::ExclusionFilter;
use rustix::{
    fs::{self as rfs, Mode as FileMode, OFlags},
    io::Errno,
    process::geteuid,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{Mode, RunError, Selection, output, standalone};

const ROW_ONE: &str = "01890abc-def0-7123-8abc-000000000001";
const ROW_TWO: &str = "01890abc-def0-7123-8abc-000000000002";
const RECORD: &str = "01890abc-def0-7123-8abc-000000000000";
const WORKER: &str = "worker@fixture";
const PROFILE: [u8; 32] = [0; 32];
const PROFILE_HEX: &str = "0000000000000000000000000000000000000000000000000000000000000000";

pub(super) fn execute(root: &Path, mode: Mode, cut: bool) -> Result<u8, RunError> {
    let workspace = WorkspaceGuard::open_workspace_directory(root).map_err(RunError::Workspace)?;
    let meta = workspace.metadata().map_err(|_| RunError::Config)?;
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.permissions().mode() & 0o077 != 0
    {
        return Err(RunError::Config);
    }
    let state = root.join("state");
    match DirBuilder::new().mode(0o700).create(&state) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(RunError::Config),
    }
    if let Mode::Standalone(task) = mode {
        let task_name = task.to_str().ok_or(RunError::Usage)?;
        let guard =
            WorkspaceGuard::open(root, &[Rule::File(task_name)], &[], &[Rule::Tree("state")])
                .map_err(|_| RunError::Authority)?;
        return standalone(
            Stub,
            guard,
            super::profile::private_journal(&state)?,
            &task,
            ExclusionFilter::default(),
            Selection {
                wire: WireFormat::OpenAiResponses,
                provider: "fixture",
                model: "requested",
                profile: None,
                skill: None,
            },
        );
    }

    let mut server = DiskCortex { root, cut };
    if let Mode::Exact(row) = &mode {
        let id = run_id(row).ok_or(RunError::Authority)?;
        if fs::symlink_metadata(state.join(format!("run-{id}"))).is_ok() {
            let mut writer = writer(&state, row, &id)?;
            let receipt =
                recover_direct(&mut writer, &now()?, &mut server).map_err(|_| RunError::Held)?;
            server.pickup(row)?;
            output(&receipt, false)?;
            return Ok(0);
        }
    }

    let exact = match mode {
        Mode::Exact(row) => Some(row),
        Mode::Queue => None,
        Mode::Standalone(_) => unreachable!(),
    };
    let scope = Scope::new("fixture", "worker", WORKER).ok_or(RunError::Authority)?;
    let driver = Driver {
        root,
        state: &state,
        current: None,
    };
    let mut work = DirectLoop::new(ScopedCortex::new(scope, server), driver);
    let mut receipts = Vec::new();
    loop {
        let request = exact
            .as_ref()
            .map_or(DirectRequest::Next, |row| DirectRequest::Exact(row.clone()));
        match work
            .run_once(RunMode::DirectCortex, request)
            .map_err(|_| RunError::Held)?
        {
            LoopOutcome::Idle => break,
            LoopOutcome::Returned { claim, .. } => receipts.push(claim.row_id),
        }
        if exact.is_some() {
            break;
        }
    }
    let (client, driver) = work.into_parts();
    let journal_root = driver.state;
    drop(driver);
    let mut server = client.into_transport();
    for row in receipts {
        let id = run_id(&row).ok_or(RunError::Authority)?;
        // Re-serve each immutable receipt and count downstream pickup only
        // after its return is committed. Reopening requires a new writer lease.
        let mut writer = writer(journal_root, &row, &id)?;
        let receipt =
            recover_direct(&mut writer, &now()?, &mut server).map_err(|_| RunError::Held)?;
        server.pickup(&row)?;
        output(&receipt, exact.is_none())?;
    }
    Ok(0)
}

fn run_id(row: &str) -> Option<String> {
    match row {
        ROW_ONE => Some("01890abc-dead-7123-8abc-000000000001".into()),
        ROW_TWO => Some("01890abc-dead-7123-8abc-000000000002".into()),
        _ => None,
    }
}

fn now() -> Result<String, RunError> {
    utc_now().map_err(|_| RunError::Execution)
}

fn writer(state: &Path, row: &str, id: &str) -> Result<Writer, RunError> {
    Writer::acquire(
        state,
        json!({"mode":"direct-cortex","run_id":id,"project_id":"fixture",
        "worker":WORKER,"row_id":row,"admission_id":"fixture-admission","binding_generation":1}),
        &now()?,
        ExclusionFilter::default(),
    )
    .map_err(|_| RunError::Held)
}

struct Driver<'a> {
    root: &'a Path,
    state: &'a Path,
    current: Option<Writer>,
}

impl RunDriver for Driver<'_> {
    type Error = RunError;

    fn prepare_claim(&mut self, row: &ScopedRow) -> Result<PreparedClaim, RunError> {
        // Drop the preceding run's writer before moving to the next row.
        self.current.take();
        let run_id = run_id(&row.row.id).ok_or(RunError::Authority)?;
        let key = Uuid::now_v7().to_string();
        let mut writer = writer(self.state, &row.row.id, &run_id)?;
        if writer.generation() != 1 {
            return Err(RunError::Held);
        }
        record(
            &mut writer,
            "accepted",
            json!({"source":"operator","profile_sha256":PROFILE_HEX}),
        )?;
        record(&mut writer, "claim_intent", json!({"idempotency_key":key}))?;
        self.current = Some(writer);
        Ok(PreparedClaim { run_id, key })
    }

    fn execute_claimed(&mut self, claim: &Claim) -> Result<PreparedReturn, RunError> {
        let writer = self.current.as_mut().ok_or(RunError::Held)?;
        if writer.identity()["run_id"] != claim.run_id
            || writer.identity()["row_id"] != claim.row_id
        {
            return Err(RunError::Held);
        }
        let scope = claim_data(claim);
        record(writer, "claimed", scope.clone())?;
        let guard = WorkspaceGuard::open(
            self.root,
            &[],
            &[],
            &[Rule::Tree("state"), Rule::File("server.json")],
        )
        .map_err(|_| RunError::Authority)?;
        let result = NativeEngine::new(Stub, guard)
            .run(
                writer,
                RunInput {
                    task_id: "fixture-task",
                    task: "Complete the admitted synthetic task.",
                    turn_id: "turn-1",
                    wire: WireFormat::OpenAiResponses,
                    provider: "fixture",
                    requested_model: "requested",
                    profile_sha256: Some(PROFILE),
                },
            )
            .map_err(|_| RunError::Held)?;
        let RunOutcome::Completed(receipt) = result else {
            return Err(RunError::Held);
        };
        let key = Uuid::now_v7().to_string();
        record(
            writer,
            "return_intent",
            json!({
                "idempotency_key":key,"claim":scope,"receipt":receipt_reference(&receipt),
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
        let writer = self.current.as_mut().ok_or(RunError::Held)?;
        record(
            writer,
            "returned",
            json!({
                "cortex_round":claim.round,"claim_incarnation":claim.incarnation,"receipt_sha256":hex(proof.sha256),
            }),
        )
    }
}

fn claim_data(claim: &Claim) -> Value {
    json!({"cortex_round":claim.round,"claim_incarnation":claim.incarnation,"claimant":WORKER})
}

fn receipt_reference(receipt: &SealedReceipt) -> Value {
    json!({"receipt_sha256":receipt.digest_hex(),"through_seq":receipt.through_seq()})
}

fn record(writer: &mut Writer, kind: &str, data: Value) -> Result<(), RunError> {
    writer
        .append_fact("nuvo", kind, &now()?, data)
        .map(|_| ())
        .map_err(|_| RunError::Held)
}

fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut value = String::with_capacity(64);
    for byte in bytes {
        write!(value, "{byte:02x}").expect("writing to String");
    }
    value
}

struct Stub;

impl Provider for Stub {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<ModelResponse, Refusal> {
        if request.wire != WireFormat::OpenAiResponses || request.model != "requested" {
            return Err(Refusal::AuthorityMismatch);
        }
        let body: Value =
            serde_json::from_slice(request.input).map_err(|_| Refusal::InvalidInput)?;
        if body["input"][0]["content"]
            .as_str()
            .is_none_or(str::is_empty)
        {
            return Err(Refusal::InvalidInput);
        }
        Ok(ModelResponse {
            disposition: nuvo_provider::ResponseDisposition::Final,
            wire: request.wire,
            provider: "fixture".into(),
            served_model: "gateway/Exact-Model".into(),
            usage: Usage {
                input_tokens: 2,
                output_tokens: 1,
            },
            output: json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixture complete."}]}]),
        })
    }
}

struct DiskCortex<'a> {
    root: &'a Path,
    cut: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct State {
    claims: u32,
    commits: u32,
    pickups: u32,
    rows: [SavedRow; 2],
}

#[derive(Default, Deserialize, Serialize)]
struct SavedRow {
    claim_run: Option<String>,
    #[serde(default)]
    reviewed: bool,
    digest: Option<[u8; 32]>,
    size: u64,
    picked: bool,
}

impl DiskCortex<'_> {
    fn path(&self) -> PathBuf {
        self.root.join("server.json")
    }

    fn state(&self) -> Result<State, RunError> {
        let flags =
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
        let file = match rfs::open(self.path(), flags, FileMode::empty()) {
            Ok(handle) => File::from(handle),
            Err(Errno::NOENT) => return Ok(State::default()),
            Err(_) => return Err(RunError::Held),
        };
        let meta = file.metadata().map_err(|_| RunError::Held)?;
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != geteuid().as_raw()
            || meta.mode() & 0o7177 != 0
        {
            return Err(RunError::Held);
        }
        let mut bytes = Vec::new();
        file.take(16_385)
            .read_to_end(&mut bytes)
            .map_err(|_| RunError::Held)?;
        if bytes.len() > 16_384 {
            return Err(RunError::Held);
        }
        serde_json::from_slice(&bytes).map_err(|_| RunError::Held)
    }

    fn persist(&self, state: &State) -> Result<(), RunError> {
        let pending = self.root.join(".server.pending");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&pending)
            .map_err(|_| RunError::Held)?;
        let bytes = serde_json::to_vec(state).map_err(|_| RunError::Held)?;
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|_| RunError::Held)?;
        fs::rename(pending, self.path()).map_err(|_| RunError::Held)?;
        File::open(self.root)
            .and_then(|file| file.sync_all())
            .map_err(|_| RunError::Held)
    }

    fn pickup(&mut self, id: &str) -> Result<(), RunError> {
        let index = index(id).ok_or(RunError::Held)?;
        let mut snapshot = self.state()?;
        let row = &mut snapshot.rows[index];
        if row.digest.is_none() {
            return Err(RunError::Held);
        }
        if !row.picked {
            row.picked = true;
            snapshot.pickups += 1;
            self.persist(&snapshot)?;
        }
        Ok(())
    }
}

fn index(id: &str) -> Option<usize> {
    match id {
        ROW_ONE => Some(0),
        ROW_TWO => Some(1),
        _ => None,
    }
}

fn projected(id: &str, state: &State) -> Option<ScopedRow> {
    let order;
    let kind;
    let status;
    let latest_return;
    let claim;
    if id == RECORD {
        order = 0;
        kind = WorkKind::Record;
        status = WorkState::Pending;
        claim = None;
        latest_return = None;
    } else {
        let index = index(id)?;
        let saved = &state.rows[index];
        order = index as u64 + 1;
        kind = WorkKind::Act;
        claim = saved
            .claim_run
            .as_ref()
            .map(|run_id| fixture_claim(id, run_id));
        latest_return = saved
            .digest
            .zip(claim.as_ref())
            .map(|(sha256, claim)| CommittedProof {
                claim: claim.clone(),
                author: WORKER.into(),
                receipt: ReceiptProof {
                    sha256,
                    size: saved.size,
                },
            });
        status = if latest_return.is_some() {
            if saved.reviewed {
                WorkState::Accepted
            } else {
                WorkState::Returned
            }
        } else if claim.is_some() {
            WorkState::Claimed
        } else {
            WorkState::Pending
        };
    }
    Some(ScopedRow {
        row: WorkRow {
            id: id.into(),
            round: 7,
            kind,
            state: status,
        },
        class: HandoffClass::Task,
        project: "fixture".into(),
        role: "worker".into(),
        assignee: Some(WORKER.into()),
        holder: claim.as_ref().map(|_| WORKER.to_owned()),
        claim,
        start_authorized: true,
        created_order: order,
        latest_return,
    })
}

fn fixture_claim(id: &str, run_id: &str) -> Claim {
    Claim {
        row_id: id.into(),
        run_id: run_id.into(),
        round: 7,
        incarnation: 23,
    }
}

impl CortexV2 for DiskCortex<'_> {
    type Error = RunError;

    fn get_mine(&self, path: &str, cursor: Option<&str>) -> Result<MinePage, RunError> {
        if path != MINE_PATH || cursor.is_some() {
            return Err(RunError::Authority);
        }
        let state = self.state()?;
        Ok(MinePage {
            rows: [RECORD, ROW_ONE, ROW_TWO]
                .into_iter()
                .filter_map(|id| projected(id, &state))
                .collect(),
            next: None,
        })
    }

    fn get_row(&self, id: &str) -> Result<Option<ScopedRow>, RunError> {
        Ok(projected(id, &self.state()?))
    }

    fn post_claim(
        &mut self,
        id: &str,
        round: u32,
        run_id: &str,
        _key: &str,
    ) -> Result<MoveAck, RunError> {
        let index = index(id).ok_or(RunError::Authority)?;
        let mut snapshot = self.state()?;
        if round != 7 || snapshot.rows[index].claim_run.is_some() {
            return Err(RunError::Held);
        }
        snapshot.rows[index].claim_run = Some(run_id.into());
        snapshot.claims += 1;
        self.persist(&snapshot)?;
        Ok(MoveAck {
            claim: fixture_claim(id, run_id),
            state: WorkState::Claimed,
        })
    }

    fn post_return(
        &mut self,
        claim: &Claim,
        _key: &str,
        artifact: &EvidenceArtifact,
    ) -> Result<MoveAck, RunError> {
        let index = index(&claim.row_id).ok_or(RunError::Authority)?;
        let mut snapshot = self.state()?;
        let row = &mut snapshot.rows[index];
        let EvidenceLocation::InlineBase64(encoded) = &artifact.location else {
            return Err(RunError::Held);
        };
        let bytes = STANDARD.decode(encoded).map_err(|_| RunError::Held)?;
        let digest: [u8; 32] = Sha256::digest(&bytes).into();
        if row.claim_run.as_deref() != Some(claim.run_id.as_str())
            || *claim != fixture_claim(&claim.row_id, &claim.run_id)
            || row.digest.is_some()
            || bytes.len() > 1024 * 1024
            || digest != artifact.sha256
        {
            return Err(RunError::Held);
        }
        row.digest = Some(digest);
        row.size = bytes.len() as u64;
        row.reviewed = self.cut;
        snapshot.commits += 1;
        self.persist(&snapshot)?;
        if self.cut {
            std::process::exit(71);
        }
        Ok(MoveAck {
            claim: claim.clone(),
            state: WorkState::Returned,
        })
    }
}

impl EvidenceReader for DiskCortex<'_> {
    fn read_committed(&mut self, row_id: &str) -> Result<Option<CommittedEvidence>, RecoveryError> {
        let row = self
            .get_row(row_id)
            .map_err(|_| RecoveryError::ReadUnavailable)?;
        Ok(row
            .and_then(|row| row.latest_return)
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
