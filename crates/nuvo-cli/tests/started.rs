// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! NUVO may be started by a program that ignores SIGCHLD. It then has to give that signal back,
//! or the result of every program it starts is thrown away. The same on Linux and on a Mac.

#![allow(
    clippy::disallowed_methods,
    reason = "integration tests start fixture programs"
)]

use std::{
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Child, Command, Output, Stdio},
    thread,
    time::Duration,
};

use serde_json::json;

#[allow(dead_code)]
#[path = "support/scripted.rs"]
mod scripted;

use scripted::{KEY, Say, model};

const ORDER: &str = "Look at the project.";

#[test]
fn an_order_still_sees_its_commands_and_its_check_end() {
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command":"printf green; exit 3"})),
        Say::Call(
            "bash",
            json!({"command":"sh -c 'exit 5'; printf 'inner %s' \"$?\""}),
        ),
        Say::Text("Done."),
    ]);
    let mut order = Order::new(&address);
    let output = order.run();
    let results: Vec<_> = events(&output)
        .into_iter()
        .filter(|event| event["type"] == "tool_result")
        .map(|event| event["result"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[0].contains("green"), "{}", results[0]);
    assert!(results[0].contains("[exit 3]"), "{}", results[0]);
    // The program NUVO starts did not carry the ignored signal: its own child is waited for.
    assert!(results[1].contains("inner 5"), "{}", results[1]);
}

struct Order {
    project: tempfile::TempDir,
    address: String,
}

impl Order {
    fn new(address: &str) -> Self {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("order.txt"), ORDER).unwrap();
        Self {
            project,
            address: address.to_owned(),
        }
    }

    /// Starts NUVO as a program that ignores SIGCHLD starts it, and waits for it to end.
    fn run(&mut self) -> Output {
        let binary = env!("CARGO_BIN_EXE_nuvo");
        let mut command = Command::new(binary);
        // A shell does not hand an ignored SIGCHLD on, so ignore it right before NUVO starts.
        // Only this one call runs there, and it may run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGCHLD, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command
            .args([
                "run",
                "--order",
                "order.txt",
                "--minutes",
                "1",
                "--result",
                "result.txt",
                // NUVO waits for the check itself, so an ignored signal would lose its result.
                "--check",
                "true",
            ])
            .current_dir(self.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("NUVO_HOME", self.path().join("nuvo-home"))
            .env("NUVO_PROVIDER_URL", &self.address)
            .env("NUVO_PROVIDER_KEY", KEY)
            .env("NUVO_PROVIDER_FORMAT", "chat_completions")
            .env("NUVO_MODEL", "order-model")
            .env("NUVO_EFFORT", "low")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = finish(child);
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        output
    }

    fn path(&self) -> &Path {
        self.project.path()
    }
}

/// Reads while it waits, as a pipe holds very little, and ends a program that hangs.
fn finish(child: Child) -> Output {
    let id = i32::try_from(child.id()).unwrap();
    let (send, ended) = std::sync::mpsc::channel();
    thread::spawn(move || send.send(child.wait_with_output().unwrap()));
    ended
        .recv_timeout(Duration::from_secs(12))
        .unwrap_or_else(|_| {
            let _ = rustix::process::kill_process(
                rustix::process::Pid::from_raw(id).unwrap(),
                rustix::process::Signal::KILL,
            );
            panic!("NUVO did not end: {:?}", ended.recv())
        })
}

fn events(output: &Output) -> Vec<serde_json::Value> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
