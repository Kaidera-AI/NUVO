// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use crate::{Claim, WorkKind, WorkRow, WorkState};

pub const MINE_PATH: &str = "/v2/handoffs?mine=true";
const MAX_QUEUE_PAGES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandoffClass {
    Task,
    Other,
}

#[derive(Clone)]
pub struct ScopedRow {
    pub row: WorkRow,
    pub class: HandoffClass,
    pub project: String,
    pub role: String,
    pub assignee: Option<String>,
    pub holder: Option<String>,
    pub claim: Option<Claim>,
    /// Authority must come from the typed, authenticated admission projection.
    pub start_authorized: bool,
    /// Creation instant ordered across all pages, with row ID as tie-breaker.
    pub created_order: u64,
    pub latest_return: Option<CommittedProof>,
}

pub struct MinePage {
    pub rows: Vec<ScopedRow>,
    pub next: Option<String>,
}

pub struct MoveAck {
    pub claim: Claim,
    pub state: WorkState,
}

pub enum EvidenceLocation {
    Reference(String),
    InlineBase64(String),
}

pub struct EvidenceArtifact {
    pub location: EvidenceLocation,
    pub sha256: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReceiptProof {
    pub sha256: [u8; 32],
    pub size: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedProof {
    pub claim: Claim,
    pub author: String,
    pub receipt: ReceiptProof,
}

/// Adapter boundary for the release-1 Cortex v2 client.
///
/// A production adapter must bind this connection to the admitted principal
/// and project. Convert generic rows to typed tasks only with explicit
/// authenticated classification and start authority. Missing authority is
/// false and an unknown action maps to Unknown. Summaries do not supply either.
pub trait CortexV2 {
    type Error;

    /// GET /v2/handoffs?mine=true using this adapter's continuation token.
    fn get_mine(&self, path: &str, cursor: Option<&str>) -> Result<MinePage, Self::Error>;
    /// GET /v2/handoffs/{id}, including the latest committed artifact proof.
    fn get_row(&self, id: &str) -> Result<Option<ScopedRow>, Self::Error>;
    /// Atomically check the offered round and bind the run ID. Return the
    /// server's independent claim incarnation, or refuse an unsupported fence.
    fn post_claim(
        &mut self,
        id: &str,
        round: u32,
        run_id: &str,
        key: &str,
    ) -> Result<MoveAck, Self::Error>;
    /// Atomically fence the return on the exact claim and admitted principal.
    fn post_return(
        &mut self,
        claim: &Claim,
        key: &str,
        artifact: &EvidenceArtifact,
    ) -> Result<MoveAck, Self::Error>;
}

#[derive(Clone)]
pub struct Scope {
    project: String,
    role: String,
    worker: String,
}

impl Scope {
    pub fn new(project: &str, role: &str, worker: &str) -> Option<Self> {
        let (agent, worker_project) = worker.split_once('@')?;
        if worker_project != project || ![project, role, agent].into_iter().all(valid_scope_name) {
            return None;
        }
        Some(Self {
            project: project.into(),
            role: role.into(),
            worker: worker.into(),
        })
    }

    fn matches_task(&self, candidate: &ScopedRow) -> bool {
        candidate.class == HandoffClass::Task
            && candidate.row.kind == WorkKind::Act
            && valid_row_id(&candidate.row.id)
            && candidate.project == self.project
            && candidate.role == self.role
            && candidate
                .assignee
                .as_deref()
                .is_none_or(|assignee| assignee == self.worker)
    }

    fn eligible(&self, candidate: &ScopedRow) -> bool {
        self.matches_task(candidate)
            && candidate.start_authorized
            && candidate.row.state == WorkState::Pending
            && candidate.holder.is_none()
            && candidate.claim.is_none()
    }

    fn owns(&self, candidate: &ScopedRow, claim: &Claim) -> bool {
        self.matches_task(candidate)
            && candidate.row.state == WorkState::Claimed
            && candidate.holder.as_deref() == Some(self.worker.as_str())
            && candidate.row.id == claim.row_id
            && candidate.row.round == claim.round
            && candidate.claim.as_ref() == Some(claim)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum CortexError<E> {
    Transport(E),
    InconsistentPage,
    NotEligible,
    InvalidRunIdentity,
    MutationHeld,
    ClaimUnconfirmed,
    ReturnUnconfirmed,
}

/// The permit orders a local mutation against revocation. It is acquired
/// after the final read and held through the POST, including a transport error.
pub trait MutationGate {
    type Permit;

    fn acquire(&self) -> Option<Self::Permit>;
}

impl MutationGate for () {
    type Permit = ();

    fn acquire(&self) -> Option<()> {
        Some(())
    }
}

pub struct ScopedCortex<T> {
    scope: Scope,
    transport: T,
}

impl<T: CortexV2> ScopedCortex<T> {
    pub fn new(scope: Scope, transport: T) -> Self {
        Self { scope, transport }
    }

    pub fn into_transport(self) -> T {
        self.transport
    }

    pub fn next_eligible(&self) -> Result<Option<ScopedRow>, CortexError<T::Error>> {
        let mut cursor = None;
        let mut next_tokens = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut oldest = None::<ScopedRow>;
        for _ in 0..MAX_QUEUE_PAGES {
            let page = self
                .transport
                .get_mine(MINE_PATH, cursor.as_deref())
                .map_err(CortexError::Transport)?;
            for candidate in page.rows {
                if !seen.insert(candidate.row.id.clone()) {
                    return Err(CortexError::InconsistentPage);
                }
                if self.scope.eligible(&candidate)
                    && oldest.as_ref().is_none_or(|other| {
                        (candidate.created_order, &candidate.row.id)
                            < (other.created_order, &other.row.id)
                    })
                {
                    oldest = Some(candidate);
                }
            }
            let Some(next) = page.next else {
                return Ok(oldest);
            };
            if next.is_empty() || !next_tokens.insert(next.clone()) {
                return Err(CortexError::InconsistentPage);
            }
            cursor = Some(next);
        }
        Err(CortexError::InconsistentPage)
    }

    pub fn exact_eligible(&self, id: &str) -> Result<Option<ScopedRow>, CortexError<T::Error>> {
        if !valid_row_id(id) {
            return Ok(None);
        }
        let row = self.transport.get_row(id).map_err(CortexError::Transport)?;
        Ok(row.filter(|entry| entry.row.id == id && self.scope.eligible(entry)))
    }

    pub fn claim(
        &mut self,
        offer: &ScopedRow,
        run_id: &str,
        key: &str,
    ) -> Result<Claim, CortexError<T::Error>> {
        self.claim_with_gate(offer, run_id, key, &())
    }

    pub fn claim_with_gate(
        &mut self,
        offer: &ScopedRow,
        run_id: &str,
        key: &str,
        gate: &impl MutationGate,
    ) -> Result<Claim, CortexError<T::Error>> {
        if !valid_v7(run_id) || !valid_v7(key) || run_id == key {
            return Err(CortexError::InvalidRunIdentity);
        }
        if !self.scope.eligible(offer) {
            return Err(CortexError::NotEligible);
        }
        let id = offer.row.id.as_str();
        let Some(current) = self.exact_eligible(id)? else {
            return Err(CortexError::NotEligible);
        };
        if current.row.round != offer.row.round {
            return Err(CortexError::NotEligible);
        }
        let ack = {
            let _permit = gate.acquire().ok_or(CortexError::MutationHeld)?;
            self.transport
                .post_claim(id, offer.row.round, run_id, key)
                .map_err(CortexError::Transport)?
        };
        if ack.state != WorkState::Claimed
            || ack.claim.row_id != id
            || ack.claim.round != offer.row.round
            || ack.claim.run_id != run_id
            || !valid_incarnation(ack.claim.incarnation)
        {
            return Err(CortexError::ClaimUnconfirmed);
        }
        self.confirm_claim(&ack.claim)?;
        Ok(ack.claim)
    }

    fn confirm_claim(&self, claim: &Claim) -> Result<(), CortexError<T::Error>> {
        self.transport
            .get_row(&claim.row_id)
            .map_err(CortexError::Transport)?
            .filter(|row| self.scope.owns(row, claim) && row.start_authorized)
            .map(|_| ())
            .ok_or(CortexError::ClaimUnconfirmed)
    }

    pub fn return_and_readback(
        &mut self,
        claim: &Claim,
        artifact: &EvidenceArtifact,
        size: u64,
        key: &str,
    ) -> Result<ReceiptProof, CortexError<T::Error>> {
        self.return_and_readback_with_gate(claim, artifact, size, key, &())
    }

    pub fn return_and_readback_with_gate(
        &mut self,
        claim: &Claim,
        artifact: &EvidenceArtifact,
        size: u64,
        key: &str,
        gate: &impl MutationGate,
    ) -> Result<ReceiptProof, CortexError<T::Error>> {
        if !valid_row_id(&claim.row_id)
            || !valid_v7(&claim.run_id)
            || !valid_v7(key)
            || key == claim.run_id
            || !valid_incarnation(claim.incarnation)
        {
            return Err(CortexError::InvalidRunIdentity);
        }
        let row = self.read_same_round(claim)?;
        let expected = ReceiptProof {
            sha256: artifact.sha256,
            size,
        };
        if row.latest_return.is_some() {
            return self.checked_return(row, claim, expected);
        }
        if !self.scope.owns(&row, claim) || !row.start_authorized {
            return Err(CortexError::ReturnUnconfirmed);
        }
        self.post_and_confirm_return(claim, artifact, expected, key, gate)
    }

    fn post_and_confirm_return(
        &mut self,
        claim: &Claim,
        artifact: &EvidenceArtifact,
        expected: ReceiptProof,
        key: &str,
        gate: &impl MutationGate,
    ) -> Result<ReceiptProof, CortexError<T::Error>> {
        let ack = {
            let _permit = gate.acquire().ok_or(CortexError::MutationHeld)?;
            self.transport
                .post_return(claim, key, artifact)
                .map_err(CortexError::Transport)?
        };
        if &ack.claim != claim || !matches!(ack.state, WorkState::Returned | WorkState::Accepted) {
            return Err(CortexError::ReturnUnconfirmed);
        }
        self.checked_return(self.read_same_round(claim)?, claim, expected)
    }

    fn read_same_round(&self, claim: &Claim) -> Result<ScopedRow, CortexError<T::Error>> {
        self.transport
            .get_row(&claim.row_id)
            .map_err(CortexError::Transport)?
            .filter(|row| {
                row.row.id == claim.row_id
                    && row.row.round == claim.round
                    && self.scope.matches_task(row)
            })
            .ok_or(CortexError::ReturnUnconfirmed)
    }

    fn checked_return(
        &self,
        row: ScopedRow,
        claim: &Claim,
        expected: ReceiptProof,
    ) -> Result<ReceiptProof, CortexError<T::Error>> {
        row.latest_return
            .filter(|proof| {
                proof.claim == *claim
                    && proof.author == self.scope.worker
                    && proof.receipt == expected
            })
            .map(|proof| proof.receipt)
            .ok_or(CortexError::ReturnUnconfirmed)
    }
}

fn valid_incarnation(incarnation: u64) -> bool {
    (1..=9_007_199_254_740_991).contains(&incarnation)
}

fn valid_scope_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

fn valid_row_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

fn valid_v7(value: &str) -> bool {
    valid_row_id(value) && value.as_bytes()[14] == b'7' && b"89ab".contains(&value.as_bytes()[19])
}

mod https;
pub use https::{CortexHttp, HttpError, HttpsTransport};
