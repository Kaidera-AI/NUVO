// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

struct Process(Option<Child>);

impl Process {
    fn wait(mut self) -> Output {
        self.0.take().unwrap().wait_with_output().unwrap()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
    command.env_clear();
    command
}

fn wait_until<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            Instant::now() < until,
            "active run did not reach the test boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

struct ActiveRun {
    root: tempfile::TempDir,
    profile: PathBuf,
    run: Process,
    provider: TcpStream,
    directory: PathBuf,
    id: String,
}

impl ActiveRun {
    fn start() -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        provider.set_nonblocking(true).unwrap();
        let work = root.path();
        let journal = work.join("journal");
        let profile = work.join("profile.json");
        fs::write(work.join("task.txt"), "Synthetic stop test").unwrap();
        fs::write(
            &profile,
            json!({
                "schema_version":1,"workspace":work,"journal_root":journal,
                "provider_catalogue":{"slots":[{"id":"fixture","provider":"fixture","wire":"openai-responses",
                    "base_url":format!("http://{}/v1", provider.local_addr().unwrap()),
                    "models":["fixture"],"auth":"loopback-without-key"}]},
                "slot":"fixture","requested_model":"fixture",
                "read":[{"file":"task.txt"}],"write":[{"file":"effect.txt"}]
            }).to_string(),
        ).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
        let run = Process(Some(
            binary()
                .args(["run", "--task", "task.txt", "--config"])
                .arg(&profile)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        ));
        let (stream, _) = wait_until(|| provider.accept().ok());
        stream.set_nonblocking(false).unwrap(); // A Mac hands it down from the listener.
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("POST /v1/responses "));
        let mut length = 0;
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut input = vec![0; length];
        reader.read_exact(&mut input).unwrap();
        assert!(length > 0);
        let directory = fs::read_dir(&journal)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let id = directory
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("run-")
            .unwrap()
            .to_owned();
        Self {
            root,
            profile,
            run,
            provider: stream,
            directory,
            id,
        }
    }

    fn wait_for_revoke(&self) {
        wait_until(|| {
            let state: Value =
                serde_json::from_slice(&fs::read(self.directory.join("turn-control.json")).ok()?)
                    .ok()?;
            (state["request"]["reason"] == "security_revoke").then_some(())
        });
    }

    fn complete(mut self, reason: &str) -> (Vec<Value>, tempfile::TempDir) {
        // Keep the response pending until the run has sealed its receipt.
        wait_until(|| self.run.0.as_mut().unwrap().try_wait().unwrap());
        drop(self.provider);
        let output = self.run.wait();
        assert_eq!(output.status.code(), Some(4), "{:?}", output.stderr);
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["identity"]["run_id"], self.id);
        assert_eq!(receipt["outcome"], "interrupted");
        assert_eq!(receipt["stop_reason"], reason);
        assert_eq!(receipt["model_calls"][0]["outcome"], "interrupted");
        assert_eq!(receipt["files_written"], json!([]));
        assert!(!self.root.path().join("effect.txt").exists());
        assert!(self.root.path().join("task.txt").is_file());
        let events = fs::read_to_string(self.directory.join("journal.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        (events, self.root)
    }
}

fn rpc(profile: &Path, input: &Value) -> Process {
    let mut child = binary()
        .args(["rpc", "--config"])
        .arg(profile)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
    Process(Some(child))
}

fn reply(process: Process) -> Value {
    let output = process.wait();
    assert!(output.status.success(), "{:?}", output.stderr);
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_stop_interrupts_an_in_flight_request_and_seals_operator_reason() {
    let run = ActiveRun::start();
    let output = binary()
        .args(["stop", "--run", &run.id, "--config"])
        .arg(&run.profile)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let (stopped, _root) = run.complete("operator");
    assert_eq!(
        stopped
            .iter()
            .filter(|e| e["event"] == "run_stopped")
            .count(),
        1
    );
}

#[test]
fn cli_and_rpc_security_revoke_have_the_same_stop_events_and_receipt_reason() {
    let cli_run = ActiveRun::start();
    let output = binary()
        .args([
            "stop",
            "--run",
            &cli_run.id,
            "--reason",
            "security_revoke",
            "--config",
        ])
        .arg(&cli_run.profile)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let (cli_events, _cli_root) = cli_run.complete("security_revoke");

    let rpc_run = ActiveRun::start();
    let request = json!({"jsonrpc":"2.0","id":1,"method":"turn/interrupt","params":{
        "run_id":rpc_run.id,"turn_id":"turn-1","binding_generation":1,
        "command_id":"parity-stop","reason":"security_revoke"
    }});
    let pending = rpc(&rpc_run.profile, &request);
    rpc_run.wait_for_revoke();
    let (rpc_events, _rpc_root) = rpc_run.complete("security_revoke");
    let mut stops = rpc_events
        .iter()
        .filter(|event| event["event"] == "run_stopped");
    let rpc_stop = stops.next().unwrap();
    assert!(stops.next().is_none());
    assert_eq!(reply(pending)["result"]["ack_seq"], rpc_stop["seq"]);

    let event_names = |events: &[Value]| {
        events
            .iter()
            .map(|event| event["event"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(event_names(&cli_events), event_names(&rpc_events));
    let cli_stop = cli_events
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    assert_eq!(
        cli_stop["data"],
        json!({"turn_id":"turn-1","reason":"security_revoke"})
    );
    assert_eq!(rpc_stop["data"]["reason"], cli_stop["data"]["reason"]);
    assert_eq!(rpc_stop["data"]["turn_id"], cli_stop["data"]["turn_id"]);
}

#[test]
fn rpc_stop_checks_the_binding_and_acknowledges_the_durable_stop() {
    let run = ActiveRun::start();
    let mut request = json!({"jsonrpc":"2.0","id":1,"method":"turn/interrupt","params":{
        "run_id":run.id,"turn_id":"other-turn","binding_generation":1,"command_id":"stop-1","reason":"security_revoke"
    }});
    assert_eq!(
        reply(rpc(&run.profile, &request))["error"]["data"]["code"],
        "not_eligible"
    );
    request["params"]["turn_id"] = json!("turn-1");
    request["params"]["binding_generation"] = json!(2);
    assert_eq!(
        reply(rpc(&run.profile, &request))["error"]["data"]["code"],
        "stale_binding"
    );

    request["params"]["binding_generation"] = json!(1);
    let process = rpc(&run.profile, &request);
    run.wait_for_revoke();
    let profile = run.profile.clone();
    let (events, _root) = run.complete("security_revoke");
    let accepted = reply(process);
    let stop = events
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    assert_eq!(stop["data"]["reason"], "security_revoke");
    let digest = nuvo_cli::rpc::interrupt_digest(&stop["identity"], &request["params"]).unwrap();
    assert_eq!(stop["data"]["command_sha256"], digest);
    assert!(!stop.to_string().contains("stop-1"));
    assert_eq!(stop["seq"], accepted["result"]["ack_seq"]);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "run_stopped")
            .count(),
        1
    );
    request["id"] = json!(2);
    assert_eq!(
        reply(rpc(&profile, &request))["result"]["ack_seq"],
        stop["seq"]
    );
    request["params"]["reason"] = json!("operator");
    assert_eq!(
        reply(rpc(&profile, &request))["error"]["data"]["code"],
        "command_conflict"
    );
}
