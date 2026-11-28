// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use nuvo_cortex::{
    Claim, CommittedReturn, CortexClient, ReturnEvidence, WorkKind, WorkRow, WorkState,
};

#[derive(Debug, Eq, PartialEq)]
enum FixtureError {
    MissingRow,
    NotActionable,
    Conflict,
}

/// A single synthetic scope, with in-memory claim and return readback.
struct TestClient {
    row: WorkRow,
    claim: Option<(String, Claim)>,
    returned: Option<(String, CommittedReturn)>,
}

impl TestClient {
    fn new(kind: WorkKind) -> Self {
        Self {
            row: WorkRow {
                id: "fixture-row".into(),
                round: 1,
                kind,
                state: WorkState::Pending,
            },
            claim: None,
            returned: None,
        }
    }
}

impl CortexClient for TestClient {
    type Error = FixtureError;

    fn list_mine(&self) -> Result<Vec<WorkRow>, Self::Error> {
        Ok(vec![self.row.clone()])
    }

    fn read_row(&self, row_id: &str) -> Result<Option<WorkRow>, Self::Error> {
        Ok((self.row.id == row_id).then(|| self.row.clone()))
    }

    fn claim(
        &mut self,
        row_id: &str,
        run_id: &str,
        idempotency_key: &str,
    ) -> Result<Claim, Self::Error> {
        let row = self.read_row(row_id)?.ok_or(FixtureError::MissingRow)?;
        if row.kind != WorkKind::Act {
            return Err(FixtureError::NotActionable);
        }
        if let Some((key, claim)) = &self.claim {
            return if key == idempotency_key && claim.run_id == run_id {
                Ok(claim.clone())
            } else {
                Err(FixtureError::Conflict)
            };
        }

        let claim = Claim {
            row_id: row.id,
            run_id: run_id.into(),
            round: row.round,
            incarnation: 1,
        };
        self.claim = Some((idempotency_key.into(), claim.clone()));
        self.row.state = WorkState::Claimed;
        Ok(claim)
    }

    fn read_return(&self, row_id: &str) -> Result<Option<CommittedReturn>, Self::Error> {
        Ok(self
            .returned
            .as_ref()
            .filter(|(_, result)| result.claim.row_id == row_id)
            .map(|(_, result)| result.clone()))
    }

    fn return_with_evidence(
        &mut self,
        claim: &Claim,
        evidence: &ReturnEvidence,
        idempotency_key: &str,
    ) -> Result<CommittedReturn, Self::Error> {
        if self.claim.as_ref().map(|(_, stored)| stored) != Some(claim) {
            return Err(FixtureError::Conflict);
        }
        if let Some((key, result)) = &self.returned {
            return if key == idempotency_key && &result.evidence == evidence {
                Ok(result.clone())
            } else {
                Err(FixtureError::Conflict)
            };
        }

        let result = CommittedReturn {
            claim: claim.clone(),
            evidence: evidence.clone(),
        };
        self.returned = Some((idempotency_key.into(), result.clone()));
        self.row.state = WorkState::Returned;
        Ok(result)
    }
}

#[test]
fn reads_claim_and_return_using_only_the_port() {
    let mut fixture = TestClient::new(WorkKind::Act);
    let client: &mut dyn CortexClient<Error = FixtureError> = &mut fixture;
    let rows = client.list_mine().unwrap();
    let row_id = &rows[0].id;
    assert_eq!(client.read_row(row_id).unwrap().as_ref(), rows.first());
    assert_eq!(client.read_return(row_id).unwrap(), None);

    let claim = client
        .claim(row_id, "fixture-run", "claim-attempt")
        .unwrap();
    assert_eq!(
        client.claim(row_id, "different-run", "claim-attempt"),
        Err(FixtureError::Conflict)
    );
    let evidence = ReturnEvidence {
        artifact_ref: "fixture-receipt".into(),
        receipt_sha256: [7; 32],
    };
    let committed = client
        .return_with_evidence(&claim, &evidence, "return-attempt")
        .unwrap();
    assert_eq!(client.read_return(row_id).unwrap(), Some(committed.clone()));
    assert_eq!(
        client.read_row(row_id).unwrap().unwrap().state,
        WorkState::Returned
    );
    assert_eq!(
        client
            .return_with_evidence(&claim, &evidence, "return-attempt")
            .unwrap(),
        committed
    );

    let conflicting = ReturnEvidence {
        receipt_sha256: [8; 32],
        ..evidence
    };
    assert_eq!(
        client.return_with_evidence(&claim, &conflicting, "return-attempt"),
        Err(FixtureError::Conflict)
    );
}

#[test]
fn refuses_non_act_rows_and_distinguishes_absence() {
    for kind in [WorkKind::Record, WorkKind::Decide, WorkKind::Unknown] {
        let mut client = TestClient::new(kind);
        assert_eq!(
            client.claim("fixture-row", "fixture-run", "claim-attempt"),
            Err(FixtureError::NotActionable)
        );
        assert_eq!(client.read_row("missing-row").unwrap(), None);
    }
}
