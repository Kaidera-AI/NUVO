// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use nuvo_cli::rpc;
use rustix::io::{FdFlags, fcntl_setfd};
use serde_json::{Value, json};

#[path = "kos_issuer.rs"]
mod kos_issuer;
use kos_issuer::Issuer;

static SPAWN: Mutex<()> = Mutex::new(());

macro_rules! fixture_json {
    ($name:literal) => {
        serde_json::from_str::<Value>(include_str!(concat!(
            "../../../nuvo-receipt/tests/fixtures/kos-admission-v1/",
            $name
        )))
        .unwrap()
    };
}

#[path = "replay_and_hold.rs"]
mod replay_and_hold;

const RUN: &str = "01890abc-def0-7123-8abc-1234567890a1";
const GENERATION: u64 = 7;
const START: &str = "start-fixture-turn";
const WAIT: Duration = Duration::from_secs(15);

struct RpcProcess {
    child: Child,
    input: ChildStdin,
    frames: Receiver<Vec<u8>>,
    pending: Vec<Value>,
    output: Vec<Vec<u8>>,
    issuer: Option<Issuer>,
}

impl RpcProcess {
    fn open(profile: Option<&Path>) -> Self {
        Self::open_with_channel(profile, None)
    }

    fn open_with_channel(profile: Option<&Path>, channel: Option<(Issuer, UnixStream)>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
        command.arg("rpc").env_clear();
        if let Some(profile) = profile {
            command.arg("--config").arg(profile);
        }
        // Serialize launches while the private child descriptor is inheritable.
        let spawn = SPAWN.lock().unwrap();
        if let Some((_, fd)) = &channel {
            fcntl_setfd(fd, FdFlags::empty()).unwrap();
            command.env("NUVO_KOS_CONTROL_FD", fd.as_raw_fd().to_string());
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let issuer = channel.map(|(issuer, _)| issuer);
        drop(spawn);
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let (sender, frames) = mpsc::channel();
        thread::spawn(move || {
            for line in output.split(b'\n').map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            input,
            frames,
            pending: Vec::new(),
            output: Vec::new(),
            issuer,
        }
    }

    fn issuer(&self) -> &Issuer {
        self.issuer.as_ref().unwrap()
    }

    fn send(&mut self, frame: &Value) {
        assert!(nuvo_journal::valid_rpc(frame));
        writeln!(self.input, "{frame}").unwrap();
        self.input.flush().unwrap();
    }

    fn receive(&mut self, matches: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(index) = self.pending.iter().position(&matches) {
                return self.pending.remove(index);
            }
            let bytes = self
                .frames
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("RPC did not emit the requested frame");
            self.pending
                .push(serde_json::from_slice(&bytes).expect("RPC frame is JSON"));
            self.output.push(bytes);
        }
    }

    fn reply(&mut self, frame: &Value) -> Value {
        self.send(frame);
        self.receive(|reply| reply["id"] == frame["id"])
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn stop_and_read_stderr(&mut self) -> Vec<u8> {
        self.stop();
        self.output.extend(self.frames.iter());
        let mut stderr = Vec::new();
        self.child
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        stderr
    }
}

impl Drop for RpcProcess {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Integrated {
    _root: tempfile::TempDir,
    profile: PathBuf,
    journal: PathBuf,
    bundle: PathBuf,
    provider: TcpListener,
    identity: Value,
    claim: Value,
    scope: Value,
    required: Value,
    build: Value,
    requests: Value,
}

impl Integrated {
    fn new() -> Self {
        Self::with_model("openai-responses", "fixture")
    }

    fn with_model(wire: &str, model: &str) -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(env!("CARGO_MANIFEST_DIR"))
            .unwrap();
        let base = root.path().canonicalize().unwrap();
        let workspace = base.join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("task.txt"), "Read-only synthetic KOS task").unwrap();
        let journal_root = base.join("journal");
        let profile = base.join("profile.json");
        let provider = TcpListener::bind("127.0.0.1:0").unwrap();
        provider.set_nonblocking(true).unwrap();
        let fixture = fixture_json!("admitted-turn.json");
        let trusted = &fixture["trusted_admission"];
        let managed = &fixture["managed_skill"];
        let placement = managed["skills_root_ref"]["path"].as_str().unwrap();
        let bundle = workspace.join(placement);
        fs::create_dir_all(&bundle).unwrap();
        let skill = bundle.join("SKILL.md");
        fs::write(&skill, managed["skill_file_contents"].as_str().unwrap()).unwrap();
        fs::set_permissions(&skill, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&bundle, fs::Permissions::from_mode(0o555)).unwrap();
        let identity = trusted["identity"].clone();
        let claim = trusted["claim"].clone();
        let mut build = trusted["build"].clone();
        build["version"] = json!(env!("CARGO_PKG_VERSION"));
        let bytes = serde_json::to_vec(&json!({
            "schema_version":1,"workspace":workspace,"journal_root":journal_root,
            "provider_catalogue":{"slots":[{"id":"fixture","provider":"fixture","wire":wire,
                "base_url":format!("http://{}/v1", provider.local_addr().unwrap()),"models":[model],"auth":"loopback-without-key"}]},
            "slot":"fixture","requested_model":model,"read":[{"tree":placement},{"file":"task.txt"}],"write":[],
            "skills_root_ref":managed["skills_root_ref"]
        })).unwrap();
        fs::write(&profile, &bytes).unwrap();
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o600)).unwrap();
        let profile_sha256 = rpc::digest(&bytes);
        let mut scope = trusted["scope"].clone();
        scope["profile_sha256"] = json!(profile_sha256);
        let scope_sha256 = rpc::digest(&serde_json_canonicalizer::to_vec(&scope).unwrap());
        let mut required = trusted["effective"].clone();
        required["profile_sha256"] = json!(profile_sha256);
        required["scope_sha256"] = json!(scope_sha256);
        let mut requests = fixture["requests"].clone();
        requests["turn_start"]["params"]["chosen_model"] = json!({
            "wire":wire,"provider":"fixture","model":model
        });
        Self {
            _root: root,
            profile,
            journal: journal_root.join(format!("run-{RUN}")),
            bundle,
            provider,
            identity,
            claim,
            scope,
            required,
            build,
            requests,
        }
    }

    fn admission(&self) -> Value {
        json!({"identity":self.identity,"claim":self.claim,"exclusive_round":true,
            "claim_committed":true,"row_kind":"ACT",
            "status":"active","permissions":{"start":true,"read_seal":true},"freshness_ms":4000,
            "scope":self.scope,"input_sha256":rpc::digest(self.requests["turn_start"]["params"]["input"].as_str().unwrap().as_bytes()),
            "build":self.build,"effective":self.required,"expires_utc":"2099-01-01T00:00:00Z"})
    }

    fn launch(&self) -> RpcProcess {
        self.launch_with(self.admission(), None)
    }

    fn stopped_settlement(&self, stop: &Value) -> Value {
        let mut grant = self.admission();
        grant["status"] = json!("held");
        grant["permissions"] = json!({"start":false,"read_seal":false});
        grant["settle_stopped"] = json!({
            "turn_id":stop["data"]["turn_id"],"stop_seq":stop["seq"],
            "command_sha256":stop["data"]["command_sha256"],"model_call_id":"model-1",
            "settlement":{"elapsed_ms":25,
                "served_model":{"wire":"openai-responses","provider":"fixture","model":"fixture"},
                "usage":{"input_tokens":4,"output_tokens":2}}
        });
        grant
    }

    fn launch_for_seal(&self, bytes: &[u8]) -> RpcProcess {
        let receipt: Value = serde_json::from_slice(bytes).unwrap();
        let mut grant = self.admission();
        grant["read_seal"] =
            json!({"receipt_sha256":rpc::digest(bytes),"through_seq":receipt["through_seq"]});
        self.launch_with(grant, None)
    }

    fn launch_with(&self, mut admission: Value, pause_before: Option<&'static str>) -> RpcProcess {
        if admission.get("launch_id").is_none() {
            admission["launch_id"] = json!(uuid::Uuid::now_v7().to_string());
        }
        RpcProcess::open_with_channel(
            Some(&self.profile),
            Some(Issuer::open(admission, pause_before)),
        )
    }

    fn thread_frame(&self, id: u64, operation: &str) -> Value {
        let mut frame = self.requests[if operation == "start" {
            "bootstrap"
        } else {
            "resume"
        }]
        .clone();
        frame["id"] = json!(id);
        frame["params"]["command_id"] = json!(format!("thread-{id}"));
        frame["params"]["scope"] = self.scope.clone();
        frame["params"]["capabilities"]["required"] = self.required.clone();
        frame["params"]["capabilities"]["expected_build"] = self.build.clone();
        frame
    }

    fn ready(&self, process: &mut RpcProcess) -> String {
        let reply = process.reply(&self.thread_frame(1, "start"));
        assert_eq!(
            reply["result"]["capabilities"]["status"], "ready",
            "trusted KOS admission must bootstrap"
        );
        assert_eq!(reply["result"]["state"]["identity"], self.identity);
        assert_eq!(reply["result"]["state"]["claim"], self.claim);
        reply["result"]["capabilities"]["capabilities_sha256"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn turn_frame(&self, id: u64, capabilities: &str) -> Value {
        let mut frame = self.requests["turn_start"].clone();
        frame["id"] = json!(id);
        frame["params"]["capabilities_sha256"] = json!(capabilities);
        frame
    }

    fn wait_for_provider(&self) -> TcpStream {
        let (socket, body) = self.provider_request("/v1/responses");
        assert!(std::str::from_utf8(&body).unwrap().contains("verified"));
        socket
    }

    fn provider_request(&self, path: &str) -> (TcpStream, Vec<u8>) {
        let mut socket = wait_until(|| self.provider.accept().ok().map(|(socket, _)| socket));
        socket.set_nonblocking(false).unwrap(); // A Mac hands it down from the listener.
        socket.set_read_timeout(Some(WAIT)).unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with(&format!("POST {path} ")));
        let mut bytes = 0;
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                bytes = length.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; bytes];
        reader.read_exact(&mut body).unwrap();
        (socket, body)
    }

    fn no_pending_provider_call(&self) {
        assert_eq!(
            self.provider.accept().unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    fn events(&self) -> Vec<Value> {
        self.events_if_present()
            .expect("the admitted run must have a journal")
    }

    fn journal_text_if_present(&self) -> Option<String> {
        match fs::read_to_string(self.journal.join("journal.jsonl")) {
            Ok(journal) => Some(journal),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => panic!("journal read failed: {error}"),
        }
    }

    fn events_if_present(&self) -> Option<Vec<Value>> {
        let journal = self.journal_text_if_present()?;
        assert!(
            journal.is_empty() || journal.ends_with('\n'),
            "journal contains a partial record"
        );
        let events = journal
            .split_terminator('\n')
            .map(|line| {
                nuvo_journal::parse_unique(line.as_bytes())
                    .expect("journal record is unambiguous JSON")
            })
            .collect::<Vec<_>>();
        if !events.is_empty() {
            nuvo_journal::validate_records(&events, &nuvo_secrets::ExclusionFilter::default())
                .expect("journal records are valid and sequential");
            assert_eq!(events[0]["identity"], self.identity);
        }
        Some(events)
    }

    fn receipt_on_disk(&self) -> Vec<u8> {
        wait_until(|| {
            self.events()
                .iter()
                .any(|event| event["event"] == "receipt_sealed")
                .then(|| {
                    fs::read(self.journal.join("receipt.json"))
                        .expect("sealed receipt must be readable")
                })
        })
    }
}

impl Drop for Integrated {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.bundle, fs::Permissions::from_mode(0o755));
    }
}

