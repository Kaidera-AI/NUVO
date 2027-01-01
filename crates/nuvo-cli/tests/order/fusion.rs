// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::*;

const LEADER: &str = "env/order-model";
const PARTNER: &str = "local/peer";
const TASK: &str =
    "Fix the wrong answer in answer.txt and run the project test to show that it is correct.";
const ANSWER: &str = "The corrected value passes the project test.";

#[test]
fn an_order_with_a_partner_looks_talks_works_and_checks() {
    order_with_partner(false);
}

#[test]
fn an_order_with_a_partner_works_and_checks_only() {
    order_with_partner(true);
}

fn order_with_partner(only_check: bool) {
    let mut script = Vec::new();
    if !only_check {
        script.extend([
            Say::Text("I inspected the project."),
            Say::Text("I inspected the project."),
            Say::Text("Use the exact value from the test."),
            Say::Text("Change answer.txt and run make test."),
        ]);
    }
    script.extend([
        Say::Call(
            "edit",
            json!({"path":"answer.txt","edits":[{"oldText":"wrong","newText":"correct"}]}),
        ),
        Say::Call("bash", json!({"command":"make test"})),
        Say::Text(ANSWER),
        Say::Call("read", json!({"path":"answer.txt"})),
        Say::Text("The value is correct.\nACCEPT"),
    ]);
    let (url, seen) = model(script);
    let home = tempfile::tempdir().unwrap();
    let mut order = Order::new(&url, TASK, "1");
    fs::write(order.path().join("answer.txt"), "wrong\n").unwrap();
    fs::write(
        order.path().join("Makefile"),
        "test:\n\t@grep -x correct answer.txt\n",
    )
    .unwrap();
    order
        .command
        .env("NUVO_HOME", home.path())
        .env("NUVO_PARTNER", PARTNER)
        .env(
            "NUVO_MODELS",
            json!([{"id":PARTNER,"format":"chat_completions"}]).to_string(),
        );
    if !only_check {
        order.command.env("NUVO_FUSION", "full");
    }
    let output = finish(order.spawn(), 0);
    let events = events(&output);
    assert_eq!(events.last().unwrap()["type"], "end");
    assert_eq!(events.last().unwrap()["reason"], "finished");
    let rows: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "step")
        .collect();
    let mut expected = Vec::new();
    if !only_check {
        expected.extend([
            ("look", LEADER, "in_progress"),
            ("look", PARTNER, "in_progress"),
            ("look", LEADER, "completed"),
            ("look", PARTNER, "completed"),
            ("talk", PARTNER, "in_progress"),
            ("talk", PARTNER, "completed"),
            ("talk", LEADER, "in_progress"),
            ("talk", LEADER, "completed"),
        ]);
    }
    expected.extend([
        ("check", PARTNER, "in_progress"),
        ("check", PARTNER, "completed"),
    ]);
    assert_eq!(rows.len(), expected.len());
    let turn = rows[0]["turn"].as_str().unwrap();
    assert!(!turn.is_empty());
    let mut open = std::collections::HashSet::new();
    for (row, (step, model, status)) in rows.into_iter().zip(expected) {
        assert_eq!(row["turn"], turn);
        assert_eq!(row["step"], step);
        assert_eq!(row["model"], model);
        assert_eq!(row["status"], status);
        assert_eq!(row["attempt"], 1);
        assert!(row.get("text").is_none());
        assert!(
            row["title"]
                .as_str()
                .unwrap()
                .to_lowercase()
                .starts_with(step)
        );
        let id = row["id"].as_str().unwrap();
        assert!(if status == "in_progress" {
            open.insert(id)
        } else {
            open.remove(id)
        });
    }
    assert!(open.is_empty());
    let request_count = if only_check { 5 } else { 9 };
    let usage: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "usage")
        .collect();
    assert_eq!(usage.len(), request_count);
    let pair = |u: &Value| (u["model"].to_string(), u["purpose"].to_string());
    let mut expected = vec![(json!(LEADER).to_string(), json!("answer").to_string()); 3];
    expected.extend(vec![
        (json!(PARTNER).to_string(), json!("check").to_string());
        2
    ]);
    if !only_check {
        for model in [LEADER, PARTNER] {
            for purpose in ["look", "talk"] {
                expected.push((json!(model).to_string(), json!(purpose).to_string()));
            }
        }
    }
    let mut reported: Vec<_> = usage.into_iter().map(pair).collect();
    reported.sort_unstable();
    expected.sort_unstable();
    assert_eq!(reported, expected);
    let requests: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(requests.len(), request_count);
    if !only_check {
        let mut looks = [
            requests[0]["model"].as_str().unwrap(),
            requests[1]["model"].as_str().unwrap(),
        ];
        looks.sort_unstable();
        assert_eq!(looks, ["order-model", "peer"]);
        assert_eq!(requests[2]["model"], "peer");
        assert_eq!(requests[3]["model"], "order-model");
    }
    let work = &requests[request_count - 5..];
    for request in &work[..3] {
        assert_eq!(request["model"], "order-model");
    }
    for request in &work[3..] {
        assert_eq!(request["model"], "peer");
        assert!(!request["messages"].to_string().contains(ANSWER));
    }
    let read = work[4]["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(read["role"], "tool");
    assert!(read["content"].as_str().unwrap().contains("correct"));
    assert_eq!(
        fs::read_to_string(order.path().join("answer.txt")).unwrap(),
        "correct\n"
    );
    assert_eq!(order.result(), ANSWER);
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "text")
            .collect::<Vec<_>>(),
        [&json!({"type":"text","text":ANSWER})]
    );
}

