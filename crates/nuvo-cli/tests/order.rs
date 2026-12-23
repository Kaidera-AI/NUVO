// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Unattended orders against the same scripted provider as ACP.
//! The closed box is built for Linux only; elsewhere NUVO refuses an order.
#![cfg(target_os = "linux")]

use std::{
    fs,
    io::Write,
    net::TcpListener,
    os::unix::{fs::{PermissionsExt, symlink}, net::UnixListener},
    path::Path,
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

#[allow(dead_code)]
#[path = "support/scripted.rs"]
mod scripted;

use scripted::{KEY, Say, model};

struct Order {
    project: tempfile::TempDir,
    command: Command,
}

impl Order {
    fn new(address: &str, text: &str, minutes: &str) -> Self {
        Self::with_result(address, text, minutes, Path::new("result.txt"))
    }

    fn with_result(address: &str, text: &str, minutes: &str, result: &Path) -> Self {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("order.txt"), text).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
        command
            .args(["run", "--order", "order.txt", "--minutes", minutes, "--result"])
            .arg(result)
            .current_dir(project.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("NUVO_HOME", project.path().join("nuvo-home"))
            .env("NUVO_PROVIDER_URL", address)
            .env("NUVO_PROVIDER_KEY", KEY)
            .env("NUVO_PROVIDER_FORMAT", "chat_completions")
            .env("NUVO_MODEL", "order-model")
            .env("NUVO_EFFORT", "low")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Self { project, command }
    }

    fn path(&self) -> &Path {
        self.project.path()
    }

    fn result(&self) -> String {
        fs::read_to_string(self.path().join("result.txt")).unwrap()
    }

    fn spawn(&mut self) -> Child {
        self.command.spawn().unwrap()
    }
}

fn finish(child: Child, code: i32) -> Output {
    let id = i32::try_from(child.id()).unwrap();
    let (send, ended) = std::sync::mpsc::channel();
    // Reads while it waits: a pipe may hold very little.
    thread::spawn(move || send.send(child.wait_with_output().unwrap()));
    let output = ended.recv_timeout(Duration::from_secs(12)).unwrap_or_else(|_| {
        let _ = rustix::process::kill_process(rustix::process::Pid::from_raw(id).unwrap(), rustix::process::Signal::KILL);
        panic!("the order did not exit: {:?}", ended.recv())
    });
    assert_eq!(
        output.status.code(),
        Some(code),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn events(output: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .inspect(|event| assert!(event.is_object(), "{event}"))
        .collect()
}

fn usage(input: u64, cached: u64, output: u64) -> Value {
    json!({"type":"usage","usage":{
        "input_tokens":input,"cached_input_tokens":cached,"output_tokens":output
    }})
}

fn usages(events: &[Value]) -> Vec<Value> {
    events.iter().filter(|event| event["type"] == "usage").cloned().collect()
}

fn tool_results(output: &Output) -> Vec<Value> {
    events(output).into_iter().filter(|event| event["type"] == "tool_result").collect()
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

#[test]
fn confines_commands_and_file_tools_to_the_working_copy_and_read_roots() {
    let outside = tempfile::tempdir().unwrap();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let hidden = outside.path().join("hidden.txt");
    let outside_write = outside.path().join("new.txt");
    let first_file = first.path().join("one.txt");
    let second_file = second.path().join("two.txt");
    fs::write(&hidden, "hidden").unwrap();
    fs::write(&first_file, "one\n").unwrap();
    fs::write(&second_file, "two\n").unwrap();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":format!("printf changed > {}", quote(&outside_write))})),
        Say::Call("bash", json!({"command":"printf changed > .git/keep.txt"})),
        Say::Call("bash", json!({"command":"printf changed > git-link.txt"})),
        Say::Call("bash", json!({"command":"printf changed > outside-link.txt"})),
        Say::Call("bash", json!({"command":format!("cat {}", quote(&hidden))})),
        Say::Call("write", json!({"path":outside_write,"content":"changed"})),
        Say::Call("write", json!({"path":".git/keep.txt","content":"changed"})),
        Say::Call("edit", json!({"path":"git-link.txt","oldText":"keep","newText":"changed"})),
        Say::Call("write", json!({"path":"outside-link.txt","content":"changed"})),
        Say::Call("read", json!({"path":hidden})),
        Say::Call("read", json!({"path":"outside-link.txt"})),
        Say::Call("bash", json!({"command":format!("printf changed > {}", quote(&first_file))})),
        Say::Call("write", json!({"path":second_file,"content":"changed"})),
        Say::Call("bash", json!({"command":format!("cat {} {}", quote(&first_file), quote(&second_file))})),
        Say::Call("read", json!({"path":first_file})),
        Say::Call("read", json!({"path":second_file})),
        Say::Text("Finished."),
    ]);
    let mut order = Order::new(&address, "Check the sandbox.", "1");
    order.command.arg("--read").arg(first.path()).arg("--read").arg(second.path());
    fs::create_dir(order.path().join(".git")).unwrap();
    fs::write(order.path().join(".git/keep.txt"), "keep").unwrap();
    symlink(".git/keep.txt", order.path().join("git-link.txt")).unwrap();
    symlink(&hidden, order.path().join("outside-link.txt")).unwrap();

    let results = tool_results(&finish(order.spawn(), 0));
    assert_eq!(results.len(), 16, "{results:?}");
    for event in &results[..13] {
        assert_eq!(event["ok"], false, "{event}");
    }
    for (event, expected) in results[13..].iter().zip(["one\ntwo", "one\n", "two\n"]) {
        assert_eq!(event["ok"], true, "{event}");
        assert_eq!(event["result"], expected, "{event}");
    }
    assert!(!outside_write.exists());
    assert_eq!(fs::read_to_string(hidden).unwrap(), "hidden");
    assert_eq!(fs::read_to_string(order.path().join(".git/keep.txt")).unwrap(), "keep");
    assert_eq!(fs::read_to_string(first_file).unwrap(), "one\n");
    assert_eq!(fs::read_to_string(second_file).unwrap(), "two\n");
}

#[test]
fn isolates_network_and_local_sockets_and_builds_with_a_private_tmp() {
    let network = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = network.local_addr().unwrap().port();
    let host_tmp = tempfile::tempdir_in("/tmp").unwrap();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":format!(": > /dev/tcp/127.0.0.1/{port}")})),
        Say::Call("bash", json!({"command":format!(
            "test \"$TMPDIR\" = /tmp && test ! -e {} && \
             cc check.c -o \"$TMPDIR/nuvo-built\" && echo built",
            quote(host_tmp.path())
        )})),
        Say::Call("bash", json!({
            "command":"test -S service.sock && \"$TMPDIR/nuvo-built\""
        })),
        Say::Text("Finished."),
    ]);
    let mut order = Order::new(&address, "Check the sandbox.", "1");
    let _local = UnixListener::bind(order.path().join("service.sock")).unwrap();
    fs::write(order.path().join("check.c"), r#"
#include <sys/socket.h>
#include <sys/un.h>
#include <stdio.h>

int main(void) {
    struct sockaddr_un address = { .sun_family = AF_UNIX, .sun_path = "service.sock" };
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd >= 0 && connect(fd, (struct sockaddr *)&address, sizeof address) == 0) {
        return 1;
    }
    puts("socket blocked");
    return 0;
}
"#).unwrap();

    let results = tool_results(&finish(order.spawn(), 0));
    assert_eq!(results.len(), 3, "{results:?}");
    assert_eq!(results[0]["ok"], false, "{}", results[0]);
    assert_eq!(results[1]["ok"], true, "{}", results[1]);
    assert_eq!(results[1]["result"], "built");
    assert_eq!(results[2]["ok"], true, "{}", results[2]);
    assert_eq!(results[2]["result"], "socket blocked");
}