fn wait_until<T>(mut observe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = observe() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "integrated turn did not reach the expected boundary"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn send_http(mut provider: TcpStream, status: &str, body: &str) -> std::io::Result<()> {
    write!(
        provider,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn answer_model(provider: TcpStream, output: Value) -> std::io::Result<()> {
    let body = json!({"model":"fixture","status":"completed","output":output,
        "usage":{"input_tokens":1,"output_tokens":1}})
    .to_string();
    send_http(provider, "200 OK", &body)
}

fn complete_model(provider: TcpStream) {
    answer_model(
        provider,
        json!([{"type":"message","role":"assistant",
        "content":[{"type":"output_text","text":"Synthetic answer"}]}]),
    )
    .unwrap();
}

fn release_queued_read(provider: TcpStream) {
    let result = answer_model(
        provider,
        json!([{"type":"function_call","name":"read",
        "call_id":"late-read","arguments":"{\"path\":\"task.txt\"}"}]),
    );
    if let Err(error) = result {
        assert!(matches!(
            error.kind(),
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
        ));
    }
}

fn terminal(process: &mut RpcProcess) -> Value {
    process.receive(|frame| frame["method"] == "turn/completed")["params"].clone()
}

fn canonical(value: &Value) -> Vec<u8> {
    serde_json_canonicalizer::to_vec(value).unwrap()
}

fn credential_canary() -> String {
    let fixture = fixture_json!("sink-canaries.json");
    let recipe = &fixture["generated_input_marker"];
    format!(
        "{}{}",
        recipe["prefix"].as_str().unwrap(),
        recipe["repeat_character"]
            .as_str()
            .unwrap()
            .repeat(recipe["repeat_count"].as_u64().unwrap() as usize)
    )
}

fn assert_refused(frame: &Value) {
    assert!(frame["error"]["data"]["code"].as_str().is_some());
    assert!(frame.get("result").is_none());
}

fn held(frame: &Value) -> bool {
    frame["error"]["data"]["code"] == "work_held"
        || matches!(
            frame["result"]["state"]["phase"].as_str(),
            Some("held" | "reconciling")
        )
}

/// On a busy computer the writer that is gone may hold its lease a little longer, and the second
/// that NUVO has to ask for its authority may be too short.
fn reply_when_free(reader: &mut RpcProcess, frame: &Value) -> Value {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let answer = reader.reply(frame);
        let again = held(&answer) || answer["error"]["data"]["code"] == "authority_missing";
        if !again || std::time::Instant::now() > end {
            return answer;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn count(events: &[Value], names: &[&str]) -> usize {
    events
        .iter()
        .filter(|event| {
            event["event"]
                .as_str()
                .is_some_and(|name| names.contains(&name))
        })
        .count()
}

fn assert_no_new_dispatch(fixture: &Integrated, baseline: &[Value]) {
    fixture.no_pending_provider_call();
    let work = [
        "turn_started",
        "model_dispatch_intent",
        "file_input_admitted",
        "tool_result",
        "effect_intent",
    ];
    let observed = if baseline.is_empty() {
        // Refused pre-admission requests need not have a run directory.
        fixture.events_if_present().unwrap_or_default()
    } else {
        fixture.events()
    };
    assert_eq!(count(&observed, &work), count(baseline, &work));
}

#[test]
fn integrated_native_inherited_unix_control_channel() {
    let fixture = Integrated::new();
    let mut local = RpcProcess::open(Some(&fixture.profile));
    assert_refused(&local.reply(&fixture.thread_frame(1, "start")));
    drop(local);

    let mut inherited = fixture.launch();
    let reply = inherited.reply(&fixture.thread_frame(2, "start"));
    assert_eq!(
        reply["result"]["capabilities"]["status"], "ready",
        "the native child must accept its inherited connected Unix stream"
    );
    assert!(inherited.issuer().observed("observe"));
}

#[test]
fn integrated_start_fences_unbound_and_stale_admission() {
    let fixture = Integrated::new();
    let refusal = RpcProcess::open(None).reply(&fixture.thread_frame(10, "start"));
    assert_eq!(refusal["error"]["data"]["code"], "authority_missing");
    let mut process = fixture.launch();
    for (id, section, field, value, code) in [
        (11, "claim", "cortex_round", json!(2), "scope_mismatch"),
        (
            12,
            "scope",
            "profile_sha256",
            json!("0".repeat(64)),
            "scope_mismatch",
        ),
        (
            13,
            "identity",
            "binding_generation",
            json!(GENERATION + 1),
            "stale_binding",
        ),
    ] {
        let mut start = fixture.thread_frame(id, "start");
        start["params"][section][field] = value;
        assert_eq!(process.reply(&start)["error"]["data"]["code"], code);
    }
    let capabilities = fixture.ready(&mut process);
    let mut wrong = fixture.turn_frame(14, &"0".repeat(64));
    wrong["params"]["command_id"] = json!("wrong-capabilities");
    assert_eq!(
        process.reply(&wrong)["error"]["data"]["code"],
        "capability_mismatch"
    );
    fixture.no_pending_provider_call();
    assert!(
        fixture
            .events()
            .iter()
            .all(|event| event["event"] != "turn_started")
    );
    process.send(&fixture.turn_frame(2, &capabilities));
    answer_model(
        fixture.wait_for_provider(),
        json!([{"type":"function_call","name":"read",
        "call_id":"read-task","arguments":"{\"path\":\"task.txt\"}"}]),
    )
    .unwrap();
    complete_model(fixture.wait_for_provider());
    let done = terminal(&mut process);
    assert_eq!(done["receipt"]["identity"], fixture.identity);
    assert_eq!(done["receipt"]["outcome"], "completed");
    assert_eq!(done["receipt"]["skills_loaded"][0]["slug"], "fixture");
    assert_eq!(done["receipt"]["files_written"], json!([]));
    let events = fixture.events();
    assert!(events.iter().any(|event| event["event"] == "tool_result"
        && event["data"]["tool"] == "read"
        && event["data"]["outcome"] == "succeeded"));
    assert!(events.iter().all(|event| event["event"] != "effect_intent"));
}

#[test]
fn integrated_skill_refusals_complete_with_failed_receipts_and_no_dispatch() {
    let cases = [
        (
            "skill_root_missing",
            include_str!(
                "../../../nuvo-receipt/tests/fixtures/kos-skill-root-missing-rpc-v1.json"
            ),
        ),
        (
            "skill_digest_mismatch",
            include_str!(
                "../../../nuvo-receipt/tests/fixtures/kos-skill-digest-mismatch-rpc-v1.json"
            ),
        ),
    ];
    for (code, example) in cases {
        let fixture = Integrated::new();
        if code == "skill_root_missing" {
            let moved = fixture.bundle.with_file_name("displaced");
            fs::rename(&fixture.bundle, &moved).unwrap();
            fs::set_permissions(&moved, fs::Permissions::from_mode(0o755)).unwrap();
        } else {
            let skill = fixture.bundle.join("SKILL.md");
            fs::set_permissions(&skill, fs::Permissions::from_mode(0o644)).unwrap();
            fs::write(&skill, b"# Changed skill\n").unwrap();
            fs::set_permissions(&skill, fs::Permissions::from_mode(0o444)).unwrap();
        }

        let mut process = fixture.launch();
        let capabilities = fixture.ready(&mut process);
        let turn = fixture.turn_frame(2, &capabilities);
        let ack = process.reply(&turn);
        assert_eq!(ack["result"]["disposition"], "accepted", "{code}");
        let frame = process.receive(|frame| frame["method"] == "turn/completed");
        assert!(nuvo_journal::valid_rpc(&frame));
        let expected = nuvo_journal::parse_unique(example.as_bytes()).unwrap();
        assert!(nuvo_journal::valid_rpc(&expected));
        assert_eq!(frame["method"], expected["method"], "{code}");
        let actual = &frame["params"];
        let expected = &expected["params"];
        let receipt = &actual["receipt"];
        let state = &actual["state"];
        assert_eq!(actual["outcome"], "failed");
        assert_eq!(actual["outcome"], expected["outcome"]);
        assert_eq!(actual["run_id"], fixture.identity["run_id"]);
        assert_eq!(
            actual["binding_generation"],
            fixture.identity["binding_generation"]
        );
        assert_eq!(actual["turn_id"], turn["params"]["turn_id"]);
        assert_eq!(state["phase"], expected["state"]["phase"]);
        assert_eq!(state["return"], expected["state"]["return"]);
        assert_eq!(receipt["identity"], fixture.identity);
        assert_eq!(receipt["outcome"], actual["outcome"]);
        assert_eq!(receipt["through_seq"], actual["seq"]);
        assert_eq!(state["terminal_seq"], actual["seq"]);
        assert_eq!(state["receipt"]["through_seq"], actual["seq"]);
        let sealed = fixture.receipt_on_disk();
        assert_eq!(sealed, canonical(receipt));
        assert_eq!(state["receipt"]["receipt_sha256"], rpc::digest(&sealed));
        let refusals = receipt["refusals"].as_array().unwrap();
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0]["refusal"]["code"], code);
        assert_eq!(refusals[0]["refusal"]["stage"], "skill");
        assert_eq!(refusals[0]["refusal"]["turn_id"], actual["turn_id"]);
        assert_eq!(
            refusals[0]["refusal"],
            expected["receipt"]["refusals"][0]["refusal"]
        );
        for field in ["model_calls", "skills_loaded", "files_written"] {
            assert_eq!(receipt[field], json!([]));
            assert_eq!(receipt[field], expected["receipt"][field]);
        }
        let events = fixture.events();
        assert_eq!(count(&events, &["turn_started"]), 1);
        assert_eq!(
            count(
                &events,
                &[
                    "model_dispatch_intent",
                    "model_settled",
                    "file_input_admitted",
                    "tool_result",
                    "effect_intent",
                    "skill_loaded"
                ]
            ),
            0,
            "{code}",
        );
        fixture.no_pending_provider_call();
    }
}

#[test]
fn integrated_new_launch_requires_its_own_capability_decision() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let old = fixture.ready(&mut first);
    drop(first);

    let mut second = fixture.launch();
    let mut stale = fixture.turn_frame(2, &old);
    stale["params"]["command_id"] = json!("new-command-with-old-capabilities");
    assert_eq!(
        second.reply(&stale)["error"]["data"]["code"],
        "capability_missing",
        "a fresh launch must refuse the previous launch's capability digest"
    );
    let ready = second.reply(&fixture.thread_frame(3, "start"));
    let current = ready["result"]["capabilities"]["capabilities_sha256"]
        .as_str()
        .expect("the fresh launch can negotiate");
    assert_ne!(current, old);
    stale["id"] = json!(4);
    stale["params"]["command_id"] = json!("different-new-command-with-old-capabilities");
    assert_eq!(
        second.reply(&stale)["error"]["data"]["code"],
        "capability_mismatch"
    );
    fixture.no_pending_provider_call();
    second.send(&fixture.turn_frame(5, current));
    complete_model(fixture.wait_for_provider());
    fixture.receipt_on_disk();
}

#[test]
fn integrated_command_replay_dispatches_once_after_lost_ack() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    let start = fixture.turn_frame(2, &capabilities);
    first.send(&start);
    complete_model(fixture.wait_for_provider());
    let receipt = fixture.receipt_on_disk();
    drop(first);
    let events = fixture.events();
    let ack = events
        .iter()
        .find(|event| {
            event["event"] == "rpc_command_acknowledged"
                && event["data"]["command"]["command_id"] == START
        })
        .expect("start decision was durable");
    let mut restarted = fixture.launch_for_seal(&receipt);
    let resumed = restarted.reply(&fixture.thread_frame(3, "resume"));
    assert_eq!(resumed["result"]["state"]["phase"], "terminal");
    let mut replay_request = fixture_json!("lost-ack-replay.json")["replay_request"].clone();
    replay_request["params"]["capabilities_sha256"] = json!(capabilities);
    assert_eq!(replay_request["params"], start["params"]);
    let replay = restarted.reply(&replay_request);
    assert_eq!(replay["result"]["ack_seq"], ack["seq"]);
    assert_eq!(replay["result"]["disposition"], "accepted");
    let mut changed = fixture_json!("changed-input-replay.json")["request"].clone();
    changed["params"]["capabilities_sha256"] = json!(capabilities);
    assert_eq!(
        restarted.reply(&changed)["error"]["data"]["code"],
        "command_conflict"
    );
    let events = fixture.events();
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "turn_started")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "rpc_command_disposition"
                && event["data"]["command"]["command_id"] == START
                && event["data"]["disposition"] == "applied")
            .count(),
        1
    );
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_interrupt_fences_dispatch_and_seals_bound_turn() {
    let fixture = Integrated::new();
    let mut process = fixture.launch();
    let capabilities = fixture.ready(&mut process);
    // All four observations use the same clock. Accepting the connection is
    // the provider-side observation of the model dispatch.
    let issued = Instant::now();
    process.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let last_dispatch = Instant::now();
    let kos_received = Instant::now();
    let interrupt = fixture_json!("interrupt.json");
    let mut without_channel = RpcProcess::open(Some(&fixture.profile));
    assert_refused(&without_channel.reply(&interrupt["request"]));
    drop(without_channel);
    let reply = reply_when_free(&mut process, &interrupt["request"]);
    let durable_acceptance = Instant::now();
    let before_release = fixture.events();
    assert!(
        issued <= last_dispatch
            && last_dispatch <= kos_received
            && kos_received <= durable_acceptance
    );
    assert!(last_dispatch.duration_since(issued) <= Duration::from_secs(60));
    release_queued_read(pending);
    let done = terminal(&mut process);
    let events = fixture.events();
    let stop = events
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    assert_eq!(reply["result"]["ack_seq"], stop["seq"]);
    assert_eq!(done["receipt"]["identity"], fixture.identity);
    assert_eq!(done["receipt"]["outcome"], interrupt["expected"]["outcome"]);
    assert_eq!(
        done["receipt"]["stop_reason"],
        interrupt["expected"]["stop_reason"]
    );
    assert_eq!(done["receipt"]["files_written"], json!([]));
    assert_eq!(canonical(&done["receipt"]), fixture.receipt_on_disk());
    assert_no_new_dispatch(&fixture, &before_release);
    assert_eq!(
        count(
            &events,
            &["file_input_admitted", "tool_result", "effect_intent"]
        ),
        0
    );
}

