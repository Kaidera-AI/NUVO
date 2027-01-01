// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Another model starts an order over when the check stays red.

use std::io::{BufRead, BufReader};

use super::*;

const TASK: &str = "Put the right word into answer.txt.";
const CHECK: &str = "grep -qx right answer.txt";

/// A project in Git, with NUVO's own folder outside it.
fn over(address: &str, minutes: &str) -> (Order, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let mut order = Order::new(address, TASK, minutes);
    fs::write(order.path().join("answer.txt"), "start\n").unwrap();
    fs::write(order.path().join(".gitignore"), "built\nresult.txt\n").unwrap();
    git(order.path(), &["init", "-q"]);
    git(order.path(), &["add", "."]);
    second(&mut order, "--then", "review-model");
    let models = json!([
        {"id":"account/order-model", "format":"chat_completions"},
        {"id":"account/review-model", "format":"chat_completions", "efforts":["high", "low"]},
        {"id":"account/plan-model", "format":"chat_completions"}
    ]);
    order
        .command
        .env("NUVO_MODELS", models.to_string())
        .args(["--check", CHECK])
        .env("NUVO_HOME", home.path());
    (order, home)
}

pub(super) fn git(folder: &Path, words: &[&str]) {
    let done = Command::new("git")
        .args(words)
        .current_dir(folder)
        .status()
        .unwrap();
    assert!(done.success());
}

fn write(path: &str, content: &str) -> Say {
    Say::Call("write", json!({"path":path,"content":content}))
}

/// The first model writes a wrong word and one file more, and the check is red three times.
fn red() -> Vec<Say> {
    vec![
        write("answer.txt", "wrong\n"),
        write("more.txt", "more\n"),
        Say::Text("The first model is done with the whole order."),
        Say::Text("I see no fault."),
        Say::Text("I still see none."),
    ]
}

fn read(order: &Order, name: &str) -> Option<String> {
    fs::read_to_string(order.path().join(name)).ok()
}

fn only(output: &Output, kind: &str) -> Vec<Value> {
    let mut all = events(output);
    all.retain(|event| event["type"] == kind);
    all
}

/// No copy of the project stays in NUVO's folder.
fn no_copies(home: &Path) {
    for entry in fs::read_dir(home).unwrap() {
        let copies = entry.unwrap().path().join("message");
        assert!(!copies.exists(), "{}", copies.display());
    }
}

#[test]
fn order_then_keeps_the_same_read_only_private_file() {
    let mut script = red();
    script.extend([
        Say::Call("bash", json!({"command":"cat .env"})),
        Say::Call("read", json!({"path":".env.other"})),
        write("answer.txt", "right\n"),
        Say::Text("The word is right."),
    ]);
    let (address, _) = model(script);
    let (mut order, _home) = over(&address, "1");
    fs::write(order.path().join(".env"), "brindlewort").unwrap();
    fs::write(order.path().join(".env.other"), "quillfern").unwrap();
    order.command.args(["--may-read", ".env"]);
    let output = finish(order.spawn(), 0);
    let results = tool_results(&output);
    assert!(
        results
            .iter()
            .any(|result| result["result"].as_str().unwrap().contains("brindlewort"))
    );
    assert!(results.iter().any(|result| result["refused"] == true));
    assert!(
        results
            .iter()
            .all(|result| !result["result"].as_str().unwrap().contains("quillfern"))
    );
}

/// A copy of a private file stood there when the order began. Neither model can read it.
#[test]
fn the_model_that_starts_over_gets_no_copy_of_a_private_file() {
    let mut script = red();
    script.extend([
        Say::Call("bash", json!({"command":"cat settings; echo looked"})),
        Say::Call("read", json!({"path":"settings"})),
        write("answer.txt", "right\n"),
        Say::Text("The word is right."),
    ]);
    let (address, _) = model(script);
    let (mut order, _home) = over(&address, "1");
    fs::write(order.path().join(".env"), "brindlewort").unwrap();
    fs::copy(order.path().join(".env"), order.path().join("settings")).unwrap();
    let results = tool_results(&finish(order.spawn(), 0));
    assert!(results[2]["result"].to_string().contains("looked"));
    assert_eq!(results[3]["refused"], true);
    for result in results {
        assert!(!result.to_string().contains("brindlewort"), "{result}");
    }
}