#[test]
fn a_fresh_box_after_a_time_limit_keeps_the_same_walls() {
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("hidden.txt"), "hidden words").unwrap();
    let swap = format!("mv tools moved && mkdir tools && ln -s {} tools/bin", quote(outside.path()));
    let slow = json!({"command":"sleep 30","timeout":1});
    let (address, _) = model(vec![
        Say::Call("bash", slow.clone()),
        Say::Call("bash", json!({"command":"echo again > again.txt && cat again.txt"})),
        Say::Call("bash", json!({"command":swap})),
        Say::Call("bash", slow),
        Say::Call("bash", json!({"command":"cat tools/bin/hidden.txt"})),
        Say::Call("read", json!({"path":"tools/bin/hidden.txt"})),
        Say::Text("Finished."),
    ]);
    let mut order = Order::new(&address, "Check the sandbox.", "1");
    let tools = order.path().join("tools/bin");
    fs::create_dir_all(&tools).unwrap();
    order.command.arg("--read").arg(tools);

    let results = tool_results(&finish(order.spawn(), 0));
    assert_eq!(results.len(), 6, "{results:?}");
    assert_eq!(results[0]["ok"], false, "{}", results[0]);
    assert!(results[0]["result"].as_str().unwrap().contains("ran past its time limit"));
    assert_eq!(results[1]["result"], "again", "{}", results[1]);
    for event in &results[4..] {
        assert_eq!(event["ok"], false, "{event}");
        assert!(!event.to_string().contains("hidden words"), "{event}");
    }
}

