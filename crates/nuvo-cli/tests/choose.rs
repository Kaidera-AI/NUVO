// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! `nuvo choose`: which connected model does a job of Cortex. One JSON in, one JSON out.

#![allow(
    clippy::disallowed_methods,
    reason = "integration tests start fixture programs"
)]

use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

fn choose(input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .arg("choose")
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // A refused input may be answered before it is read to its end.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn answer(input: &Value) -> Value {
    let out = choose(&input.to_string());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn table() -> Value {
    json!({"version": 1, "day": "2026-01-01", "test": "invented", "jobs": {
        "embedding": {"scale": 100, "margin": 3, "unit": "1M tokens", "models": [
            {"model": "alpha-embed", "also": ["alpha.embed:1", "alpha-vector"], "price": 0.3, "size": 2048, "quality": 90.5},
            {"model": "alpha-embed", "also": ["alpha.embed:1", "alpha-vector"], "price": 0.3, "size": 768, "quality": 89.5},
            {"model": "beta-embed", "price": 0.1, "size": 512, "quality": 80.0}
        ]},
        "enrichment": {"scale": 10, "margin": 0.5, "unit": "1,000 records", "models": [
            {"model": "alpha-large", "price": 6.0, "effort": "low", "quality": 9.0},
            {"model": "beta-small", "also": ["beta.small"], "price": 2.0, "effort": "none", "quality": 8.75},
            {"model": "gamma-small", "price": 1.0, "effort": "low", "quality": 7.0},
            {"model": "delta-failed", "price": 0.5, "effort": "low", "failed": "Only 10 % of its answers had the right form."}
        ]},
        "reranking": {"scale": 100, "margin": 3, "unit": "1,000 questions", "models": [
            {"model": "alpha-rank", "price": 4.0, "quality": 95.0},
            {"model": "beta-rank", "also": ["beta.rank"], "price": 2.0, "quality": 94.0}
        ]}
    }})
}

fn job(job: &str, ids: &[&str]) -> Value {
    let models: Vec<_> = ids
        .iter()
        .map(|id| json!({"providerId": "p1", "id": id}))
        .collect();
    json!({"version": 1, "job": job, "models": models, "table": table()})
}

#[test]
fn embedding_takes_the_better_model_in_its_smaller_size() {
    let mut ask = job("embedding", &["beta-embed"]);
    ask["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"providerId": "p2", "id": "my-embedder", "name": "alpha-embed"}));
    ask["current"] = json!({"providerId": "p1", "id": "beta-embed", "size": 512});
    let got = answer(&ask);
    assert_eq!(got["version"], 1);
    assert_eq!(got["job"], "embedding");
    assert_eq!(got["state"], "chosen");
    assert_eq!(
        got["choice"],
        json!({"providerId": "p2", "id": "my-embedder", "size": 768})
    );
    assert_eq!(
        got["why"],
        "The smaller size of your best measured model; it loses 1.00 of 100 points."
    );
    assert_eq!(got["rebuild"], true);
    // Models keep their order and show the numbers of the setting that would be used.
    assert_eq!(got["models"][0]["id"], "beta-embed");
    assert_eq!(got["models"][0]["state"], "measured");
    assert_eq!(
        got["models"][1],
        json!({"providerId": "p2", "id": "my-embedder", "state": "measured", "quality": 89.5, "price": 0.3})
    );
    assert_eq!(got["measured"]["qualityUnit"], "points of 100");
    assert_eq!(got["measured"]["priceUnit"], "US$ per 1M tokens");
    assert_eq!(got["measured"]["day"], "2026-01-01");
    assert!(got["measured"]["priceFrom"].is_string());
}

#[test]
fn rebuild_only_when_the_model_or_the_size_changes() {
    let mut ask = job("embedding", &["alpha-embed"]);
    assert_eq!(answer(&ask)["rebuild"], false);
    ask["current"] = json!({"providerId": "p1", "id": "alpha-embed", "size": 768});
    assert_eq!(answer(&ask)["rebuild"], false);
    ask["current"]["size"] = json!(2048);
    assert_eq!(answer(&ask)["rebuild"], true);
    // The same model at another account makes the same numbers.
    ask["current"] = json!({"providerId": "gone", "id": "alpha-vector", "size": 768});
    assert_eq!(answer(&ask)["rebuild"], false);
    // A deployment whose own name says nothing: its model name is sent along.
    ask["current"] =
        json!({"providerId": "gone", "id": "old-one", "name": "alpha-embed", "size": 768});
    assert_eq!(answer(&ask)["rebuild"], false);
    // Only embedding knows a rebuild.
    let mut ask = job("enrichment", &["beta-small"]);
    ask["current"] = json!({"providerId": "p1", "id": "alpha-large"});
    assert!(answer(&ask).get("rebuild").is_none());
}

#[test]
fn help_says_to_close_the_input() {
    let out = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["choose", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let said = String::from_utf8(out.stdout).unwrap();
    assert!(
        said.contains("Close the input after the request."),
        "{said}"
    );
}

#[test]
fn times_as_much_only_from_one_point_seven_five_up() {
    let mut ask = job("enrichment", &["alpha-large", "beta-small"]);
    // Prices 3 and 2: one and a half times is not twice as much.
    ask["table"]["jobs"]["enrichment"]["models"][0]["price"] = json!(3);
    assert_eq!(
        answer(&ask)["why"],
        "Loses 0.25 of 10 points against alpha-large, which costs more."
    );
    ask["table"]["jobs"]["enrichment"]["models"][0]["price"] = json!(3.5);
    assert_eq!(
        answer(&ask)["why"],
        "Loses 0.25 of 10 points against alpha-large, which costs about 2 times as much."
    );
}

#[test]
fn a_cheap_model_wins_inside_the_margin_and_the_reason_says_what_it_loses() {
    let got = answer(&job("enrichment", &["alpha-large", "beta-small"]));
    assert_eq!(
        got["choice"],
        json!({"providerId": "p1", "id": "beta-small", "effort": "none"})
    );
    assert_eq!(
        got["why"],
        "Loses 0.25 of 10 points against alpha-large, which costs about 3 times as much."
    );
    let got = answer(&job("reranking", &["alpha-rank", "beta-rank"]));
    assert_eq!(
        got["choice"],
        json!({"providerId": "p1", "id": "beta-rank"})
    );
    assert_eq!(
        got["why"],
        "Loses 1.00 of 100 points against alpha-rank, which costs about 2 times as much."
    );
}

#[test]
fn the_margin_counts_from_the_best_connected_model() {
    let got = answer(&job("enrichment", &["alpha-large"]));
    assert_eq!(
        got["choice"],
        json!({"providerId": "p1", "id": "alpha-large", "effort": "low"})
    );
    assert_eq!(got["why"], "Your only measured model for this job.");
    // Outside the margin against beta-small, but the best one here.
    let got = answer(&job("enrichment", &["gamma-small"]));
    assert_eq!(got["choice"]["id"], "gamma-small");
    let got = answer(&job("enrichment", &["gamma-small", "beta-small"]));
    assert_eq!(got["choice"]["id"], "beta-small");
    assert_eq!(got["why"], "The best of your 2 measured models.");
}

#[test]
fn a_model_that_failed_the_test_is_never_chosen() {
    let got = answer(&job("enrichment", &["delta-failed", "beta-small"]));
    assert_eq!(got["choice"]["id"], "beta-small");
    assert_eq!(got["why"], "Your only measured model for this job.");
    assert_eq!(got["models"][0]["state"], "failed");
    assert!(
        got["models"][0]["why"]
            .as_str()
            .unwrap()
            .starts_with("Only 10 % ")
    );
    let got = answer(&job("enrichment", &["delta-failed"]));
    assert_eq!(got["state"], "not_measured");
    assert!(got.get("choice").is_none());
}

#[test]
fn names_are_exact_or_listed_or_end_in_a_date() {
    for id in ["alpha-vector", "alpha.embed:1", "Alpha-Embed"] {
        assert_eq!(answer(&job("embedding", &[id]))["choice"]["id"], id);
    }
    for id in ["beta-small-2026-09-22", "beta.small"] {
        assert_eq!(answer(&job("enrichment", &[id]))["choice"]["id"], id);
    }
    for id in [
        "beta-small-preview",
        "beta-smal",
        "beta-small-2026",
        "small",
        "",
    ] {
        let got = answer(&job("enrichment", &[id]));
        assert_eq!(got["state"], "not_measured", "{id}");
        assert_eq!(
            got["models"][0],
            json!({"providerId": "p1", "id": id, "state": "not_measured"})
        );
        assert_eq!(
            got["why"],
            "None of your connected models is measured for this job. Pick one by hand."
        );
        assert!(got.get("choice").is_none() && got.get("rebuild").is_none());
    }
    // The name counts, not the name of the deployment.
    let mut ask = job("enrichment", &[]);
    ask["models"] = json!([{"providerId": "p1", "id": "beta-small", "name": "something-else"}]);
    assert_eq!(answer(&ask)["state"], "not_measured");
}

#[test]
fn the_same_model_at_two_accounts_goes_to_the_first() {
    let mut ask = job("reranking", &["beta-rank"]);
    ask["models"]
        .as_array_mut()
        .unwrap()
        .push(json!({"providerId": "p2", "id": "beta.rank"}));
    let got = answer(&ask);
    assert_eq!(got["choice"]["providerId"], "p1");
    assert_eq!(got["why"], "Your only measured model for this job.");
    assert_eq!(got["models"].as_array().unwrap().len(), 2);
    let got = answer(&job("embedding", &[]));
    assert_eq!(got["state"], "not_measured");
}

#[test]
fn a_wrong_question_gets_one_sentence_and_exit_2() {
    let mut other_version = job("embedding", &["alpha-embed"]);
    other_version["version"] = json!(2);
    let long = format!(
        "{{\"version\":1,\"job\":\"embedding\",\"models\":[],\"x\":\"{}\"}}",
        "x".repeat(2 << 20)
    );
    for input in [
        "",
        "[]",
        "{",
        &job("chat", &["beta-small"]).to_string(),
        &other_version.to_string(),
        &long,
    ] {
        let out = choose(input);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(
            said.ends_with(".\n") && said.lines().count() == 1,
            "{said:?}"
        );
    }
    let out = Command::new(env!("CARGO_BIN_EXE_nuvo"))
        .args(["choose", "extra"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "nuvo choose does not know the word after choose.\nUsage: nuvo choose\n"
    );
}

#[test]
fn choose_takes_the_table_it_is_given() {
    let mut ask = job("enrichment", &["alpha-large", "beta-small"]);
    assert_eq!(answer(&ask)["choice"]["id"], "beta-small");
    ask["table"]["jobs"]["enrichment"]["models"][1]["price"] = json!(8.0);
    assert_eq!(answer(&ask)["choice"]["id"], "alpha-large");
}

#[test]
fn choose_without_a_table_says_so() {
    let mut ask = job("embedding", &["alpha-embed"]);
    ask.as_object_mut().unwrap().remove("table");
    let out = choose(&ask.to_string());
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_eq!(
        out.stderr,
        b"The question brings no measured numbers. Put them into the field `table`.\n"
    );

    for bad_table in [
        json!(null),
        json!("not a table"),
        json!([]),
        json!({}),
        json!({"version": 2, "day": "2026-01-01", "jobs": table()["jobs"]}),
        json!({"version": 1, "day": "2026-01-01", "jobs": {}}),
        json!({"version": 1, "day": "2026-01-01", "jobs": {"embedding": {"scale": 100, "margin": 3, "unit": "items", "models": "bad"}}}),
    ] {
        ask["table"] = bad_table;
        let out = choose(&ask.to_string());
        assert_eq!(out.status.code(), Some(2), "{}", ask["table"]);
        assert!(out.stdout.is_empty());
        let said = String::from_utf8(out.stderr).unwrap();
        assert!(
            said.ends_with(".\n") && said.lines().count() == 1,
            "{said:?}"
        );
        assert_eq!(said.matches('.').count(), 1, "{said:?}");
    }
}

#[test]
fn chosen_models_show_the_globally_chosen_row() {
    let mut ask = job("enrichment", &["alpha-large", "beta-small"]);
    ask["table"]["jobs"]["enrichment"]["models"] = json!([
        {"model": "alpha-large", "price": 8, "quality": 9.5},
        {"model": "beta-small", "price": 1, "quality": 8.9, "effort": "none"},
        {"model": "beta-small", "price": 2, "quality": 9.1, "effort": "low"}
    ]);
    let got = answer(&ask);
    assert_eq!(got["choice"]["effort"], "low");
    assert_eq!(got["models"][1]["price"], 2.0);
    assert_eq!(got["models"][1]["quality"], 9.1);
}

#[test]
fn bad_table_numbers_and_rows_are_refused() {
    let original = job("enrichment", &["beta-small"]);
    let mut cases = Vec::new();
    for (field, value) in [
        ("scale", json!(0)),
        ("scale", json!(-1)),
        ("margin", json!(-1)),
    ] {
        let mut ask = original.clone();
        ask["table"]["jobs"]["enrichment"][field] = value;
        cases.push(ask);
    }
    for (field, value) in [
        ("price", json!(-0.1)),
        ("quality", json!(-0.1)),
        ("quality", json!(10.1)),
        ("price", json!("bad")),
    ] {
        let mut ask = original.clone();
        // An unconnected row is checked too.
        ask["table"]["jobs"]["enrichment"]["models"][0][field] = value;
        cases.push(ask);
    }
    for row in [
        json!({"model": "other", "price": 1}),
        json!({"model": "other", "price": 1, "quality": 1, "failed": "failed"}),
    ] {
        let mut ask = original.clone();
        ask["table"]["jobs"]["enrichment"]["models"]
            .as_array_mut()
            .unwrap()
            .push(row);
        cases.push(ask);
    }
    let mut ask = original.clone();
    ask["table"]["jobs"]["reranking"]["models"][0]["price"] = json!(-1);
    cases.push(ask);
    for bad_table in [
        json!(null),
        json!({}),
        json!({"version": 2}),
        json!({"version": 1, "jobs": {}}),
    ] {
        let mut ask = original.clone();
        ask["table"] = bad_table;
        cases.push(ask);
    }
    for ask in cases {
        let out = choose(&ask.to_string());
        assert_eq!(out.status.code(), Some(2), "{ask}");
        assert!(out.stdout.is_empty());
        assert_eq!(
            out.stderr,
            b"The measured numbers in `table` cannot be read.\n"
        );
    }
    for (before, after) in [
        ("\"scale\":10", "\"scale\":1e400"),
        ("\"margin\":0.5", "\"margin\":1e400"),
        ("\"price\":6.0", "\"price\":1e400"),
        ("\"quality\":9.0", "\"quality\":1e400"),
    ] {
        let huge = original.to_string().replace(before, after);
        assert!(huge.contains("1e400"));
        let out = choose(&huge);
        assert_eq!(out.status.code(), Some(2));
        // No number of JSON is that large.
        assert_eq!(out.stderr, b"Input is not the expected JSON.\n");
    }
}

#[test]
fn zero_margin_compares_exactly_and_free_models_can_win() {
    let mut ask = job("enrichment", &["alpha-large", "beta-small"]);
    ask["table"]["jobs"]["enrichment"]["margin"] = json!(0);
    ask["table"]["jobs"]["enrichment"]["models"][1]["quality"] = json!(8.9999999999);
    assert_eq!(answer(&ask)["choice"]["id"], "alpha-large");
    ask["table"]["jobs"]["enrichment"]["margin"] = json!(0.5);
    ask["table"]["jobs"]["enrichment"]["models"][1]["quality"] = json!(8.75);
    ask["table"]["jobs"]["enrichment"]["models"][1]["price"] = json!(0);
    let got = answer(&ask);
    assert_eq!(got["choice"]["id"], "beta-small");
    assert_eq!(
        got["why"],
        "Loses 0.25 of 10 points against alpha-large, which is not free."
    );
    ask["table"]["jobs"]["enrichment"]["models"][1]["price"] = json!(1e-300);
    assert_eq!(
        answer(&ask)["why"],
        "Loses 0.25 of 10 points against alpha-large, which costs more."
    );
}

#[test]
fn equal_prices_compare_models_by_quality_and_sizes_by_size() {
    let mut ask = job("embedding", &["alpha-embed", "beta-embed"]);
    ask["table"]["jobs"]["embedding"]["models"][2]["price"] = json!(0.3);
    ask["table"]["jobs"]["embedding"]["models"][2]["quality"] = json!(90.0);
    // Compare models by their best quality before choosing a size of the winner.
    let got = answer(&ask);
    assert_eq!(got["choice"]["id"], "alpha-embed");
    assert_eq!(got["choice"]["size"], 768);
    assert_eq!(
        got["why"],
        "The smaller size of your best measured model; it loses 1.00 of 100 points."
    );
    ask["table"]["jobs"]["embedding"]["models"][2]["quality"] = json!(91.0);
    let got = answer(&ask);
    assert_eq!(got["choice"]["id"], "beta-embed");
    assert_eq!(got["why"], "The best of your 2 measured models.");
    ask["table"]["jobs"]["embedding"]["models"][2]["quality"] = json!(80.0);
    let got = answer(&ask);
    assert_eq!(got["choice"]["size"], 768);
    assert_eq!(
        got["why"],
        "The smaller size of your best measured model; it loses 1.00 of 100 points."
    );
    let got = answer(&job("embedding", &["alpha-embed"]));
    assert_eq!(
        got["why"],
        "The smaller size of your best measured model; it loses 1.00 of 100 points."
    );
}

#[test]
fn comparison_uses_cheapest_model_with_best_quality_in_either_order() {
    let mut ask = job("enrichment", &["alpha-large", "gamma-small", "beta-small"]);
    ask["table"]["jobs"]["enrichment"]["models"][2] =
        json!({"model": "gamma-small", "price": 4, "quality": 9});
    let expected =
        "Loses 0.25 of 10 points against gamma-small, which costs about 2 times as much.";
    assert_eq!(answer(&ask)["why"], expected);
    ask["models"].as_array_mut().unwrap().swap(0, 1);
    assert_eq!(answer(&ask)["why"], expected);
}

#[test]
fn unknown_jobs_and_question_versions_keep_their_own_sentence() {
    let mut ask = job("chat", &[]);
    ask["table"]["jobs"]["chat"] = ask["table"]["jobs"]["enrichment"].clone();
    for input in [ask, {
        let mut ask = job("enrichment", &[]);
        ask["version"] = json!(2);
        ask["table"] = json!(null);
        ask
    }] {
        let out = choose(&input.to_string());
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(
            out.stderr,
            b"This NUVO does not know that version or job.\n"
        );
    }
    for version in [json!(-1), json!(256), json!(1.5)] {
        let mut ask = job("enrichment", &[]);
        ask["version"] = version;
        let out = choose(&ask.to_string());
        assert_eq!(out.status.code(), Some(2));
        assert_eq!(
            out.stderr,
            b"This NUVO does not know that version or job.\n"
        );
    }
}
