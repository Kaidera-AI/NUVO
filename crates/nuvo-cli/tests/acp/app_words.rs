// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The app gives a chat standing instructions when it opens it: who a bot is, what it can show.

use super::*;

fn system(seen: &Receiver<(String, Value)>) -> String {
    let (_, request) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    request["messages"][0]["content"].as_str().unwrap().into()
}

fn open(host: &mut Host, method: &str, session: &str, project: &Path, words: &str) -> String {
    let opened = host.request(
        method,
        json!({"sessionId": session, "cwd": project, "mcpServers": [],
            "_meta": {"kaidera/instructions": words}}),
        "no",
    );
    let result = &opened.result["result"];
    result["sessionId"].as_str().unwrap_or(session).into()
}

#[test]
fn the_words_of_the_app_hold_for_the_whole_chat_and_are_new_at_each_open() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let notes = project.path().join("AGENTS.md");
    fs::write(&notes, "Money is counted in cents.").unwrap();
    let (address, seen) = model((0..5).map(|_| Say::Text("Rye.")).collect());
    let mut host = Host::start(home.path(), &address, "tiny", &[]);

    let first = open(
        &mut host,
        "session/new",
        "",
        project.path(),
        "You are Taster.",
    );
    for _ in 0..2 {
        host.prompt(&first, "Which bread?", "no");
        let told = system(&seen);
        assert!(told.contains("You are Taster."), "{told}");
        assert!(told.contains("Money is counted in cents."));
    }
    // Another chat in the same folder hears nothing of it, and no file says it.
    let other = host.open(project.path());
    host.prompt(&other, "Which bread?", "no");
    assert!(!system(&seen).contains("Taster"));
    assert_eq!(
        fs::read_to_string(&notes).unwrap(),
        "Money is counted in cents."
    );
    assert_eq!(fs::read_dir(project.path()).unwrap().count(), 1);
    host.stop();

    let mut host = Host::start(home.path(), &address, "tiny", &[]);
    for method in ["session/load", "session/resume"] {
        open(&mut host, method, &first, project.path(), method);
        host.prompt(&first, "And now?", "no");
        let told = system(&seen);
        assert!(told.contains(&format!("<app>\n{method}\n</app>")), "{told}");
        assert!(!told.contains("Taster"));
    }
    host.stop();
}

/// A skill that lies only in .claude/skills is still listed, answered to /name and read.
#[test]
fn a_claude_skill_is_listed_named_and_read_in_a_chat() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let skill = project.path().join(".claude/skills/inspect");
    fs::create_dir_all(&skill).unwrap();
    fs::write(
        skill.join("SKILL.md"),
        "---\ndescription: Look at bread\n---\nLook at the crust.\n",
    )
    .unwrap();
    let (address, seen) = model(vec![Say::Text("Rye.")]);
    let mut host = Host::start(home.path(), &address, "tiny", &[]);
    let session = host.open(project.path());
    host.prompt(&session, "/inspect the bread", "no");
    let (_, request) = seen.recv_timeout(Duration::from_secs(2)).unwrap();
    let told = request.to_string();
    assert!(told.contains("inspect"), "{told}");
    assert!(told.contains("Look at bread"), "{told}");
    assert!(told.contains("Look at the crust."), "{told}");
    host.stop();
}

/// Skills in the folder of one program are not used, and the person hears it once.
#[test]
fn skills_in_the_folder_of_one_program_are_named_once() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let skill = project.path().join(".other/skills/bake");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "---\ndescription: Bread\n---\n").unwrap();
    let (address, seen) = model((0..3).map(|_| Say::Text("Rye.")).collect());
    let mut host = Host::start(home.path(), &address, "tiny", &[]);
    let mut told = Vec::new();
    for _ in 0..2 {
        let chat = host.open(project.path());
        let turn = host.prompt(&chat, "Which bread?", "no");
        assert!(!system(&seen).contains("bake"));
        let said = turn.text("agent_message_chunk");
        assert!(said.starts_with("Rye."), "{said}");
        told.push(said.contains("are not read any more") && said.contains(": bake. "));
    }
    assert_eq!(told, [true, false]);
    fs::create_dir_all(project.path().join(".agents")).unwrap();
    let moved = project.path().join(".agents/skills");
    fs::rename(project.path().join(".other/skills"), moved).unwrap();
    let chat = host.open(project.path());
    host.prompt(&chat, "Which bread?", "no");
    assert!(system(&seen).contains("bake"));
    host.stop();
}