#[test]
fn gives_an_empty_home_and_the_allowed_programs_and_no_open_files() {
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let programs = home.path().join("programs");
    let hidden = home.path().join("other-programs");
    for (folder, name) in [(&programs, "allowed-program"), (&hidden, "hidden-program")] {
        fs::create_dir(folder).unwrap();
        fs::write(folder.join(name), "#!/bin/sh\necho ran\n").unwrap();
        fs::set_permissions(folder.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(home.path().join("private.txt"), "private words").unwrap();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"allowed-program"})),
        Say::Call("bash", json!({"command":"hidden-program"})),
        Say::Call("bash", json!({"command":"ls -A ~ && mkdir ~/.cache && echo kept > ~/.cache/x && cat ~/.cache/x"})),
        Say::Call("bash", json!({"command":"cd /proc/$$/fd && for f in *; do [ $f -le 2 ] || readlink $f; done"})),
        Say::Text("Finished."),
    ]);
    let mut order = Order::new(&address, "Check the sandbox.", "1");
    let path = format!("{}:{}:/usr/bin:/bin", programs.display(), hidden.display());
    order.command.arg("--read").arg(&programs).env("HOME", home.path()).env("PATH", path);

    let results = tool_results(&finish(order.spawn(), 0));
    assert_eq!(results.len(), 4, "{results:?}");
    assert_eq!(results[0]["result"], "ran", "{}", results[0]);
    assert_eq!(results[1]["ok"], false, "{}", results[1]);
    assert_eq!(results[2]["result"], "programs\nkept", "{}", results[2]);
    assert!(!home.path().join(".cache").exists());
    let open = results[3]["result"].as_str().unwrap();
    assert!(!open.contains('/') || open.lines().all(|file| file.starts_with("/dev/")), "{open}");
}

#[test]
fn missing_or_broken_bwrap_refuses_before_any_command_or_model_call() {
    let no_bwrap = tempfile::tempdir().unwrap();
    for reason in ["bwrap is missing", "test namespace setup failed"] {
        if reason != "bwrap is missing" {
            let bwrap = no_bwrap.path().join("bwrap");
            fs::write(&bwrap, "#!/bin/sh\necho 'test namespace setup failed' >&2\nexit 1\n").unwrap();
            fs::set_permissions(&bwrap, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let mut order = Order::new(&address, "Run a command.", "1");
        order.command.env("PATH", no_bwrap.path());
        let output = finish(order.spawn(), 3);
        assert_end(&output, "not_started");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(reason), "{stderr}");
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(matches!(listener.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));
        assert!(!order.path().join("ran.txt").exists());
        assert!(!order.path().join("result.txt").exists());
    }
}

#[test]
fn finishes_one_order_in_the_working_copy_without_signing_in() {
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"pwd"})),
        Say::Call("bash", json!({"command":"printf built > build.txt"})),
        Say::Text("Order finished."),
    ]);
    let order_text = "boot worker\nCheck the working copy and build.\n";
    let mut order = Order::new(&address, order_text, "1");
    let cortex = order.path().join("cortex");
    fs::write(&cortex, "#!/bin/sh\ntouch cortex-ran\n").unwrap();
    fs::set_permissions(&cortex, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:/usr/bin:/bin", order.path().display());
    order.command.env("PATH", path);
    let output = finish(order.spawn(), 0);
    assert!(!order.path().join("cortex-ran").exists());
    assert_eq!(order.result(), "Order finished.");
    assert_eq!(fs::read_to_string(order.path().join("build.txt")).unwrap(), "built");
    let (headers, body) = seen.try_recv().unwrap();
    assert!(headers.contains(&format!("authorization: Bearer {KEY}")));
    assert_eq!(body["model"], "order-model");
    assert_eq!(body["reasoning_effort"], "low");
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1], json!({"role":"user","content":order_text}));
    let events = events(&output);
    assert_eq!(events[1], usage(10, 0, 2));
    assert_eq!(events[2]["type"], "tool_call");
    assert_eq!(events[2]["arguments"]["command"], "pwd");
    assert_eq!(events[3]["type"], "tool_result");
    assert_eq!(events[3]["id"], events[2]["id"]);
    assert_eq!(events[3]["result"], order.path().display().to_string());
    assert!(events.iter().any(|event| event["type"] == "text"));
    assert_eq!(usages(&events), vec![usage(10, 0, 2); 3]);
}

#[test]
fn refuses_guarded_commands_and_tells_the_model_how_to_end() {
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"rm keep.txt"})),
        Say::Text("QUESTION FOR THE LEAD: May I remove keep.txt?"),
    ]);
    let mut order = Order::new(&address, "Remove keep.txt", "1");
    fs::write(order.path().join("keep.txt"), "keep me").unwrap();
    let output = finish(order.spawn(), 0);
    assert!(order.path().join("keep.txt").exists());
    assert!(order.result().starts_with("QUESTION FOR THE LEAD:"));
    let events = events(&output);
    assert_eq!(events[3]["type"], "tool_result");
    assert_eq!(events[3]["ok"], false);
    let refusal = events[3]["result"].as_str().unwrap();
    assert!(refusal.contains("End with one line that starts with \"QUESTION FOR THE LEAD:\""));
    seen.try_recv().unwrap();
    let (_, next) = seen.try_recv().unwrap();
    assert_eq!(next["messages"].as_array().unwrap().last().unwrap()["content"], refusal);
}