#[test]
fn no_model_starts_over_beside_a_private_link_to_a_folder_elsewhere() {
    let (address, seen) = model(vec![]);
    let (mut order, home) = over(&address, "1");
    symlink(home.path(), order.path().join(".ssh")).unwrap();
    let output = finish(order.spawn(), 3);
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    let why = "to no other model because .ssh leads to a folder outside";
    assert!(said.contains(why), "{said}");
    assert!(seen.try_recv().is_err());
}

#[test]
fn another_model_starts_over_from_the_same_files_after_a_red_check() {
    let mut script = red();
    script.extend([
        write("answer.txt", "right\n"),
        Say::Text("The word is right."),
    ]);
    let (address, seen) = model(script);
    let (mut order, home) = over(&address, "1");
    fs::write(order.path().join("built"), "built before\n").unwrap();
    let output = finish(order.spawn(), 0);
    let end = assert_end(&output, "finished");
    assert_eq!(end["model"], "account/review-model");
    assert_eq!(
        only(&output, "start_over"),
        [json!({"type":"start_over","ok":true,
            "model":"account/review-model","after":"account/order-model","effort":"high",
            "why":"The check failed 3 times."})]
    );
    // The last line names both models and what each has used.
    let used = |model: &str, calls: u64| {
        json!({"model": model, "calls": calls, "input_tokens": 10 * calls,
            "cached_input_tokens": 0, "output_tokens": 2 * calls, "cached_write_tokens": 0})
    };
    assert_eq!(
        end["spent"],
        json!([
            used("account/order-model", 5),
            used("account/review-model", 2)
        ])
    );
    let tries: Vec<_> = only(&output, "check")
        .iter()
        .map(|check| (check["try"].as_u64(), check["ok"].as_bool()))
        .collect();
    let tried = |number, ok| (Some(number), Some(ok));
    assert_eq!(
        tries,
        [
            tried(1, false),
            tried(2, false),
            tried(3, false),
            tried(1, true)
        ]
    );
    let models: Vec<_> = only(&output, "usage")
        .iter()
        .map(|line| line["model"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        models[..5]
            .iter()
            .all(|model| model.ends_with("order-model")),
        "{models:?}"
    );
    assert!(
        models[5..]
            .iter()
            .all(|model| model.ends_with("review-model")),
        "{models:?}"
    );

    assert_eq!(read(&order, "answer.txt").as_deref(), Some("right\n"));
    assert_eq!(read(&order, "more.txt"), None);
    assert_eq!(read(&order, "built").as_deref(), Some("built before\n"));
    assert_eq!(
        order.result(),
        format!(
            "The word is right.\nThis is the work of account/review-model. account/order-model did not pass the check, so its files were put back first.\nCheck `{CHECK}` ended with exit 0.\n"
        )
    );
    // It gets the order as the first one got it, and hears nothing of the first try.
    let requests: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(requests.len(), 7);
    assert_eq!(requests[5]["model"], "review-model");
    // It thinks as hard as its own entry says, not as the first model does.
    assert_ne!(requests[0]["reasoning_effort"], "high");
    assert_eq!(requests[5]["reasoning_effort"], "high");
    let first = requests[0]["messages"].to_string();
    assert_eq!(
        requests[5]["messages"].to_string(),
        first.replace("order-model", "review-model")
    );
    no_copies(home.path());
}

#[test]
fn the_first_models_files_come_back_when_the_second_does_not_pass_either() {
    let mut script = red();
    script.extend([
        write("answer.txt", "also wrong\n"),
        write("other.txt", "other\n"),
        Say::Text("The second model is done."),
        Say::Text("No fault here."),
        Say::Text("None at all."),
    ]);
    let (address, seen) = model(script);
    let (mut order, home) = over(&address, "1");
    let output = finish(order.spawn(), 6);
    let end = assert_end(&output, "check_failed");
    assert_eq!(end["model"], "account/order-model");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("wrong\n"));
    assert_eq!(read(&order, "more.txt").as_deref(), Some("more\n"));
    assert_eq!(read(&order, "other.txt"), None);
    let result = order.result();
    assert!(
        result.starts_with("The first model is done with the whole order."),
        "{result}"
    );
    assert!(!result.contains("The second model is done."), "{result}");
    assert!(result.contains("\naccount/review-model started the order over, and its work did not pass the check either. The project is as account/order-model left it.\n"), "{result}");
    assert_eq!(seen.try_iter().count(), 10);
    no_copies(home.path());
}