/// Nobody is asked any more: not for the repair that the check would want, and no reviewer.
/// Whoever ordered the work finds the mark of the stop in the last line and reads the provider's
/// words at the head of the result.
#[test]
fn an_order_ends_when_a_filter_stops_its_partner() {
    for only_check in [true, false] {
        for reviewer in [None, Some(PARTNER), Some("local/judge")] {
            order_whose_partner_is_stopped(only_check, reviewer);
        }
    }
}

fn order_whose_partner_is_stopped(only_check: bool, reviewer: Option<&str>) {
    let error = json!({"error":{"code":"content_filter","message":"Filter fixture"}});
    let page = "I inspected the project.";
    let mut script = Vec::new();
    if !only_check {
        script.extend([Say::Text(page), Say::Text(page)]);
    } else {
        script.extend([
            Say::Call(
                "edit",
                json!({"path":"answer.txt","edits":[{"oldText":"wrong","newText":"half"}]}),
            ),
            Say::Text("A first change."),
        ]);
    }
    script.extend([
        Say::Error(400, error),
        Say::Text("Nobody asks for this.\nACCEPT"),
    ]);
    let (url, seen) = model(script);
    let home = tempfile::tempdir().unwrap();
    let mut order = Order::new(&url, TASK, "1");
    fs::write(order.path().join("answer.txt"), "wrong\n").unwrap();
    order
        .command
        .args(["--check", "grep -x correct answer.txt"])
        .env("NUVO_HOME", home.path())
        .env("NUVO_PARTNER", PARTNER)
        .env(
            "NUVO_MODELS",
            json!([
                {"id":PARTNER,"format":"chat_completions"},
                {"id":"local/judge","format":"chat_completions"},
            ])
            .to_string(),
        );
    if !only_check {
        order.command.env("NUVO_FUSION", "full");
    }
    if let Some(reviewer) = reviewer {
        order.command.args(["--reviewer", reviewer]);
    }
    let output = finish(order.spawn(), 1);
    let end = assert_end(&output, "failed");
    let why = "The order ended because the provider stopped the partner, or the partner refused. NUVO asked no other model.";
    assert_eq!(end["message"], why, "{end}");
    assert_eq!(end["safetyStop"], true, "{end}");
    let stop = json!({"model": PARTNER, "providerEvent": "HTTP 400",
        "providerCode": "content_filter", "providerWords": "Filter fixture", "safetyStop": true});
    assert_eq!(end["partnerStopped"], stop, "{end}");
    assert!(events(&output).iter().all(|event| event["type"] != "check"));
    let head = "NUVO: local/peer was stopped by a filter of its provider, so this message ends here. This can be a false alarm. No model sees this message again. The provider says: “Filter fixture” (HTTP 400, content_filter)\n\n";
    // A page for the partner is no result.
    let answer = if only_check { "A first change.\n" } else { "" };
    assert_eq!(order.result(), format!("{head}{answer}{why}\n"));
    let asked = seen.try_iter().map(|(_, body)| body["model"].clone());
    let mut asked: Vec<_> = asked
        .map(|model| model.as_str().unwrap().to_owned())
        .collect();
    if only_check {
        assert_eq!(asked, ["order-model", "order-model", "peer"]);
    } else {
        // Both look at the same time, then the partner compares.
        asked[..2].sort_unstable();
        assert_eq!(asked, ["order-model", "peer", "peer"]);
    }
    let file = fs::read_to_string(order.path().join("answer.txt")).unwrap();
    assert_eq!(file, if only_check { "half\n" } else { "wrong\n" });
}