#[test]
fn stops_a_running_command_and_its_child_at_the_time_limit() {
    let marker = format!("120.{}", std::process::id());
    let (address, _) = model(vec![Say::Call("bash", json!({
        "command":format!("sleep {marker} & wait")
    }))]);
    let mut order = Order::new(&address, "Run the command", "0.05");
    let child = order.spawn();
    let deadline = Instant::now() + Duration::from_secs(2);
    let pid = loop {
        let found = fs::read_dir("/proc").unwrap().flatten().find_map(|entry| {
            let path = entry.path();
            let args = fs::read(path.join("cmdline")).ok()?;
            args.split(|byte| *byte == 0).any(|word| word == marker.as_bytes()).then_some(path)
        });
        if let Some(pid) = found {
            break pid;
        }
        assert!(Instant::now() < deadline, "the order never started sleep");
        thread::sleep(Duration::from_millis(10));
    };
    let output = finish(child, 4);
    assert_end(&output, "time_limit");
    assert_eq!(order.result(), "The order reached its time limit.\n");
    assert_eq!(usages(&events(&output)), [usage(10, 0, 2)]);
    let deadline = Instant::now() + Duration::from_secs(2);
    while pid.exists() {
        assert!(Instant::now() < deadline, "child {} was left behind", pid.display());
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn stops_a_slow_answer_and_prints_usage_received_before_the_cutoff() {
    let (ready, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"pwd"})),
        Say::Gated(
            vec![
                json!({"choices":[{"delta":{"content":"Still working"}}]}),
                json!({"choices":[],"usage":{
                    "prompt_tokens":23,"prompt_tokens_details":{"cached_tokens":8},
                    "completion_tokens":4
                }}),
            ],
            ready,
            gate,
        ),
    ]);
    let mut order = Order::new(&address, "Run the command and report", "0.05");
    let child = order.spawn();
    started.recv_timeout(Duration::from_secs(2)).unwrap();
    let output = finish(child, 4);
    drop(release);
    assert_eq!(order.result(), "The order reached its time limit.\n");
    let events = events(&output);
    assert!(events.iter().any(|event| event == &json!({"type":"text","text":"Still working"})));
    assert_eq!(usages(&events), [usage(10, 0, 2), usage(23, 8, 4)]);
}

#[test]
fn reports_the_summary_usage_for_its_own_model_answer() {
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"head -c 9000 /dev/zero | tr '\\0' x"})),
        Say::Error(400, json!({"error":{"code":"context_length_exceeded"}})),
        Say::Events(vec![
            json!({"choices":[{"delta":{"content":"Earlier work finished."}}]}),
            json!({"choices":[],"usage":{
                "prompt_tokens":29,"prompt_tokens_details":{"cached_tokens":5},
                "completion_tokens":7
            }}),
        ]),
        Say::Text("Finished."),
    ]);
    let mut order = Order::new(&address, "Inspect the project.", "1");
    let output = finish(order.spawn(), 0);
    let requests: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2]["messages"][0]["content"], "Summarize the conversation faithfully and concisely.");
    // The order itself stays word for word beside the summary.
    let last = requests[3]["messages"].to_string();
    assert!(last.contains("Inspect the project.") && last.contains("Earlier work finished."), "{last}");
    assert!(!last.contains("xxxx"), "{last}");
    assert_eq!(usages(&events(&output)), [usage(10, 0, 2), usage(29, 5, 7), usage(10, 0, 2)]);
    assert_eq!(order.result(), "Finished.");
}

#[test]
fn keeps_the_provider_key_out_of_output_files_and_command_environment() {
    let (first, second) = KEY.split_at(KEY.len() / 2);
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":
            "env > child-env.txt; test -z \"${NUVO_PROVIDER_KEY+x}\""
        })),
        Say::Call("write", json!({"path":"leaked.txt","content":KEY})),
        Say::Events(vec![
            json!({"choices":[{"delta":{"content":first}}]}),
            json!({"choices":[{"delta":{"content":second}}]}),
        ]),
    ]);
    let mut order = Order::new(&address, "Check the child environment.", "1");
    let output = finish(order.spawn(), 0);
    assert!(!String::from_utf8_lossy(&output.stdout).contains(KEY));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(KEY));
    assert!(!order.path().join("leaked.txt").exists());
    for entry in fs::read_dir(order.path()).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(KEY));
    }
    let environment = fs::read_to_string(order.path().join("child-env.txt")).unwrap();
    assert!(!environment.contains("NUVO_PROVIDER_KEY="));
    assert_eq!(order.result(), "[key removed]");
    let events = events(&output);
    assert_eq!(events[3]["ok"], true);
    assert_eq!(events[6]["ok"], false);
    assert!(seen.try_iter().all(|(_, body)| !body.to_string().contains(KEY)));
}

#[test]
fn writes_a_failure_result_and_refuses_to_start_without_an_order() {
    let (address, _) = model(vec![Say::Error(400, json!({"error":{"message":"Could not work"}}))]);
    let mut order = Order::new(&address, "Finish this order", "1");
    finish(order.spawn(), 1);
    assert!(order.result().contains("Could not work"));
    assert_eq!(order.result().lines().count(), 1);
    fs::remove_file(order.path().join("result.txt")).unwrap();
    fs::remove_file(order.path().join("order.txt")).unwrap();
    finish(order.spawn(), 3);
    assert!(!order.path().join("result.txt").exists());
}

