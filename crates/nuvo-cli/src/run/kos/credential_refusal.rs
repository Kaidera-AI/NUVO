// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    cell::Cell,
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool, mpsc},
    thread,
};

use nuvo_cli::rpc;
use nuvo_engine::{NativeEngine, SkillRootRef, SkillSource, utc_now};
use nuvo_guard::{Rule, WorkspaceGuard};
use nuvo_provider::{
    Catalogue, CredentialResolver, HttpRequest, HttpResponse, ProviderClient, Refusal, Transport,
    Url, WireFormat,
};
use nuvo_receipt::recover_integrated;
use nuvo_secrets::ExclusionFilter;
use serde_json::{Value, json};

use super::super::{Integrated, ProfileBinding, Selection, projection, turn};
use super::{Channel, FIRST_CHECK};

const REFERENCE: &str = "fixture-credential-reference";
const ENDPOINT: &str = "https://provider.invalid/v1/responses";

struct ReadOnlyBundle(PathBuf);

impl Drop for ReadOnlyBundle {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

struct RefusingResolver<'a>(&'a Cell<usize>);

impl CredentialResolver for RefusingResolver<'_> {
    fn resolve(&mut self, reference: &str, slot: &str, destination: &Url) -> Option<String> {
        self.0.set(self.0.get() + 1);
        assert_eq!(
            (reference, slot, destination.as_str()),
            (REFERENCE, "fixture", ENDPOINT)
        );
        None
    }
}

struct CountingTransport<'a>(&'a Cell<usize>);

impl Transport for CountingTransport<'_> {
    fn post(&mut self, _: HttpRequest<'_>) -> Result<HttpResponse, Refusal> {
        self.0.set(self.0.get() + 1);
        Err(Refusal::TransportUncertain)
    }
}

fn rpc_reply(backend: &mut Integrated<'_>, filter: &ExclusionFilter, request: &Value) -> Value {
    let mut reply = Vec::new();
    rpc::serve(backend, filter, format!("{request}\n").as_bytes(), &mut reply).unwrap();
    serde_json::from_slice(&reply).unwrap()
}