#[test]
fn integrated_chat_model_checks_the_admitted_tuple_and_reads_back_the_seal() {
    let fixture = Integrated::with_model("openai-chat-completions", "vendor/model");
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    let baseline = fixture.events_if_present().unwrap_or_default();
    let mut mismatched = fixture.turn_frame(2, &capabilities);
    mismatched["params"]["chosen_model"]["model"] = json!("vendor/other");
    assert_eq!(
        first.reply(&mismatched)["error"]["data"]["code"],
        "invalid_input"
    );
    assert_no_new_dispatch(&fixture, &baseline);

    let start = fixture.turn_frame(3, &capabilities);
    first.send(&start);
    let (socket, request) = fixture.provider_request("/v1/chat/completions");
    let request: Value = serde_json::from_slice(&request).unwrap();
    assert_eq!(request["model"], "vendor/model");
    let chat_response = include_str!("../../../nuvo-provider/tests/fixtures/chat-completions.json");
    send_http(socket, "200 OK", chat_response).unwrap();
    let bytes = fixture.receipt_on_disk();
    drop(first);

    let mut resumed = fixture.launch_for_seal(&bytes);
    let reply = resumed.reply(&fixture.thread_frame(4, "resume"));
    let receipt = &reply["result"]["receipt"];
    assert_eq!(canonical(receipt), bytes);
    assert_eq!(
        reply["result"]["state"]["receipt"]["receipt_sha256"],
        rpc::digest(&bytes)
    );
    assert_eq!(
        receipt["model_calls"][0]["chosen_model"],
        start["params"]["chosen_model"]
    );
    assert_eq!(
        receipt["model_calls"][0]["served_model"]["model"],
        "served-chat-v1"
    );
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_resume_returns_the_original_sealed_receipt() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    complete_model(fixture.wait_for_provider());
    let bytes = fixture.receipt_on_disk();
    drop(first);
    let mut resumed = fixture.launch_for_seal(&bytes);
    let mut stale = fixture.thread_frame(3, "resume");
    stale["params"]["identity"]["binding_generation"] = json!(GENERATION + 1);
    assert_eq!(
        resumed.reply(&stale)["error"]["data"]["code"],
        "stale_binding"
    );
    let reply = resumed.reply(&fixture.thread_frame(4, "resume"));
    let state = &reply["result"]["state"];
    assert_eq!(canonical(&reply["result"]["receipt"]), bytes);
    assert_eq!(state["receipt"]["receipt_sha256"], rpc::digest(&bytes));
    assert_eq!(
        state["terminal_seq"],
        reply["result"]["receipt"]["through_seq"]
    );
    drop(resumed);
    let mut forged = reply["result"]["receipt"].clone();
    forged["elapsed_ms"] = json!(forged["elapsed_ms"].as_u64().unwrap() + 1);
    fs::write(fixture.journal.join("receipt.json"), canonical(&forged)).unwrap();
    let refused = fixture
        .launch_for_seal(&bytes)
        .reply(&fixture.thread_frame(5, "resume"));
    assert!(refused["error"]["code"].is_number());
    assert!(refused.get("result").is_none());
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_outputs_exclude_credentials() {
    let fixture = Integrated::new();
    let mut process = fixture.launch();
    let capabilities = fixture.ready(&mut process);
    let canary = credential_canary();
    let mut rejected = fixture.turn_frame(3, &capabilities);
    rejected["params"]["input"] = json!(canary);
    process.send(&rejected);
    let refusal = process.receive(|frame| frame.get("error").is_some());
    assert_eq!(refusal["error"]["data"]["code"], "invalid_input");
    fixture.no_pending_provider_call();
    process.send(&fixture.turn_frame(2, &capabilities));
    complete_model(fixture.wait_for_provider());
    let done = terminal(&mut process);
    let receipt = fixture.receipt_on_disk();
    let stderr = process.stop_and_read_stderr();
    let mut resumed = fixture.launch_for_seal(&receipt);
    let reply = resumed.reply(&fixture.thread_frame(4, "resume"));
    let recovery_stderr = resumed.stop_and_read_stderr();
    assert_eq!(canonical(&done["receipt"]), receipt);
    assert_eq!(canonical(&reply["result"]["receipt"]), receipt);
    let journal = fs::read(fixture.journal.join("journal.jsonl")).unwrap();
    for data in process.output.iter().chain(resumed.output.iter()).chain([
        &journal,
        &receipt,
        &stderr,
        &recovery_stderr,
    ]) {
        assert!(
            !data
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        );
    }
}

#[test]
fn integrated_authority_withdrawn_after_negotiation_fences_dispatch() {
    let fixture = Integrated::new();
    let mut without_channel = RpcProcess::open(Some(&fixture.profile));
    assert_refused(&without_channel.reply(&fixture.thread_frame(8, "start")));
    assert_no_new_dispatch(&fixture, &[]);
    drop(without_channel);

    let boundary = fixture_json!("boundary-cases.json");
    for (field, value) in [
        (
            "claim_committed",
            boundary["authority"][2]["claim_committed"].clone(),
        ),
        ("status", boundary["authority"][3]["phase"].clone()),
        ("row_kind", boundary["authority"][4]["row_kind"].clone()),
    ] {
        let mut admission = fixture.admission();
        admission[field] = value;
        let reply = fixture
            .launch_with(admission, None)
            .reply(&fixture.thread_frame(9, "start"));
        assert_refused(&reply);
        assert_no_new_dispatch(&fixture, &[]);
    }

    for phase in ["apply_start", "dispatch_model"] {
        let fixture = Integrated::new();
        let mut active = fixture.launch_with(fixture.admission(), Some(phase));
        let capabilities = fixture.ready(&mut active);
        let start = fixture.turn_frame(2, &capabilities);
        active.send(&start);
        active.issuer().wait_for(phase, WAIT);
        let before = fixture.events();
        active
            .issuer()
            .update(|admission| admission["permissions"]["start"] = json!(false));
        active.issuer().release();
        let decision = active.receive(|frame| frame["id"] == start["id"]);
        if decision.get("error").is_some() {
            assert_refused(&decision);
        } else {
            // The durable start ACK may already precede the lost authority.
            assert_eq!(decision["result"]["disposition"], "accepted");
            wait_until(|| {
                fixture
                    .events()
                    .iter()
                    .any(|event| {
                        event["event"] == "run_status_changed" && event["data"]["phase"] == "held"
                    })
                    .then_some(())
            });
        }
        assert_no_new_dispatch(&fixture, &before);
    }
}

#[test]
fn integrated_writer_crash_at_each_boundary_recovers_or_holds() {
    // The issuer withholds the next grant after the named durable fact. The
    // external-dispatch case instead holds a request already seen by the provider.
    for (barrier, acked, started, request_sent) in [
        (Some("acknowledge_start"), false, false, false),
        (Some("apply_start"), true, false, false),
        (Some("dispatch_model"), true, true, false),
        (None, true, true, true),
    ] {
        let fixture = Integrated::new();
        let mut first = fixture.launch_with(fixture.admission(), barrier);
        let capabilities = fixture.ready(&mut first);
        let start = fixture.turn_frame(2, &capabilities);
        first.send(&start);
        let outstanding = if let Some(phase) = barrier {
            first.issuer().wait_for(phase, WAIT);
            fixture.no_pending_provider_call();
            None
        } else {
            Some(fixture.wait_for_provider())
        };
        let before = fixture.events();
        let command_fact = |event: &&Value| event["data"]["command"]["command_id"] == START;
        assert!(
            before
                .iter()
                .filter(command_fact)
                .any(|event| event["event"] == "rpc_command_recorded")
        );
        assert_eq!(
            before
                .iter()
                .filter(command_fact)
                .any(|event| event["event"] == "rpc_command_acknowledged"),
            acked
        );
        assert_eq!(count(&before, &["turn_started"]), usize::from(started));
        assert_eq!(
            count(&before, &["model_dispatch_intent"]),
            usize::from(request_sent)
        );
        assert_eq!(
            count(
                &before,
                &["file_input_admitted", "tool_result", "effect_intent"]
            ),
            0
        );
        let old_lease = before.last().unwrap()["lease_generation"].as_u64().unwrap();
        if barrier.is_some() {
            let mut overlapping = fixture.launch();
            let reply = overlapping.reply(&fixture.thread_frame(9, "resume"));
            assert!(held(&reply) || reply["error"]["data"]["code"].as_str().is_some());
            assert_eq!(
                count(&fixture.events(), &["lease_acquired"]),
                count(&before, &["lease_acquired"])
            );
            assert_no_new_dispatch(&fixture, &before);
        }
        drop(first);
        drop(outstanding);

        let mut restarted = fixture.launch();
        if barrier == Some("apply_start") {
            let _ = restarted.reply(&start);
            assert!(
                fixture
                    .events()
                    .iter()
                    .filter(command_fact)
                    .all(|event| event["event"] != "rpc_command_disposition"),
                "a cold replay must keep the acknowledged start pending"
            );
        }
        let resume = restarted.reply(&fixture.thread_frame(10, "resume"));
        let after_lease = fixture.events().last().unwrap()["lease_generation"]
            .as_u64()
            .unwrap();
        assert!(after_lease > old_lease);
        if request_sent {
            assert!(
                held(&resume),
                "unknown external work must hold on the original turn"
            );
            assert_eq!(
                count(&fixture.events(), &["run_terminal", "receipt_sealed"]),
                0
            );
            assert_no_new_dispatch(&fixture, &before);
            continue;
        }
        if started && held(&resume) {
            assert_no_new_dispatch(&fixture, &before);
            continue;
        }
        assert!(resume.get("result").is_some());
        let replay = restarted.reply(&start);
        assert_eq!(replay["result"]["disposition"], "accepted");
        if acked {
            let ack = before
                .iter()
                .filter(command_fact)
                .find(|event| event["event"] == "rpc_command_acknowledged")
                .unwrap();
            assert_eq!(replay["result"]["ack_seq"], ack["seq"]);
        }
        complete_model(fixture.wait_for_provider());
        fixture.receipt_on_disk();
        assert_eq!(count(&fixture.events(), &["turn_started"]), 1);
        fixture.no_pending_provider_call();
    }
}

#[test]
fn integrated_unvalidated_start_record_cannot_recover_stale_capabilities() {
    let fixture = Integrated::new();
    let mut original = fixture.launch();
    let stale = fixture.ready(&mut original);
    drop(original);
    let command = fixture.turn_frame(2, &stale);
    let mut cold = fixture.launch();
    assert_refused(&cold.reply(&command));
    drop(cold);
    let path = fixture.journal.join("journal.jsonl");
    let journal = fs::read_to_string(&path).unwrap();
    let (prefix, last) = journal.trim_end_matches('\n').rsplit_once('\n').unwrap();
    let last: Value = serde_json::from_str(last).unwrap();
    assert_eq!(last["event"], "rpc_command_acknowledged");
    assert_eq!(last["data"]["disposition"], "refused");
    // Model a crash immediately after the preceding unvalidated record.
    fs::write(&path, format!("{prefix}\n")).unwrap();

    let mut restarted = fixture.launch();
    let resumed = restarted.reply(&fixture.thread_frame(3, "resume"));
    assert_eq!(resumed["result"]["capabilities"]["status"], "ready");
    let answer = restarted.reply(&command);
    assert_eq!(
        answer["error"]["data"]["code"], "capability_mismatch",
        "a record without original capability validation cannot promote a stale start"
    );
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_active_read_grant_requires_exact_seal_reference() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    complete_model(fixture.wait_for_provider());
    let bytes = fixture.receipt_on_disk();
    drop(first);
    let before = fixture.events();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    for reference in [
        Value::Null,
        json!({"receipt_sha256":rpc::digest(&bytes)}),
        json!({"through_seq":receipt["through_seq"]}),
        json!({"receipt_sha256":rpc::digest(&bytes),"through_seq":0}),
    ] {
        let mut grant = fixture.admission();
        grant["read_seal"] = reference;
        let denied = fixture
            .launch_with(grant, None)
            .reply(&fixture.thread_frame(3, "resume"));
        assert!(
            denied["error"]["code"].is_number() && denied.get("result").is_none(),
            "active read grant must name the exact digest and terminal cutoff"
        );
        assert_eq!(fixture.events(), before);
    }
    let answer = fixture
        .launch_for_seal(&bytes)
        .reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(canonical(&answer["result"]["receipt"]), bytes);
    assert_eq!(fixture.events(), before);
}

#[test]
fn integrated_read_authority_returns_original_seal_without_start_permission() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    complete_model(fixture.wait_for_provider());
    let bytes = fixture.receipt_on_disk();
    let receipt: Value = serde_json::from_slice(&bytes).unwrap();
    drop(first);

    // The synthetic KOS issuer already observed its return; the child gets read permission only.
    let mut read_only = fixture.admission();
    read_only["status"] = json!("returned");
    read_only["permissions"]["start"] = json!(false);
    read_only["read_seal"] =
        json!({"receipt_sha256":rpc::digest(&bytes),"through_seq":receipt["through_seq"]});
    read_only["return_identity"] = json!("fixture-committed-return");
    let before = fixture.events();
    let mut start_only = fixture.admission();
    start_only["permissions"]["read_seal"] = json!(false);
    assert_refused(
        &fixture
            .launch_with(start_only, None)
            .reply(&fixture.thread_frame(3, "resume")),
    );
    assert_no_new_dispatch(&fixture, &before);
    let mut reader = fixture.launch_with(read_only.clone(), None);
    let resume = reader.reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(canonical(&resume["result"]["receipt"]), bytes);
    assert_eq!(resume["result"]["state"]["return"]["owner"], "kos");
    assert_eq!(
        fixture.events(),
        before,
        "readback must not advance the journal"
    );
    let mut fresh_turn = fixture.turn_frame(5, &capabilities);
    fresh_turn["params"]["command_id"] = json!("unpermitted-new-turn");
    assert_refused(&reader.reply(&fresh_turn));
    assert_no_new_dispatch(&fixture, &before);
    drop(reader);

    for (field, value) in [
        ("receipt_sha256", json!("0".repeat(64))),
        (
            "through_seq",
            json!(receipt["through_seq"].as_u64().unwrap() + 1),
        ),
    ] {
        let mut forged = read_only.clone();
        forged["read_seal"][field] = value;
        let refused = fixture
            .launch_with(forged, None)
            .reply(&fixture.thread_frame(6, "resume"));
        assert_refused(&refused);
        assert_no_new_dispatch(&fixture, &before);
    }
    let mut wrong_binding = fixture.thread_frame(7, "resume");
    wrong_binding["params"]["identity"]["binding_generation"] = json!(GENERATION + 1);
    assert_refused(
        &fixture
            .launch_with(read_only.clone(), None)
            .reply(&wrong_binding),
    );
    assert_no_new_dispatch(&fixture, &before);
    let mut wrong_project = read_only.clone();
    wrong_project["identity"]["project_id"] = json!("other-fixture");
    wrong_project["identity"]["worker"] = json!("agent@other-fixture");
    assert_refused(
        &fixture
            .launch_with(wrong_project, None)
            .reply(&fixture.thread_frame(8, "resume")),
    );
    assert_no_new_dispatch(&fixture, &before);
    let repeated = fixture
        .launch_with(read_only.clone(), None)
        .reply(&fixture.thread_frame(9, "resume"));
    assert_eq!(canonical(&repeated["result"]["receipt"]), bytes);
    assert_eq!(count(&fixture.events(), &["receipt_sealed"]), 1);
    assert_eq!(count(&fixture.events(), &["return_intent", "returned"]), 0);
    assert_no_new_dispatch(&fixture, &before);
    let seal = fixture.journal.join("receipt.json");
    fs::rename(&seal, fixture.journal.join("fixture-original-seal.json")).unwrap();
    assert_refused(
        &fixture
            .launch_with(read_only, None)
            .reply(&fixture.thread_frame(10, "resume")),
    );
    assert!(
        !seal.exists(),
        "a read authorization must not rebuild a missing seal"
    );
    assert_no_new_dispatch(&fixture, &before);
}

