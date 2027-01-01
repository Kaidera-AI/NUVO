// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One made-up answer for every way a provider ends one without a proper end. The person reads
//! what the provider said, the file beside the chat keeps it, and nothing is sent once more.

use super::*;

const QUESTION: &str = "Please describe the yellow bicycle that stands in the old shed.";
const RESPONSES: &str = "openai-responses";
const CHAT: &str = "openai-chat-completions";
const CLAUDE: &str = "anthropic-messages";

struct Case {
    format: &'static str,
    say: Say,
    /// A filter or the model said no: the message ends as a refusal, not as an error.
    refused: bool,
    /// What is kept, without the time, the model and the step.
    kept: Value,
}

fn stream(header: &str, events: &[Value]) -> Say {
    let mut reply =
        format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n{header}\r\n\r\n");
    for event in events {
        let kind = event["type"].as_str().unwrap_or("message");
        reply.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
    }
    Say::Bytes(reply.into_bytes())
}

fn refused(status: &str, header: &str, body: &Value) -> Say {
    let body = body.to_string();
    let length = body.len();
    Say::Bytes(
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n{header}\r\ncontent-length: {length}\r\n\r\n{body}"
        )
        .into_bytes(),
    )
}

fn responses(events: &[Value], refused: bool, kept: Value) -> Case {
    let mut all = vec![json!({"type":"response.created","response":{"id":"resp_1"}})];
    all.extend_from_slice(events);
    Case {
        format: RESPONSES,
        say: stream("x-request-id: req-7", &all),
        refused,
        kept,
    }
}

fn half() -> Value {
    json!({"type":"response.output_text.delta","delta":"It is old."})
}

fn failed(error: Value) -> Value {
    json!({"type":"response.failed","response":{"id":"resp_1","status":"failed","error":error}})
}

fn incomplete(reason: &str) -> Value {
    json!({"type":"response.incomplete","response":{"id":"resp_1","status":"incomplete",
        "incomplete_details":{"reason":reason}}})
}

fn chat(events: &[Value], refused: bool, kept: Value) -> Case {
    let begun = json!({"object":"chat.completion.chunk",
        "choices":[{"index":0,"delta":{"content":"It is old."}}]});
    let mut all = vec![begun];
    all.extend_from_slice(events);
    Case {
        format: CHAT,
        say: stream("apim-request-id: req-7", &all),
        refused,
        kept,
    }
}

fn ended(reason: &str, results: Value) -> Value {
    json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{},
        "finish_reason":reason,"content_filter_results":results}]})
}

fn claude(events: &[Value], refused: bool, kept: Value) -> Case {
    let mut all = vec![
        anthropic_start(json!({"input_tokens":3,"output_tokens":0})),
        anthropic_block(0, json!({"type":"text","text":""})),
        anthropic_delta(0, json!({"type":"text_delta","text":"It is old."})),
    ];
    all.extend_from_slice(events);
    Case {
        format: CLAUDE,
        say: stream("request-id: req-7", &all),
        refused,
        kept,
    }
}

