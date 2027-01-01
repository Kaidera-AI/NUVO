// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the model sees after a tool call. Each test names one behaviour that a model needs to go on
//! without a second look.

use std::{fs, io, os::unix::fs::MetadataExt, sync::atomic::AtomicBool};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{Done, Tools};
use crate::{client::Client, config::Config, options::Accounts, shell::Shell, store::Call};

struct Desk {
    dir: TempDir,
    config: Config,
    client: Client,
    tools: Tools,
}

impl Desk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().into(),
            emx_file: None,
            cortex: None,
        };
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        let owner = fs::metadata(dir.path()).unwrap().uid();
        tools.guard_settings = Some((dir.path().join("no-guard"), owner));
        let client = Client::for_order(Box::new(io::sink()));
        Self {
            dir,
            config,
            client,
            tools,
        }
    }

    fn call(&mut self, name: &str, input: Value) -> Done {
        let call = Call {
            id: "1".into(),
            name: name.into(),
            arguments: input.to_string(),
        };
        let stop = AtomicBool::new(false);
        self.tools
            .run(&self.config, &self.client, "s", &call, &stop)
    }

    fn bash(&mut self, command: &str) -> Done {
        self.call("bash", json!({"command": command, "timeout": 20}))
    }
}

fn slow_line(text: &str) -> &str {
    let line = text.lines().last().unwrap();
    let seconds = line
        .strip_prefix("[It took ")
        .and_then(|line| line.strip_suffix(" s. A command as slow as this can run in the background with & and its output in a file, while you go on.]") )
        .expect("the last line must tell how long the command took");
    seconds.parse::<u64>().unwrap();
    line
}

fn slow_desk() -> Desk {
    crate::shell::test_slow_command(std::time::Duration::from_millis(600));
    Desk::new()
}

#[test]
fn elapsed_slow_success_tells_the_model_how_long_it_took() {
    let mut desk = slow_desk();
    let done = desk.bash("sleep 0.9; echo done");
    assert!(done.ok);
    println!("exit 0: {}", done.text);
    let line = slow_line(&done.text);
    assert_eq!(done.text, format!("done\n{line}"));
}

#[test]
fn elapsed_slow_failure_tells_the_model_after_the_exit_code() {
    let mut desk = slow_desk();
    let done = desk.bash("sleep 0.9; echo done; (exit 3)");
    assert!(!done.ok);
    println!("exit 3: {}", done.text);
    let line = slow_line(&done.text);
    assert_eq!(done.text, format!("done\n[exit 3]\n{line}"));
}

#[test]
fn elapsed_reports_whole_seconds() {
    let mut desk = slow_desk();
    let done = desk.bash("sleep 1.1; echo done");
    assert!(done.ok);
    let line = slow_line(&done.text);
    let seconds: u64 = line["[It took ".len()..]
        .split_once(' ')
        .unwrap()
        .0
        .parse()
        .unwrap();
    assert!(seconds >= 1, "{line}");
}

#[test]
fn elapsed_quick_commands_keep_their_exact_answer() {
    let mut desk = slow_desk();
    assert_eq!(desk.bash("echo done").text, "done");
    assert_eq!(desk.bash("echo done; (exit 3)").text, "done\n[exit 3]");
    assert_eq!(desk.bash(":").text, "[no output]");
    slow_line(&desk.bash("sleep 0.9; echo done").text);
}

#[test]
fn elapsed_a_background_command_gets_no_slow_line() {
    let mut desk = slow_desk();
    let done = desk.bash("sleep 2 > background.txt 2>&1 & echo started");
    assert!(done.ok);
    assert_eq!(done.text, "started");
    slow_line(&desk.bash("sleep 0.9; echo done").text);
}

#[test]
fn elapsed_a_time_limit_keeps_its_existing_note_alone() {
    let mut desk = slow_desk();
    let done = desk.call("bash", json!({"command": "sleep 2", "timeout": 1}));
    assert!(!done.ok);
    assert!(done.text.contains("[Stopped after 1 s,"), "{}", done.text);
    assert!(!done.text.contains("[It took "), "{}", done.text);
    assert_eq!(done.text.matches("[Stopped after").count(), 1);
    slow_line(&desk.bash("sleep 0.9; echo done").text);
}

#[test]
fn elapsed_stop_keeps_its_existing_note_alone() {
    let mut desk = slow_desk();
    let stop = AtomicBool::new(false);
    let call = Call {
        id: "1".into(),
        name: "bash".into(),
        arguments: json!({"command": "sleep 2", "timeout": 5}).to_string(),
    };
    let done = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(900));
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        desk.tools
            .run(&desk.config, &desk.client, "s", &call, &stop)
    });
    assert!(!done.ok);
    assert!(done.text.contains("[Stopped."), "{}", done.text);
    assert!(!done.text.contains("[It took "), "{}", done.text);
    slow_line(&desk.bash("sleep 0.9; echo done").text);
}

