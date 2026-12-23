// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

const ROW: &str = "01890abc-def0-7123-8abc-000000000001";

fn root() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--fixture-root"])
        .arg(root.canonicalize().unwrap())
        .args(args)
        .env_clear()
        .output()
        .unwrap()
}

fn server(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join("server.json")).unwrap()).unwrap()
}

#[test]
fn standalone_command_yields_a_receipt_without_a_cortex_adapter() {
    let work = root();
    fs::write(work.path().join("task.txt"), "Synthetic standalone task").unwrap();
    let result = run(work.path(), &["--task", "task.txt"]);
    assert!(result.status.success(), "{:?}", result.status.code());
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["identity"]["mode"], "standalone");
    assert_eq!(receipt["outcome"], "completed");
    assert_eq!(
        receipt["model_calls"][0]["served_model"]["model"],
        "gateway/Exact-Model"
    );
    assert!(!work.path().join("server.json").exists());
    assert!(work.path().join("state").exists());
}

#[test]
fn exact_run_once_recovers_one_commit_and_one_pickup_after_lost_notification() {
    let work = root();
    let first = run(work.path(), &["--row", ROW, "--once", "--fixture-cut"]);
    assert_eq!(first.status.code(), Some(71));
    assert!(first.stdout.is_empty());
    let before = server(work.path());
    assert_eq!(before["commits"], 1);
    assert_eq!(before["pickups"], 0);
    assert_eq!(before["claims"], 1);
    assert_eq!(before["rows"][0]["reviewed"], true);

    let resumed = run(work.path(), &["--row", ROW, "--once"]);
    assert!(resumed.status.success(), "{:?}", resumed.status.code());
    let receipt: Value = serde_json::from_slice(&resumed.stdout).unwrap();
    assert_eq!(receipt["identity"]["row_id"], ROW);
    assert_eq!(receipt["model_calls"].as_array().unwrap().len(), 1);
    let reissued = run(work.path(), &["--row", ROW, "--once"]);
    assert!(reissued.status.success());
    assert_eq!(reissued.stdout, resumed.stdout);
    let after = server(work.path());
    assert_eq!(after["commits"], 1);
    assert_eq!(after["claims"], 1);
    assert_eq!(after["pickups"], 1);
}

#[test]
fn supervised_run_drains_actionable_rows_and_leaves_record_untouched() {
    let work = root();
    let result = run(work.path(), &[]);
    assert!(result.status.success(), "{:?}", result.status.code());
    let receipts: Vec<Value> = std::str::from_utf8(&result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["identity"]["row_id"], ROW);
    let state = server(work.path());
    assert_eq!(state["claims"], 2);
    assert_eq!(state["commits"], 2);
    assert_eq!(state["pickups"], 2);
}

#[test]
fn exact_row_requires_once_and_standalone_is_exclusive() {
    let work = root();
    for args in [
        &["--row", ROW][..],
        &["--row", ROW, "--once", "--task", "task.txt"][..],
        &["--once"][..],
    ] {
        assert_eq!(run(work.path(), args).status.code(), Some(2));
    }
    assert!(!work.path().join("state").exists());
    assert!(!work.path().join("server.json").exists());
}

#[test]
fn direct_command_without_an_admitted_backend_refuses() {
    let result = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--row", ROW, "--once"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(result.stdout.is_empty());
    assert_eq!(result.stderr, b"cortex_contract_missing\n");
}

#[test]
fn chat_profile_launches_with_a_slash_qualified_requested_model() {
    let temp = root();
    let base = temp.path().canonicalize().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let provider = thread::spawn(move || answer_chat_request(listener));

    let result = run_chat_profile(&base, &endpoint, "vendor/model");
    let request = provider.join().unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    assert_eq!(request.unwrap()["model"], "vendor/model");
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["outcome"], "completed");
    assert_eq!(
        receipt["model_calls"][0]["chosen_model"]["model"],
        "vendor/model"
    );
    assert_eq!(
        receipt["model_calls"][0]["served_model"]["model"],
        "served-chat-v1"
    );
}

#[test]
fn malformed_chat_model_is_refused_before_creating_run_state() {
    let temp = root();
    let base = temp.path().canonicalize().unwrap();
    for model in [
        "vendor/../model",
        "vendor/./model",
        "vendor//model",
        "vendor/",
        "/model",
        "vendor/model name",
        "vendor/model\n",
    ] {
        let result = run_chat_profile(&base, "http://127.0.0.1:9/v1", model);
        assert_eq!(result.status.code(), Some(3), "{model:?}");
        assert_eq!(result.stderr, b"invalid_run_profile\n", "{model:?}");
        assert!(!base.join("new-state").exists(), "{model:?}");
    }
}

fn run_chat_profile(base: &Path, endpoint: &str, model: &str) -> Output {
    let state = base.join("new-state");
    let profile = base.join("profile.json");
    fs::write(
        &profile,
        serde_json::json!({
            "schema_version":1, "workspace":base, "journal_root":state,
            "provider_catalogue":{"slots":[{
                "id":"fixture", "provider":"fixture", "wire":"openai-chat-completions",
                "base_url":endpoint, "models":[model], "auth":"loopback-without-key"
            }]}, "slot":"fixture", "requested_model":model,
            "read":[{"file":"task.txt"}]
        })
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(base.join("task.txt"), "Synthetic standalone task").unwrap();
    Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--task", "task.txt", "--config"])
        .arg(profile)
        .env_clear()
        .output()
        .unwrap()
}

fn answer_chat_request(listener: TcpListener) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("chat fixture accept: {err}"),
        }
    };
    socket.set_nonblocking(false).unwrap(); // A Mac hands it down from the listener.
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&mut socket);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(line.starts_with("POST /v1/chat/completions "));
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
    }
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    let response = include_str!("../../nuvo-provider/tests/fixtures/chat-completions.json");
    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
    Some(serde_json::from_slice(&request).unwrap())
}

