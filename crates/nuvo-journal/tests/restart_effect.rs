// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

use nuvo_journal::{EffectGate, EffectIntent, EffectObservation, EffectResult, Writer};
use nuvo_secrets::ExclusionFilter;
use serde_json::json;

const TIME: &str = "2026-11-28T04:46:00Z";
const RUN: &str = "01890abc-def0-7123-8abc-1234567890ab";
const KEY: &str = "01890abc-def0-7123-8abc-1234567890cd";
const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn acquire(root: &Path) -> Writer {
    Writer::acquire(
        root,
        json!({"mode":"standalone","run_id":RUN}),
        TIME,
        ExclusionFilter::default(),
    )
    .unwrap()
}

struct Target<'a>(&'a Path);

impl EffectGate for Target<'_> {
    fn inspect(&mut self, intent: &EffectIntent) -> EffectObservation {
        assert_eq!(intent.idempotency_key, KEY);
        if fs::read_to_string(self.0).is_ok_and(|v| v == KEY) {
            EffectObservation::Applied {
                observed_sha256: DIGEST.into(),
            }
        } else {
            EffectObservation::Uncertain
        }
    }

    fn retry(&mut self, _: &EffectIntent) -> EffectObservation {
        panic!("the committed effect must not execute again")
    }
}

#[test]
fn effect_child() {
    let Ok(root) = std::env::var("NUVO_SYNTHETIC_EFFECT_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let mut writer = acquire(root);
    writer
        .append_fact(
            "nuvo",
            "effect_intent",
            TIME,
            json!({
                "effect_id":"effect-1","idempotency_key":KEY,"turn_id":"turn-1","call_id":"call-1",
                "tool":"write","path":"fixture.txt","before_sha256":null,"intended_sha256":DIGEST
            }),
        )
        .unwrap();
    // The independent target accepts the effect and durably records its key.
    use std::io::Write;
    let mut business = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join("business"))
        .unwrap();
    business.write_all(KEY.as_bytes()).unwrap();
    business.sync_all().unwrap();
    std::process::exit(71);
}

#[test]
fn boundary_a_reopens_same_run_and_reconciles_one_effect_under_a_new_fence() {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let exit = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "effect_child"])
        .env("NUVO_SYNTHETIC_EFFECT_ROOT", root.path())
        .status()
        .unwrap();
    assert_eq!(exit.code(), Some(71));
    let mut resumed = acquire(root.path());
    assert_eq!(resumed.generation(), 2);
    assert!(
        Writer::acquire(
            root.path(),
            json!({"mode":"standalone","run_id":RUN}),
            TIME,
            ExclusionFilter::default()
        )
        .is_err()
    );
    let mut target = Target(&root.path().join("business"));
    assert_eq!(
        resumed
            .recover_effect("effect-1", TIME, &mut target)
            .unwrap(),
        EffectResult::Confirmed
    );
    assert_eq!(
        resumed
            .recover_effect("effect-1", TIME, &mut target)
            .unwrap(),
        EffectResult::Confirmed
    );
    assert_eq!(
        fs::read_to_string(root.path().join("business")).unwrap(),
        KEY
    );
    assert_eq!(
        resumed
            .events()
            .iter()
            .filter(|e| e["event"] == "effect_confirmed")
            .count(),
        1
    );
}

#[test]
fn rejected_credential_metadata_does_not_reach_journal_bytes() {
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let exact = "synthetic-resolved-file-label";
    let shaped = ["ghp_", &"x".repeat(30)].concat();
    let mut writer = Writer::acquire(
        root.path(),
        json!({"mode":"standalone","run_id":RUN}),
        TIME,
        ExclusionFilter::new([exact]).unwrap(),
    )
    .unwrap();
    for candidate in [exact, shaped.as_str()] {
        assert!(writer.append_fact("nuvo", "effect_intent", TIME, json!({
            "effect_id":"effect-1","idempotency_key":KEY,"turn_id":"turn-1","call_id":"call-1",
            "tool":"write","path":format!("fixture/{candidate}"),"before_sha256":null,"intended_sha256":DIGEST
        })).is_err());
    }
    assert_eq!(writer.events().len(), 1);
    let journal = fs::read_to_string(root.path().join(format!("run-{RUN}/journal.jsonl"))).unwrap();
    assert!(!journal.contains(exact));
    assert!(!journal.contains(&shaped));
}
