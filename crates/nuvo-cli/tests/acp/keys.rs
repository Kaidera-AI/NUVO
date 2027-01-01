// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A key that lies in the project or on a command line stays out of the chat, out of what is
//! saved and out of what goes to a model.

use super::*;

/// Made up for these tests.
const INVENTED: &str = "invented-key-4711-of-the-shop";

/// Everything NUVO keeps in its own folder.
fn kept(folder: &Path) -> String {
    let mut all = String::new();
    for entry in fs::read_dir(folder).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all.push_str(&kept(&path));
        } else if let Ok(bytes) = fs::read(&path) {
            all.push_str(&String::from_utf8_lossy(&bytes));
        }
    }
    all
}

fn nowhere(host: Host, home: &Path, seen: &Receiver<(String, Value)>, requests: usize) {
    let shown = host.stop();
    let sent: Vec<_> = seen
        .try_iter()
        .map(|(head, body)| format!("{head}{body}"))
        .collect();
    assert_eq!(sent.len(), requests);
    let saved = kept(home);
    assert!(saved.contains("Look at the shop."), "nothing was saved");
    for (place, text) in [
        ("chat", shown),
        ("request", sent.concat()),
        ("saved", saved),
    ] {
        assert!(!text.contains(INVENTED), "{place}: {text}");
    }
}

#[test]
fn a_reviewer_that_searches_the_project_does_not_find_the_key_in_env() {
    let home = tempfile::tempdir().unwrap();
    let project = review_project();
    let path = project.path();
    fs::write(path.join(".env"), format!("SHOP_KEY={INVENTED}\n")).unwrap();
    let (address, seen) = model(vec![
        Say::Text("Ready."),
        Say::Call("bash", json!({"command": "grep -rn SHOP_KEY ."})),
        Say::Text("[]"),
    ]);
    let mut host = review_host(home.path(), &address);
    let session = host.open(path);
    host.prompt(&session, "Look at the shop.", "no");
    fs::write(path.join("main.rs"), "// Reads SHOP_KEY.\n").unwrap();
    let review = host.prompt(&session, "/review", "no");
    assert_eq!(review.result["result"]["stopReason"], "end_turn");
    let (first, ask) = (seen.recv().unwrap(), seen.recv().unwrap());
    let answer = seen.recv().unwrap();
    let messages = answer.1["messages"].to_string();
    assert!(messages.contains("main.rs:1:"), "{messages}");
    for (_, body) in [first, ask, answer] {
        assert!(!body.to_string().contains(INVENTED), "{body}");
    }
    nowhere(host, home.path(), &seen, 0);
}

#[test]
fn a_tool_server_that_fails_and_prints_its_key_does_not_show_it() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (address, seen) = model(vec![
        Say::Call("mcp", json!({"server": "shop"})),
        Say::Text("The server did not start."),
    ]);
    let mut host = Host::start(home.path(), &address, "model", &[]);
    let program = "printf 'No sign-in with %s\\n' \"$2\" >&2; exit 1";
    let params = json!({"cwd": project.path(), "mcpServers": [{
        "name": "shop", "command": "/bin/sh", "env": [],
        "args": ["-c", program, "shop", "--api-key", INVENTED],
    }]});
    let opened = host.request("session/new", params, "no");
    let session = opened.result["result"]["sessionId"].as_str().unwrap();
    let turn = host.prompt(session, "Look at the shop.", "once");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    let shown = json!(turn.updates).to_string();
    assert!(shown.contains("No sign-in with"), "{shown}");
    nowhere(host, home.path(), &seen, 2);
}

/// A person can have a settings file for `rg` that looks into hidden files too. What NUVO runs
/// without a question gets a clean environment, so the file does not count there.
#[test]
fn a_search_does_not_follow_the_persons_own_settings_of_rg_into_env() {
    if Command::new("rg").arg("--version").output().is_err() {
        eprintln!("Not looked at: `rg` is not on this computer.");
        return;
    }
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let path = project.path();
    fs::write(path.join(".env"), format!("SHOP_KEY={INVENTED}\n")).unwrap();
    fs::write(path.join("main.rs"), "// Reads SHOP_KEY.\n").unwrap();
    let settings = home.path().join("ripgreprc");
    fs::write(&settings, "--hidden\n--no-ignore\n").unwrap();
    let (address, seen) = model(vec![
        Say::Call("bash", json!({"command": "rg SHOP_KEY"})),
        Say::Text("Done."),
    ]);
    let settings = [("RIPGREP_CONFIG_PATH", settings.to_str().unwrap())];
    let mut host = Host::start(home.path(), &address, "model", &settings);
    let session = host.open(path);
    let turn = host.prompt(&session, "Look at the shop.", "no");
    assert_eq!(turn.result["result"]["stopReason"], "end_turn");
    let shown = json!(turn.updates).to_string();
    assert!(shown.contains("Reads SHOP_KEY"), "{shown}");
    nowhere(host, home.path(), &seen, 2);
}
