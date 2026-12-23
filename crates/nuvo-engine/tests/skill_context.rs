// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    rc::Rc,
    time::Duration,
};

use nuvo_engine::{
    EngineError, NativeEngine, RunInput, RunOutcome, SkillRoot, SkillRootRef, SkillSource, utc_now,
};
use nuvo_guard::{GuardRefusal, Rule, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_provider::{ModelRequest, ModelResponse, Provider, Refusal, Usage, WireFormat};
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SKILL: &str = "Synthetic skill text for a guarded context.";
const SLUG: &str = "fixture-skill";
const CREDENTIAL: &str = "fixture-private-skill-value";
const IDENTITY: &str = "01890abc-def0-7123-8abc-1234567890a9";

struct Stub {
    calls: Rc<RefCell<Vec<Value>>>,
    fail: bool,
    expires_on_reply: Option<Rc<Cell<bool>>>,
}

impl Provider for Stub {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<Self::Response, Self::Error> {
        self.calls
            .borrow_mut()
            .push(serde_json::from_slice(request.input).unwrap());
        if self.fail {
            return Err(Refusal::Unavailable);
        }
        let (disposition, output) = if let Some(expired) = &self.expires_on_reply {
            expired.set(true);
            (
                nuvo_provider::ResponseDisposition::Continue,
                json!([{
                    "type":"function_call","call_id":"write-fixture","name":"write",
                    "arguments":json!({"path":"story.txt","text":"late"}).to_string(),
                }]),
            )
        } else {
            (
                nuvo_provider::ResponseDisposition::Final,
                json!([{"type":"message","content":[{"type":"output_text","text":"Done."}]}]),
            )
        };
        Ok(ModelResponse {
            disposition,
            wire: request.wire,
            provider: "fixture".into(),
            served_model: "served".into(),
            output,
            usage: Usage {
                input_tokens: 4,
                output_tokens: 2,
            },
        })
    }
}

fn input() -> RunInput<'static> {
    RunInput {
        task_id: "task-1",
        task: "Complete the synthetic fixture.",
        turn_id: "turn-1",
        wire: WireFormat::OpenAiResponses,
        provider: "fixture",
        requested_model: "requested",
        profile_sha256: None,
    }
}

struct Fixture {
    _workspace: tempfile::TempDir,
    journal: tempfile::TempDir,
    root: std::path::PathBuf,
    calls: Rc<RefCell<Vec<Value>>>,
}

impl Fixture {
    fn new() -> Self {
        let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let journal = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = workspace.path().canonicalize().unwrap();
        Self {
            _workspace: workspace,
            journal,
            root,
            calls: Rc::default(),
        }
    }

    fn writer(&self) -> Writer {
        Writer::acquire(
            &self.journal.path().canonicalize().unwrap(),
            json!({"mode":"standalone","run_id":IDENTITY}),
            &utc_now().unwrap(),
            ExclusionFilter::new([CREDENTIAL]).unwrap(),
        )
        .unwrap()
    }

    fn engine(&self, read: &[Rule<'_>], protected: &[Rule<'_>], fail: bool) -> NativeEngine<Stub> {
        let guard = WorkspaceGuard::open(&self.root, read, &[], protected).unwrap();
        NativeEngine::new(
            Stub {
                calls: self.calls.clone(),
                fail,
                expires_on_reply: None,
            },
            guard,
        )
    }

    fn write_skill(&self, root: &str, body: &str) {
        let directory = self.root.join(root).join(SLUG);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("SKILL.md"), body).unwrap();
    }

    fn lock_digest(&self, path: &str) -> Option<String> {
        fs::read(self.root.join(path).join("skills-lock.json"))
            .ok()
            .map(|lock| format!("{:x}", Sha256::digest(lock)))
    }

    fn write_lock(&self, root: &str, hash: &str) {
        let root = self.root.join(root);
        fs::create_dir_all(&root).unwrap();
        let lock = json!({"version":2,"skills":{(SLUG):{"computedHash":hash}}});
        fs::write(root.join("skills-lock.json"), lock.to_string()).unwrap();
    }
}

fn events(writer: &Writer, kind: &str) -> Vec<Value> {
    writer
        .events()
        .iter()
        .filter(|event| event["event"] == kind)
        .cloned()
        .collect()
}