#[test]
fn elapsed_slow_cut_and_saved_output_keeps_the_line_after_the_exit_code() {
    let mut desk = slow_desk();
    let done = desk.bash("sleep 0.9; printf 'row %s\\n' {1..20000}; (exit 3)");
    assert!(!done.ok);
    assert!(done.text.contains("bytes left out"), "{}", done.text);
    assert!(done.text.contains("all of it is in"), "{}", done.text);
    let line = slow_line(&done.text);
    assert!(done.text.ends_with(&format!("\n[exit 3]\n{line}")));
}

#[test]
fn elapsed_line_follows_a_note_about_unused_arguments() {
    let mut desk = slow_desk();
    let done = desk.call(
        "bash",
        json!({"command": "sleep 0.9; echo done", "timeout": 5, "extra": true}),
    );
    assert!(done.text.contains("extra"), "{}", done.text);
    slow_line(&done.text);
}

#[test]
fn a_server_in_the_background_lives_on_when_a_later_command_runs_out_of_time() {
    let mut desk = Desk::new();
    let begun = desk.bash("sleep 97 & echo $! > server.pid");
    assert!(begun.ok, "{}", begun.text);
    let late = desk.call("bash", json!({"command": "sleep 5", "timeout": 1}));
    assert!(!late.ok);
    assert_eq!(late.ran.unwrap().code, None);
    assert!(late.may_have_changed_files);
    let pid = fs::read_to_string(desk.dir.path().join("server.pid")).unwrap();
    let pid = rustix::process::Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    let alive = rustix::process::test_kill_process(pid).is_ok();
    assert!(
        alive,
        "the server is gone; the model was told only: {}",
        late.text
    );
}

#[test]
fn a_command_that_ran_out_of_time_says_what_was_lost_and_how_to_go_on() {
    let mut desk = Desk::new();
    desk.bash("sleep 97 &");
    let late = desk.call("bash", json!({"command": "sleep 5", "timeout": 1}));
    let said = late.text.to_lowercase();
    assert!(
        said.contains("1 s") && said.contains("timeout") && said.contains("background"),
        "{}",
        late.text
    );
}

#[test]
fn a_long_output_can_be_read_in_full_afterwards() {
    let mut desk = Desk::new();
    let done = desk.bash("for i in $(seq 1 20000); do echo line $i; done");
    assert!(done.text.contains("bytes left out"));
    let path = done
        .text
        .split_whitespace()
        .find(|word| word.starts_with('/'));
    assert!(
        path.is_some(),
        "no file is named: {:?}",
        done.text.lines().find(|l| l.contains("left out"))
    );
}

#[test]
fn twice_counts_a_failed_test_behind_tail() {
    let mut desk = Desk::new();
    desk.tools.own_end = true;
    fs::write(desk.dir.path().join("Makefile"), "test:\n\tfalse\n").unwrap();
    let first = desk.bash("make test");
    let second = desk.bash("make test | tail -1");
    let mut tests = crate::fusion::twice::Tests::default();
    let first_ran = first.ran.unwrap();
    let second_ran = second.ran.unwrap();
    assert_eq!(first_ran.code, Some(2), "{}", first.text);
    assert_eq!(second_ran.code, first_ran.code, "{}", second.text);
    assert_eq!(tests.ran(&first_ran.folder, "make test", 2), None);
    assert_eq!(
        tests.ran(&second_ran.folder, "make test | tail -1", 2),
        Some("make test".into())
    );
}

#[test]
fn twice_counts_the_same_test_in_a_project_behind_a_link() {
    let mut desk = Desk::new();
    fs::write(desk.dir.path().join("Makefile"), "test:\n\tfalse\n").unwrap();
    let place = tempfile::tempdir().unwrap();
    let link = place.path().join("project");
    std::os::unix::fs::symlink(desk.dir.path(), &link).unwrap();
    let guard = desk.tools.guard_settings.take();
    desk.tools = Tools::new(link.clone(), Shell::new(&link));
    desk.tools.guard_settings = guard;
    let inside = format!("cd {} && make test", link.display());
    for commands in [["make test", "make test"], [&*inside, "make test"]] {
        let mut tests = crate::fusion::twice::Tests::default();
        let helps = commands.map(|command| {
            let ran = desk.bash(command).ran.unwrap();
            tests.ran(&ran.folder, command, ran.code.unwrap())
        });
        assert_eq!(helps, [None, Some("make test".into())]);
        // The same test runs again where it ran before.
        let [seen] = tests.seen() else {
            panic!("{:?}", tests.seen())
        };
        let (test, stop) = ((&*seen.folder, &*seen.command), AtomicBool::new(false));
        let again = desk
            .tools
            .again(&desk.config, &desk.client, "s", test, &stop);
        assert_eq!(again.unwrap().code, Some(2));
    }
    // The paths of a box are its own: out here one of the same name says nothing.
    let mut boxed = crate::fusion::twice::Tests::default();
    boxed.boxed = true;
    boxed.ran(&link, "make test", 2);
    assert_eq!(boxed.seen()[0].folder, link);
}