#[test]
fn credential_refused_ends_the_attempt_once() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../nuvo-receipt/tests/fixtures/kos-admission-v1/admitted-turn.json"
    ))
    .unwrap();
    let trusted = &fixture["trusted_admission"];
    let managed = &fixture["managed_skill"];
    let skill_ref = &managed["skills_root_ref"];
    let skill_path = skill_ref["path"].as_str().unwrap();
    let skill_sha = skill_ref["bundle_sha256"].as_str().unwrap();
    let temp = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let workspace = temp.path().join("workspace");
    let bundle = ReadOnlyBundle(workspace.join(skill_path));
    fs::create_dir_all(&bundle.0).unwrap();
    let skill_file = bundle.0.join("SKILL.md");
    fs::write(&skill_file, managed["skill_file_contents"].as_str().unwrap()).unwrap();
    fs::set_permissions(&skill_file, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&bundle.0, fs::Permissions::from_mode(0o555)).unwrap();
    fs::write(workspace.join("task.txt"), "Read-only synthetic KOS task").unwrap();
    let guard = WorkspaceGuard::open(
        &workspace,
        &[Rule::Tree(skill_path), Rule::File("task.txt")],
        &[],
        &[],
    )
    .unwrap();
    let journal = temp.path().join("journal");
    let root = super::super::super::profile::private_journal(&journal)
        .ok()
        .expect("private journal");
    let filter = ExclusionFilter::default();

    let mut start = fixture["requests"]["turn_start"].clone();
    let mut scope = trusted["scope"].clone();
    scope["provider_credential_ref"] = json!(REFERENCE);
    let mut effective = trusted["effective"].clone();
    effective["scope_sha256"] = json!(rpc::scope_digest(&scope).unwrap());
    let mut build = trusted["build"].clone();
    build["version"] = json!(env!("CARGO_PKG_VERSION"));
    let launch_id = uuid::Uuid::now_v7().to_string();
    let grant = json!({
        "identity":trusted["identity"],"claim":trusted["claim"],"exclusive_round":true,
        "claim_committed":true,"row_kind":"ACT","status":"active",
        "permissions":{"start":true,"read_seal":true},"freshness_ms":5000,
        "scope":scope,"effective":effective,"build":build,
        "input_sha256":rpc::digest(start["params"]["input"].as_str().unwrap().as_bytes()),
        "launch_id":launch_id,"expires_utc":"2099-01-01T00:00:00Z",
        "route_binding":{
            "run_id":trusted["identity"]["run_id"],"turn_id":start["params"]["turn_id"],
            "launch_id":launch_id,"binding_generation":trusted["identity"]["binding_generation"],
            "account":"account-a","slot":"fixture","canonical_endpoint":ENDPOINT,
            "provider":"fixture","wire":"openai-responses","requested_model":"fixture",
            "credential_revision":3,"profile_sha256":scope["profile_sha256"]
        }
    });
    // One authenticated issuer supplies the same grant for the entire attempt.
    let (issuer, child) = UnixStream::pair().unwrap();
    let mut replies = issuer.try_clone().unwrap();
    let issuer = thread::spawn(move || {
        for probe in BufReader::new(issuer).lines() {
            let probe: Value = serde_json::from_str(&probe.unwrap()).unwrap();
            writeln!(replies, "{}", json!({"id":probe["id"],"admission":grant})).unwrap();
        }
    });
    let channel = Arc::new(Mutex::new(Channel {
        stream: BufReader::new(child),
        serial: 0,
        freshness: FIRST_CHECK,
        binding: None,
    }));
    let (jobs, work) = mpsc::sync_channel(1);
    let (_done, finished) = mpsc::sync_channel(1);
    let mut backend = Integrated {
        root: &root,
        filter: &filter,
        profile: ProfileBinding {
            sha256: scope["profile_sha256"].as_str().unwrap().to_owned(),
            read_set: vec![skill_path.to_owned(), "task.txt".to_owned()],
            slot: "fixture".to_owned(),
            credential_ref: REFERENCE,
            skill: json!({"slug":"fixture","sha256":skill_sha}),
            chosen_model: start["params"]["chosen_model"].clone(),
        },
        channel: Arc::clone(&channel),
        binding: None,
        launch_capability: None,
        start_check: None,
        writer: None,
        read_events: Vec::new(),
        pending: None,
        running: false,
        jobs,
        finished,
    };
    let mut bootstrap = fixture["requests"]["bootstrap"].clone();
    bootstrap["params"]["scope"] = scope;
    bootstrap["params"]["capabilities"]["required"] = effective;
    bootstrap["params"]["capabilities"]["expected_build"] = build;
    let ready = rpc_reply(&mut backend, &filter, &bootstrap);
    assert_eq!(ready["result"]["capabilities"]["status"], "ready", "{ready}");
    start["params"]["capabilities_sha256"] =
        ready["result"]["capabilities"]["capabilities_sha256"].clone();
    let accepted = rpc_reply(&mut backend, &filter, &start);
    assert_eq!(accepted["result"]["disposition"], "accepted", "{accepted}");
    let job = work.try_recv().expect("one admitted job");
    let binding = job.binding.clone();

    let resolver_calls = Cell::new(0);
    let provider_calls = Cell::new(0);
    let catalogue = Catalogue::from_json(
        br#"{"slots":[{
            "id":"fixture","provider":"fixture","wire":"openai-responses",
            "base_url":"https://provider.invalid/v1","models":["fixture"],"auth":"api-key"
        }]}"#,
    )
    .unwrap();
    let provider = ProviderClient::bind(
        &catalogue,
        "fixture",
        "fixture",
        Some(REFERENCE),
        CountingTransport(&provider_calls),
        RefusingResolver(&resolver_calls),
    )
    .unwrap();
    let mut writer = turn::run(
        &mut NativeEngine::new(provider, guard),
        job,
        Selection {
            wire: WireFormat::OpenAiResponses,
            provider: "fixture",
            model: "fixture",
            profile: Some([0xaa; 32]),
            skill: Some((
                SkillSource::Managed(SkillRootRef {
                    path: skill_path,
                    bundle_sha256: skill_sha,
                }),
                "fixture",
            )),
        },
        channel,
        &AtomicBool::new(true),
    );
    drop(backend);
    issuer.join().unwrap();

    assert_eq!(resolver_calls.get(), 1, "one lookup, with no retry or fallback");
    assert_eq!(provider_calls.get(), 0, "credential refusal must prevent POST");
    let terminal = recover_integrated(&mut writer, &utc_now().unwrap()).unwrap();
    let admission = projection::admission(
        &binding,
        writer.events(),
        Some(terminal.receipt.canonical_json.clone()),
    )
    .ok()
    .expect("terminal admission");
    let notification = rpc::terminal_notification(&admission, &writer, &terminal)
        .ok()
        .expect("turn/completed");
    let completed: Value = serde_json::from_slice(&notification).unwrap();
    assert_eq!(completed["method"], "turn/completed");
    assert_eq!(completed["params"]["outcome"], "failed");
    let refusals = completed["params"]["receipt"]["refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 1);
    for kind in ["turn_started", "model_dispatch_intent", "model_settled", "run_terminal"] {
        assert_eq!(
            writer.events().iter().filter(|event| event["event"] == kind).count(),
            1,
            "{kind}"
        );
    }
    assert_eq!(refusals[0]["refusal"]["code"], "credential_refused");
}
