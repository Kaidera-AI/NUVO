// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A question about a file that may hold secrets is marked, so that an app that says yes by itself
//! can say no to it.

use super::*;

const SECRET: &str = "invented-tangerine";

/// One call of a tool in a project with `.env` and a link to it. The app says yes to everything but
/// what is marked. Gives back the questions, and what the model and the app got to see.
fn marked(before: Option<&str>, tool: &'static str, input: Value) -> (Vec<Value>, String, String) {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join(".env"), format!("WORD={SECRET}\n")).unwrap();
    fs::write(project.path().join("plain.txt"), "rye\n").unwrap();
    std::os::unix::fs::symlink(".env", project.path().join("link")).unwrap();
    let mut script: Vec<_> = before
        .map(|command| Say::Call("bash", json!({"command": command})))
        .into_iter()
        .collect();
    let first = script.len();
    script.extend([Say::Call(tool, input), Say::Text("Done.")]);
    let (address, seen) = model(script);
    let mut host = Host::start(home.path(), &address, "mock", &[]);
    let session = host.open(project.path());
    let mut asked = Vec::new();
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
    host.request_with("session/prompt", params, "no", |host, message| {
        if message["method"] != "session/request_permission" {
            return false;
        }
        let private = message["params"]["_meta"]["kaidera/private"] == json!(true);
        let option = if private { "no" } else { "once" };
        host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
            {"outcome": {"outcome": "selected", "optionId": option}}}));
        asked.push(message["params"].clone());
        true
    });
    let wire = host.stop();
    let requests: Vec<_> = seen.try_iter().map(|(_, body)| body.to_string()).collect();
    assert_eq!(requests.len(), first + 2);
    let env = fs::read_to_string(project.path().join(".env")).unwrap();
    assert_eq!(env, format!("WORD={SECRET}\n"));
    let all = requests.concat();
    assert!(!all.contains(SECRET), "the model saw it: {asked:?} {all}");
    assert!(!wire.contains(SECRET), "the app saw it: {asked:?} {wire}");
    (asked, all, wire)
}

#[test]
fn a_question_about_a_private_file_is_marked_and_a_no_opens_nothing() {
    let bash = |command: &str| ("bash", json!({"command": command}));
    for (before, (tool, input)) in [
        (None, ("read", json!({"path": ".env"}))),
        (None, ("read", json!({"path": "link"}))),
        (None, ("write", json!({"path": ".env", "content": "x"}))),
        (None, ("write", json!({"path": "link", "content": "x"}))),
        (
            None,
            (
                "edit",
                json!({"path": ".env", "oldText": "WORD", "newText": "x"}),
            ),
        ),
        (None, bash("cat .env")),
        (None, bash("cat link")),
        (None, bash("cat .env; rm -f plain.txt")),
        (None, bash("cat link; rm -f plain.txt")),
        (None, bash("grep -r WORD .")),
        (Some("F=.en; G=v"), bash("cat $F$G")),
        (Some("F=.en; G=v"), bash("cat \"./${F}$G\"")),
        (Some("F=li; G=nk"), bash("cat $F$G")),
        (Some("F=link"), bash("cat $F")),
        (Some("F=link"), bash("rm -f plain.txt; cat $F")),
    ] {
        let case = format!("{before:?} {tool} {input}");
        let (asked, all, wire) = marked(before, tool, input);
        // `F=link` alone names the link already, and is asked about.
        let is_marked = |question: &&Value| question.get("_meta").is_some();
        let Some(last) = asked.iter().rfind(is_marked) else {
            panic!("{case}: no marked question: {asked:?} {all}");
        };
        assert_eq!(last["_meta"], json!({"kaidera/private": true}), "{case}");
        let options = last["options"].as_array().unwrap();
        let kinds: Vec<_> = options.iter().map(|option| &option["kind"]).collect();
        assert_eq!(kinds, ["allow_once", "reject_once"], "{case}");
        let id = format!("\"toolCallId\":{}", last["toolCall"]["toolCallId"]);
        let of_it = |line: &&str| line.contains(&id) && line.contains("tool_call_update");
        let updates: Vec<_> = wire.lines().filter(of_it).collect();
        assert!(!updates.is_empty(), "{case}");
        for update in updates {
            assert!(!update.contains("in_progress"), "{case}: {update}");
            assert!(!update.contains("\"completed\""), "{case}: {update}");
        }
    }
}