fn hash(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

fn refuse(
    fixture: &Fixture,
    engine: &mut NativeEngine<Stub>,
    root: Option<&str>,
    slug: &str,
    expected: &str,
) {
    let mut writer = fixture.writer();
    let lock_digest = root.and_then(|path| fixture.lock_digest(path));
    let source = root.map(|path| SkillRoot {
        path,
        lock_sha256: lock_digest.as_deref(),
    });
    let outcome = engine
        .run_with_skill(&mut writer, input(), source, slug)
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Failed(_)));
    assert!(fixture.calls.borrow().is_empty());
    assert!(events(&writer, "skill_loaded").is_empty());
    assert!(events(&writer, "skill_dropped").is_empty());
    let refused = events(&writer, "refused");
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0]["data"]["code"], expected);
    assert_eq!(refused[0]["data"]["stage"], "skill");
}

#[test]
fn unnamed_task_runs_with_no_skills_scope_or_lock() {
    let f = Fixture::new();
    let mut writer = f.writer();
    let outcome = f.engine(&[], &[], false).run(&mut writer, input()).unwrap();
    let RunOutcome::Completed(receipt) = outcome else {
        panic!("expected a completed task");
    };
    let document: Value = serde_json::from_slice(&receipt.canonical_json).unwrap();
    assert_eq!(document["skills_loaded"], json!([]));
    assert_eq!(f.calls.borrow().len(), 1);
    assert!(events(&writer, "skill_loaded").is_empty());
    assert!(events(&writer, "skill_dropped").is_empty());
}

#[test]
fn named_skill_is_supplied_and_receipt_binds_its_load_and_drop() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let mut writer = f.writer();
    let outcome = f
        .engine(&[Rule::Tree("skills")], &[], false)
        .run_with_skill(
            &mut writer,
            input(),
            Some(SkillRoot {
                path: "skills",
                lock_sha256: f.lock_digest("skills").as_deref(),
            }),
            SLUG,
        )
        .unwrap();
    let RunOutcome::Completed(receipt) = outcome else {
        panic!("expected a completed task");
    };
    assert_eq!(f.calls.borrow()[0]["input"][0]["content"], SKILL);
    assert_eq!(f.calls.borrow()[0]["input"][1]["content"], input().task);
    let loaded = events(&writer, "skill_loaded");
    let dropped = events(&writer, "skill_dropped");
    let inputs = events(&writer, "input_recorded");
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[1]["data"]["kind"], "skill");
    assert_eq!(inputs[1]["data"]["sha256"], hash(SKILL));
    assert!(inputs[1]["seq"].as_u64() < loaded[0]["seq"].as_u64());
    assert_eq!(loaded.len(), 1);
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0]["data"]["reason"], "task_completed");
    assert!(loaded[0]["seq"].as_u64() < events(&writer, "model_settled")[0]["seq"].as_u64());
    assert!(dropped[0]["seq"].as_u64() < events(&writer, "run_terminal")[0]["seq"].as_u64());
    let document: Value = serde_json::from_slice(&receipt.canonical_json).unwrap();
    assert_eq!(
        document["skills_loaded"],
        json!([{
            "task_id":"task-1","slug":SLUG,"sha256":hash(SKILL),
            "loaded_seq":loaded[0]["seq"],"dropped_seq":dropped[0]["seq"],
        }])
    );
    assert!(
        !String::from_utf8(receipt.canonical_json)
            .unwrap()
            .contains(SKILL)
    );
    assert!(
        !serde_json::to_string(writer.events())
            .unwrap()
            .contains(SKILL)
    );
}

