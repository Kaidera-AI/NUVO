// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The computer owner's optional guard: it is asked before each action, and at the start of
//! a chat for the rules that hold.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use crate::{
    client::POLL,
    process::SpawnLocked,
    shell::{Ending, Shell, nonblocking},
};

pub(crate) const PATH: &str = "/etc/nuvo/guard.toml";
const MAX: usize = 64 * 1024;
const NOT_TEXT: &str = "the folder's name is not valid text";

#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Unconfigured,
    Allow,
    Ask(String),
    Deny(String),
}

struct Settings {
    program: PathBuf,
    timeout: Duration,
}

// The expected owner is an argument so the same rule can be tested unprivileged.
fn trusted(info: &fs::Metadata, owner: u32) -> bool {
    info.is_file() && info.uid() == owner && info.mode() & 0o022 == 0
}

/// Nobody else can put another file in its place: every folder above belongs to root or the
/// owner, and others may not write there. A sticky folder keeps its files to their owners.
fn trusted_place(path: &Path, owner: u32) -> bool {
    path.ancestors()
        .skip(1)
        .all(|folder| match fs::metadata(folder) {
            Ok(info) => {
                (info.uid() == 0 || info.uid() == owner)
                    && (info.mode() & 0o022 == 0 || info.mode() & 0o1000 != 0)
            }
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        })
}