#[test]
fn a_claude_answer_reports_its_tokens() {
    let (address, seen) = model(vec![Say::Events(vec![
        json!({"type":"message_start","message":{"model":"claude","usage":{
            "input_tokens":3,"cache_read_input_tokens":20,"output_tokens":0
        }}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Done."}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ])]);
    let mut order = Order::new(&address, "Say done", "1");
    order.command.env("NUVO_PROVIDER_FORMAT", "messages");
    let output = finish(order.spawn(), 0);
    let (headers, body) = seen.try_recv().unwrap();
    assert!(headers.contains(&format!("x-api-key: {KEY}")));
    assert!(headers.contains("anthropic-version: 2026-10-21"));
    assert!(!headers.to_lowercase().contains("authorization:"));
    assert_eq!(body["max_tokens"], 64_000);
    assert_eq!(usages(&events(&output)), [usage(23, 20, 2)]);
    assert_eq!(order.result(), "Done.");
}

#[test]
fn an_answer_the_provider_paused_is_not_finished() {
    let (address, _) = model(vec![Say::Events(vec![
        json!({"type":"message_start","message":{"model":"claude","usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Half."}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"pause_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ])]);
    let mut order = Order::new(&address, "Say it", "1");
    order.command.env("NUVO_PROVIDER_FORMAT", "messages");
    let output = finish(order.spawn(), 1);
    assert_eq!(assert_end(&output, "failed")["message"], "The order ended: paused.");
}

#[test]
fn the_git_folder_of_a_project_inside_the_project_cannot_be_changed() {
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"echo x >> lib/part/.git/config; echo y >> lib/part/code.txt; echo z >> lib/link/.git"})),
        Say::Text("Done."),
    ]);
    let mut order = Order::new(&address, "Change it.", "1");
    let part = order.path().join("lib/part");
    fs::create_dir_all(part.join(".git")).unwrap();
    fs::create_dir_all(order.path().join("lib/link")).unwrap();
    for file in [part.join(".git/config"), part.join("code.txt"), order.path().join("lib/link/.git")] {
        fs::write(file, "as it was\n").unwrap();
    }
    finish(order.spawn(), 0);
    let read = |path: &str| fs::read_to_string(order.path().join(path)).unwrap();
    assert_eq!(read("lib/part/.git/config"), "as it was\n");
    assert_eq!(read("lib/link/.git"), "as it was\n");
    assert_eq!(read("lib/part/code.txt"), "as it was\ny\n");
}

#[test]
fn an_answer_that_said_why_it_ends_needs_no_done_line() {
    let call = json!({"index":0,"id":"c1","function":{"name":"bash","arguments":"{\"command\":\"echo ran\"}"}});
    let counted = json!({"choices":[],"usage":{"prompt_tokens":9,"completion_tokens":3}});
    let (address, _) = model(vec![
        Say::Closed(vec![
            json!({"choices":[{"delta":{"tool_calls":[call]},"finish_reason":null}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            counted.clone(),
        ]),
        Say::Closed(vec![
            json!({"choices":[{"delta":{"content":"Done."},"finish_reason":"stop"}]}),
            counted,
        ]),
    ]);
    let output = finish(Order::new(&address, "Run it", "1").spawn(), 0);
    assert_eq!(tool_results(&output)[0]["result"], "ran");
    assert_eq!(usages(&events(&output)), [usage(9, 0, 3), usage(9, 0, 3)]);

    let (address, _) = model(vec![Say::Closed(vec![
        json!({"choices":[{"delta":{"content":"Only half"},"finish_reason":null}]}),
    ])]);
    let mut order = Order::new(&address, "Say it", "1");
    finish(order.spawn(), 1);
    assert_eq!(order.result(), "The answer ended too early.\n");
}

fn assert_end(output: &Output, reason: &str) -> Value {
    let mut events = events(output);
    let last = events.pop().expect("the order did not report its end");
    assert_eq!(last["type"], "end", "{last}");
    assert_eq!(last["reason"], reason, "{last}");
    assert!(last["message"].is_string(), "{last}");
    assert!(events.iter().all(|event| event["type"] != "end"), "{events:?}");
    last
}

fn account(address: &str, key: &str) -> Value {
    json!({
        "account": {
            "providerId": "entry-1", "label": "Order account", "baseUrl": address,
            "headers": {"Authorization": format!("Bearer {key}"), "X-Account-Key": "extra-test-header"},
            "models": [
                {"id": "other", "format": "openai-responses"},
                {"id": "chosen", "format": "openai-chat-completions",
                 "contextWindow": 200_000, "maxOutput": 2048, "efforts": ["low", "high"]}
            ]
        },
        "model": "entry-1/chosen",
        "effort": "medium"
    })
}

#[test]
fn takes_the_account_from_stdin_and_keeps_its_key_in_memory() {
    const STDIN_KEY: &str = "stdin-key-712c083";
    let (ready, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command":"env > child-env.txt"})),
        Say::Call("write", json!({"path":"leaked.txt","content":STDIN_KEY})),
        Say::Gated(
            vec![json!({"choices":[{"delta":{"content":STDIN_KEY}}]})],
            ready,
            gate,
        ),
    ]);
    let mut order = Order::new("invalid legacy provider", "Use the supplied account.", "1");
    order.command
        .args(["--account", "-"])
        .env("NUVO_CONTEXT_WINDOW", "invalid")
        .env("NUVO_MODELS", "invalid")
        .stdin(Stdio::piped());
    assert!(order.command.get_envs().all(|(_, value)| {
        value.is_none_or(|value| !value.to_string_lossy().contains(STDIN_KEY))
    }));
    let mut child = order.spawn();
    let mut stdin = child.stdin.take().unwrap();
    let input = account(&address, STDIN_KEY).to_string();
    stdin.write_all(input.as_bytes()).unwrap();
    assert!(matches!(
        seen.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    // Trailing whitespace counts toward the byte limit and is valid up through exactly 1 MiB.
    stdin.write_all(&vec![b' '; 1024 * 1024 - input.len()]).unwrap();
    drop(stdin);

    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let argv = fs::read(format!("/proc/{}/cmdline", child.id())).unwrap();
    assert!(!String::from_utf8_lossy(&argv).contains(STDIN_KEY));
    let requests: Vec<_> = seen.try_iter().collect();
    assert_eq!(requests.len(), 3);
    for (headers, body) in requests {
        assert!(headers.starts_with("POST /v1/chat/completions "));
        assert!(headers.contains(&format!("authorization: Bearer {STDIN_KEY}")));
        assert!(headers.contains("x-account-key: extra-test-header"));
        assert_eq!(body["model"], "chosen");
        assert_eq!(body["reasoning_effort"], "high");
        assert!(!body.to_string().contains(STDIN_KEY));
    }
    release.send(()).unwrap();

    let output = finish(child, 0);
    assert_eq!(events(&output)[0], json!({
        "type": "start", "nuvo": env!("CARGO_PKG_VERSION"),
        "model": "entry-1/chosen", "effort": "high"
    }));
    assert_end(&output, "finished");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(STDIN_KEY));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(STDIN_KEY));
    assert!(!order.path().join("leaked.txt").exists());
    assert!(!order.path().join("nuvo-home").exists());
    for entry in fs::read_dir(order.path()).unwrap() {
        let bytes = fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(STDIN_KEY));
    }
    let environment = fs::read_to_string(order.path().join("child-env.txt")).unwrap();
    assert!(!environment.lines().any(|line| line.starts_with("NUVO_")));
    assert_eq!(order.result(), "[key removed]");
}

#[test]
fn rejects_bad_account_input_without_echoing_it_or_starting() {
    const MARKER: &str = "private-input-91b52";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let valid = account(&address, MARKER);
    let mut wrong_model = valid.clone();
    wrong_model["model"] = json!(MARKER);
    let mut wrong_effort = valid.clone();
    wrong_effort["effort"] = json!(MARKER);
    let mut wrong_account = valid.clone();
    wrong_account["account"]["headers"] = json!(MARKER);
    let too_large = format!(
        "{valid}{}",
        " ".repeat(1024 * 1024 + 1 - valid.to_string().len())
    );
    for input in [
        format!("[{valid}]"),
        format!("{valid}\n{{}}"),
        format!("{{\"{MARKER}\":"),
        wrong_model.to_string(),
        wrong_effort.to_string(),
        wrong_account.to_string(),
        too_large,
    ] {
        let mut order = Order::new(&address, "Do not start.", "1");
        order.command.args(["--account", "-"]).stdin(Stdio::piped());
        let mut child = order.spawn();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = finish(child, 3);
        assert_end(&output, "not_started");
        assert_eq!(events(&output).len(), 1);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert_eq!(stderr.lines().count(), 1, "{stderr}");
        assert!(!stderr.contains(MARKER), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(MARKER));
        assert!(!order.path().join("result.txt").exists());
    }
    assert!(matches!(listener.accept(), Err(err) if err.kind() == std::io::ErrorKind::WouldBlock));

    let mut order = Order::new(&address, "Do not start.", "1");
    order.command.args(["--account", "secrets.json"]);
    let output = finish(order.spawn(), 3);
    assert_end(&output, "not_started");
    assert_eq!(String::from_utf8_lossy(&output.stderr).lines().count(), 1);
}

#[test]
fn reports_the_chat_provider_error_kind_and_redacts_its_message() {
    for (status, kind) in [
        (401, "access_refused"),
        (402, "limit_reached"),
        (400, "provider_error"),
    ] {
        let (address, _) = model(vec![Say::Error(status, json!({"error":{"message": KEY}}))]);
        let output = finish(Order::new(&address, "Try it.", "1").spawn(), 1);
        let end = assert_end(&output, "failed");
        assert_eq!(end["kind"], kind);
        assert!(end["message"].as_str().unwrap().contains("[key removed]"));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(KEY));
    }
}

#[test]
fn marks_nuvo_refusals_and_extracts_the_final_question() {
    let outside = tempfile::tempdir().unwrap();
    let file = outside.path().join("outside.txt");
    fs::write(&file, "private").unwrap();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"rm keep.txt"})),
        Say::Call("read", json!({"path": file})),
        Say::Call("bash", json!({"command":"false"})),
        Say::Text("I stopped.\nQUESTION FOR THE LEAD: May I read the file?\n"),
    ]);
    let mut order = Order::new(&address, "Check the files.", "1");
    let output = finish(order.spawn(), 0);
    let end = assert_end(&output, "question");
    assert_eq!(end["message"], "May I read the file?");
    let results = tool_results(&output);
    assert_eq!(results.len(), 3);
    for result in &results[..2] {
        assert_eq!(result["ok"], false);
        assert_eq!(result["refused"], true);
    }
    assert_eq!(results[2]["ok"], false);
    assert!(results[2].get("refused").is_none());
    assert!(results[2]["result"].as_str().unwrap().contains("[exit 1]"));
}

fn signal_order(child: Child, signal: i32) -> Output {
    let sent = Instant::now();
    // The Child is still owned by this test and has not been reaped.
    assert_eq!(
        unsafe { libc::kill(child.id().try_into().unwrap(), signal) },
        0
    );
    let output = finish(child, 5);
    assert!(sent.elapsed() < Duration::from_secs(2), "{:?}", sent.elapsed());
    assert_end(&output, "stopped");
    output
}

#[test]
fn sigterm_stops_the_command_and_its_child() {
    let marker = format!("121.{}", std::process::id());
    let (address, _) = model(vec![Say::Call("bash", json!({
        "command": format!("sleep {marker} & wait")
    }))]);
    let mut order = Order::new(&address, "Run the command.", "1");
    let child = order.spawn();
    let deadline = Instant::now() + Duration::from_secs(5);
    let pid = loop {
        let found = fs::read_dir("/proc").unwrap().flatten().find_map(|entry| {
            let path = entry.path();
            let args = fs::read(path.join("cmdline")).ok()?;
            args.split(|byte| *byte == 0).any(|word| word == marker.as_bytes()).then_some(path)
        });
        if let Some(pid) = found {
            break pid;
        }
        assert!(Instant::now() < deadline, "the order never started sleep");
        thread::sleep(Duration::from_millis(10));
    };
    let sent = Instant::now();
    signal_order(child, libc::SIGTERM);
    assert_eq!(order.result(), "The order was stopped.\n");
    while pid.exists() {
        assert!(
            sent.elapsed() < Duration::from_secs(2),
            "child {} was left behind",
            pid.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn sigterm_and_sigint_stop_a_provider_answer_in_progress() {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let (ready, started) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (address, _) = model(vec![Say::Gated(
            vec![json!({"choices":[{"delta":{"content":"Still working"}}]})],
            ready,
            gate,
        )]);
        let mut order = Order::new(&address, "Wait for the provider.", "1");
        let child = order.spawn();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        signal_order(child, signal);
        drop(release);
        assert_eq!(order.result(), "The order was stopped.\n");
    }
}

#[test]
fn hands_on_only_the_variables_that_were_named() {
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"env > child-env.txt"})),
        Say::Text("Done."),
    ]);
    let mut order = Order::new(&address, "Look at the environment.", "1");
    order
        .command
        .args(["--env", "CV2_ADMITTED", "--env", "EMPTY_ONE"])
        .env("CV2_ADMITTED", "slot 3, $HOME 'as it is'")
        .env("EMPTY_ONE", "")
        .env("NOT_NAMED", "stays outside");
    finish(order.spawn(), 0);
    let environment = fs::read_to_string(order.path().join("child-env.txt")).unwrap();
    let lines: Vec<_> = environment.lines().collect();
    assert!(lines.contains(&"CV2_ADMITTED=slot 3, $HOME 'as it is'"), "{environment}");
    assert!(lines.contains(&"EMPTY_ONE="));
    assert!(!environment.contains("NOT_NAMED") && !environment.contains("NUVO_PROVIDER_KEY"));
}