#[test]
fn a_question_of_the_second_model_names_who_asks() {
    let mut script = red();
    script.extend([
        write("answer.txt", "also wrong\n"),
        Say::Text("QUESTION FOR THE LEAD: which word is right?"),
    ]);
    let (address, _) = model(script);
    let (mut order, home) = over(&address, "1");
    let output = finish(order.spawn(), 6);
    let end = assert_end(&output, "question");
    assert_eq!(end["model"], "account/order-model");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("wrong\n"));
    let result = order.result();
    assert!(
        result.starts_with("QUESTION FOR THE LEAD: which word is right?\naccount/review-model started the order over. This question is from account/review-model. The project is as account/order-model left it.\n"),
        "{result}"
    );
    no_copies(home.path());
}

/// Its work passes, so it stays, and the question stands beside it.
#[test]
fn a_question_of_the_second_model_does_not_undo_work_that_passes() {
    let mut script = red();
    script.extend([
        write("answer.txt", "right\n"),
        Say::Text("QUESTION FOR THE LEAD: is this enough?"),
    ]);
    let (address, _) = model(script);
    let (mut order, home) = over(&address, "1");
    let output = finish(order.spawn(), 6);
    let end = assert_end(&output, "question");
    assert_eq!(end["model"], "account/review-model");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("right\n"));
    let result = order.result();
    assert!(
        result.starts_with(
            "QUESTION FOR THE LEAD: is this enough?\nThis is the work of account/review-model."
        ),
        "{result}"
    );
    no_copies(home.path());
}

#[test]
fn a_provider_that_stops_an_answer_ends_the_order_with_no_other_model() {
    let filtered = || {
        Say::Events(vec![
            json!({"choices":[{"delta":{"content":"No."},"finish_reason":"content_filter"}]}),
        ])
    };
    // Of the first model there is no other one.
    let (address, seen) = model(vec![write("answer.txt", "wrong\n"), filtered()]);
    let (mut order, home) = over(&address, "1");
    let output = finish(order.spawn(), 1);
    let end = assert_end(&output, "failed");
    assert_eq!(end["model"], "account/order-model");
    assert!(only(&output, "start_over").is_empty());
    assert_eq!(seen.try_iter().count(), 2);
    no_copies(home.path());

    // Of the second one the order ends as well, and the first result is there.
    let mut script = red();
    script.extend([write("answer.txt", "half"), filtered()]);
    let (address, seen) = model(script);
    let (mut order, _home) = over(&address, "1");
    let output = finish(order.spawn(), 1);
    assert_end(&output, "failed");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("wrong\n"));
    assert_eq!(seen.try_iter().count(), 7);
}

/// Not only the worker: a filter that stops a helper of the order keeps the second model out too.
#[test]
fn a_helper_that_a_provider_stops_ends_the_order_with_no_other_model() {
    let filtered = || {
        Say::Error(
            400,
            json!({"error":{"code":"content_filter","message":"Filter fixture"}}),
        )
    };
    let done = || {
        [
            write("answer.txt", "right\n"),
            Say::Text("The word is right."),
        ]
    };
    let red_again = || {
        [
            write("answer.txt", "wrong\n"),
            Say::Text("a"),
            Say::Text("b"),
            Say::Text("c"),
        ]
    };
    let repair = Say::Text("answer.txt:1 needs a word more.\nREPAIR");
    let cases = [
        ("--planner", vec![filtered()], 1),
        (
            "--reviewer",
            done().into_iter().chain([filtered()]).collect(),
            3,
        ),
        // The second review comes after a repair.
        (
            "--reviewer",
            done()
                .into_iter()
                .chain([repair, Say::Text("It is right as it is."), filtered()])
                .collect(),
            5,
        ),
    ];
    for (helper, script, requests) in cases {
        let more = red_again();
        let script: Vec<_> = script.into_iter().chain(more).collect();
        let (address, seen) = model(script);
        let (mut order, home) = over(&address, "1");
        order.command.args([helper, "plan-model"]);
        let output = finish(order.spawn(), 1);
        let end = assert_end(&output, "failed");
        assert_eq!(
            (&end["safetyStop"], &end["providerWords"]),
            (&json!(true), &json!("Filter fixture")),
            "{helper} {end}"
        );
        assert!(only(&output, "start_over").is_empty(), "{helper}");
        assert_eq!(seen.try_iter().count(), requests, "{helper}");
        no_copies(home.path());
    }
}