fn cases() -> Vec<Case> {
    let mut azure = failed(Value::Null);
    azure["response"]["content_filters"] = json!([
        {"source_type":"prompt","blocked":false,"content_filter_results":{"hate":{"filtered":false}}},
        {"source_type":"completion","blocked":true,"content_filter_results":{
            "jailbreak":{"filtered":true,"detected":true},"violence":{"filtered":false}}},
    ]);
    let policy = json!({"error":{"code":"misalignment_policy_violation","type":"invalid_request_error",
        "message":"The made-up check said no.","misalignment":{"detailed_explanation":"It was a fixture.",
        "error_type":"fixture"}}});
    let repeats = format!("This cannot be answered: {QUESTION}");
    vec![
        responses(
            &[half(), failed(Value::Null)],
            false,
            json!({"providerEvent":"response.failed","requestId":"req-7","unexplained":true}),
        ),
        responses(
            &[
                half(),
                failed(json!({"code":"made_up_fault","message":"The made-up store is away."})),
            ],
            false,
            json!({"providerEvent":"response.failed","providerCode":"made_up_fault",
                "providerWords":"The made-up store is away.","requestId":"req-7"}),
        ),
        responses(
            &[half(), azure],
            true,
            json!({"providerEvent":"response.failed","providerFilters":["jailbreak"],
                "requestId":"req-7","safetyStop":true}),
        ),
        responses(
            &[
                half(),
                failed(json!({"code":"cyber_policy","message":"A made-up policy stopped it."})),
            ],
            true,
            json!({"providerEvent":"response.failed","providerCode":"cyber_policy",
                "providerWords":"A made-up policy stopped it.","requestId":"req-7","safetyStop":true}),
        ),
        responses(
            &[half(), incomplete("content_filter")],
            true,
            json!({"providerEvent":"response.incomplete","providerReason":"content_filter",
                "requestId":"req-7","safetyStop":true}),
        ),
        responses(
            &[half(), incomplete("reasoning_deadline_exceeded")],
            false,
            json!({"providerEvent":"response.incomplete",
                "providerReason":"reasoning_deadline_exceeded","requestId":"req-7"}),
        ),
        responses(
            &[
                half(),
                json!({"type":"error","code":"made_up_error","message":"A made-up error.","param":null}),
            ],
            false,
            json!({"providerEvent":"error","providerCode":"made_up_error",
                "providerWords":"A made-up error.","requestId":"req-7"}),
        ),
        // The words of a provider may hold a piece of the request, or the key.
        responses(
            &[
                half(),
                failed(json!({"code":"cyber_policy","message":repeats})),
            ],
            true,
            json!({"providerEvent":"response.failed","providerCode":"cyber_policy",
                "providerWordsLeftOut":true,"requestId":"req-7","safetyStop":true}),
        ),
        responses(
            &[
                half(),
                failed(json!({"code":"made_up_fault","message":format!("The key {KEY} is odd.")})),
            ],
            false,
            json!({"providerEvent":"response.failed","providerCode":"made_up_fault",
                "providerWords":"The key [key removed] is odd.","requestId":"req-7"}),
        ),
        chat(
            &[ended(
                "content_filter",
                json!({"hate":{"filtered":true,"severity":"high"}}),
            )],
            true,
            json!({"providerEvent":"chat.completion.chunk","providerReason":"content_filter",
                "providerFilters":["hate"],"requestId":"req-7","safetyStop":true}),
        ),
        chat(
            &[ended("sensitive", Value::Null)],
            true,
            json!({"providerEvent":"chat.completion.chunk","providerReason":"sensitive",
                "requestId":"req-7","safetyStop":true}),
        ),
        chat(
            &[
                json!({"error":{"code":"engine_down","type":"server_error","message":"A made-up engine."}}),
            ],
            false,
            json!({"providerEvent":"error","providerCode":"engine_down",
                "providerWords":"A made-up engine.","requestId":"req-7"}),
        ),
        chat(
            &[],
            false,
            json!({"providerEvent":"chat.completion.chunk","providerReason":"no_end",
                "requestId":"req-7","unexplained":true}),
        ),
        claude(
            &[
                anthropic_close(0),
                json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":{
                    "type":"refusal","category":"fixture","explanation":"The model will not."}},
                    "usage":{"output_tokens":2}}),
                json!({"type":"message_stop"}),
            ],
            true,
            json!({"providerEvent":"message_delta","providerReason":"refusal",
                "providerCode":"fixture","providerWords":"The model will not.","requestId":"req-7",
                "safetyStop":true}),
        ),
        // A word that no list names is a no too, and a no stays one whatever comes behind it.
        responses(
            &[half(), incomplete("safety")],
            true,
            json!({"providerEvent":"response.incomplete","providerReason":"safety",
                "requestId":"req-7","safetyStop":true}),
        ),
        responses(
            &[
                json!({"type":"response.refusal.delta","delta":"It is old."}),
                failed(json!({"code":"made_up_fault","message":"The made-up store is away."})),
            ],
            true,
            json!({"providerEvent":"response.failed","providerCode":"made_up_fault",
                "providerWords":"The made-up store is away.","requestId":"req-7","refused":true}),
        ),
        responses(
            &[
                json!({"type":"response.refusal.delta","delta":"It is old."}),
                completed(),
            ],
            true,
            json!({"providerEvent":"response.refusal.delta","requestId":"req-7","refused":true}),
        ),
        responses(
            &[
                json!({"type":"response.refusal.delta","delta":"It is old."}),
                failed(Value::Null),
            ],
            true,
            json!({"providerEvent":"response.failed","requestId":"req-7","refused":true}),
        ),
        // The half call before the no is not kept.
        chat(
            &[
                json!({"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"tool_calls":[
                    {"index":0,"id":"c1","function":{"name":"read","arguments":"{\"pa"}}]}}]}),
                json!({"object":"chat.completion.chunk","choices":[{"index":0,
                    "delta":{"refusal":"The model will not."}}]}),
            ],
            true,
            json!({"providerEvent":"chat.completion.chunk","providerReason":"no_end",
                "requestId":"req-7","refused":true}),
        ),
        chat(
            &[json!({"error":{"type":"invalid_request_error",
                "message":"Output blocked by content filtering policy"}})],
            true,
            json!({"providerEvent":"error","providerCode":"invalid_request_error",
                "providerWords":"Output blocked by content filtering policy",
                "requestId":"req-7","safetyStop":true}),
        ),
        Case {
            format: CHAT,
            say: Say::Bytes(
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-request-id: req-7\r\n\r\ndata: [DONE]\n\n"
                    .to_vec(),
            ),
            refused: false,
            kept: json!({"providerEvent":"empty answer","requestId":"req-7","unexplained":true}),
        },
        claude(
            &[anthropic_close(0), json!({"type":"message_stop"})],
            false,
            json!({"providerEvent":"message_stop","requestId":"req-7","unexplained":true}),
        ),
        claude(
            &[json!({"type":"message_delta","delta":{"stop_reason":"guardrail_intervened"},
                "usage":{"output_tokens":2}})],
            true,
            json!({"providerEvent":"message_delta","providerReason":"guardrail_intervened",
                "requestId":"req-7","safetyStop":true}),
        ),
        claude(
            &[json!({"type":"error","request_id":"req-7",
                "error":{"type":"api_error","message":"A made-up fault inside."}})],
            false,
            json!({"providerEvent":"error","providerCode":"api_error",
                "providerWords":"A made-up fault inside.","requestId":"req-7"}),
        ),
        Case {
            format: RESPONSES,
            say: refused("403 Forbidden", "x-request-id: req-7", &policy),
            refused: true,
            kept: json!({"providerEvent":"HTTP 403","providerCode":"misalignment_policy_violation",
                "providerWords":"The made-up check said no. It was a fixture.","requestId":"req-7",
                "safetyStop":true}),
        },
    ]
}