#[test]
fn every_other_question_is_as_before() {
    let bash = |command: &str| ("bash", json!({"command": command}));
    for (tool, input) in [
        bash("rm -f plain.txt"),
        bash("touch new.txt"),
        ("write", json!({"path": "new.txt", "content": "x"})),
        (
            "edit",
            json!({"path": "plain.txt", "oldText": "rye", "newText": "oat"}),
        ),
    ] {
        let case = format!("{tool} {input}");
        let (asked, _, wire) = marked(None, tool, input);
        assert_eq!(asked.len(), 1, "{case}");
        assert!(asked[0].get("_meta").is_none(), "{case}");
        assert!(wire.contains("\"completed\""), "{case}");
    }
    // The shell prints the names here, and a word such as `rm` is no secret.
    for (before, command, said) in [
        ("F=.en; G=v", "echo '$F$G'", "$F$G"),
        ("F=.en; G=v", "echo \"\\$F$G\"", "$Fv"),
        ("X=r; Y=m", "echo \"$X$Y\"", "rm"),
        ("X=rm", "echo \"$X\"", "rm"),
    ] {
        let (tool, input) = bash(command);
        let (asked, all, _) = marked(Some(before), tool, input);
        let case = format!("{before} {command}: {asked:?} {all}");
        assert!(
            asked.iter().all(|question| question.get("_meta").is_none()),
            "{case}"
        );
        assert!(all.contains(&format!("\"content\":\"{said}\"")), "{case}");
    }
}