#[test]
fn managed_skill_admits_exact_bytes_and_receipts_the_bundle_drop() {
    let f = Fixture::new();
    let digest = "ba68ac9d1efd395e7e568127324fc9bffa2c1292b2816f20e5a93cd8e299b04a";
    let path = format!("seat/example/{SLUG}/{digest}");
    let root = f.root.join(&path);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("SKILL.md"), "# Skill\n").unwrap();
    fs::set_permissions(root.join("SKILL.md"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    let mut writer = f.writer();
    let outcome = f
        .engine(&[Rule::Tree(&path)], &[], false)
        .run_with_skill_source_in_window(
            &mut writer,
            input(),
            SkillSource::Managed(SkillRootRef {
                path: &path,
                bundle_sha256: digest,
            }),
            SLUG,
            &|| Some(Duration::MAX),
        );
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
    let RunOutcome::Completed(receipt) = outcome.unwrap() else {
        panic!("expected verified managed skill");
    };
    assert_eq!(f.calls.borrow()[0]["input"][0]["content"], "# Skill\n");
    assert_eq!(
        events(&writer, "input_recorded")[1]["data"]["sha256"],
        hash("# Skill\n")
    );
    assert_eq!(
        events(&writer, "skill_dropped")[0]["data"]["reason"],
        "task_completed"
    );
    let document: Value = serde_json::from_slice(&receipt.canonical_json).unwrap();
    assert_eq!(document["skills_loaded"][0]["sha256"], digest);
    assert!(document["skills_loaded"][0]["dropped_seq"].is_u64());
    assert_eq!(fs::read(root.join("SKILL.md")).unwrap(), b"# Skill\n");
}

#[test]
fn invalid_or_missing_pin_is_refused_before_provider_use() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash("different bytes"));
    let mut engine = f.engine(&[Rule::Tree("skills")], &[], false);
    refuse(&f, &mut engine, Some("skills"), SLUG, "skill_pin_mismatch");

    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    fs::write(
        f.root.join("skills/skills-lock.json"),
        br#"{"version":2,"skills":{}}"#,
    )
    .unwrap();
    let mut engine = f.engine(&[Rule::Tree("skills")], &[], false);
    refuse(&f, &mut engine, Some("skills"), SLUG, "skill_pin_missing");
}

#[test]
fn a_path_slug_or_parent_component_is_refused() {
    for slug in [
        "fixture-skill/SKILL.md",
        "../fixture-skill",
        "..",
        "fixture--skill",
    ] {
        let f = Fixture::new();
        let mut engine = f.engine(&[Rule::Tree(".")], &[], false);
        refuse(&f, &mut engine, Some("skills"), slug, "skill_invalid_slug");
    }

    let f = Fixture::new();
    let mut engine = f.engine(&[Rule::Tree(".")], &[], false);
    refuse(
        &f,
        &mut engine,
        Some("skills/../elsewhere"),
        SLUG,
        "skill_path_denied",
    );
}

#[test]
fn symlink_in_the_lock_root_or_body_is_refused() {
    for relative in [
        "skills",
        "skills/skills-lock.json",
        "skills/fixture-skill",
        "skills/fixture-skill/SKILL.md",
    ] {
        let f = Fixture::new();
        f.write_skill("outside", SKILL);
        f.write_lock("outside", &hash(SKILL));
        if relative != "skills" {
            f.write_skill("skills", SKILL);
            f.write_lock("skills", &hash(SKILL));
        }
        let link = f.root.join(relative);
        if link.is_dir() {
            fs::remove_dir_all(&link).unwrap();
        } else if link.is_file() {
            fs::remove_file(&link).unwrap();
        }
        let outside = f
            .root
            .join(Path::new(relative).strip_prefix("skills").unwrap());
        let real = f
            .root
            .join("outside")
            .join(outside.strip_prefix(&f.root).unwrap());
        symlink(real, link).unwrap();
        let mut engine = f.engine(&[Rule::Tree("skills")], &[], false);
        refuse(&f, &mut engine, Some("skills"), SLUG, "skill_path_denied");
    }
}

#[test]
fn approved_root_keeps_read_scope_and_the_deny_floor() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let mut engine = f.engine(&[Rule::File("skills/skills-lock.json")], &[], false);
    refuse(&f, &mut engine, Some("skills"), SLUG, "skill_path_denied");

    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let mut engine = f.engine(
        &[Rule::Tree("skills")],
        &[Rule::File("skills/fixture-skill/SKILL.md")],
        false,
    );
    refuse(&f, &mut engine, Some("skills"), SLUG, "skill_path_denied");

    let f = Fixture::new();
    let mut engine = f.engine(&[Rule::Tree(".")], &[], false);
    refuse(&f, &mut engine, Some(".env"), SLUG, "skill_path_denied");
}

#[test]
fn excluded_content_never_reaches_provider_and_failure_drops_valid_context() {
    let f = Fixture::new();
    f.write_skill("skills", CREDENTIAL);
    f.write_lock("skills", &hash(CREDENTIAL));
    let mut engine = f.engine(&[Rule::Tree("skills")], &[], false);
    refuse(&f, &mut engine, Some("skills"), SLUG, "skill_load_failed");

    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let mut writer = f.writer();
    let outcome = f
        .engine(&[Rule::Tree("skills")], &[], true)
        .run_with_skill(
            &mut writer,
            input(),
            Some(SkillRoot {
                path: "skills",
                lock_sha256: f.lock_digest("skills").as_deref(),
            }),
            SLUG,
        )
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Failed(_)));
    assert_eq!(
        events(&writer, "skill_dropped")[0]["data"]["reason"],
        "task_failed"
    );
}