#[test]
fn integrated_revoke_lost_reply_and_channel_loss() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending_provider = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    first.send(&revoke);
    let boundary = fixture_json!("boundary-cases.json");
    let replay = &boundary["revoke"][1]["replay_request"];
    assert_eq!(revoke["params"], replay["params"]);
    assert_ne!(revoke["id"], replay["id"]);
    // Ignore the original response and retry while the original socket is open.
    let repeated = first.reply(replay);
    let unresolved = fixture.events();
    let stop = unresolved
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    assert_eq!(repeated["result"]["ack_seq"], stop["seq"]);
    assert_eq!(count(&unresolved, &["run_stopped"]), 1);
    assert_eq!(
        count(
            &unresolved,
            &["model_settled", "run_terminal", "receipt_sealed"]
        ),
        0,
        "revoke acknowledgement must not settle an unresolved provider call"
    );
    assert!(!fixture.journal.join("receipt.json").exists());
    assert!(
        !first
            .pending
            .iter()
            .any(|frame| frame["method"] == "turn/completed")
    );
    fixture.no_pending_provider_call();

    // A reply on that same socket proves the original call settled.
    release_queued_read(pending_provider);
    let done = terminal(&mut first);
    let original_seal = fixture.receipt_on_disk();
    assert_eq!(canonical(&done["receipt"]), original_seal);
    let events = fixture.events();
    let model = events
        .iter()
        .find(|event| event["event"] == "model_settled")
        .unwrap();
    assert_eq!(model["data"]["model_call_id"], "model-1");
    assert_eq!(model["data"]["outcome"], "completed");
    assert!(model["seq"].as_u64() > stop["seq"].as_u64());
    assert_eq!(count(&events, &["model_settled"]), 1);
    assert_eq!(count(&events, &["run_stopped"]), 1);
    assert_no_new_dispatch(&fixture, &unresolved);
    drop(first);
    let mut restarted = fixture.launch_for_seal(&original_seal);
    let resume = restarted.reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(canonical(&resume["result"]["receipt"]), original_seal);
    assert_eq!(restarted.reply(replay)["result"]["ack_seq"], stop["seq"]);

    let fixture = Integrated::new();
    let mut process = fixture.launch();
    let capabilities = fixture.ready(&mut process);
    process.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let before = fixture.events();
    let disconnected = Instant::now();
    process.issuer().disconnect();
    release_queued_read(pending);
    let clock = &boundary["revoke"][2]["fake_clock_ms"];
    let disconnect_ms = clock["disconnect"].as_u64().unwrap();
    for (index, at) in clock["queued_dispatch_attempts"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let delay = Duration::from_millis(at.as_u64().unwrap() - disconnect_ms);
        thread::sleep(delay.saturating_sub(disconnected.elapsed()));
        let id = 5 + index as u64;
        let mut after_disconnect = fixture.turn_frame(id, &capabilities);
        after_disconnect["params"]["command_id"] = json!(format!("after-channel-loss-{id}"));
        assert_refused(&process.reply(&after_disconnect));
        assert_no_new_dispatch(&fixture, &before);
    }
    wait_until(|| {
        fixture
            .events()
            .iter()
            .any(|event| {
                event["event"] == "run_status_changed"
                    && matches!(
                        event["data"]["phase"].as_str(),
                        Some("held" | "reconciling")
                    )
            })
            .then_some(())
    });
    assert_no_new_dispatch(&fixture, &before);
}