#[test]
fn twice_reads_test_counts_from_the_whole_answer() {
    let mut desk = Desk::new();
    let rows = "printf 'row %s\\n' {1..20000}";
    let mixed = desk.bash(&format!(
        "echo 'running 0 tests'; {rows}; echo 'running 1 test'; {rows}"
    ));
    assert!(mixed.text.contains("all of it is in"));
    assert!(!mixed.text.contains("running 1 test"));
    assert_eq!(mixed.ran.unwrap().code, Some(0));

    let none = desk.bash(&format!("{rows}; echo 'running 0 tests'; {rows}"));
    assert!(none.text.contains("all of it is in"));
    assert!(!none.text.contains("running 0 tests"));
    assert_eq!(none.ran.unwrap().code, Some(127));
}

#[test]
fn a_command_that_cannot_start_is_kept_out_of_fusions_test_results() {
    let mut desk = Desk::new();
    let missing = desk.dir.path().join("gone");
    fs::create_dir(&missing).unwrap();
    assert!(desk.bash("cd gone").ok);
    fs::remove_dir(&missing).unwrap();
    let done = desk.bash("cargo test");
    assert!(!done.ok);
    let ran = done.ran.unwrap();
    assert_eq!(ran.folder.file_name().unwrap(), "gone");
    assert_eq!(ran.code, Some(127));
    assert!(!done.may_have_changed_files);
}

#[test]
fn the_beginning_and_the_end_of_a_very_long_output_are_there() {
    let mut desk = Desk::new();
    let done = desk.bash(
        "echo FIRST ERROR; head -c 3000000 /dev/zero | tr '\\0' 'x' | fold -w 100; echo LAST ERROR",
    );
    assert!(done.text.contains("LAST ERROR"));
    assert!(
        done.text.contains("FIRST ERROR"),
        "begins with: {:?}",
        &done.text[..60]
    );
}

#[test]
fn a_progress_bar_costs_one_line() {
    let mut desk = Desk::new();
    let done = desk
        .bash("for i in $(seq 1 500); do printf '\\rloading %d of 500' $i; done; echo; echo ready");
    assert!(done.text.contains("500 of 500") && done.text.contains("ready"));
    assert!(done.text.len() < 200, "{} bytes", done.text.len());
}

#[test]
fn an_edit_answers_with_the_lines_that_are_there_now() {
    let mut desk = Desk::new();
    fs::write(desk.dir.path().join("a.rs"), "one\ntwo\nthree\nfour\n").unwrap();
    let done = desk.call(
        "edit",
        json!({"path": "a.rs", "edits": [{"oldText": "three", "newText": "drei"}]}),
    );
    assert!(done.ok);
    assert!(done.ran.is_none());
    assert!(done.may_have_changed_files);
    assert!(
        done.text.contains("drei") && done.text.contains('3'),
        "{:?}",
        done.text
    );
}

#[test]
fn an_edit_in_two_places_shows_both() {
    let mut desk = Desk::new();
    fs::write(
        desk.dir.path().join("a.rs"),
        "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
    )
    .unwrap();
    let done = desk.call(
        "edit",
        json!({"path":"a.rs", "edits":[
            {"oldText":"10", "newText":"ten"}, {"oldText":"3", "newText":"three"}
        ]}),
    );
    assert!(done.ok, "{}", done.text);
    assert_eq!(
        done.text,
        "Saved a.rs.\n1\t1\n2\t2\n3\tthree\n4\t4\n5\t5\n...\n8\t8\n9\t9\n10\tten\n11\t11\n12\t12\n"
    );
}

#[test]
fn a_long_edit_is_shortened() {
    let mut desk = Desk::new();
    fs::write(desk.dir.path().join("a.rs"), "old\n").unwrap();
    let done = desk.call(
        "edit",
        json!({"path":"a.rs", "edits":[
            {"oldText":"old", "newText": "é".repeat(5000)}
        ]}),
    );
    assert!(done.ok, "{}", done.text);
    assert!(done.text.chars().count() <= 3000, "{}", done.text.len());
    assert!(done.text.lines().count() <= 60);
    assert!(done.text.contains("left out"), "{}", done.text);
}

