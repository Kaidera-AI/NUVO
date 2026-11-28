// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod support;

use nuvo_cortex::{
    Claim, EvidenceArtifact, EvidenceLocation, HandoffClass, ReceiptProof, Scope, ScopedCortex,
    ScopedRow, WorkKind,
};
use nuvo_loop::{
    DirectLoop, DirectRequest, LoopError, LoopOutcome, PreparedClaim, PreparedReturn, RunDriver,
    RunMode, WorkLoop,
};
use support::{CLAIM_KEY, CortexDouble, PROJECT, RETURN_KEY, ROLE, RUN, WORKER, row};

#[derive(Default)]
struct Engine {
    prepared: Vec<String>,
    turns: Vec<String>,
    confirmed: u32,
}

impl RunDriver for Engine {
    type Error = ();

    fn prepare_claim(&mut self, row: &ScopedRow) -> Result<PreparedClaim, Self::Error> {
        self.prepared.push(row.row.id.clone());
        Ok(PreparedClaim {
            run_id: RUN.into(),
            key: CLAIM_KEY.into(),
        })
    }

    fn execute_claimed(&mut self, claim: &Claim) -> Result<PreparedReturn, Self::Error> {
        self.turns.push(claim.row_id.clone());
        Ok(PreparedReturn {
            artifact: EvidenceArtifact {
                location: EvidenceLocation::Reference("fixture-receipt".into()),
                sha256: [7; 32],
            },
            size: 0,
            key: RETURN_KEY.into(),
        })
    }

    fn record_confirmed(&mut self, _: &Claim, proof: &ReceiptProof) -> Result<(), Self::Error> {
        assert_eq!(
            proof,
            &ReceiptProof {
                sha256: [7; 32],
                size: 0
            }
        );
        self.confirmed += 1;
        Ok(())
    }
}

fn harness(rows: Vec<ScopedRow>) -> DirectLoop<CortexDouble, Engine> {
    let scope = Scope::new(PROJECT, ROLE, WORKER).unwrap();
    DirectLoop::new(
        ScopedCortex::new(scope, CortexDouble::new(rows)),
        Engine::default(),
    )
}

#[test]
fn idle_and_non_act_rows_cost_no_turn_or_mutation() {
    let mut held = row(5, WorkKind::Act);
    held.start_authorized = false;
    let mut wrong_role = row(6, WorkKind::Act);
    wrong_role.role = "other-role".into();
    let mut non_task = row(7, WorkKind::Act);
    non_task.class = HandoffClass::Other;
    let mut loop_ = harness(vec![
        row(1, WorkKind::Record),
        row(2, WorkKind::Decide),
        row(3, WorkKind::Unknown),
        held,
        wrong_role,
        non_task,
    ]);
    assert!(matches!(
        loop_
            .run_once(RunMode::DirectCortex, DirectRequest::Next)
            .unwrap(),
        LoopOutcome::Idle
    ));
    let (client, engine) = loop_.into_parts();
    let double = client.into_transport();
    assert_eq!(double.polls.get(), 1);
    assert_eq!((double.claims, double.returns), (0, 0));
    assert!(engine.prepared.is_empty() && engine.turns.is_empty());
}

#[test]
fn scans_past_one_hundred_records_and_stops_after_one_return() {
    let mut rows: Vec<_> = (1..=100).map(|i| row(i, WorkKind::Record)).collect();
    rows.push(row(102, WorkKind::Act));
    rows.push(row(101, WorkKind::Act));
    let expected = rows.last().unwrap().row.id.clone();
    let mut loop_ = harness(rows);
    let outcome = loop_
        .run_once(RunMode::DirectCortex, DirectRequest::Next)
        .unwrap();
    assert!(matches!(outcome, LoopOutcome::Returned { claim, .. } if claim.row_id == expected));
    let (client, engine) = loop_.into_parts();
    let double = client.into_transport();
    assert_eq!(double.polls.get(), 2);
    assert_eq!((double.claims, double.returns, engine.confirmed), (1, 1, 1));
    assert_eq!(engine.turns, vec![expected]);
}

#[test]
fn explicit_non_act_is_refused_and_integrated_never_uses_direct_client() {
    let record = row(1, WorkKind::Record);
    let id = record.row.id.clone();
    let mut loop_ = harness(vec![record, row(2, WorkKind::Act)]);
    assert!(matches!(
        loop_.run_once(RunMode::DirectCortex, DirectRequest::Exact(id)),
        Err(LoopError::NotEligible)
    ));
    assert!(matches!(
        loop_.run_once(RunMode::KosIntegrated, DirectRequest::Next),
        Err(LoopError::Mode)
    ));
    let (client, engine) = loop_.into_parts();
    let double = client.into_transport();
    assert_eq!(
        (double.claims, double.returns, double.polls.get()),
        (0, 0, 0)
    );
    assert!(engine.turns.is_empty());
}

#[test]
fn return_readback_for_a_different_round_is_not_completion() {
    let work = row(1, WorkKind::Act);
    let mut double = CortexDouble::new(vec![work]);
    double.readback_round_offset = 1;
    let scope = Scope::new(PROJECT, ROLE, WORKER).unwrap();
    let mut loop_ = DirectLoop::new(ScopedCortex::new(scope, double), Engine::default());
    assert!(matches!(
        loop_.run_once(RunMode::DirectCortex, DirectRequest::Next),
        Err(LoopError::Cortex(_))
    ));
    let (client, engine) = loop_.into_parts();
    let double = client.into_transport();
    assert_eq!((double.claims, double.returns, engine.confirmed), (1, 1, 0));
}

#[test]
fn revoked_start_authority_between_claim_and_readback_prevents_turn() {
    let mut double = CortexDouble::new(vec![row(1, WorkKind::Act)]);
    double.revoke_after_claim = true;
    let scope = Scope::new(PROJECT, ROLE, WORKER).unwrap();
    let mut loop_ = DirectLoop::new(ScopedCortex::new(scope, double), Engine::default());
    assert!(matches!(
        loop_.run_once(RunMode::DirectCortex, DirectRequest::Next),
        Err(LoopError::Cortex(
            nuvo_cortex::CortexError::ClaimUnconfirmed
        ))
    ));
    let (client, engine) = loop_.into_parts();
    let double = client.into_transport();
    assert_eq!((double.claims, double.returns), (1, 0));
    assert!(engine.turns.is_empty());
}

#[test]
fn a_different_incarnation_cannot_release_a_turn_or_return() {
    let mut double = CortexDouble::new(vec![row(1, WorkKind::Act)]);
    double.readback_incarnation_offset = 1;
    let scope = Scope::new(PROJECT, ROLE, WORKER).unwrap();
    let mut loop_ = DirectLoop::new(ScopedCortex::new(scope, double), Engine::default());
    assert!(matches!(
        loop_.run_once(RunMode::DirectCortex, DirectRequest::Next),
        Err(LoopError::Cortex(
            nuvo_cortex::CortexError::ClaimUnconfirmed
        ))
    ));
    let (client, engine) = loop_.into_parts();
    assert!(engine.turns.is_empty());
    assert_eq!(client.into_transport().returns, 0);
}
