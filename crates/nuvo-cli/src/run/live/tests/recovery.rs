// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::*;
use nuvo_provider::ResponseDisposition;
use std::path::Path;

#[derive(Default)]
struct FixturePort {
    original_claim_key: Option<String>,
    original_return: Option<PreparedReturn>,
    claim_checks: usize,
    return_checks: usize,
}

impl RecoveryPort for FixturePort {
    fn recover_claim(
        &mut self,
        _: &Claim,
        key: Option<&str>,
        _: &str,
        gate: &impl MutationGate,
    ) -> Result<(), RunError> {
        let _permit = gate.acquire().ok_or(RunError::Held)?;
        assert_eq!(key, self.original_claim_key.as_deref());
        self.claim_checks += 1;
        Ok(())
    }

    fn reconcile_return(
        &mut self,
        claim: &Claim,
        intent: PendingReturn<'_>,
        gate: &impl MutationGate,
    ) -> Result<Option<CommittedEvidence>, RecoveryError> {
        let _permit = gate.acquire().ok_or(RecoveryError::Unconfirmed)?;
        self.return_checks += 1;
        if let Some(original) = &self.original_return {
            let EvidenceLocation::InlineBase64(bytes) = &original.artifact.location else {
                panic!("expected inline evidence");
            };
            assert_eq!(intent.key, original.key);
            assert_eq!(intent.receipt.sha256, original.artifact.sha256);
            assert_eq!(
                intent.receipt.canonical_json,
                STANDARD.decode(bytes).unwrap()
            );
        }
        Ok(Some(CommittedEvidence {
            row_id: claim.row_id.clone(),
            run_id: claim.run_id.clone(),
            author: "worker@fixture".into(),
            round: u64::from(claim.round),
            incarnation: claim.incarnation,
            receipt_sha256: intent.receipt.digest_hex(),
            receipt_size: intent.receipt.canonical_json.len() as u64,
        }))
    }
}

#[derive(Default)]
struct CompletedProvider(usize);

impl Provider for CompletedProvider {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<ModelResponse, Refusal> {
        self.0 += 1;
        Ok(ModelResponse {
            wire: request.wire,
            provider: "fixture".into(),
            served_model: "requested".into(),
            usage: nuvo_provider::Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
            disposition: ResponseDisposition::Final,
            output: json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Finished"}]}]),
        })
    }
}