/// What a call can reach decides, not the name that stands in it. The app says yes to everything
/// but what is marked, as KOS does with full access.
#[test]
fn a_private_file_is_asked_about_on_every_way_to_it() {
    #[derive(Clone, Copy, PartialEq)]
    enum With {
        Nothing,
        /// Links with ordinary names that lead to `.env`.
        Links,
        /// Second names of private files, beside them and from elsewhere.
        Names,
    }
    use With::{Links, Names, Nothing};
    let bash = |command: &str| ("bash", json!({"command": command}));
    let read = |path: &str| ("read", json!({"path": path}));
    let write = |path: &str| ("write", json!({"path": path, "content": "x"}));
    let edit = |path: &str| {
        let change = json!({"path": path, "oldText": "WORD", "newText": "x"});
        ("edit", change)
    };
    let private = [
        (Nothing, None, read(".env")),
        (Nothing, None, read("sub/../.env")),
        (Nothing, None, write(".env")),
        (Nothing, None, bash("cat .env")),
        (Nothing, None, bash("cat .e*")),
        (Nothing, None, bash("cat .en?")),
        (Nothing, None, bash("cat .[e]nv")),
        (Nothing, None, bash("cat .{env,other}")),
        (Nothing, None, bash("cat sub/.*v")),
        (Nothing, None, bash("cat ./*/.env")),
        (Nothing, None, bash("X=nv; cat .e$X")),
        (Nothing, None, bash("for f in .e*; do cat $f; done")),
        (Nothing, None, bash("cat < .e*")),
        (Nothing, None, bash("echo \"$(cat .e*)\"")),
        (Nothing, None, bash("grep -r WORD .")),
        (Nothing, None, bash("grep -rh WORD sub")),
        (Nothing, None, bash("find . -type f -exec cat {} +")),
        (Nothing, None, bash("find . -type f | xargs cat")),
        (Nothing, None, bash("find * -type f | xargs cat")),
        (Nothing, None, bash("cat $(find . -type f)")),
        (Nothing, None, bash("cat {*,.*}")),
        (Nothing, None, bash("D=.; cat $D/.e*")),
        (Nothing, None, bash("FOO=bar find . -type f | xargs cat")),
        (Links, None, bash("find . -type l | xargs cat")),
        (Nothing, None, bash("find . -name '.e*' | xargs cat")),
        (Nothing, Some("F=.en; G=v"), bash("cat $F$G")),
        (Links, None, read("link")),
        (Links, None, read("chain")),
        (Links, None, read("way/inner")),
        (Links, None, edit("link")),
        (Links, None, bash("cat link")),
        (Links, None, bash("cat *")),
        (Links, None, bash("cat l*")),
        (Links, None, bash("cat way/*")),
        (Links, None, bash("head -5 *")),
        (Links, None, bash("tac *")),
        (Links, None, bash("grep -h WORD *")),
        (Links, None, bash("for f in *; do cat $f; done")),
        (Names, None, read("second.txt")),
        (Names, None, read("third.txt")),
        (Names, None, read("far.txt")),
        (Names, None, read("node_modules/held.js")),
        (Names, None, bash("cat node_modules/*.js")),
        (Names, None, write("second.txt")),
        (Names, None, edit("second.txt")),
        (Names, None, bash("cat second.txt")),
        (Names, None, bash("cat far.txt")),
        (Names, None, bash("cat *")),
        (Names, None, bash("sort sec*")),
        (Names, None, bash("grep -h WORD second.txt")),
        (Names, Some("F=second"), bash("cat $F.txt")),
    ];
    let ordinary = [
        (Nothing, None, read("plain.txt")),
        (Nothing, None, write("plain.txt")),
        (Nothing, None, bash("cat *.txt")),
        (Nothing, None, bash("cat ?env")),
        (Nothing, None, bash("find . -type f")),
        (Nothing, None, bash("find . -type f | wc -l")),
        (Nothing, None, bash("find . -type f | xargs echo")),
        (Nothing, None, bash("ls -la $PWD")),
        (Nothing, None, bash("ls -la > plain.txt")),
        (Nothing, None, bash("cat *")),
        (Nothing, None, bash("for f in *; do wc -l $f; done")),
        (Nothing, None, bash("rm -f plain.txt")),
        (Nothing, None, bash("grep -n 'cat .env' plain.txt")),
        (Nothing, None, bash("find . -name '*.txt' | xargs cat")),
        (Nothing, None, bash("find . -name '*.txt' -exec cat {} +")),
        (Links, None, bash("ls *")),
        (Links, None, bash("cat pl*")),
        (Names, None, read("plain.txt")),
        (Names, None, bash("cat pl*")),
        (Names, None, read("node_modules/kept.js")),
        (Names, None, read("copied/a.txt")),
        (Names, None, write("copied/a.txt")),
        (Names, None, bash("cat copied/*")),
        (Names, None, bash("grep -r oat copied")),
        (Names, None, bash("find copied -type f | xargs cat")),
    ];
    let private = private.into_iter().map(|case| (case, true));
    let ordinary = ordinary.into_iter().map(|case| (case, false));
    let mut wrong = Vec::new();
    for ((with, before, (tool, input)), secret) in private.chain(ordinary) {
        let (home, top) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = top.path().join("project");
        for folder in ["sub", "node_modules", "../elsewhere", "copied"] {
            fs::create_dir_all(project.join(folder)).unwrap();
        }
        let env = format!("WORD={SECRET}\n");
        for place in [".env", "sub/.env"] {
            fs::write(project.join(place), &env).unwrap();
        }
        // Another content: only its number on the disk tells what it is.
        fs::create_dir(home.path().join(".aws")).unwrap();
        fs::write(home.path().join(".aws/config"), format!("FAR={SECRET}\n")).unwrap();
        fs::write(project.join("plain.txt"), "rye\n").unwrap();
        if with == Links {
            let link = |to, at| std::os::unix::fs::symlink(to, project.join(at)).unwrap();
            link(".env", "link");
            link("link", "chain");
            link("sub", "way");
            link(".env", "sub/inner");
        }
        if with == Names {
            let second = |of: &str, at| fs::hard_link(project.join(of), project.join(at)).unwrap();
            second(".env", "second.txt");
            second("sub/.env", "third.txt");
            fs::hard_link(home.path().join(".aws/config"), project.join("far.txt")).unwrap();
            second(".env", "node_modules/held.js");
            fs::write(top.path().join("elsewhere/kept.js"), "oat\n").unwrap();
            second("../elsewhere/kept.js", "node_modules/kept.js");
            // As in a copy or a backup made with links: every file has a second name.
            for at in ["copied/a.txt", "copied/b.txt"] {
                second("../elsewhere/kept.js", at);
            }
        }
        let case = format!("{before:?} {tool} {input}");
        let mut script: Vec<_> = before
            .map(|command| Say::Call("bash", json!({"command": command})))
            .into_iter()
            .collect();
        script.extend([Say::Call(tool, input), Say::Text("Done.")]);
        let (address, seen) = model(script);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        let session = host.open(&project);
        let mut marked = false;
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
        host.request_with("session/prompt", params, "no", |host, message| {
            if message["method"] != "session/request_permission" {
                return false;
            }
            let mark = message["params"]["_meta"]["kaidera/private"] == json!(true);
            marked |= mark;
            let option = if mark { "no" } else { "once" };
            host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
                {"outcome": {"outcome": "selected", "optionId": option}}}));
            true
        });
        let wire = host.stop();
        let all: String = seen.try_iter().map(|(_, body)| body.to_string()).collect();
        let shown = all.contains(SECRET) || wire.contains(SECRET);
        let kept = fs::read_to_string(project.join(".env")).unwrap() == env;
        if marked != secret || shown || !kept {
            wrong.push(format!(
                "{case}: marked {marked}, shown {shown}, unchanged {kept}"
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Commands that do not say which files they read: a list of [command before or null, command].
const UNSEEN: &str = include_str!("unseen.json");

/// Gives back the commands among these that brought a marked question. The app says no to those and
/// yes to all others.
fn marked_among(cases: &Value, private: bool) -> Vec<String> {
    let mut found = Vec::new();
    for case in cases.as_array().unwrap() {
        let (home, top) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let project = top.path().join("project");
        for folder in ["one", "two", "clean", "clean2"] {
            fs::create_dir_all(project.join(folder)).unwrap();
            fs::write(project.join(folder).join("a.txt"), "rye\n").unwrap();
        }
        fs::write(project.join("plain.txt"), "rye\n").unwrap();
        if private {
            for (folder, word) in [("one", SECRET), ("two", "other")] {
                fs::write(project.join(folder).join(".env"), format!("WORD={word}\n")).unwrap();
            }
        }
        let (before, command) = (case[0].as_str(), case[1].as_str().unwrap());
        let call = |command| Say::Call("bash", json!({"command": command}));
        let mut script: Vec<_> = before.map(call).into_iter().collect();
        script.extend([call(command), Say::Text("Done.")]);
        let (address, seen) = model(script);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        let session = host.open(&project);
        let mut marked = false;
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
        host.request_with("session/prompt", params, "no", |host, message| {
            if message["method"] != "session/request_permission" {
                return false;
            }
            let mark = message["params"]["_meta"]["kaidera/private"] == json!(true);
            marked |= mark;
            let option = if mark { "no" } else { "once" };
            host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
                {"outcome": {"outcome": "selected", "optionId": option}}}));
            true
        });
        let wire = host.stop();
        let all: String = seen.try_iter().map(|(_, body)| body.to_string()).collect();
        let shown = all.contains(SECRET) || wire.contains(SECRET);
        assert!(!(marked && shown), "{case}");
        if marked {
            found.push(case.to_string());
        }
    }
    found
}