fn host(home: &Path, url: &str, format: &str) -> Host {
    let mut host = Host::kos(home);
    let headers = json!({"authorization": format!("Bearer {KEY}")});
    let models = json!([{"id":"m","format":format},{"id":"other","format":format}]);
    assert!(set_account(&mut host, &account("p", url, headers, models))["result"].is_object());
    host
}

fn kept(home: &Path, session: &str) -> Vec<Value> {
    fs::read_to_string(home.join(format!("chats/{session}.stops.jsonl")))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn every_end_without_a_proper_end_says_what_the_provider_said() {
    for Case {
        format,
        say,
        refused,
        kept: expected,
    } in cases()
    {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (url, seen, finish) = scripted::watch_model(vec![say], |_, _, say| say);
        let mut host = host(home.path(), &url, format);
        let session = host.open(project.path());
        choose_model(&mut host, &session, "p/m");
        let turn = host.prompt(&session, QUESTION, "no");
        host.stop();
        finish();
        let sent: Vec<_> = seen.try_iter().collect();
        assert_eq!(sent.len(), 1, "{expected}");

        let mut told = turn.text("agent_message_chunk");
        if refused {
            assert_eq!(turn.result["result"]["stopReason"], "refusal", "{expected}");
        } else {
            let error = &turn.result["error"];
            told.push_str(error["message"].as_str().unwrap());
            let data = error["data"]["kaidera"].as_object().unwrap();
            for (name, value) in expected.as_object().unwrap() {
                assert_eq!(data.get(name), Some(value), "{error}");
            }
        }
        assert!(
            told.contains("It is old.")
                || ["HTTP 403", "empty answer"]
                    .contains(&expected["providerEvent"].as_str().unwrap())
        );
        for (name, value) in expected.as_object().unwrap() {
            for word in value.as_array().unwrap_or(&vec![value.clone()]) {
                let word = word.as_str().unwrap_or_default();
                assert!(told.contains(word), "{name}: {told}");
            }
        }
        if expected["safetyStop"] == true {
            assert!(told.contains("the provider's filter stopped"), "{told}");
        }
        if expected["unexplained"] == true {
            assert!(told.contains("It may have been a filter"), "{told}");
        }

        let chat = home.path().join(format!("chats/{session}.jsonl"));
        let chat = fs::read_to_string(chat).unwrap();
        assert!(!chat.contains("\"arguments\""), "{chat}");

        let mut lines = kept(home.path(), &session);
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = lines[0].as_object_mut().unwrap();
        assert!(line.remove("at").unwrap().as_u64().unwrap() > 0);
        assert_eq!(line.remove("model").unwrap(), "p/m");
        assert_eq!(line.remove("step").unwrap(), "answer");
        assert_eq!(lines[0], expected);
        let all = format!("{told}{}{}", turn.result, lines[0]);
        assert!(!all.contains(KEY) && !all.contains(QUESTION), "{all}");
    }
}

#[test]
fn auto_sends_a_message_that_a_filter_stopped_to_no_other_model() {
    let filter = json!({"error":{"code":"content_filter","message":"A made-up filter."}});
    let nothing = || {
        Say::Events(vec![
            json!({"type":"response.created","response":{}}),
            failed(Value::Null),
        ])
    };
    for (say, format, why) in [
        (
            Say::Error(400, filter),
            CHAT,
            "The provider says: “A made-up filter.”",
        ),
        (nothing(), RESPONSES, "It may have been a filter"),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let answer = match format {
            CHAT => Say::Text("Four."),
            _ => Say::Events(vec![
                json!({"type":"response.output_text.delta","delta":"Four."}),
                completed(),
            ]),
        };
        let (url, seen, finish) = scripted::watch_model(vec![say, answer], |_, _, say| say);
        let mut account = auto_account(&url);
        for model in account["models"].as_array_mut().unwrap() {
            model["format"] = json!(format);
        }
        let mut host = Host::kos(home.path());
        set_account(&mut host, &account);
        let session = host.open(project.path());
        assert!(choose_model(&mut host, &session, "a/auto")["result"].is_object());
        let turn = host.prompt(&session, QUESTION, "no");
        let told = turn.result["error"]["message"].as_str().unwrap();
        assert!(
            told.contains("sent it to no other model") && told.contains(why),
            "{told}"
        );
        // Another model that the person chooses does not get the message either.
        choose_model(&mut host, &session, "a/large");
        let next = host.prompt(&session, "What is two plus two?", "no");
        assert_eq!(next.text("agent_message_chunk"), "Four.");
        host.stop();
        finish();
        let sent: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(
            (&sent[0]["model"], &sent[1]["model"]),
            (&json!("small"), &json!("large"))
        );
        assert!(
            !sent[1].to_string().contains("yellow bicycle"),
            "{}",
            sent[1]
        );
        let lines = kept(home.path(), &session);
        assert_eq!((lines.len(), &lines[0]["step"]), (1, &json!("choose")));
    }
}

/// The full chat holds what the filter saw in the summary's request, so it is not sent either.
#[test]
fn a_stop_of_the_summary_ends_the_message_and_the_chat_is_not_sent_whole() {
    let filter = json!({"error":{"code":"content_filter","message":"A made-up filter."}});
    for (say, why, step) in [
        (
            Say::Error(400, filter),
            "The provider's content filter stopped it",
            json!({"safetyStop":true}),
        ),
        (
            Say::Events(vec![json!({"error":{}})]),
            "It may have been a filter",
            json!({"unexplained":true}),
        ),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        saved_chat(
            home.path(),
            &[
                json!({"kind":"user","text":format!("Earlier fixture {}", "a".repeat(28_000))}),
                json!({"kind":"assistant","text":"Earlier answer."}),
            ],
        );
        let (url, seen, finish) = scripted::watch_model(vec![say], |_, _, say| say);
        let window = [("NUVO_CONTEXT_WINDOW", "8192")];
        let mut host = Host::start(home.path(), &url, "m", &window);
        load(&mut host, "chat", project.path());
        let turn = host.prompt("chat", "Latest fixture", "no");
        host.stop();
        finish();
        let told = turn.result["error"]["message"].as_str().unwrap();
        assert!(told.contains(why), "{told}");
        assert_eq!(seen.try_iter().count(), 1);
        let lines = kept(home.path(), "chat");
        assert_eq!((lines.len(), &lines[0]["step"]), (1, &json!("shorten")));
        for (name, value) in step.as_object().unwrap() {
            assert_eq!(&lines[0][name], value, "{lines:?}");
        }
    }
}

#[test]
fn a_question_after_stop_is_not_answered_together_with_the_stopped_one() {
    let thought = || vec![json!({"choices":[{"delta":{"reasoning_content":"Hm"}}]})];
    let works = || Say::Call("bash", json!({"command": "bash -c 'echo done'"}));
    for (before, waits) in [(None, "a thought"), (Some(works()), "a command that ran")] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (started, ready) = mpsc::channel();
        let (release, waiting) = mpsc::channel();
        let steps = before.into_iter().chain([
            Say::Gated(thought(), started, waiting),
            Say::Text("Only the last."),
            Say::Text("Yes."),
        ]);
        let (address, seen) = model(steps.collect());
        let mut host = Host::start(home.path(), &address, "m", &[]);
        let session = host.open(project.path());
        send_prompt(&mut host, &session);
        if waits != "a thought" {
            let asked = wait_for(&mut host, |m| m["method"] == "session/request_permission");
            host.send(&json!({"jsonrpc": "2.0", "id": asked["id"],
                "result": {"outcome": {"outcome": "selected", "optionId": "once"}}}));
        }
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        host.send(
            &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
        );
        let stopped = wait_for(&mut host, |m| m["id"] == "turn");
        assert_eq!(stopped["result"]["stopReason"], "cancelled", "{waits}");
        release.send(()).unwrap();

        // The note stands between the two, once, also when the chat is opened again.
        for (question, again) in [("Only the last one.", false), ("Sure?", true)] {
            if again {
                host.stop();
                host = Host::start(home.path(), &address, "m", &[]);
                let opened = host.request(
                    "session/load",
                    json!({"sessionId": session, "cwd": project.path(), "mcpServers": []}),
                    "no",
                );
                assert!(!opened.text("user_message_chunk").contains("pressed Stop"));
            }
            host.prompt(&session, question, "no");
            let request = seen
                .try_iter()
                .last()
                .expect("the question reached the model")
                .1;
            let messages = request["messages"].to_string();
            let place = |words: &str| messages.find(words).unwrap_or_else(|| panic!("{messages}"));
            assert!(place("Start") < place("The user pressed Stop here."));
            assert!(place("The user pressed Stop here.") < place("Only the last one."));
            assert_eq!(messages.matches("pressed Stop").count(), 1);
        }
        host.stop();
    }
}
