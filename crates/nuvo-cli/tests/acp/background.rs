// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Programs that a command left running, such as a web server.

use super::*;

const NOTE: &str = "[From NUVO, not the user] What ran in the background has ended:";

fn bash(command: &str) -> Say {
    Say::Call("bash", json!({"command": command}))
}

/// The end of a request: the person's words, and before them those of NUVO.
fn question(seen: &Receiver<(String, Value)>) -> String {
    let (_, body) = seen.recv_timeout(Duration::from_secs(5)).unwrap();
    body["messages"].as_array().unwrap().last().unwrap()["content"].to_string()
}

/// The number, the name and the state of a program, if the message is about one.
fn program(message: &Value) -> Option<(String, String, &'static str)> {
    let update = &message["params"]["update"];
    let (task, state) = match message["method"].as_str()? {
        "_kaidera/task_backgrounded" => (update, "running"),
        "_kaidera/task_completed" => {
            let task = &update["task_snapshot"];
            let stopped = task["explicitly_killed"].as_bool().unwrap();
            (task, if stopped { "stopped" } else { "ended" })
        }
        _ => return None,
    };
    let what = message["method"].as_str()?.trim_start_matches("_kaidera/");
    assert_eq!(update["sessionUpdate"], what);
    assert_eq!(task["kind"], "bash");
    let word = |name: &str| task[name].as_str().unwrap().to_owned();
    Some((word("task_id"), word("description"), state))
}

/// Bash clears it away a moment after its end.
fn is_gone(id: &str) -> bool {
    (0..40).any(|_| {
        std::thread::sleep(Duration::from_millis(50));
        !lives(id)
    })
}

fn lives(id: &str) -> bool {
    let pid = id.split_once('-').unwrap().0;
    let asked = Command::new("/bin/kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status();
    asked.unwrap().success()
}

#[test]
fn a_reopened_chat_knows_that_its_server_has_ended() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // Many models write the way into the folder first; in a list only the program counts.
    let start = format!(
        "cd {} && sleep 97 > server.log 2>&1 &",
        project.path().display()
    );
    let (address, seen) = model(vec![
        bash(&start),
        Say::Text("It runs."),
        Say::Text("It still runs."),
        Say::Text("I start it again."),
        Say::Text("Nothing new."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let session = host.open(project.path());
    host.prompt(&session, "Start the server", "once");
    host.prompt(&session, "Does it run?", "no");
    for _ in 0..2 {
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(question(&seen), "\"Does it run?\"");
    let wire = host.stop();
    assert!(!wire.contains("_kaidera/task"), "nobody asked for it");

    let mut host = Host::start(home.path(), &address, "m", &[]);
    let loaded = load(&mut host, &session, project.path());
    assert!(loaded.result.get("result").is_some(), "{}", loaded.result);
    host.prompt(&session, "Where is it?", "no");
    let asked = question(&seen);
    assert!(asked.contains(NOTE), "{asked}");
    assert!(asked.contains("- sleep 97 > server.log"), "{asked}");
    // It is said once, and the person does not see it.
    host.prompt(&session, "And now?", "no");
    assert_eq!(question(&seen), "\"And now?\"");
    assert!(!host.stop().contains(NOTE));
}

#[test]
fn an_app_with_rows_for_them_hears_of_each_program_and_stops_one() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    // The second one is no longer in the list of bash, and it starts one of its own.
    let start = "sleep 97 &\n\
                 bash -c 'trap \"\" TERM; sleep 98; true' & disown\n\
                 sleep 1.5 &";
    let (address, seen) = model(vec![
        bash(start),
        Say::Text("They run."),
        Say::Text("Good."),
    ]);
    let mut host = Host::start(home.path(), &address, "m", &[]);
    let can = json!({"_meta": {"kaidera/background": true}});
    host.request(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": can}),
        "no",
    );
    let session = host.open(project.path());
    let mut told = Vec::new();
    let prompt = json!([{"type": "text", "text": "Start them"}]);
    host.request_with(
        "session/prompt",
        json!({"sessionId": session, "prompt": prompt}),
        "once",
        |_, message| {
            let program = program(message);
            let ours = program.is_some();
            told.extend(program);
            ours
        },
    );
    let started = &told[..3];
    let id_of = |name: &str| {
        let found = started.iter().find(|(_, called, _)| called == name);
        found.unwrap_or_else(|| panic!("{started:?}")).0.clone()
    };
    assert!(started.iter().all(|(_, _, state)| *state == "running"));
    let (server, short) = (id_of("sleep 97"), id_of("sleep 1.5"));

    // Nobody asks anything, and the app hears that the short one has ended.
    let ended = told
        .get(3)
        .cloned()
        .or_else(|| program(&wait_for(&mut host, |m| program(m).is_some())));
    assert_eq!(ended, Some((short, "sleep 1.5".into(), "ended")));

    let mut stop = |id: &str| {
        let params = json!({"sessionId": session, "taskId": id});
        let mut told = None;
        let reply = host.request_with("_kaidera/task/kill", params, "no", |_, message| {
            let program = program(message);
            let ours = program.is_some();
            told = told.take().or(program);
            ours
        });
        let result = &reply.result["result"]["result"];
        assert_eq!(result["taskId"], id);
        let outcome = result["outcome"].as_str().unwrap().to_owned();
        (outcome, told.map(|(_, _, state)| state))
    };
    let (killed, gone) = (
        ("killed".into(), Some("stopped")),
        ("already_exited".into(), None),
    );
    assert!(lives(&server));
    assert_eq!(stop(&server), killed);
    assert!(is_gone(&server));
    assert_eq!(stop(&server), gone);
    assert_eq!(stop("1-1"), gone);
    host.prompt(&session, "Go on", "no");
    for _ in 0..2 {
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let asked = question(&seen);
    assert!(
        asked.contains("- sleep 97 (the user stopped it)"),
        "{asked}"
    );
    assert!(asked.contains("- sleep 1.5\\n"), "{asked}");
    assert!(!asked.contains("sleep 98"), "{asked}");

    // One that does not listen to a polite word, with a child of its own.
    let stubborn = started.iter().find(|(_, name, _)| name.contains("trap"));
    let (stubborn, ..) = stubborn.unwrap_or_else(|| panic!("{started:?}"));
    assert!(lives(stubborn));
    let params = json!({"sessionId": session, "taskId": stubborn});
    let reply = host.request("_kaidera/task/kill", params, "no");
    assert_eq!(reply.result["result"]["result"]["outcome"], "killed");
    assert!(is_gone(stubborn));
    host.stop();
}