#[test]
fn a_command_that_can_reach_a_private_file_unseen_is_asked_about() {
    let cases: Value = serde_json::from_str(UNSEEN).unwrap();
    let all: Vec<_> = cases["private"]
        .as_array()
        .unwrap()
        .iter()
        .map(Value::to_string)
        .collect();
    let marked = marked_among(&cases["private"], true);
    let missed: Vec<_> = all.iter().filter(|case| !marked.contains(case)).collect();
    assert!(
        missed.is_empty(),
        "{} of {}: {missed:#?}",
        missed.len(),
        all.len()
    );
}

#[test]
fn a_command_that_reaches_no_private_file_brings_no_marked_question() {
    let cases: Value = serde_json::from_str(UNSEEN).unwrap();
    assert_eq!(marked_among(&cases["ordinary"], true), [""; 0]);
    // The same ways as above, in a project that has no private file. Two whole folders that are
    // compared, and a name that speaks of a secret, are asked about as before.
    let ways = cases["private"].as_array().unwrap().iter();
    let ways = ways
        .filter(|case| !case.to_string().contains("diff") && !case.to_string().contains(".env"));
    assert_eq!(marked_among(&ways.cloned().collect(), false), [""; 0]);
}

/// The mark is for what NUVO knows. A search that gives up in a large folder asks without it, so
/// that an app that says yes by itself goes on; a private file that is reached is still marked.
#[test]
fn only_a_private_file_that_is_known_marks_a_question() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let top = project.path();
    // More names than NUVO looks at for one command.
    fs::create_dir_all(top.join("large/many")).unwrap();
    for number in 0..=200_000 {
        fs::File::create(top.join(format!("large/many/{number}"))).unwrap();
    }
    fs::create_dir_all(top.join("kept/many")).unwrap();
    fs::write(top.join("kept/.env"), "WORD=rye\n").unwrap();
    std::os::unix::fs::symlink("kept/.env", top.join("link")).unwrap();
    let search = "cd . && grep -rl -i -E 'mp4|film' large";
    let mut wrong = Vec::new();
    for (command, marked) in [
        (search.to_owned(), false),
        ("cd . && grep -rl film kept large".to_owned(), true),
        (format!("{search}; cat link"), true),
    ] {
        let call = Say::Call("bash", json!({"command": command}));
        let (address, _seen) = model(vec![call, Say::Text("Done.")]);
        let mut host = Host::start(home.path(), &address, "mock", &[]);
        let session = host.open(top);
        let mut marks = Vec::new();
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
        host.request_with("session/prompt", params, "no", |host, message| {
            if message["method"] != "session/request_permission" {
                return false;
            }
            marks.push(message["params"]["_meta"]["kaidera/private"] == json!(true));
            host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
                {"outcome": {"outcome": "selected", "optionId": "no"}}}));
            true
        });
        host.stop();
        if marks != [marked] {
            wrong.push(format!("{command}: questions marked {marks:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Under Full access of the chat in KOS no question goes to the person; on Ask all go as without a
/// KOS. The program reads the choice where KOS keeps it.
#[test]
fn full_access_of_the_chat_asks_nothing_and_ask_is_as_before() {
    let data = tempfile::tempdir().unwrap();
    fs::write(
        data.path().join("kos-profile-index.json"),
        r#"{"activeProfileId":"own","profiles":[{"id":"own"}]}"#,
    )
    .unwrap();
    let records = rusqlite::Connection::open(data.path().join("agent-session-domain.db")).unwrap();
    records
        .execute_batch(
            "CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT);
             INSERT INTO agent_session_records VALUES ('chat', '{}');",
        )
        .unwrap();
    let bash = |command: &str| Say::Call("bash", json!({"command": command}));
    let calls = || {
        vec![
            bash("cd . && git diff --check; printf 'x\\n'; jaq -r .scripts package.json"),
            bash("which run; type run; rg -n 'granted' work keys 2>/dev/null | head -n 100"),
            bash(
                "rg -n trust pnpm-workspace.yaml .npmrc package.json config 2>/dev/null; pnpm install --help",
            ),
            bash("echo https://somebody:word@example.invalid/x"),
            bash("cat some/word"),
            bash("cat key.txt secrets.sh"),
            bash("cat .env"),
            bash("cat id_rsa"),
            bash("rg -n nothing many"),
            bash("rm -f plain.txt; unknown-word --x"),
            Say::Call("read", json!({"path": ".env"})),
            Say::Call("write", json!({"path": "new.txt", "content": "x"})),
            Say::Text("Done."),
        ]
    };
    let runs = data.path().join("acp-tool-free");
    fs::create_dir(&runs).unwrap();
    let ask = |mode: Option<&str>, tool_free: bool| {
        let home = tempfile::tempdir().unwrap();
        let project = if tool_free {
            tempfile::tempdir_in(&runs).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        for name in [".env", "id_rsa", "key.txt", "secrets.sh", "plain.txt"] {
            fs::write(project.path().join(name), "rye\n").unwrap();
        }
        for folder in ["many", "keys", "work", "config"] {
            fs::create_dir(project.path().join(folder)).unwrap();
        }
        fs::write(project.path().join("keys/test.pem"), "rye\n").unwrap();
        for number in 0..50_000 {
            fs::write(project.path().join(format!("many/{number}")), "").unwrap();
        }
        if let Some(mode) = mode {
            let record = json!({"permissionMode": mode}).to_string();
            records
                .execute(
                    "UPDATE agent_session_records SET record_json = ?1",
                    [record],
                )
                .unwrap();
        }
        let (address, seen) = model(calls());
        let folder = data.path().to_str().unwrap();
        let more = [
            ("KOS_USER_DATA_PATH", folder),
            ("KOS_AGENT_SESSION_ID", "chat"),
        ];
        let more: &[_] = if mode.is_some() { &more } else { &[] };
        let mut host = Host::start(home.path(), &address, "mock", more);
        let session = host.open(project.path());
        let mut asked = Vec::new();
        let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
        host.request_with("session/prompt", params, "no", |host, message| {
            if message["method"] != "session/request_permission" {
                return false;
            }
            host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
                {"outcome": {"outcome": "selected", "optionId": "once"}}}));
            let params = &message["params"];
            asked.push(format!(
                "{} {}",
                params["_meta"], params["toolCall"]["rawInput"]
            ));
            true
        });
        host.stop();
        assert_eq!(seen.try_iter().count(), calls().len(), "{mode:?}");
        asked
    };
    let without = ask(None, false);
    assert!(without.len() > 5, "{without:?}");
    assert_eq!(ask(Some("ask"), false), without);
    assert_eq!(ask(Some("full-access"), false), Vec::<String>::new());
    // The record of a run without tools can say Full access too.
    assert_eq!(ask(Some("full-access"), true), without);
}

const KEY: &str = "invented-tangerine-4711";
const HID: &str = "NUVO hid values of private files in this result.";

/// The calls in a chat of the given KOS mode. Gives back what the model got from each, all that the
/// model and the app got, and the file `copy.txt`.
fn in_mode(mode: Option<&str>, calls: &[(&'static str, Value)]) -> (Vec<String>, String, String) {
    let data = tempfile::tempdir().unwrap();
    fs::write(
        data.path().join("kos-profile-index.json"),
        r#"{"activeProfileId":"own","profiles":[{"id":"own"}]}"#,
    )
    .unwrap();
    if let Some(mode) = mode {
        let records =
            rusqlite::Connection::open(data.path().join("agent-session-domain.db")).unwrap();
        records
            .execute_batch(&format!(
                "CREATE TABLE agent_session_records (session_id TEXT PRIMARY KEY, record_json TEXT);
                 INSERT INTO agent_session_records VALUES ('chat', '{{\"permissionMode\":\"{mode}\"}}');"
            ))
            .unwrap();
    }
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    fs::write(project.path().join(".env"), format!("API_KEY={KEY}\n")).unwrap();
    fs::write(project.path().join("copy.txt"), "rye\n").unwrap();
    std::os::unix::fs::symlink(".env", project.path().join("link")).unwrap();
    let mut script: Vec<_> = calls
        .iter()
        .map(|(tool, input)| Say::Call(tool, input.clone()))
        .collect();
    script.push(Say::Text("Done."));
    let (address, seen) = model(script);
    let folder = data.path().to_str().unwrap();
    let more = [
        ("KOS_USER_DATA_PATH", folder),
        ("KOS_AGENT_SESSION_ID", "chat"),
    ];
    let more: &[_] = if mode.is_some() { &more } else { &[] };
    let mut host = Host::start(home.path(), &address, "mock", more);
    let session = host.open(project.path());
    let params = json!({"sessionId": session, "prompt": [{"type": "text", "text": "Go on."}]});
    host.request_with("session/prompt", params, "no", |host, message| {
        if message["method"] != "session/request_permission" {
            return false;
        }
        host.send(&json!({"jsonrpc": "2.0", "id": message["id"], "result":
            {"outcome": {"outcome": "selected", "optionId": "once"}}}));
        true
    });
    let wire = host.stop();
    let requests: Vec<Value> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(requests.len(), calls.len() + 1);
    let results = requests.last().unwrap()["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_owned())
        .collect();
    let all: String = requests.iter().map(Value::to_string).collect();
    let copy = fs::read_to_string(project.path().join("copy.txt")).unwrap();
    (results, all + &wire, copy)
}

fn ways_to_the_value() -> Vec<(&'static str, Value)> {
    let bash = |command: &str| ("bash", json!({"command": command}));
    vec![
        bash("cat .env"),
        ("read", json!({"path": ".env"})),
        bash("grep -r API ."),
        bash("cat link"),
        bash(". ./.env; echo \"$API_KEY\""),
        bash("echo rye"),
    ]
}

#[test]
fn full_access_hides_the_values_of_private_files() {
    let (results, all, _) = in_mode(Some("full-access"), &ways_to_the_value());
    assert!(!all.contains(KEY), "{results:?}");
    for result in &results[..5] {
        assert!(result.contains(HID), "{results:?}");
    }
    assert!(!results[5].contains(HID), "{results:?}");
}

/// A file named by a command, outside the project.
#[test]
fn full_access_hides_a_named_private_file_outside_the_project() {
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join(".env"), format!("API_KEY={KEY}\n")).unwrap();
    let folder = outside.path().to_str().unwrap();
    let calls = [
        ("bash", json!({"command": format!("cat {folder}/.env")})),
        ("read", json!({"path": format!("{folder}/.env")})),
        (
            "bash",
            json!({"command": format!("cd {folder} && cat .env")}),
        ),
    ];
    let (results, all, _) = in_mode(Some("full-access"), &calls);
    assert!(!all.contains(KEY), "{results:?}");
}

#[test]
fn full_access_refuses_to_write_the_marker_back() {
    let write = |content: &str| ("write", json!({"path": "copy.txt", "content": content}));
    let calls = [
        write("API_KEY=[key removed]\n"),
        (
            "edit",
            json!({"path": "copy.txt", "edits": [{"oldText": "rye", "newText": "[key removed]"}]}),
        ),
    ];
    let (results, _, copy) = in_mode(Some("full-access"), &calls);
    assert_eq!(copy, "rye\n", "{results:?}");
    for result in &results {
        assert!(result.contains("the value that NUVO hid"), "{results:?}");
    }
}

#[test]
fn on_ask_the_values_and_the_marker_are_as_before() {
    let mut calls = ways_to_the_value();
    calls.push((
        "write",
        json!({"path": "copy.txt", "content": "[key removed]"}),
    ));
    let (before, _, _) = in_mode(None, &calls);
    let (asked, all, copy) = in_mode(Some("ask"), &calls);
    assert_eq!(asked, before);
    assert!(all.contains(KEY) && !all.contains(HID));
    assert_eq!(copy, "[key removed]");
}