#[test]
fn integrated_stop_ack_recovers_all_durable_crash_cuts() {
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    for (mailbox_active, preserve_stop_fact) in [(true, false), (false, false), (false, true)] {
        let fixture = Integrated::new();
        let mut first = fixture.launch();
        let capabilities = fixture.ready(&mut first);
        first.send(&fixture.turn_frame(2, &capabilities));
        let pending = fixture.wait_for_provider();
        let reply = reply_when_free(&mut first, &revoke);
        let ack = reply["result"]["ack_seq"].as_u64().unwrap_or_else(|| panic!("{reply}"));
        drop(first);
        drop(pending);

        let journal_path = fixture.journal.join("journal.jsonl");
        let events = fixture.events();
        let last = if preserve_stop_fact { ack } else { ack - 1 };
        let mut cut = fs::read_to_string(&journal_path)
            .unwrap()
            .lines()
            .take(last as usize)
            .collect::<Vec<_>>()
            .join("\n");
        cut.push('\n');
        fs::write(journal_path, cut).unwrap();
        let mailbox_path = fixture.journal.join("turn-control.json");
        let mut mailbox: Value = serde_json::from_slice(&fs::read(&mailbox_path).unwrap()).unwrap();
        mailbox["ack"] = Value::Null;
        mailbox["active"] = json!(mailbox_active);
        fs::write(mailbox_path, canonical(&mailbox)).unwrap();

        let mut restarted = fixture.launch();
        let restored = reply_when_free(&mut restarted, &revoke)["result"]["ack_seq"]
            .as_u64()
            .expect("restart must recover the original durable stop");
        let recovered = fixture.events();
        let stop = recovered
            .iter()
            .find(|event| event["event"] == "run_stopped")
            .unwrap();
        assert_eq!(stop["seq"], restored);
        if preserve_stop_fact {
            assert_eq!(restored, ack);
        }
        assert_eq!(reply_when_free(&mut restarted, &revoke)["result"]["ack_seq"], restored);
        assert_eq!(count(&recovered, &["run_stopped"]), 1);
        assert_eq!(count(&recovered, &["run_terminal", "receipt_sealed"]), 0);
        assert_no_new_dispatch(&fixture, &events);
    }
}

