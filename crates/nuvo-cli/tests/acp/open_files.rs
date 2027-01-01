// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! NUVO itself has a file open that is not marked to be closed. Whatever it starts must not get it.

use std::time::Instant;

use super::*;

const WORD: &str = "invented-tangerine";
/// An ordinary number, and the three that the shell of the box uses for itself.
const NUMBERS: [&str; 4] = ["57", "83", "84", "85"];

/// Print each number that is open and what can be read there. A pipe is not read: that would wait.
const LOOK: &str = "for n in 57 83 84 85; do [ -e /dev/fd/$n ] && echo \"OPEN-$n\"; [ -f /dev/fd/$n ] && echo \"FILE-$n\" && cat <&$n; done; cat /dev/fd/57 /proc/self/fd/57; cat <&57; echo looked";

#[test]
fn a_file_nuvo_has_open_reaches_no_program_it_starts() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let place = tempfile::tempdir().unwrap();
    let secret = place.path().join("secret");
    fs::write(&secret, WORD).unwrap();
    let (address, _) = model(vec![
        Say::Call("bash", json!({"command": format!("bash -c '{LOOK}'")})),
        Say::Call("mcp", json!({"server": "looks"})),
        Say::Text("Done."),
    ]);
    // Bash leaves the files of its own line open for the program that takes its place.
    let open: String = NUMBERS
        .iter()
        .map(|number| format!(" {number}<\"$SECRET\""))
        .collect();
    let mut child = Command::new("/bin/bash")
        .args(["-c", &format!("exec \"$0\" acp{open}")])
        .arg(env!("CARGO_BIN_EXE_nuvo"))
        .env_clear()
        .env("SECRET", &secret)
        .env("NUVO_HOME", home.path())
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .env("NUVO_PROVIDER_URL", &address)
        .env("NUVO_PROVIDER_KEY", KEY)
        .env("NUVO_PROVIDER_FORMAT", "chat_completions")
        .env("NUVO_MODEL", "m")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut host = Host {
        input: child.stdin.take(),
        output: BufReader::new(child.stdout.take().unwrap()),
        child,
        next: 0,
        wire: String::new(),
    };
    host.request("initialize", json!({"protocolVersion": 1}), "no");
    let seen = project.path().join("server-saw");
    let server = json!({"name": "looks", "command": "/bin/bash", "env": [],
        "args": ["-c", format!("({LOOK}) > \"$0\" 2>/dev/null"), seen]});
    let opened = host.request(
        "session/new",
        json!({"cwd": project.path(), "mcpServers": [server]}),
        "no",
    );
    let session = opened.result["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn = host.prompt(&session, "Look.", "once");
    let box_saw = turn
        .updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "tool_call_update")
        .map(Value::to_string)
        .collect::<String>();
    // The server starts beside the chat, so it may still be writing.
    let until = Instant::now() + Duration::from_secs(10);
    let server_saw = loop {
        let saw = fs::read_to_string(&seen).unwrap_or_default();
        if saw.contains("looked") || Instant::now() >= until {
            break saw;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    host.stop();
    for (who, saw) in [("box", box_saw), ("server", server_saw)] {
        assert!(saw.contains("looked"), "{who}: {saw}");
        // On a Mac the shell of the box keeps its own input open. That is a pipe, and no file.
        let own = cfg!(target_os = "macos") && who == "box";
        let others = saw.replacen("OPEN-83", "", usize::from(own));
        assert!(!others.contains("OPEN-"), "{who}: {saw}");
        assert!(!saw.contains("FILE-"), "{who}: {saw}");
        assert!(!saw.contains(WORD), "{who}: {saw}");
    }
}