#[test]
fn refuses_to_hand_on_what_could_be_a_secret_or_change_the_box() {
    let names = [
        "MY_API_KEY", "GITHUB_TOKEN", "Db_Password", "CLIENT_SECRET", "AWS_CREDENTIALS", "PGPASSFILE", "HTTP_AUTH",
        "SESSION_COOKIE", "PATH", "HOME", "LD_PRELOAD", "BASH_ENV", "GIT_DIR", "NUVO_MODEL", "1ST", "A-B", "A=B", "",
    ];
    for name in names {
        let (address, seen) = model(vec![Say::Text("must not be asked")]);
        let mut order = Order::new(&address, "Do nothing.", "1");
        order.command.args(["--env", name]);
        if !name.is_empty() && !name.contains('=') && !["PATH", "HOME", "NUVO_MODEL", "LD_PRELOAD"].contains(&name) {
            // (With LD_PRELOAD the system's loader itself would print the value.)
            order.command.env(name, "value-of-it");
        }
        let output = finish(order.spawn(), 3);
        assert!(seen.try_recv().is_err(), "{name}: the model was asked");
        let said = String::from_utf8(output.stderr).unwrap();
        assert!(said.lines().count() == 1 && said.contains(name) && !said.contains("value-of-it"), "{name}: {said}");
    }
}

