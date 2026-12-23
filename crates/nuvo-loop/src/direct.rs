// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use nuvo_cortex::{
    Claim, CortexError, CortexV2, EvidenceArtifact, MutationGate, ReceiptProof, ScopedCortex,
    ScopedRow,
};

use crate::{RunMode, WorkLoop};

pub enum DirectRequest {
    Next,
    Exact(String),
}

pub struct PreparedClaim {
    pub run_id: String,
    pub key: String,
}

pub struct PreparedReturn {
    pub artifact: EvidenceArtifact,
    pub size: u64,
    pub key: String,
}

/// Engine/journal seam for direct execution. The tests exercise it with a
/// test double. A real driver must have an admitted binding before preparing
/// any claim or releasing work to a model.
pub trait RunDriver {
    type Error;

    /// Commit the run identity and claim intent before the client can mutate.
    /// Recovery of an uncertain prior mutation belongs to its durable run.
    fn prepare_claim(&mut self, row: &ScopedRow) -> Result<PreparedClaim, Self::Error>;

    fn claim_gate(&self) -> impl MutationGate {}

    /// Commit the verified claim before releasing a turn. Seal the filtered
    /// receipt and commit the return intent before exposing this result.
    fn execute_claimed(&mut self, claim: &Claim) -> Result<PreparedReturn, Self::Error>;

    fn return_gate(&self) -> impl MutationGate {}

    /// Append the confirmed return observation after authoritative readback.
    fn record_confirmed(&mut self, claim: &Claim, proof: &ReceiptProof) -> Result<(), Self::Error>;
}

pub enum LoopOutcome {
    Idle,
    Returned { claim: Claim, proof: ReceiptProof },
}

#[derive(Debug, Eq, PartialEq)]
pub enum LoopError<C, R> {
    Mode,
    NotEligible,
    ReusedMutationKey,
    Cortex(CortexError<C>),
    Driver(R),
}

/// Performs one supervised dispatch. The caller may poll again for continuous
/// mode. One invocation can start at most one eligible ACT task.
pub struct DirectLoop<T, D> {
    cortex: ScopedCortex<T>,
    driver: D,
}

impl<T, D> DirectLoop<T, D> {
    pub fn new(cortex: ScopedCortex<T>, driver: D) -> Self {
        Self { cortex, driver }
    }

    pub fn into_parts(self) -> (ScopedCortex<T>, D) {
        (self.cortex, self.driver)
    }
}

impl<T: CortexV2, D: RunDriver> WorkLoop for DirectLoop<T, D> {
    type Work = DirectRequest;
    type Outcome = LoopOutcome;
    type Error = LoopError<T::Error, D::Error>;

    fn run_once(&mut self, mode: RunMode, work: DirectRequest) -> Result<LoopOutcome, Self::Error> {
        if mode != RunMode::DirectCortex {
            return Err(LoopError::Mode);
        }
        let offer = match work {
            DirectRequest::Next => {
                let Some(offer) = self.cortex.next_eligible().map_err(LoopError::Cortex)? else {
                    return Ok(LoopOutcome::Idle);
                };
                offer
            }
            DirectRequest::Exact(id) => self
                .cortex
                .exact_eligible(&id)
                .map_err(LoopError::Cortex)?
                .ok_or(LoopError::NotEligible)?,
        };
        let requested = self
            .driver
            .prepare_claim(&offer)
            .map_err(LoopError::Driver)?;
        let claim = self
            .cortex
            .claim_with_gate(
                &offer,
                &requested.run_id,
                &requested.key,
                &self.driver.claim_gate(),
            )
            .map_err(LoopError::Cortex)?;
        let result = self
            .driver
            .execute_claimed(&claim)
            .map_err(LoopError::Driver)?;
        if result.key == requested.key {
            return Err(LoopError::ReusedMutationKey);
        }
        let proof = self
            .cortex
            .return_and_readback_with_gate(
                &claim,
                &result.artifact,
                result.size,
                &result.key,
                &self.driver.return_gate(),
            )
            .map_err(LoopError::Cortex)?;
        self.driver
            .record_confirmed(&claim, &proof)
            .map_err(LoopError::Driver)?;
        Ok(LoopOutcome::Returned { claim, proof })
    }
}
