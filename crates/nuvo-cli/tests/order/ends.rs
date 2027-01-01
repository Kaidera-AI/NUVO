// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! An order that is stopped, killed or answered with rubbish, at stages where its own tests do
//! not look.

use super::*;

fn held() -> (Say, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (ready, reached) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    (Say::Gated(vec![], ready, gate), reached, release)
}

#[test]
fn an_empty_order_does_not_start() {
    for text in ["", " \n\t\n"] {
        let (address, seen) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
        let mut order = Order::new(&address, text, "1");
        let output = finish(order.spawn(), 3);
        let end = assert_end(&output, "not_started");
        assert_eq!(end["message"], "The order file is empty.");
        assert!(seen.try_recv().is_err());
        assert!(!order.path().join("result.txt").exists());
    }
}

#[test]
fn a_result_file_that_is_a_folder_does_not_start() {
    let (address, seen) = model(vec![Say::Text("Done.")]);
    let mut order = Order::new(&address, "Do it.", "1");
    fs::create_dir(order.path().join("result.txt")).unwrap();
    let output = finish(order.spawn(), 3);
    assert_end(&output, "not_started");
    assert!(seen.try_recv().is_err());
    assert!(order.path().join("result.txt").is_dir());
}

#[test]
fn the_time_limit_during_a_repair_names_the_red_check_and_the_limit() {
    let (ready, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (address, _) = model(vec![
        Say::Text("Done."),
        Say::Text("Done."),
        Say::Gated(
            vec![json!({"choices": [{"delta": {"content": "Fixing it now"}}]})],
            ready,
            gate,
        ),
    ]);
    let mut order = Order::new(&address, "Do it.", "0.1");
    order.command.args(["--check", "exit 3"]);
    let child = order.spawn();
    started.recv_timeout(Duration::from_secs(20)).unwrap();
    let output = finish(child, 4);
    drop(release);
    assert_checks(&output, &[Some(3)]);
    assert_end(&output, "time_limit");
    let result = order.result();
    assert!(
        result.ends_with("Check `exit 3` ended with exit 3.\nThe order reached its time limit.\n"),
        "{result}"
    );
}

#[test]
fn the_end_names_what_the_reviewer_spent_too() {
    let (address, seen) = model(vec![
        Say::Text("Done."),
        Say::Text("Done."),
        Say::Text("Looked.\nACCEPT"),
    ]);
    let mut order = Order::new(&address, "Do it.", "1");
    reviewer(&mut order, "review-model");
    let output = finish(order.spawn(), 0);
    let end = assert_end(&output, "finished");
    let used = |model: &str, calls: u64| {
        json!({"model": model, "calls": calls, "input_tokens": 10 * calls,
            "cached_input_tokens": 0, "output_tokens": 2 * calls, "cached_write_tokens": 0})
    };
    assert_eq!(
        end["spent"],
        json!([
            used("account/order-model", 2),
            used("account/review-model", 1)
        ])
    );
    assert_eq!(seen.try_iter().count(), 3);
}

#[test]
fn a_full_disk_says_why_the_order_result_was_not_written() {
    small_disk::mounted(
        "ends::a_full_disk_says_why_the_order_result_was_not_written",
        |disk| {
            let result = disk.join("result.txt");
            fs::File::create(&result).unwrap();
            small_disk::fill(disk);
            let (address, _) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
            let mut order = Order::with_result(&address, "Do it.", "1", &result);
            let output = finish(order.spawn(), 1);
            let end = assert_end(&output, "failed");
            assert_eq!(
                end["message"],
                "The result file could not be written. The disk is full. Make room, then go on."
            );
        },
    );
}

#[test]
fn a_result_file_that_cannot_be_written_ends_failed() {
    const NAME: &str = "ends::a_result_file_that_cannot_be_written_ends_failed";
    const PROJECT: &str = "NUVO_TEST_SMALL_DISK_PROJECT";
    if let Some(project) = std::env::var_os(PROJECT) {
        let output = Command::new(env!("CARGO_BIN_EXE_nuvo"))
            .args([
                "run",
                "--order",
                "order.txt",
                "--minutes",
                "1",
                "--result",
                "result.txt",
            ])
            .current_dir(&project)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("NUVO_HOME", Path::new(&project).join("nuvo-home"))
            .env("NUVO_PROVIDER_URL", std::env::var("NUVO_TEST_URL").unwrap())
            .env("NUVO_PROVIDER_KEY", KEY)
            .env("NUVO_PROVIDER_FORMAT", "chat_completions")
            .env("NUVO_MODEL", "order-model")
            .output()
            .unwrap();
        let code = output.status.code();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let said = stdout.contains(
            "\"reason\":\"failed\",\"message\":\"The result file could not be written.\"",
        );
        assert_eq!(
            code,
            Some(1),
            "said the write failed: {said}, {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(said, "{stdout}");
        return;
    }
    // A block is 1,024 bytes on Linux and 512 on a Mac. The files of the box fit, the answer does not.
    let long: &'static str = Box::leak(format!("word {}", "x".repeat(200_000)).into_boxed_str());
    let (address, _) = model(vec![Say::Text(long), Say::Text(long)]);
    let order = Order::new(&address, "Do it.", "1");
    let done = Command::new("bash")
        .args([
            "-c",
            "ulimit -f 128; trap '' XFSZ; exec \"$0\" --exact \"$1\" 2>&1",
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(NAME)
        .env(PROJECT, order.path())
        .env("NUVO_TEST_URL", &address)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&done.stdout);
    let passed = said.lines().any(|line| line.contains("1 passed"));
    assert!(
        done.status.success() && passed,
        "the child test {}: {said}",
        if passed {
            "ended badly"
        } else {
            "did not pass"
        }
    );
    let result = fs::read_to_string(order.path().join("result.txt")).unwrap_or_default();
    assert!(
        result.starts_with("word ") && result.len() < long.len(),
        "the result is {result:?}"
    );
}

#[test]
fn two_orders_do_not_write_to_the_same_result_file() {
    let (ready, reached) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let words =
        json!({"choices": [{"delta": {"content": "By the first."}, "finish_reason": "stop"}]});
    let (address, _) = model(vec![
        Say::Gated(vec![words], ready, gate),
        Say::Text("By the first."),
    ]);
    let mut order = Order::new(&address, "Do it.", "1");
    let first = order.spawn();
    reached.recv_timeout(Duration::from_secs(20)).unwrap();
    let second = finish(order.spawn(), 3);
    let end = assert_end(&second, "not_started");
    assert_eq!(
        end["message"],
        "Another program holds this result file, probably an order that is still running. Give each order its own --result."
    );
    release.send(()).unwrap();
    assert_end(&finish(first, 0), "finished");
    assert_eq!(order.result(), "By the first.");
    // The file is free again.
    let (address, _) = model(vec![Say::Text("Later."), Say::Text("Later.")]);
    order.command.env("NUVO_PROVIDER_URL", &address);
    finish(order.spawn(), 0);
    assert_eq!(order.result(), "Later.");
}

#[test]
fn a_stop_from_outside_ends_an_order_at_every_stage() {
    for stage in ["silent", "words", "check", "review"] {
        let (hold, reached, release) = held();
        let done = Say::Text("Worker's answer.");
        let (address, seen) = model(match stage {
            "silent" => vec![hold],
            "words" => vec![
                Say::Events(vec![json!({"choices": [{"delta": {
                    "content": "I start the build.",
                    "tool_calls": [{"index": 0, "id": "c1", "function": {
                        "name": "bash", "arguments": "{\"command\":\"true\"}"
                    }}],
                }}]})]),
                hold,
            ],
            "check" => vec![done, Say::Text("Worker's answer.")],
            _ => vec![done, Say::Text("Worker's answer."), hold],
        });
        let mut order = Order::new(&address, "Do the work.", "1");
        match stage {
            "silent" | "words" => {}
            "check" => {
                order.command.args(["--check", BEAT]);
            }
            _ => reviewer(&mut order, "review-model"),
        }
        let child = order.spawn();
        if stage == "check" {
            wait_for_beat(order.path());
        } else {
            reached.recv_timeout(Duration::from_secs(60)).unwrap();
        }
        // The Child is still owned by this test and has not been reaped.
        let sent = unsafe { libc::kill(child.id().try_into().unwrap(), libc::SIGTERM) };
        assert_eq!(sent, 0);
        let output = finish(child, 5);
        drop(release);
        assert_end(&output, "stopped");
        let result = order.result();
        match stage {
            "silent" => assert_eq!(result, "The order was stopped.\n"),
            // Its words alone would not tell that the work is half done.
            "words" => assert_eq!(result, "I start the build.\nThe order was stopped.\n"),
            "check" => {
                assert_checks(&output, &[None]);
                assert_no_beat(order.path());
                assert!(result.starts_with("Worker's answer.\nCheck `"), "{result}");
                let end = "` was stopped.\nThe order was stopped.\n";
                assert!(result.ends_with(end), "{result}");
            }
            _ => {
                assert_eq!(reviews(&output)[0]["ok"], false);
                let review = "Worker's answer.\nReview 1 by account/review-model: ";
                assert!(result.starts_with(review), "{result}");
                assert!(!result.contains("ACCEPT"), "{result}");
            }
        }
        assert_eq!(
            seen.try_iter().count(),
            match stage {
                "review" => 3,
                "words" | "check" => 2,
                _ => 1,
            }
        );
    }
}

#[test]
fn nothing_of_a_check_runs_on_when_nuvo_is_killed() {
    let (address, _) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
    let mut order = Order::new(&address, "Do the work.", "1");
    let command = format!("{FAR_BEAT}; {BEAT}");
    order.command.args(["--check", &command]);
    let mut child = order.spawn();
    wait_for_beat(order.path());
    child.kill().unwrap();
    child.wait().unwrap();
    assert_no_beat(order.path());
}

#[test]
fn rubbish_from_a_provider_is_a_failed_order_and_never_an_accepted_one() {
    for reviewed in [false, true] {
        let page = b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\n\r\n<html>ACCEPT\nACCEPT\n";
        let page = Say::Bytes(page.to_vec());
        let (address, _) = model(if reviewed {
            vec![Say::Text("Done."), Say::Text("Done."), page]
        } else {
            vec![page]
        });
        let mut order = Order::new(&address, "Do the work.", "1");
        if reviewed {
            reviewer(&mut order, "review-model");
        }
        let output = finish(order.spawn(), 1);
        let end = assert_end(&output, "failed");
        assert!(!end.to_string().contains("ACCEPT"), "{end}");
        let reviews = reviews(&output);
        assert_eq!(reviews.len(), usize::from(reviewed));
        assert!(reviews.iter().all(|review| review["ok"] == false));
        let result = order.result();
        let said = "The answer broke off before its end. Try again.";
        assert!(
            result.contains(said) && !result.contains("ACCEPT"),
            "{result}"
        );
        assert_eq!(result.starts_with("Done.\n"), reviewed, "{result}");
    }
}

#[test]
fn an_order_writes_nothing_to_a_full_disk_of_its_own_and_finishes() {
    small_disk::mounted(
        "ends::an_order_writes_nothing_to_a_full_disk_of_its_own_and_finishes",
        |disk| {
            let (address, seen) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
            let mut order = Order::new(&address, "Do it.", "1");
            order.command.env("NUVO_HOME", disk.join("nuvo-home"));
            let filler = small_disk::fill(disk);
            let output = finish(order.spawn(), 0);
            assert_end(&output, "finished");
            assert_eq!(order.result(), "Done.");
            assert_eq!(seen.try_iter().count(), 2);
            fs::remove_file(filler).unwrap();
        },
    );
}

#[test]
fn an_order_with_then_on_a_full_disk_of_its_own_names_the_disk() {
    small_disk::mounted(
        "ends::an_order_with_then_on_a_full_disk_of_its_own_names_the_disk",
        |disk| {
            let (address, seen) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
            let mut order = Order::new(&address, "Put the right word into answer.txt.", "1");
            order.command.env("NUVO_HOME", disk.join("nuvo-home"));
            super::over::git(order.path(), &["init", "-q"]);
            fs::write(order.path().join("answer.txt"), "start\n").unwrap();
            super::over::git(order.path(), &["add", "."]);
            second(&mut order, "--then", "review-model");
            order.command.args(["--check", "grep -qx right answer.txt"]);
            let filler = small_disk::fill(disk);
            let output = finish(order.spawn(), 3);
            let end = assert_end(&output, "not_started");
            assert!(
                end["message"].as_str().unwrap().contains("disk is full"),
                "{}",
                end["message"]
            );
            assert!(seen.try_recv().is_err());
            assert_eq!(
                fs::read_to_string(order.path().join("answer.txt")).unwrap(),
                "start\n"
            );
            fs::remove_file(filler).unwrap();
        },
    );
}
