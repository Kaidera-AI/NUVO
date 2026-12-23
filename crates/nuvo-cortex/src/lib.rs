// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Work-row port. Transport and credential custody belong to its implementation.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkKind {
    Act,
    Record,
    Decide,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkState {
    Pending,
    Claimed,
    Returned,
    Accepted,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkRow {
    pub id: String,
    pub round: u32,
    pub kind: WorkKind,
    pub state: WorkState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claim {
    pub row_id: String,
    pub run_id: String,
    pub round: u32,
    pub incarnation: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReturnEvidence {
    pub artifact_ref: String,
    pub receipt_sha256: [u8; 32],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommittedReturn {
    pub claim: Claim,
    pub evidence: ReturnEvidence,
}

pub trait CortexClient {
    type Error;

    fn list_mine(&self) -> Result<Vec<WorkRow>, Self::Error>;
    fn read_row(&self, row_id: &str) -> Result<Option<WorkRow>, Self::Error>;

    fn claim(
        &mut self,
        row_id: &str,
        run_id: &str,
        idempotency_key: &str,
    ) -> Result<Claim, Self::Error>;

    fn read_return(&self, row_id: &str) -> Result<Option<CommittedReturn>, Self::Error>;

    fn return_with_evidence(
        &mut self,
        claim: &Claim,
        evidence: &ReturnEvidence,
        idempotency_key: &str,
    ) -> Result<CommittedReturn, Self::Error>;
}

mod v2;

pub use v2::{
    CommittedProof, CortexError, CortexHttp, CortexV2, EvidenceArtifact, EvidenceLocation,
    HandoffClass, HttpError, HttpsTransport, MINE_PATH, MinePage, MoveAck, MutationGate,
    ReceiptProof, Scope, ScopedCortex, ScopedRow,
};