#[test]
fn an_edit_counts_lines_after_insertions_and_deletions() {
    let mut desk = Desk::new();
    fs::write(
        desk.dir.path().join("a.rs"),
        "one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\r\nseven\r\neight\r\n",
    )
    .unwrap();
    let done = desk.call(
        "edit",
        json!({"path":"a.rs", "edits":[
            {"oldText":"two", "newText":"two\nadded"},
            {"oldText":"seven\n", "newText":""}
        ]}),
    );
    assert!(done.ok, "{}", done.text);
    assert_eq!(
        done.text,
        "Saved a.rs.\n1\tone\n2\ttwo\n3\tadded\n4\tthree\n5\tfour\n6\tfive\n7\tsix\n8\teight\n"
    );
}

#[test]
fn a_long_multiline_edit_and_a_write_answer() {
    let mut desk = Desk::new();
    let written = desk.call("write", json!({"path":"a.rs", "content":"old\n"}));
    assert_eq!(written.text, "Saved a.rs.");
    let done = desk.call(
        "edit",
        json!({"path":"a.rs", "edits":[
            {"oldText":"old", "newText": "line\n".repeat(100)}
        ]}),
    );
    assert!(done.ok, "{}", done.text);
    assert!(done.text.lines().count() <= 60);
    assert!(done.text.chars().count() <= 3000);
    assert!(done.text.contains("left out"));
}

#[test]
fn a_picture_says_which_file_it_is() {
    let mut desk = Desk::new();
    let bytes = &b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x09\0\0\0\x03"[..];
    fs::write(desk.dir.path().join("chart.png"), bytes).unwrap();
    let done = desk.call("read", json!({"path": "chart.png"}));
    assert!(done.text.contains("chart.png"), "{:?}", done.text);
}

#[test]
fn a_command_in_the_words_of_another_program_is_understood() {
    let mut desk = Desk::new();
    let done = desk.call("bash", json!({"cmd": "echo hello"}));
    assert!(done.ok && done.text.contains("hello"), "{:?}", done.text);
}

#[test]
fn a_missing_argument_is_answered_with_all_that_the_tool_takes() {
    let mut desk = Desk::new();
    let done = desk.call("bash", json!({"timeout": 5}));
    assert!(!done.ok, "{:?}", done.text);
    assert!(
        done.text.contains(r#"{"command":"text"}"#),
        "{:?}",
        done.text
    );
    assert!(done.text.contains("timeout (number)"), "{:?}", done.text);
    let done = desk.call("write", json!({"path": "a.txt"}));
    assert!(!done.ok, "{:?}", done.text);
    assert!(done.text.ends_with('}'), "{:?}", done.text);
}

#[test]
fn an_argument_that_nobody_reads_is_named() {
    let mut desk = Desk::new();
    let done = desk.call(
        "bash",
        json!({"command": "echo hello", "timeoutSeconds": 5}),
    );
    assert!(done.text.contains("timeoutSeconds"), "{:?}", done.text);
}

#[test]
fn a_missing_file_says_what_is_there() {
    let mut desk = Desk::new();
    fs::write(desk.dir.path().join("Config.toml"), "a = 1\n").unwrap();
    // To the disk of a Mac both names are the same file.
    let same = desk.dir.path().join("config.toml").exists();
    let done = desk.call("read", json!({"path": "config.toml"}));
    assert!(
        done.ok == same && (same || done.text.contains("Config.toml")),
        "{:?}",
        done.text
    );
}

#[test]
fn size_of_what_is_sent_each_time() {
    let desk = Desk::new();
    let tools = super::definitions(&desk.config).to_string();
    check_sent_size(tools.len() + crate::emx::CORE.len());
    println!(
        "tools {} characters, core rules {} characters",
        tools.len(),
        crate::emx::CORE.len()
    );
}

#[test]
fn size_limit_rejects_growth_over_a_tenth() {
    assert!(std::panic::catch_unwind(|| check_sent_size(2200)).is_ok());
    let error = std::panic::catch_unwind(|| check_sent_size(2201)).unwrap_err();
    assert_eq!(
        error.downcast_ref::<String>().unwrap(),
        "Tools and opening text grew from 2000 to 2201 bytes. Reduce them."
    );
}

fn check_sent_size(size: usize) {
    const OLD: usize = 2000;
    assert!(
        size <= OLD * 11 / 10,
        "Tools and opening text grew from {OLD} to {size} bytes. Reduce them."
    );
}

#[test]
fn a_command_that_ends_with_exit_keeps_its_exit_code_and_the_shell() {
    let mut desk = Desk::new();
    desk.bash("export KEPT=yes");
    let good = desk.bash("echo all tests green; code=0; exit $code");
    assert!(
        good.ok,
        "a green check came back as a failure: {:?}",
        good.text
    );
    let bad = desk.bash("echo one test red; exit 3");
    assert!(!bad.ok && bad.text.contains("exit 3"), "{:?}", bad.text);
    assert!(desk.bash("echo $KEPT").text.contains("yes"));
}