#[test]
fn refuses_a_named_variable_that_is_missing_or_holds_the_provider_key() {
    for value in [None, Some(format!("before-{KEY}-after"))] {
        let (address, seen) = model(vec![Say::Text("must not be asked")]);
        let mut order = Order::new(&address, "Do nothing.", "1");
        order.command.args(["--env", "BUILD_MODE"]);
        if let Some(value) = &value {
            order.command.env("BUILD_MODE", value);
        }
        let output = finish(order.spawn(), 3);
        assert!(seen.try_recv().is_err());
        let said = format!("{}{}", String::from_utf8_lossy(&output.stderr), String::from_utf8_lossy(&output.stdout));
        let why = if value.is_some() { "holds a key" } else { "is not set" };
        assert!(said.contains("BUILD_MODE") && said.contains(why) && !said.contains(KEY), "{said}");
    }
}

#[test]
fn a_link_of_the_project_never_leads_the_result_out_of_it() {
    let other = tempfile::tempdir().unwrap();
    let kept = other.path().join("kept.txt");
    fs::write(&kept, "kept").unwrap();
    let link = |to: &Path, at: std::path::PathBuf| std::os::unix::fs::symlink(to, at).unwrap();
    for (result, hard) in [
        ("result.txt", false),
        ("result.txt", true),
        ("out/kept.txt", false),
        ("sub/../out/kept.txt", false),
    ] {
        let mut order =
            Order::with_result("http://127.0.0.1:9/v1", "Run a command.", "1", Path::new(result));
        match (result, hard) {
            (_, true) => fs::hard_link(&kept, order.path().join(result)).unwrap(),
            ("result.txt", _) => link(&kept, order.path().join(result)),
            _ => link(other.path(), order.path().join("out")),
        }
        let output = finish(order.spawn(), 3);
        let stderr = String::from_utf8(output.stderr).unwrap();
        let why = match (result, hard) {
            (_, true) => "a second name",
            ("sub/../out/kept.txt", _) => "must not go back with ..",
            _ => "must not be a link of the project",
        };
        assert!(stderr.contains(why), "{stderr}");
        assert_eq!(fs::read_to_string(&kept).unwrap(), "kept", "{result}");
    }
    // The caller's own link, outside the project, is how KOS takes the answer.
    let (address, _) = model(vec![Say::Text("Order finished.")]);
    let own = other.path().join("own.txt");
    link(&kept, own.clone());
    let mut order = Order::with_result(&address, "Say it.", "1", &own);
    finish(order.spawn(), 0);
    assert_eq!(fs::read_to_string(&kept).unwrap(), "Order finished.");
    // Beside the project, and in a new folder of it.
    for result in ["../beside.txt", "new/result.txt"] {
        let (address, _) = model(vec![Say::Text("Here.")]);
        let mut order = Order::with_result(&address, "Say it.", "1", Path::new(result));
        let project = other.path().join("project");
        fs::create_dir_all(&project).unwrap();
        fs::copy(order.path().join("order.txt"), project.join("order.txt")).unwrap();
        order.command.current_dir(&project);
        finish(order.spawn(), 0);
        assert_eq!(fs::read_to_string(project.join(result)).unwrap(), "Here.");
    }
    // The caller's link to its usual place, which the project made a link to somewhere else.
    let mut order = Order::with_result("http://127.0.0.1:9/v1", "Say it.", "1", &other.path().join("usual"));
    link(&kept, order.path().join("result.txt"));
    link(&order.path().canonicalize().unwrap().join("result.txt"), other.path().join("usual"));
    fs::write(&kept, "kept").unwrap();
    let output = finish(order.spawn(), 3);
    assert!(String::from_utf8(output.stderr).unwrap().contains("must not be a link of the project"));
    assert_eq!(fs::read_to_string(&kept).unwrap(), "kept");
    // Where a link leads and back again is another place than it looks.
    let mut order = Order::with_result("http://127.0.0.1:9/v1", "Say it.", "1", Path::new("in/../result.txt"));
    fs::create_dir_all(order.path().join("one/two")).unwrap();
    link(Path::new("one/two"), order.path().join("in"));
    fs::write(order.path().join("result.txt"), "kept").unwrap();
    finish(order.spawn(), 3);
    assert_eq!(order.result(), "kept");
}