fn settings(path: &Path, owner: u32) -> Result<Option<Settings>, String> {
    // Also without a file: whoever may write to its folder could have taken it away.
    if !trusted_place(path, owner) {
        return Err("The folder of the guard settings must be writable only by root.".into());
    }
    let link = match fs::symlink_metadata(path) {
        Ok(link) => link,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("Cannot inspect the guard settings file.".into()),
    };
    if !trusted(&link, owner) {
        return Err("The guard settings file must be a regular file owned by root and writable only by its owner.".into());
    }
    let file = File::open(path).map_err(|_| "Cannot read the guard settings file.")?;
    if !trusted(
        &file
            .metadata()
            .map_err(|_| "Cannot inspect the guard settings file.")?,
        owner,
    ) {
        return Err(
            "The guard settings file must be owned by root and writable only by its owner.".into(),
        );
    }
    let mut text = String::new();
    file.take((MAX + 1) as u64)
        .read_to_string(&mut text)
        .map_err(|_| "The guard settings file is not valid text.")?;
    if text.len() > MAX {
        return Err("The guard settings file is too large.".into());
    }
    let invalid = || "The guard settings file has invalid content.".to_owned();
    let mut program = None;
    let mut timeout = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = line.split_once('=').ok_or_else(invalid)?;
        let value = value.trim();
        match key.trim() {
            "program" if program.is_none() => {
                // TOML basic and literal strings, followed optionally by a comment.
                let (string, rest) = if let Some(v) = value.strip_prefix('\'') {
                    let end = v.find('\'').ok_or_else(invalid)?;
                    (v[..end].to_owned(), &v[end + 1..])
                } else if value.starts_with('"') {
                    let mut escaped = false;
                    let mut end = None;
                    for (i, c) in value.char_indices().skip(1) {
                        if c == '"' && !escaped {
                            end = Some(i);
                            break;
                        }
                        if c == '\\' {
                            escaped = !escaped;
                        } else {
                            escaped = false;
                        }
                    }
                    let end = end.ok_or_else(invalid)?;
                    (
                        serde_json::from_str::<String>(&value[..=end]).map_err(|_| invalid())?,
                        &value[end + 1..],
                    )
                } else {
                    return Err(invalid());
                };
                if !rest.trim().is_empty() && !rest.trim().starts_with('#') {
                    return Err(invalid());
                }
                let path = PathBuf::from(string);
                if !path.is_absolute() {
                    return Err("The guard program path must be absolute.".into());
                }
                program = Some(path);
            }
            "timeout_seconds" if timeout.is_none() => {
                let value = value.split('#').next().unwrap_or("").trim();
                let seconds = value
                    .parse::<u64>()
                    .ok()
                    .filter(|n| (1..=60).contains(n) && !value.starts_with('0'))
                    .ok_or_else(invalid)?;
                timeout = Some(Duration::from_secs(seconds));
            }
            _ => return Err(invalid()),
        }
    }
    // Links are followed here once, so what is checked is what runs.
    let program = program
        .ok_or_else(invalid)?
        .canonicalize()
        .map_err(|_| "The guard program is missing or cannot be inspected.")?;
    if !trusted_place(&program, owner) {
        return Err("The folder of the guard program must be writable only by root.".into());
    }
    let info = fs::metadata(&program)
        .map_err(|_| "The guard program is missing or cannot be inspected.")?;
    if !trusted(&info, owner) {
        return Err("The guard program must be a regular file owned by root and writable only by its owner.".into());
    }
    if info.mode() & 0o111 == 0 {
        return Err("The guard program is not executable.".into());
    }
    Ok(Some(Settings {
        program,
        timeout: timeout.unwrap_or(Duration::from_secs(10)),
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "one question to the guard, each part is needed"
)]
pub(crate) fn check(
    path: &Path,
    owner: u32,
    shell: &mut Shell,
    session: &str,
    folder: &Path,
    name: &str,
    input: &Value,
    cancel: &AtomicBool,
) -> Result<Decision, String> {
    let Some(settings) = settings(path, owner)? else {
        return Ok(Decision::Unconfigured);
    };
    // A command runs where the last one left the shell, a file tool in the project.
    let place = if name == "bash" {
        shell.place()
    } else {
        folder
    };
    let place = place.to_str().ok_or_else(|| failed(NOT_TEXT))?;
    let mut request = json!({"hook_event_name":"PreToolUse", "session_id": session, "cwd": place,
        "tool_name": name, "tool_input": input, "harness":"nuvo"});
    // A command may name a file by a variable that an earlier one set.
    if name == "bash"
        && let Some(command) = input["command"].as_str()
    {
        let variables = shell
            .variables(command, cancel)
            .map_err(|why| failed(&why))?;
        if !variables.is_empty() {
            request["variables"] = json!(variables);
        }
    }
    let answer =
        ask(&settings, shell, folder, &[], &request, cancel).map_err(|why| failed(&why))?;
    match answer.code {
        0 if answer.out.is_empty() && !answer.heard => Err(failed("it did not read the request")),
        0 => parse(&answer.out),
        2 => Ok(Decision::Deny(
            String::from_utf8_lossy(&answer.err).trim().to_owned(),
        )),
        _ => Err(failed("unexpected exit")),
    }
}

/// The rules of this computer that hold for this chat, in the guard's own words. `source` is
/// why it is asked: the chat starts, goes on after a break, or was shortened.
pub(crate) fn rules(
    path: &Path,
    owner: u32,
    shell: &Shell,
    session: &str,
    folder: &Path,
    source: &str,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    let Some(mut settings) = settings(path, owner)? else {
        return Ok(None);
    };
    settings.timeout = settings.timeout.min(Duration::from_secs(10));
    let request = json!({"hook_event_name":"SessionStart", "source": source, "session_id": session,
        "cwd": folder.to_str().ok_or(NOT_TEXT)?});
    let answer = ask(
        &settings,
        shell,
        folder,
        &["nuvo", "Start"],
        &request,
        cancel,
    )?;
    if answer.code != 0 {
        return Err("unexpected exit".into());
    }
    let out = String::from_utf8(answer.out).map_err(|_| "invalid text")?;
    // What is not an object is the text itself.
    if !out.trim_start().starts_with('{') {
        return Ok(Some(out.trim().to_owned()).filter(|text| !text.is_empty()));
    }
    let value: Value = serde_json::from_str(&out).map_err(|_| "invalid JSON")?;
    let hook = &value["hookSpecificOutput"];
    if hook["hookEventName"] != "SessionStart" {
        return Err("invalid event".into());
    }
    let text = hook["additionalContext"]
        .as_str()
        .ok_or("invalid response")?
        .trim();
    Ok((!text.is_empty()).then(|| text.to_owned()))
}

struct Answer {
    code: i32,
    out: Vec<u8>,
    err: Vec<u8>,
    /// It read the request to the end.
    heard: bool,
}

fn ask(
    settings: &Settings,
    shell: &Shell,
    folder: &Path,
    words: &[&str],
    request: &Value,
    cancel: &AtomicBool,
) -> Result<Answer, String> {
    let project = folder.to_str().ok_or(NOT_TEXT)?;
    let data = serde_json::to_vec(request).map_err(|_| "invalid input")?;
    let mut command = shell.guard_command(&settings.program);
    // A guard finds the project's rules also after `cd` out of it.
    command.args(words).env("PROJECT_DIR", project);
    // The name before 0.2.24. A guard that reads it must go on refusing what it refused. Owner:
    // the lead of NUVO. It goes at the earliest with the first NUVO after 1 April 2027, and only
    // when at least two releases before have said at the start that a guard still reads it.
    command.env("CLAUDE_PROJECT_DIR", project);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let deadline = Instant::now() + settings.timeout;
    let child = loop {
        match command.spawn_locked() {
            Ok(child) => break child,
            // The program is being replaced at this moment.
            Err(e)
                if e.raw_os_error() == Some(rustix::io::Errno::TXTBSY.raw_os_error())
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(format!("could not start: {e}")),
        }
    };
    let mut child = Ending(child);
    let mut stdin = child.0.stdin.take().ok_or("no input pipe")?;
    let mut stdout = child.0.stdout.take().ok_or("no output pipe")?;
    let mut stderr = child.0.stderr.take().ok_or("no error pipe")?;
    nonblocking(&stdin).map_err(|_| "pipe error")?;
    nonblocking(&stdout).map_err(|_| "pipe error")?;
    nonblocking(&stderr).map_err(|_| "pipe error")?;
    let mut pending = data.as_slice();
    let mut heard = true;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut out_end = false;
    let mut err_end = false;
    let mut status = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        if Instant::now() >= deadline {
            return Err("time limit".into());
        }
        if !pending.is_empty() {
            match stdin.write(pending) {
                Ok(n) => pending = &pending[n..],
                // It may answer without reading to the end, but silence is then no answer.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    heard = false;
                    pending = &[];
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return Err("input error".into()),
            }
        }
        // Closing stdin tells a guard reading to EOF that the object is complete.
        if pending.is_empty() {
            drop(stdin);
            break;
        }
        read_pipe(&mut stdout, &mut out, &mut out_end).map_err(|_| "output error")?;
        read_pipe(&mut stderr, &mut err, &mut err_end).map_err(|_| "output error")?;
        if out.len() + err.len() > MAX {
            return Err("too much output".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        // Read once more after the limit: an answer in the last moment counts.
        let late = Instant::now() >= deadline;
        read_pipe(&mut stdout, &mut out, &mut out_end).map_err(|_| "output error")?;
        read_pipe(&mut stderr, &mut err, &mut err_end).map_err(|_| "output error")?;
        if out.len() + err.len() > MAX {
            return Err("too much output".into());
        }
        if status.is_none() {
            status = child.0.try_wait().map_err(|_| "process error")?;
        }
        if let Some(status) = status.filter(|_| out_end && err_end) {
            let code = status.code().ok_or("terminated by signal")?;
            return Ok(Answer {
                code,
                out,
                err,
                heard,
            });
        }
        if late {
            return Err("time limit".into());
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn read_pipe(reader: &mut impl Read, data: &mut Vec<u8>, ended: &mut bool) -> io::Result<()> {
    if *ended {
        return Ok(());
    }
    let mut buf = [0; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                *ended = true;
                return Ok(());
            }
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if data.len() > MAX {
                    return Ok(());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn failed(cause: &str) -> String {
    format!("The guard program did not answer, so this was not done. ({cause})")
}

fn parse(out: &[u8]) -> Result<Decision, String> {
    if out.is_empty() {
        return Ok(Decision::Allow);
    }
    let value: Value = serde_json::from_slice(out).map_err(|_| failed("invalid JSON"))?;
    let hook = value
        .get("hookSpecificOutput")
        .and_then(Value::as_object)
        .ok_or_else(|| failed("invalid response"))?;
    if hook.get("hookEventName").and_then(Value::as_str) != Some("PreToolUse") {
        return Err(failed("invalid event"));
    }
    let reason = match hook.get("permissionDecisionReason") {
        None => "".to_owned(),
        Some(Value::String(reason)) => reason.clone(),
        _ => return Err(failed("invalid reason")),
    };
    match hook.get("permissionDecision").and_then(Value::as_str) {
        Some("allow") => Ok(Decision::Allow),
        Some("ask") => Ok(Decision::Ask(reason)),
        Some("deny") => Ok(Decision::Deny(reason)),
        _ => Err(failed("invalid decision")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{MetadataExt, PermissionsExt},
        sync::atomic::AtomicBool,
    };

    struct Fixture {
        dir: tempfile::TempDir,
        config: PathBuf,
        program: PathBuf,
        owner: u32,
    }
    impl Fixture {
        fn new(script: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let config = dir.path().join("guard.toml");
            let program = dir.path().join("guard.sh");
            fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(
                &config,
                format!(
                    "program = {:?}\ntimeout_seconds = 1\n",
                    program.to_str().unwrap()
                ),
            )
            .unwrap();
            let owner = fs::metadata(&config).unwrap().uid();
            Self {
                dir,
                config,
                program,
                owner,
            }
        }
        fn check(&self, name: &str, input: Value) -> Result<Decision, String> {
            check(
                &self.config,
                self.owner,
                &mut Shell::new(self.dir.path()),
                "session-123",
                self.dir.path(),
                name,
                &input,
                &AtomicBool::new(false),
            )
        }
    }
    fn response(decision: &str) -> String {
        format!(
            "printf '%s' '{{\"hookSpecificOutput\":{{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"{decision}\",\"permissionDecisionReason\":\"because\"}}}}'"
        )
    }

    #[test]
    fn absence_validation_and_changes_take_effect() {
        let f = Fixture::new(&response("allow"));
        assert!(trusted(&fs::metadata(&f.config).unwrap(), f.owner));
        assert!(!trusted(
            &fs::metadata(&f.config).unwrap(),
            f.owner.wrapping_add(1)
        ));
        assert_eq!(f.check("read", json!({})).unwrap(), Decision::Allow);
        fs::set_permissions(&f.config, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            f.check("read", json!({}))
                .unwrap_err()
                .contains("settings file")
        );
        fs::set_permissions(&f.config, fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(&f.program, fs::Permissions::from_mode(0o720)).unwrap();
        assert!(f.check("read", json!({})).unwrap_err().contains("program"));
        fs::set_permissions(&f.program, fs::Permissions::from_mode(0o700)).unwrap();
        let zero = format!("program = {:?}\ntimeout_seconds = 01", f.program);
        for text in [
            "program = \"relative\"",
            "program = \"/missing\"",
            "timeout_seconds = 0",
            "garbage",
            &zero,
        ] {
            fs::write(&f.config, text).unwrap();
            assert!(f.check("read", json!({})).is_err(), "{text}");
        }
        fs::remove_file(&f.config).unwrap();
        fs::remove_file(&f.program).unwrap();
        assert_eq!(f.check("read", json!({})).unwrap(), Decision::Unconfigured);
    }

    #[test]
    fn decisions_and_failures() {
        for (script, expected) in [
            (response("allow"), Decision::Allow),
            (response("ask"), Decision::Ask("because".into())),
            (response("deny"), Decision::Deny("because".into())),
            (
                "echo forbidden >&2; exit 2".into(),
                Decision::Deny("forbidden".into()),
            ),
            ("cat > /dev/null; exit 0".into(), Decision::Allow),
        ] {
            let f = Fixture::new(&script);
            assert_eq!(
                f.check("read", json!({}))
                    .unwrap_or_else(|error| panic!("{script}: {error}")),
                expected
            );
        }
        for (script, cause) in [
            ("exit 3", "unexpected exit"),
            ("kill -KILL $$", "signal"),
            ("printf rubbish", "invalid JSON"),
            ("head -c 70000 /dev/zero", "too much output"),
            ("printf '{\"hookSpecificOutput\":{}}'", "invalid event"),
        ] {
            let f = Fixture::new(script);
            let result = f.check("read", json!({})).unwrap_err();
            assert!(
                result.contains("The guard program did not answer, so this was not done.")
                    && result.contains(cause),
                "{result}"
            );
        }
    }

    #[test]
    fn an_answer_counts_when_the_input_was_not_read_to_the_end() {
        for (decision, expected) in [
            ("allow", Decision::Allow),
            ("deny", Decision::Deny("because".into())),
        ] {
            let f = Fixture::new(&format!("exec 0<&-; {}", response(decision)));
            assert_eq!(
                f.check("write", json!({"content": "x".repeat(1024 * 1024)}))
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn silence_without_reading_the_input_holds_the_action() {
        let f = Fixture::new("exec 0<&-; exit 0");
        let input = json!({"content": "x".repeat(1024 * 1024)});
        assert!(
            f.check("write", input)
                .unwrap_err()
                .contains("did not read")
        );
    }

    #[test]
    fn nobody_else_may_write_to_the_folders_above() {
        let f = Fixture::new(&response("allow"));
        let folder = f.dir.path().join("open");
        fs::create_dir(&folder).unwrap();
        let program = folder.join("guard.sh");
        fs::copy(&f.program, &program).unwrap();
        let link = f.dir.path().join("link");
        std::os::unix::fs::symlink(&program, &link).unwrap();
        fs::write(&f.config, format!("program = {link:?}")).unwrap();
        assert_eq!(f.check("read", json!({})).unwrap(), Decision::Allow);
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            f.check("read", json!({}))
                .unwrap_err()
                .contains("folder of the guard program")
        );
        // A settings file that somebody could have taken away is not the same as none.
        let gone = folder.join("guard.toml");
        assert!(settings(&gone, f.owner).is_err());
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(settings(&gone, f.owner).unwrap().is_none());
        assert!(
            settings(&f.dir.path().join("none/guard.toml"), f.owner)
                .unwrap()
                .is_none()
        );
    }

    /// A guard that a person already has names the old variable. Without a value it would find
    /// nothing to refuse and let the action through.
    #[test]
    fn an_old_guard_and_a_new_one_refuse_as_before() {
        for name in ["CLAUDE_PROJECT_DIR", "PROJECT_DIR"] {
            let f = Fixture::new(&format!(
                "cat > /dev/null; if test -e \"${name}/locked\"; then echo locked >&2; exit 2; fi"
            ));
            let project = f.dir.path().canonicalize().unwrap();
            fs::write(project.join("locked"), []).unwrap();
            fs::create_dir(project.join("sub")).unwrap();
            let mut shell = Shell::new(&project);
            shell
                .run("cd sub", Duration::from_secs(5), &AtomicBool::new(false))
                .unwrap();
            for tool in ["bash", "write"] {
                let decided = check(
                    &f.config,
                    f.owner,
                    &mut shell,
                    "s",
                    &project,
                    tool,
                    &json!({}),
                    &AtomicBool::new(false),
                )
                .unwrap();
                assert_eq!(decided, Decision::Deny("locked".into()), "{name} {tool}");
            }
            // The rules at the start of a chat.
            fs::write(
                &f.program,
                format!("#!/bin/sh\ncat > /dev/null; printf %s \"${name}\""),
            )
            .unwrap();
            let said = rules(
                &f.config,
                f.owner,
                &shell,
                "s",
                &project,
                "startup",
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(said.as_deref(), project.to_str(), "{name}");
        }
    }

    #[test]
    fn a_command_is_shown_with_the_folder_it_runs_in() {
        let f = Fixture::new("cat > \"$PROJECT_DIR/input.json\"");
        let project = f.dir.path().canonicalize().unwrap();
        fs::create_dir(project.join("sub")).unwrap();
        let mut shell = Shell::new(&project);
        shell
            .run("cd sub", Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap();
        for (name, place) in [("bash", project.join("sub")), ("write", project.clone())] {
            check(
                &f.config,
                f.owner,
                &mut shell,
                "s",
                &project,
                name,
                &json!({}),
                &AtomicBool::new(false),
            )
            .unwrap();
            let got: Value =
                serde_json::from_slice(&fs::read(project.join("input.json")).unwrap()).unwrap();
            assert_eq!(got["cwd"], json!(place), "{name}");
        }
        if cfg!(target_os = "macos") {
            return;
        } // A Mac makes no such folder name.
        use std::os::unix::ffi::OsStrExt;
        let odd = project.join(std::ffi::OsStr::from_bytes(b"\xff"));
        fs::create_dir(&odd).unwrap();
        assert!(
            check(
                &f.config,
                f.owner,
                &mut Shell::new(&odd),
                "s",
                &odd,
                "bash",
                &json!({}),
                &AtomicBool::new(false)
            )
            .unwrap_err()
            .contains("not valid text")
        );
    }

    #[test]
    fn a_command_is_shown_with_what_its_variables_hold() {
        let f = Fixture::new("cat > input.json");
        let mut shell = Shell::new(f.dir.path());
        let mut variables = |name: &str, input: Value| {
            check(
                &f.config,
                f.owner,
                &mut shell,
                "s",
                f.dir.path(),
                name,
                &input,
                &AtomicBool::new(false),
            )
            .unwrap();
            let got: Value =
                serde_json::from_slice(&fs::read(f.dir.path().join("input.json")).unwrap())
                    .unwrap();
            if name == "bash" {
                shell
                    .run(
                        input["command"].as_str().unwrap(),
                        Duration::from_secs(5),
                        &AtomicBool::new(false),
                    )
                    .unwrap();
            }
            got.get("variables").cloned()
        };
        assert_eq!(variables("bash", json!({"command":"F=.env"})), None);
        assert_eq!(
            variables("bash", json!({"command":"cat $F ${NOT_SET}"})),
            Some(json!({"F":".env"}))
        );
        assert_eq!(
            variables("write", json!({"path":"$F", "content":"$F"})),
            None
        );
    }

    #[test]
    fn timeout_and_cancel_end_the_child_group() {
        for cancel_early in [false, true] {
            let f = Fixture::new("sleep 300 & echo $! > child.pid; wait");
            let cancelled = AtomicBool::new(false);
            std::thread::scope(|scope| {
                if cancel_early {
                    scope.spawn(|| {
                        while !f.dir.path().join("child.pid").exists() {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        cancelled.store(true, Ordering::Relaxed);
                    });
                }
                let result = check(
                    &f.config,
                    f.owner,
                    &mut Shell::new(f.dir.path()),
                    "s",
                    f.dir.path(),
                    "bash",
                    &json!({}),
                    &cancelled,
                )
                .unwrap_err();
                assert!(
                    result.contains(if cancel_early {
                        "stopped"
                    } else {
                        "time limit"
                    }),
                    "{result}"
                );
            });
            let pid = fs::read_to_string(f.dir.path().join("child.pid")).unwrap();
            // It is killed, but on a busy computer it needs a moment to be gone.
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                let state =
                    fs::read_to_string(format!("/proc/{}/stat", pid.trim())).unwrap_or_default();
                let known = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
                if state.contains(") Z") || rustix::process::test_kill_process(known).is_err() {
                    break;
                }
                assert!(Instant::now() < until, "{state}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn input_and_environment_are_the_tool_call_without_provider_key() {
        let f = Fixture::new("cat > input.json; env > environment; exit 0");
        for (name, input) in [
            ("bash", json!({"command":"echo hello", "timeout":12})),
            ("write", json!({"path":"a.txt", "content":"hello\n"})),
        ] {
            assert_eq!(f.check(name, input.clone()).unwrap(), Decision::Allow);
            let got: Value =
                serde_json::from_slice(&fs::read(f.dir.path().join("input.json")).unwrap())
                    .unwrap();
            assert_eq!(
                got,
                json!({"hook_event_name":"PreToolUse", "session_id":"session-123", "cwd": f.dir.path(), "tool_name":name, "tool_input":input, "harness":"nuvo"})
            );
            let env = fs::read_to_string(f.dir.path().join("environment")).unwrap();
            // Of NUVO's own environment only what is known to be harmless. Tests run with these.
            assert!(!env.contains("NUVO_") && !env.contains("CARGO_"), "{env}");
            // A project cannot put a program of its own in the guard's way.
            assert!(
                env.lines()
                    .any(|line| line == "PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"),
                "{env}"
            );
        }
    }

    #[test]
    fn provider_key_is_removed_from_a_real_child_environment() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "guard::tests::environment_probe", "--nocapture"])
            .env("NUVO_PROVIDER_KEY", "guard-test-provider-key")
            .env("NUVO_GUARD_TEST_PROBE", "yes")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    fn environment_probe() {
        if std::env::var_os("NUVO_GUARD_TEST_PROBE").is_none() {
            return;
        }
        let f = Fixture::new("cat > input.json; env > environment");
        f.check("bash", json!({"command":"echo hi"})).unwrap();
        for name in ["input.json", "environment"] {
            let content = fs::read_to_string(f.dir.path().join(name)).unwrap();
            assert!(!content.contains("guard-test-provider-key"), "{name}");
        }
    }
}