#[test]
fn integrated_unknown_provider_stop_stays_unsealed_after_restart() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let reply = reply_when_free(&mut first, &revoke);
    let ack = reply["result"]["ack_seq"]
        .as_u64()
        .expect("stop is acknowledged before provider settlement");
    assert_eq!(
        count(
            &fixture.events(),
            &["model_settled", "run_terminal", "receipt_sealed"]
        ),
        0,
        "revoked call awaiting authoritative settlement must remain unsealed"
    );
    drop(first);
    drop(pending);

    let mut restarted = fixture.launch();
    let boundary = fixture_json!("boundary-cases.json");
    let replay = &boundary["revoke"][1]["replay_request"];
    assert_eq!(restarted.reply(replay)["result"]["ack_seq"], ack);
    assert!(held(&restarted.reply(&fixture.thread_frame(4, "resume"))));
    let events = fixture.events();
    assert_eq!(count(&events, &["run_stopped", "model_dispatch_intent"]), 2);
    assert_eq!(
        count(
            &events,
            &["model_settled", "run_terminal", "receipt_sealed"]
        ),
        0
    );
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_stop_ack_readback_survives_withdrawal_of_start() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let ack = reply_when_free(&mut first, &revoke)["result"]["ack_seq"].clone();
    drop(first);
    drop(pending);
    let before = fixture.events();

    let mut grant = fixture.admission();
    grant["permissions"] = json!({"start":false,"read_seal":false});
    let mut reader = fixture.launch_with(grant, None);
    assert_eq!(
        reply_when_free(&mut reader, &revoke)["result"]["ack_seq"],
        ack,
        "a committed stop ACK must be readable after start permission is withdrawn"
    );
    let mut changed = revoke.clone();
    changed["params"]["command_id"] = json!("different-stop-id");
    assert_refused(&reader.reply(&changed));
    changed = revoke.clone();
    changed["params"]["binding_generation"] = json!(GENERATION + 1);
    assert_refused(&reader.reply(&changed));
    let mailbox_path = fixture.journal.join("turn-control.json");
    let mut mailbox: Value = serde_json::from_slice(&fs::read(&mailbox_path).unwrap()).unwrap();
    mailbox["ack"] = Value::Null;
    fs::write(mailbox_path, canonical(&mailbox)).unwrap();
    assert_eq!(
        reply_when_free(&mut reader, &revoke)["result"]["ack_seq"],
        ack,
        "the committed journal sequence must survive a missing mailbox ACK cache"
    );
    assert_eq!(fixture.events(), before);
    fixture.no_pending_provider_call();
}