#[test]
fn restart_records_lost_context_once_without_resuming_the_model_turn() {
    let f = Fixture::new();
    let mut writer = f.writer();
    let now = utc_now().unwrap();
    for (event, data) in [
        ("accepted", json!({"source":"operator"})),
        (
            "turn_started",
            json!({
                "turn_id":"turn-1","turn_index":1,
                "chosen_model":{"wire":"openai-responses","provider":"fixture","model":"requested"}
            }),
        ),
        (
            "skill_loaded",
            json!({"task_id":"task-1","slug":SLUG,"sha256":hash(SKILL)}),
        ),
    ] {
        writer.append_fact("nuvo", event, &now, data).unwrap();
    }
    drop(writer);

    let mut writer = f.writer();
    let mut engine = f.engine(&[], &[], false);
    for _ in 0..2 {
        assert!(matches!(
            engine.run(&mut writer, input()),
            Err(EngineError::ExistingRun)
        ));
    }
    let dropped = events(&writer, "skill_dropped");
    assert_eq!(dropped.len(), 1);
    assert_eq!(dropped[0]["data"]["reason"], "reconciled_on_restart");
    assert!(f.calls.borrow().is_empty());
}

#[test]
fn pinned_source_refuses_a_replacement_root_and_writable_pins() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let guard = WorkspaceGuard::open(&f.root, &[Rule::Tree("skills")], &[], &[]).unwrap();
    let root = guard.pin_read_root("skills").unwrap();
    root.snapshot("skills-lock.json").unwrap();
    fs::rename(f.root.join("skills"), f.root.join("original")).unwrap();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    assert_eq!(
        root.snapshot("fixture-skill/SKILL.md"),
        Err(GuardRefusal::PathChanged)
    );

    let writable = WorkspaceGuard::open(
        &f.root,
        &[Rule::Tree("skills")],
        &[Rule::File("skills/skills-lock.json")],
        &[],
    )
    .unwrap();
    assert_eq!(
        writable
            .pin_read_root("skills")
            .unwrap()
            .snapshot("skills-lock.json"),
        Err(GuardRefusal::GuardDenied),
    );
}

#[test]
fn profile_must_pin_the_lock_before_its_entries_are_trusted() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let mut writer = f.writer();
    let mut engine = f.engine(&[Rule::Tree("skills")], &[], false);
    let result = engine
        .run_with_skill(
            &mut writer,
            input(),
            Some(SkillRoot {
                path: "skills",
                lock_sha256: None,
            }),
            SLUG,
        )
        .unwrap();
    assert!(matches!(result, RunOutcome::Failed(_)));
    assert_eq!(
        events(&writer, "refused")[0]["data"]["code"],
        "skill_pin_missing"
    );
    assert!(events(&writer, "skill_loaded").is_empty());
    assert!(f.calls.borrow().is_empty());
}

#[test]
fn replacing_the_lock_and_body_together_cannot_change_the_admitted_pin() {
    let f = Fixture::new();
    f.write_skill("skills", SKILL);
    f.write_lock("skills", &hash(SKILL));
    let lock_sha256 = f.lock_digest("skills").unwrap();
    let replacement = "Synthetic replacement under a different lock.";
    f.write_skill("skills", replacement);
    f.write_lock("skills", &hash(replacement));
    let mut writer = f.writer();
    let result = f
        .engine(&[Rule::Tree("skills")], &[], false)
        .run_with_skill(
            &mut writer,
            input(),
            Some(SkillRoot {
                path: "skills",
                lock_sha256: Some(&lock_sha256),
            }),
            SLUG,
        )
        .unwrap();
    assert!(matches!(result, RunOutcome::Failed(_)));
    assert_eq!(
        events(&writer, "refused")[0]["data"]["code"],
        "skill_pin_mismatch"
    );
    assert!(events(&writer, "skill_loaded").is_empty());
    assert!(f.calls.borrow().is_empty());
}