/// Whoever ordered the work counts each call and stops the order when the sum is used up. The
/// second model gets no sum of its own: what the first one used is told before it begins.
#[test]
fn the_second_model_works_inside_the_same_sum() {
    let (release, gate) = mpsc::channel();
    let mut script = red();
    script.extend([
        write("answer.txt", "half"),
        Say::GatedText("Never read.", gate),
    ]);
    let (address, _seen) = model(script);
    let (mut order, home) = over(&address, "1");
    let mut child = order.spawn();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    // 72 tokens: five calls of the first model and one of the second.
    let mut sum = 0;
    while sum < 72 {
        let line: Value = serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap();
        if line["type"] == "usage" {
            let count = |name: &str| line["usage"][name].as_u64().unwrap();
            sum += count("input_tokens") + count("output_tokens");
        }
    }
    let id = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    rustix::process::kill_process(id, rustix::process::Signal::TERM).unwrap();
    let last = lines.map(|line| line.unwrap()).last().unwrap();
    let end: Value = serde_json::from_str(&last).unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(5));
    drop(release);
    assert_eq!(end["reason"], "stopped", "{end}");
    let calls = |at: usize| {
        (
            end["spent"][at]["model"].clone(),
            end["spent"][at]["calls"].clone(),
        )
    };
    assert_eq!(calls(0), (json!("account/order-model"), json!(5)), "{end}");
    assert_eq!(calls(1), (json!("account/review-model"), json!(1)), "{end}");
    // The first result is there, not the half work of the second.
    assert_eq!(end["model"], "account/order-model");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("wrong\n"));
    no_copies(home.path());
}

#[test]
fn a_file_that_somebody_else_changed_keeps_the_second_model_out() {
    let (release, gate) = mpsc::channel();
    let mut script = red();
    script[4] = Say::GatedText("I still see none.", gate);
    let (address, seen) = model(script);
    let (mut order, home) = over(&address, "1");
    let child = order.spawn();
    for _ in 0..5 {
        seen.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    fs::write(order.path().join("answer.txt"), "the person's\n").unwrap();
    release.send(()).unwrap();
    let output = finish(child, 6);
    assert_end(&output, "check_failed");
    assert_eq!(only(&output, "start_over")[0]["ok"], false);
    assert_eq!(
        read(&order, "answer.txt").as_deref(),
        Some("the person's\n")
    );
    assert_eq!(read(&order, "more.txt").as_deref(), Some("more\n"));
    let result = order.result();
    assert!(
        result.contains("account/review-model did not start over: "),
        "{result}"
    );
    assert_eq!(seen.try_iter().count(), 0);
    no_copies(home.path());
}

#[test]
fn a_second_model_out_of_time_leaves_the_first_result() {
    let mut script = red();
    script.extend([write("answer.txt", "half"), Say::Hang]);
    let (address, _seen) = model(script);
    let (mut order, home) = over(&address, "0.08");
    let output = finish(order.spawn(), 4);
    assert_end(&output, "time_limit");
    assert_eq!(only(&output, "start_over").len(), 1);
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("wrong\n"));
    let result = order.result();
    assert!(result.ends_with("The order reached its time limit.\n"));
    let who = "account/review-model started the order over, and did not come as far as the check. The project is as account/order-model left it.";
    assert!(result.contains(who), "{result}");
    no_copies(home.path());
}