#[test]
fn integrated_read_only_stop_ack_waits_for_a_synced_journal() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let ack = reply_when_free(&mut first, &revoke)["result"]["ack_seq"].as_u64().unwrap();
    drop(first);
    drop(pending);
    let mut stop = fixture
        .events()
        .into_iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    let journal = fixture.journal.join("journal.jsonl");
    let prefix = fs::read_to_string(&journal)
        .unwrap()
        .lines()
        .take(ack as usize - 1)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&journal, format!("{prefix}\n")).unwrap();
    let mailbox_path = fixture.journal.join("turn-control.json");
    let mut mailbox: Value = serde_json::from_slice(&fs::read(&mailbox_path).unwrap()).unwrap();
    mailbox["ack"] = Value::Null;
    fs::write(mailbox_path, canonical(&mailbox)).unwrap();

    let writer = nuvo_journal::Writer::acquire(
        fixture.journal.parent().unwrap(),
        fixture.identity.clone(),
        "2026-12-12T09:35:00Z",
        nuvo_secrets::ExclusionFilter::default(),
    )
    .unwrap();
    let sequence = writer.events().len() as u64 + 1;
    stop["seq"] = json!(sequence);
    stop["lease_generation"] = json!(writer.generation());
    // A complete line is visible while the writer still owns the lease and
    // before the record's explicit synchronization boundary.
    let mut raw = fs::OpenOptions::new().append(true).open(&journal).unwrap();
    writeln!(raw, "{stop}").unwrap();

    let mut grant = fixture.admission();
    grant["permissions"] = json!({"start":false,"read_seal":false});
    let mut reader = fixture.launch_with(grant, None);
    assert!(
        held(&reader.reply(&revoke)),
        "read-only stop ACK must wait while the journal write is in progress"
    );
    raw.sync_data().unwrap();
    drop(raw);
    drop(writer);
    assert_eq!(reply_when_free(&mut reader, &revoke)["result"]["ack_seq"], sequence);
    assert_eq!(count(&fixture.events(), &["run_stopped"]), 1);
    fixture.no_pending_provider_call();
}