fn with_run(test: impl FnOnce(Driver<'_, CompletedProvider>, ScopedRow, &Path)) {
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
    let driver = Driver::new(
        CompletedProvider::default(),
        WorkspaceGuard::open(root, &[Rule::File("task.md")], &[], &[]).unwrap(),
        File::open(root).unwrap(),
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
            id: row_id,
            round: 7,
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
    test(driver, row, root);
}

#[test]
fn recovery_claim_intent_survives_missing_ack() {
    with_run(|mut driver, row, _| {
        let prepared = driver.prepare_claim(&row).ok().expect("durable intent");
        drop(driver.current.take());
        let writer = driver.writer(&row.row.id, &prepared.run_id).ok().unwrap();
        let mut cortex = FixturePort {
            original_claim_key: Some(prepared.key),
            ..FixturePort::default()
        };
        driver
            .recover_writer(&row.row.id, prepared.run_id.clone(), writer, &mut cortex)
            .ok()
            .expect("recover one claim and turn");
        assert_eq!((cortex.claim_checks, cortex.return_checks), (1, 1));
        let writer = driver.writer(&row.row.id, &prepared.run_id).ok().unwrap();
        for kind in ["claimed", "turn_started", "model_settled", "returned"] {
            assert!(
                unique_fact(&writer, kind).ok().flatten().is_some(),
                "{kind}"
            );
        }
        let (_, already_returned) = driver
            .recover_writer(&row.row.id, prepared.run_id, writer, &mut cortex)
            .ok()
            .unwrap();
        assert!(already_returned);
        assert_eq!((cortex.claim_checks, cortex.return_checks), (1, 1));
    });
}

#[test]
fn recovery_return_intent_survives_missing_post() {
    with_run(|mut driver, row, _| {
        let prepared = driver.prepare_claim(&row).ok().expect("durable intent");
        let claim = Claim {
            row_id: row.row.id.clone(),
            run_id: prepared.run_id.clone(),
            round: row.row.round,
            incarnation: u64::from(row.row.round) + 1,
        };
        let original_return = driver
            .execute_claimed(&claim)
            .ok()
            .expect("sealed and staged return");
        drop(driver.current.take());
        let writer = driver.writer(&row.row.id, &prepared.run_id).ok().unwrap();
        let mut cortex = FixturePort {
            original_return: Some(original_return),
            ..FixturePort::default()
        };
        assert!(
            driver
                .recover_writer(&row.row.id, prepared.run_id, writer, &mut cortex)
                .is_ok()
        );
        assert_eq!((cortex.claim_checks, cortex.return_checks), (0, 1));
    });
}

#[test]
fn recovery_changed_task_and_legacy_intent_stay_held() {
    for legacy in [false, true] {
        with_run(|mut driver, row, root| {
            let run = if legacy {
                let run = Uuid::now_v7().to_string();
                driver.reserve(&row.row.id, &run).ok().unwrap();
                let mut writer = driver.writer(&row.row.id, &run).ok().unwrap();
                record(
                    &mut writer,
                    "accepted",
                    json!({"source":"operator","profile_sha256":driver.profile().ok().unwrap()}),
                )
                .ok()
                .unwrap();
                record(
                    &mut writer,
                    "claim_intent",
                    json!({"idempotency_key":Uuid::now_v7().to_string()}),
                )
                .ok()
                .unwrap();
                run
            } else {
                let prepared = driver.prepare_claim(&row).ok().unwrap();
                drop(driver.current.take());
                fs::write(root.join("task.md"), "Changed after intent").unwrap();
                prepared.run_id
            };
            let mut cortex = FixturePort::default();
            assert!(matches!(
                driver.recover(&row.row.id, &mut cortex),
                Err(RunError::Held)
            ));
            assert_eq!((cortex.claim_checks, cortex.return_checks), (0, 0));
            let writer = driver.writer(&row.row.id, &run).ok().unwrap();
            assert!(
                unique_fact(&writer, "turn_started")
                    .ok()
                    .flatten()
                    .is_none()
            );
        });
    }
}

#[test]
fn recovery_keeps_the_persisted_revoke_before_claim_replay() {
    with_run(|mut driver, row, _| {
        let prepared = driver.prepare_claim(&row).ok().unwrap();
        assert!(crate::control::stop(&driver.root, &prepared.run_id, "security_revoke").is_ok());
        drop(driver.current.take());
        let mut cortex = FixturePort::default();
        assert!(matches!(
            driver.recover(&row.row.id, &mut cortex),
            Err(RunError::Held)
        ));
        assert_eq!((cortex.claim_checks, cortex.return_checks), (0, 0));
        let writer = driver.writer(&row.row.id, &prepared.run_id).ok().unwrap();
        assert!(
            unique_fact(&writer, "turn_started")
                .ok()
                .flatten()
                .is_none()
        );
    });
}

#[test]
fn recovery_revoke_during_final_claim_read_prevents_post() {
    use std::cell::Cell;

    use nuvo_cortex::{CortexV2, MinePage, MoveAck};

    struct RevokingRead<'a> {
        root: File,
        run: &'a str,
        offer: ScopedRow,
        reads: &'a Cell<usize>,
        posts: &'a Cell<usize>,
    }

    impl CortexV2 for RevokingRead<'_> {
        type Error = RunError;

        fn get_mine(&self, _: &str, _: Option<&str>) -> Result<MinePage, RunError> {
            unreachable!("the fixture reconciles an exact row");
        }

        fn get_row(&self, id: &str) -> Result<Option<ScopedRow>, RunError> {
            assert_eq!(id, self.offer.row.id);
            self.reads.set(self.reads.get() + 1);
            assert!(crate::control::stop(&self.root, self.run, "security_revoke").is_ok());
            Ok(Some(self.offer.clone()))
        }

        fn post_claim(&mut self, _: &str, _: u32, _: &str, _: &str) -> Result<MoveAck, RunError> {
            self.posts.set(self.posts.get() + 1);
            Err(RunError::Held)
        }

        fn post_return(
            &mut self,
            _: &Claim,
            _: &str,
            _: &EvidenceArtifact,
        ) -> Result<MoveAck, RunError> {
            unreachable!("a revoked claim never reaches return");
        }
    }

    struct LastReadPort<'a>(Option<RevokingRead<'a>>);

    impl RecoveryPort for LastReadPort<'_> {
        fn recover_claim(
            &mut self,
            claim: &Claim,
            key: Option<&str>,
            _: &str,
            gate: &impl MutationGate,
        ) -> Result<(), RunError> {
            let transport = self.0.take().unwrap();
            let offer = transport.offer.clone();
            let scope = Scope::new(
                &offer.project,
                &offer.role,
                offer.assignee.as_deref().unwrap(),
            )
            .unwrap();
            ScopedCortex::new(scope, transport)
                .claim_with_gate(&offer, &claim.run_id, key.unwrap(), gate)
                .map(|_| ())
                .map_err(|_| RunError::Held)
        }

        fn reconcile_return(
            &mut self,
            _: &Claim,
            _: PendingReturn<'_>,
            _: &impl MutationGate,
        ) -> Result<Option<CommittedEvidence>, RecoveryError> {
            unreachable!("a revoked claim never executes");
        }
    }

    with_run(|mut driver, row, _| {
        let prepared = driver.prepare_claim(&row).ok().unwrap();
        drop(driver.current.take());
        let reads = Cell::new(0);
        let posts = Cell::new(0);
        let row_id = row.row.id.clone();
        let mut cortex = LastReadPort(Some(RevokingRead {
            root: driver.root.try_clone().unwrap(),
            run: &prepared.run_id,
            offer: row,
            reads: &reads,
            posts: &posts,
        }));
        assert!(matches!(
            driver.recover(&row_id, &mut cortex),
            Err(RunError::Held)
        ));
        assert_eq!(reads.get(), 1);
        assert_eq!(
            posts.get(),
            0,
            "the final read persisted a revoke before POST"
        );
        let writer = driver.writer(&row_id, &prepared.run_id).ok().unwrap();
        assert!(
            unique_fact(&writer, "turn_started")
                .ok()
                .flatten()
                .is_none()
        );
    });
}

#[test]
fn direct_mutation_permit_holds_the_revoke_mailbox_lock() {
    with_run(|mut driver, row, root| {
        let prepared = driver.prepare_claim(&row).ok().unwrap();
        let gate = driver.claim_gate();
        let permits = gate.acquire().expect("the active claim can dispatch");
        let other = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.join(format!("run-{}/turn-control.lock", prepared.run_id)))
            .unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(permits);
        assert!(crate::control::stop(&driver.root, &prepared.run_id, "security_revoke").is_ok());
        assert!(gate.acquire().is_none());
    });
}
