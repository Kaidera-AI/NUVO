// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::cell::Cell;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

use nuvo_cortex::{
    Claim, CommittedProof, CortexV2, EvidenceArtifact, EvidenceLocation, HandoffClass, MinePage,
    MoveAck, ReceiptProof, ScopedRow, WorkKind, WorkRow, WorkState,
};

pub const RUN: &str = "01890abc-def0-7123-8abc-1234567890a1";
pub const CLAIM_KEY: &str = "01890abc-def0-7123-8abc-1234567890a2";
pub const RETURN_KEY: &str = "01890abc-def0-7123-8abc-1234567890a3";
pub const PROJECT: &str = "fixture";
pub const ROLE: &str = "worker";
pub const WORKER: &str = "worker@fixture";
pub const INLINE_LIMIT: usize = 1024 * 1024;

pub fn row(index: u64, kind: WorkKind) -> ScopedRow {
    ScopedRow {
        row: WorkRow {
            id: format!("01890abc-def0-7123-8abc-{index:012x}"),
            round: 7,
            kind,
            state: WorkState::Pending,
        },
        class: HandoffClass::Task,
        project: PROJECT.into(),
        role: ROLE.into(),
        assignee: Some(WORKER.into()),
        holder: None,
        claim: None,
        start_authorized: true,
        created_order: index,
        latest_return: None,
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum FixtureError {
    Missing,
    InvalidTransition,
    InlineLimit,
    InvalidBase64,
    EvidenceHashMismatch,
}

pub struct CortexDouble {
    pub rows: Vec<ScopedRow>,
    pub polls: Cell<u32>,
    pub claims: u32,
    pub returns: u32,
    pub readback_round_offset: u32,
    pub revoke_after_claim: bool,
    pub readback_incarnation_offset: u64,
}

impl CortexDouble {
    pub fn new(rows: Vec<ScopedRow>) -> Self {
        Self {
            rows,
            polls: Cell::new(0),
            claims: 0,
            returns: 0,
            readback_round_offset: 0,
            revoke_after_claim: false,
            readback_incarnation_offset: 0,
        }
    }
}

impl CortexV2 for CortexDouble {
    type Error = FixtureError;

    fn get_mine(&self, path: &str, cursor: Option<&str>) -> Result<MinePage, Self::Error> {
        assert_eq!(path, "/v2/handoffs?mine=true");
        self.polls.set(self.polls.get() + 1);
        let start = cursor.map_or(0, |value| value.parse::<usize>().unwrap());
        let stop = (start + 100).min(self.rows.len());
        Ok(MinePage {
            rows: self.rows[start..stop].to_vec(),
            next: (stop < self.rows.len()).then(|| stop.to_string()),
        })
    }

    fn get_row(&self, id: &str) -> Result<Option<ScopedRow>, Self::Error> {
        let mut row = self.rows.iter().find(|item| item.row.id == id).cloned();
        if let Some(found) = &mut row
            && found.row.state == WorkState::Returned
        {
            found.row.round += self.readback_round_offset;
        }
        if let Some(found) = &mut row
            && found.row.state == WorkState::Claimed
            && let Some(claim) = &mut found.claim
        {
            claim.incarnation += self.readback_incarnation_offset;
        }
        Ok(row)
    }

    fn post_claim(
        &mut self,
        id: &str,
        round: u32,
        run_id: &str,
        key: &str,
    ) -> Result<MoveAck, Self::Error> {
        self.claims += 1;
        assert_eq!(key, CLAIM_KEY);
        let row = self
            .rows
            .iter_mut()
            .find(|r| r.row.id == id)
            .ok_or(FixtureError::Missing)?;
        if row.row.state != WorkState::Pending || row.row.round != round {
            return Err(FixtureError::InvalidTransition);
        }
        row.row.state = WorkState::Claimed;
        row.holder = Some(WORKER.into());
        let claim = Claim {
            row_id: id.into(),
            run_id: run_id.into(),
            round,
            incarnation: 23,
        };
        row.claim = Some(claim.clone());
        if self.revoke_after_claim {
            row.start_authorized = false;
        }
        Ok(MoveAck {
            claim,
            state: row.row.state,
        })
    }

    fn post_return(
        &mut self,
        claim: &Claim,
        key: &str,
        artifact: &EvidenceArtifact,
    ) -> Result<MoveAck, Self::Error> {
        self.returns += 1;
        assert_eq!(key, RETURN_KEY);
        let row = self
            .rows
            .iter_mut()
            .find(|r| r.row.id == claim.row_id)
            .ok_or(FixtureError::Missing)?;
        if row.row.state != WorkState::Claimed || row.claim.as_ref() != Some(claim) {
            return Err(FixtureError::InvalidTransition);
        }
        let size = match &artifact.location {
            EvidenceLocation::Reference(_) => 0,
            EvidenceLocation::InlineBase64(value) => {
                if value.len() > (INLINE_LIMIT / 3 + 1) * 4 {
                    return Err(FixtureError::InlineLimit);
                }
                let bytes = STANDARD
                    .decode(value)
                    .map_err(|_| FixtureError::InvalidBase64)?;
                if bytes.len() > INLINE_LIMIT {
                    return Err(FixtureError::InlineLimit);
                }
                let digest: [u8; 32] = Sha256::digest(&bytes).into();
                if digest != artifact.sha256 {
                    return Err(FixtureError::EvidenceHashMismatch);
                }
                bytes.len() as u64
            }
        };
        row.row.state = WorkState::Returned;
        row.latest_return = Some(CommittedProof {
            claim: claim.clone(),
            author: WORKER.into(),
            receipt: ReceiptProof {
                sha256: artifact.sha256,
                size,
            },
        });
        Ok(MoveAck {
            claim: claim.clone(),
            state: row.row.state,
        })
    }
}