#[cfg(not(feature = "engine-fixture"))]
#[test]
fn integrated_default_build_refuses_stopped_settlement() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let ack = reply_when_free(&mut first, &revoke)["result"]["ack_seq"].clone();
    drop(first);
    drop(pending);
    let before = fixture.events();
    let stop = before
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();

    let mut grant = fixture.stopped_settlement(stop);
    let mut reader = fixture.launch_with(grant.clone(), None);
    let refusal = reader.reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(
        refusal["error"]["data"]["code"], "settlement_evidence_missing",
        "the default build must refuse a stopped-settlement attestation"
    );
    let canary = credential_canary();
    grant["settle_stopped"]["settlement"]["served_model"]["model"] = json!(canary);
    reader.issuer().update(|current| {
        current["settle_stopped"] = grant["settle_stopped"].clone();
    });
    let refusal = reader.reply(&fixture.thread_frame(5, "resume"));
    assert_eq!(
        refusal["error"]["data"]["code"],
        "settlement_evidence_missing"
    );
    let stderr = reader.stop_and_read_stderr();
    for output in reader.output.iter().chain(std::iter::once(&stderr)) {
        assert!(
            !output
                .windows(canary.len())
                .any(|window| window == canary.as_bytes())
        );
    }
    assert_eq!(fixture.events(), before);
    assert!(!fixture.journal.join("receipt.json").exists());
    let mut ack_reader = fixture.launch();
    assert_eq!(ack_reader.reply(&revoke)["result"]["ack_seq"], ack);
    assert_no_new_dispatch(&fixture, &before);
}

#[cfg(feature = "engine-fixture")]
#[test]
fn integrated_successor_seals_a_held_stop_after_verified_settlement() {
    let fixture = Integrated::new();
    let mut first = fixture.launch();
    let capabilities = fixture.ready(&mut first);
    first.send(&fixture.turn_frame(2, &capabilities));
    let pending = fixture.wait_for_provider();
    let revoke = fixture_json!("interrupt.json")["request"].clone();
    let ack = reply_when_free(&mut first, &revoke)["result"]["ack_seq"].clone();
    drop(first);
    drop(pending);
    let before = fixture.events();

    let stop = before
        .iter()
        .find(|event| event["event"] == "run_stopped")
        .unwrap();
    let scoped = fixture.stopped_settlement(stop);

    let mut wrong = scoped.clone();
    wrong["settle_stopped"]["model_call_id"] = json!("different-provider-call");
    assert_refused(
        &fixture
            .launch_with(wrong, None)
            .reply(&fixture.thread_frame(4, "resume")),
    );
    assert_eq!(fixture.events(), before);
    let mut ordinary = scoped.clone();
    ordinary.as_object_mut().unwrap().remove("settle_stopped");
    ordinary["status"] = json!("active");
    ordinary["permissions"]["read_seal"] = json!(true);
    assert_refused(
        &fixture
            .launch_with(ordinary, None)
            .reply(&fixture.thread_frame(4, "resume")),
    );
    assert_eq!(fixture.events(), before);

    let mut successor = fixture.launch_with(scoped, None);
    let refused = successor.reply(&revoke);
    assert_eq!(
        refused["error"]["data"]["code"], "authority_missing",
        "a settlement-only grant must not export a committed stop ACK"
    );
    assert!(refused.get("result").is_none());
    assert_eq!(fixture.events(), before);
    assert_refused(&successor.reply(&fixture.turn_frame(6, &capabilities)));
    let reconcile = successor.reply(&fixture.thread_frame(4, "resume"));
    assert!(reconcile["result"]["receipt"].is_null());
    assert!(
        fixture.journal.join("receipt.json").is_file(),
        "stopped-run scope must seal verified settlement after start permission is withdrawn"
    );
    let bytes = fixture.receipt_on_disk();
    assert_eq!(
        fixture.launch_for_seal(&bytes).reply(&revoke)["result"]["ack_seq"],
        ack
    );
    drop(successor);
    let resume = fixture
        .launch_for_seal(&bytes)
        .reply(&fixture.thread_frame(5, "resume"));
    assert_eq!(canonical(&resume["result"]["receipt"]), bytes);
    assert_no_new_dispatch(&fixture, &before);
}

#[test]
fn integrated_failed_admission_output_excludes_credentials() {
    let fixture = Integrated::new();
    let boundary = fixture_json!("boundary-cases.json");
    let canaries = fixture_json!("sink-canaries.json");
    let shape = credential_canary();
    let provider_marker = canaries["synthetic_markers"]["fake_provider_error"]
        .as_str()
        .unwrap();
    let denied = &boundary["failed_admission_output"];
    let mut invalid = fixture.admission();
    invalid["claim_committed"] = json!(false);
    invalid["permissions"] = json!({"start":false,"read_seal":false});
    invalid["scope"]["provider_credential_ref"] = json!(shape);
    invalid["private_error_detail"] = denied["private_error_detail"].clone();
    let mut first = fixture.launch_with(invalid.clone(), None);
    assert_eq!(
        first.reply(&fixture.thread_frame(1, "start")),
        denied["expected_reply"]
    );
    assert!(
        first.issuer().observed("observe"),
        "failed admission must be observed through the inherited KOS channel"
    );
    assert_no_new_dispatch(&fixture, &[]);
    let first_stderr = first.stop_and_read_stderr();
    invalid["status"] = json!("expired");
    let mut restarted = fixture.launch_with(invalid, None);
    assert_refused(&restarted.reply(&fixture.thread_frame(2, "resume")));
    assert_no_new_dispatch(&fixture, &[]);
    let recovery_stderr = restarted.stop_and_read_stderr();
    let journal = fixture
        .journal_text_if_present()
        .unwrap_or_default()
        .into_bytes();
    assert!(!fixture.journal.join("receipt.json").exists());
    let fixture = Integrated::new();
    let mut running = fixture.launch();
    let capabilities = fixture.ready(&mut running);
    running.send(&fixture.turn_frame(2, &capabilities));
    let body = json!({"error":{"message":provider_marker}}).to_string();
    send_http(fixture.wait_for_provider(), "401 Unauthorized", &body).unwrap();
    let done = terminal(&mut running);
    let bytes = fixture.receipt_on_disk();
    assert_eq!(canonical(&done["receipt"]), bytes);
    let provider_stderr = running.stop_and_read_stderr();
    let mut provider_recovery = fixture.launch_for_seal(&bytes);
    let resume = provider_recovery.reply(&fixture.thread_frame(4, "resume"));
    assert_eq!(canonical(&resume["result"]["receipt"]), bytes);
    let provider_recovery_stderr = provider_recovery.stop_and_read_stderr();
    let provider_journal = fixture
        .journal_text_if_present()
        .expect("the provider run must be journaled")
        .into_bytes();

    let forbidden = denied["forbid_in_output"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .chain([shape.as_str(), provider_marker])
        .collect::<Vec<_>>();
    for data in first
        .output
        .iter()
        .chain(restarted.output.iter())
        .chain(running.output.iter())
        .chain(provider_recovery.output.iter())
        .chain([
            &journal,
            &provider_journal,
            &bytes,
            &first_stderr,
            &recovery_stderr,
            &provider_stderr,
            &provider_recovery_stderr,
        ])
    {
        for marker in &forbidden {
            assert!(
                !data
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes())
            );
        }
    }
}