/// Its work passed. That a repair for the reviewer is not finished does not bring the red one back.
#[test]
fn a_second_model_that_passed_keeps_its_work_when_a_later_repair_is_stopped() {
    let mut script = red();
    script.extend([
        write("answer.txt", "right\n"),
        Say::Text("The word is right."),
        Say::Text("more.txt is missing.\nREPAIR"),
        write("more.txt", "half\n"),
        Say::Hang,
    ]);
    let (address, _seen) = model(script);
    let (mut order, home) = over(&address, "0.2");
    order.command.args(["--reviewer", "plan-model"]);
    let output = finish_in(order.spawn(), 4, Duration::from_secs(30));
    let end = assert_end(&output, "time_limit");
    assert_eq!(end["model"], "account/review-model");
    assert_eq!(read(&order, "answer.txt").as_deref(), Some("right\n"));
    let result = order.result();
    assert!(
        result.contains("This is the work of account/review-model."),
        "{result}"
    );
    assert!(
        result.ends_with("The order reached its time limit.\n"),
        "{result}"
    );
    no_copies(home.path());
}

#[test]
fn a_piped_account_keeps_the_copies_in_nuvos_folder_and_removes_them() {
    let mut script = red();
    script.extend([
        write("answer.txt", "right\n"),
        Say::Text("The word is right."),
    ]);
    let (address, _seen) = model(script);
    let (mut order, home) = over("invalid legacy provider", "1");
    order
        .command
        .args(["--account", "-"])
        .env("NUVO_MODELS", "invalid")
        .stdin(Stdio::piped());
    let mut input = account(&address, KEY);
    input["account"]["models"][0] =
        json!({"id": "review-model", "format": "openai-chat-completions"});
    let mut child = order.spawn();
    write!(child.stdin.take().unwrap(), "{input}").unwrap();
    let output = finish(child, 0);
    assert_eq!(
        assert_end(&output, "finished")["model"],
        "entry-1/review-model"
    );
    assert!(fs::read_dir(home.path()).unwrap().next().is_some());
    no_copies(home.path());
}

#[test]
fn a_check_that_cannot_run_never_starts_the_second_model() {
    let (address, seen) = model(vec![Say::Text("Done."), Say::Text("Done.")]);
    let mut order = Order::new(&address, TASK, "1");
    let home = tempfile::tempdir().unwrap();
    order.command.env("NUVO_HOME", home.path());
    git(order.path(), &["init", "-q"]);
    fs::write(order.path().join("answer.txt"), "start\n").unwrap();
    git(order.path(), &["add", "."]);
    second(&mut order, "--then", "review-model");
    order.command.args(["--check", &format!("echo {KEY}")]);
    let output = finish(order.spawn(), 6);
    assert_end(&output, "check_failed");
    assert_checks(&output, &[None]);
    assert!(only(&output, "start_over").is_empty());
    assert_eq!(seen.try_iter().count(), 2);
    assert!(
        order.result().contains("could not run"),
        "{}",
        order.result()
    );
}

#[test]
fn a_second_model_that_cannot_start_over_is_told_before_the_work() {
    let refused = |change: &dyn Fn(&mut Order), why: &str| {
        let (address, seen) = model(vec![]);
        let (mut order, _home) = over(&address, "1");
        change(&mut order);
        let output = finish(order.spawn(), 3);
        let end = assert_end(&output, "not_started");
        assert!(end["message"].as_str().unwrap().contains(why), "{end}");
        assert!(seen.try_recv().is_err());
    };
    refused(
        &|order| fs::remove_dir_all(order.path().join(".git")).unwrap(),
        "--then cannot be used here. This folder is not in a Git working copy.",
    );
    refused(
        &|order| {
            order.command.args(["--reviewer", "review-model"]);
        },
        "The reviewer must be another model than the one of --then.",
    );
    refused(
        &|order| {
            order.command.env("NUVO_PARTNER", "account/plan-model");
        },
        "Choose --then or a Fusion partner, not both.",
    );
    for (model_name, check, why) in [
        ("order-model", true, "The second must be another model."),
        (
            "unknown",
            true,
            "The second model is not configured for this account.",
        ),
        ("review-model", false, "--then needs a check (--check)."),
    ] {
        let (address, seen) = model(vec![]);
        let mut order = Order::new(&address, TASK, "1");
        second(&mut order, "--then", model_name);
        if check {
            order.command.args(["--check", CHECK]);
        }
        let output = finish(order.spawn(), 3);
        assert_eq!(assert_end(&output, "not_started")["message"], why);
        assert!(seen.try_recv().is_err());
    }
}