#[test]
fn managed_profile_refuses_a_wrong_digest_before_calling_the_provider() {
    let digest = "ba68ac9d1efd395e7e568127324fc9bffa2c1292b2816f20e5a93cd8e299b04a";
    let wrong_leaf = root();
    let result = run_managed_profile(
        wrong_leaf.path(),
        &format!("seat/source/fixture/{}", "0".repeat(64)),
        digest,
    );
    assert_managed_profile_refusal(result, wrong_leaf.path(), "skill_digest_mismatch");

    let wrong_bytes = root();
    let path = format!("seat/source/fixture/{digest}");
    let placement = wrong_bytes.path().join(&path);
    fs::create_dir_all(&placement).unwrap();
    let body = placement.join("SKILL.md");
    // Mismatched bytes must be refused before UTF-8 decoding the skill text.
    fs::write(&body, [0xff]).unwrap();
    fs::set_permissions(&body, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&placement, fs::Permissions::from_mode(0o555)).unwrap();
    let result = run_managed_profile(wrong_bytes.path(), &path, digest);
    fs::set_permissions(&placement, fs::Permissions::from_mode(0o755)).unwrap();
    assert_managed_profile_refusal(result, wrong_bytes.path(), "skill_digest_mismatch");
}

#[test]
fn managed_profile_refuses_a_missing_placement_without_fallback() {
    let temp = root();
    let digest = "ba68ac9d1efd395e7e568127324fc9bffa2c1292b2816f20e5a93cd8e299b04a";
    let path = format!("seat/source/fixture/{digest}");
    let placement = temp.path().join(&path);
    fs::create_dir_all(&placement).unwrap();
    let body = placement.join("SKILL.md");
    fs::write(&body, "# Skill\n").unwrap();
    fs::set_permissions(&body, fs::Permissions::from_mode(0o444)).unwrap();
    let alternate = temp.path().join(format!("seat/alternate/fixture/{digest}"));
    fs::create_dir_all(alternate.parent().unwrap()).unwrap();
    fs::rename(&placement, &alternate).unwrap();
    fs::set_permissions(&alternate, fs::Permissions::from_mode(0o555)).unwrap();
    let result = run_managed_profile(temp.path(), &path, digest);
    fs::set_permissions(&alternate, fs::Permissions::from_mode(0o755)).unwrap();
    assert_managed_profile_refusal(result, temp.path(), "skill_root_missing");
}

fn run_managed_profile(base: &Path, path: &str, digest: &str) -> Output {
    let base = base.canonicalize().unwrap();
    let profile = base.join("profile.json");
    fs::write(base.join("task.txt"), "Synthetic standalone task").unwrap();
    fs::write(&profile, serde_json::json!({
        "schema_version":1, "workspace":base, "journal_root":base.join("state"),
        "provider_catalogue":{"slots":[{
            "id":"fixture", "provider":"fixture", "wire":"openai-chat-completions",
            "base_url":"http://127.0.0.1:9/v1", "models":["fixture"], "auth":"loopback-without-key"
        }]}, "slot":"fixture", "requested_model":"fixture",
        "read":[{"file":"task.txt"},{"tree":"seat"}],
        "skills_root_ref":{"path":path, "bundle_sha256":digest}
    }).to_string()).unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["run", "--task", "task.txt", "--config"])
        .arg(profile)
        .env_clear()
        .output()
        .unwrap()
}

fn assert_managed_profile_refusal(result: Output, base: &Path, code: &str) {
    assert_eq!(result.status.code(), Some(1), "{:?}", result.stderr);
    let receipt: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(receipt["outcome"], "failed");
    assert_eq!(receipt["model_calls"], serde_json::json!([]));
    assert_eq!(receipt["skills_loaded"], serde_json::json!([]));
    assert_eq!(receipt["refusals"][0]["refusal"]["code"], code);
    assert_eq!(receipt["refusals"][0]["refusal"]["stage"], "skill");
    let base = base.canonicalize().unwrap();
    assert!(
        !String::from_utf8(result.stdout)
            .unwrap()
            .contains(base.to_str().unwrap())
    );
}

#[test]
fn standalone_refuses_an_untrusted_parent_before_creating_the_journal() {
    let scratch = root();
    let local = scratch.path().canonicalize().unwrap();
    let parent = local.join("parent");
    let workspace = parent.join("workspace");
    let journal = local.join("journal");
    let profile = local.join("profile.json");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
    fs::write(
        &profile,
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "workspace": workspace, "journal_root": journal,
            "provider_catalogue": {}, "slot": "fixture", "requested_model": "fixture",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .arg("run")
        .arg("--config")
        .arg(&profile)
        .args(["--task", "task.txt"])
        .env_clear()
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert_eq!(output.stderr, b"guard_denied\n");
    assert!(!journal.exists());
}