#[test]
fn confirmed_claim_holds_when_the_window_closes_before_turn_start() {
    let fixture = Fixture::new();
    let timestamp = utc_now().unwrap();
    let mut writer = Writer::acquire(
        &fixture.journal.path().canonicalize().unwrap(),
        json!({
            "mode":"direct-cortex","run_id":IDENTITY,"project_id":"fixture",
            "worker":"worker@fixture","row_id":"01890abc-def0-7123-8abc-1234567890a1",
            "admission_id":"admission-1","binding_generation":1,
        }),
        &timestamp,
        ExclusionFilter::default(),
    )
    .unwrap();
    writer
        .append_fact(
            "nuvo",
            "accepted",
            &timestamp,
            json!({"source":"operator","profile_sha256":"01".repeat(32)}),
        )
        .unwrap();
    writer
        .append_fact(
            "nuvo",
            "claim_intent",
            &timestamp,
            json!({"idempotency_key":"01890abc-def0-7123-8abc-1234567890a2"}),
        )
        .unwrap();
    writer
        .append_fact(
            "nuvo",
            "claimed",
            &timestamp,
            json!({"cortex_round":7,"claim_incarnation":8,"claimant":"worker@fixture"}),
        )
        .unwrap();

    let mut engine = fixture.engine(&[], &[], false);
    let input = RunInput {
        profile_sha256: Some([1; 32]),
        ..input()
    };
    let before_turn = Cell::new(true);
    let outcome = engine
        .run_in_window(&mut writer, input, &|| {
            before_turn.replace(false).then_some(Duration::MAX)
        })
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Parked));
    assert_eq!(events(&writer, "claimed").len(), 1);
    assert!(events(&writer, "turn_started").is_empty());
    assert!(events(&writer, "run_terminal").is_empty());
    assert!(fixture.calls.borrow().is_empty());
    assert_eq!(
        events(&writer, "run_status_changed")[0]["data"]["phase"],
        "held"
    );
}

#[test]
fn response_after_window_closes_cannot_start_a_tool_or_complete_the_run() {
    let fixture = Fixture::new();
    let mut writer = fixture.writer();
    let destination = fixture.root.join("story.txt");
    fs::write(&destination, b"original").unwrap();
    let expired = Rc::new(Cell::new(false));
    let guard = WorkspaceGuard::open(&fixture.root, &[], &[Rule::File("story.txt")], &[]).unwrap();
    let mut engine = NativeEngine::new(
        Stub {
            calls: fixture.calls.clone(),
            fail: false,
            expires_on_reply: Some(expired.clone()),
        },
        guard,
    );

    let outcome = engine
        .run_in_window(&mut writer, input(), &|| {
            (!expired.get()).then_some(Duration::MAX)
        })
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Parked));
    assert_eq!(events(&writer, "turn_started").len(), 1);
    assert_eq!(fixture.calls.borrow().len(), 1);
    assert!(events(&writer, "effect_intent").is_empty());
    assert!(events(&writer, "run_terminal").is_empty());
    assert!(events(&writer, "receipt_sealed").is_empty());
    assert_eq!(fs::read(destination).unwrap(), b"original");
    assert_eq!(
        events(&writer, "run_status_changed")[0]["data"]["phase"],
        "held"
    );
}

#[test]
fn expiry_after_terminal_holds_without_appending_a_refusal() {
    let fixture = Fixture::new();
    let mut writer = fixture.writer();
    let journal = fixture
        .journal
        .path()
        .join(format!("run-{IDENTITY}/journal.jsonl"));
    let mut engine = fixture.engine(&[], &[], false);
    let outcome = engine
        .run_in_window(&mut writer, input(), &|| {
            let records = fs::read_to_string(&journal).unwrap();
            let terminal = records.lines().any(|line| {
                serde_json::from_str::<Value>(line).unwrap()["event"] == "run_terminal"
            });
            (!terminal).then_some(Duration::MAX)
        })
        .unwrap();
    assert!(matches!(outcome, RunOutcome::Parked));
    assert_eq!(events(&writer, "run_terminal").len(), 1);
    assert!(events(&writer, "refused").is_empty());
    assert!(events(&writer, "receipt_sealed").is_empty());
    drop(writer);

    let mut recovered = fixture.writer();
    let receipt = nuvo_receipt::seal(&mut recovered, &utc_now().unwrap()).unwrap();
    assert_eq!(
        receipt.canonical_json,
        recovered.read_receipt().unwrap().unwrap()
    );
}
