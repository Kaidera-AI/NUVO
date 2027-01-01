// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The council card as seen by an app talking to the real ACP program.

use std::{
    os::unix::{fs::symlink, process::ExitStatusExt},
    sync::mpsc::Sender,
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};

use super::{Duration, Path, Receiver, Value, fs, json, mpsc};
use super::{
    Host, KEY, Say, account, counted, next_message,
    scripted::{cut, watch_model},
    set_account,
};
use crate::plan_file::{fits, sign_in, stand_in, text};

const META: &str = "kaidera/council";
const SEATS: &[&str] = &["A", "B", "C", "D", "E"];
const WAIT: Duration = Duration::from_secs(10);
const ANSWER: &str = "!line A bounded queue absorbs bursts.\n!point Keep a small bounded queue.";
const DRAFT: &str = "!line The draft covers overload.\n!decision Use a queue.\n!design Reject excess work with a retry interval.\n!build Bound the number of jobs.\n!test Fill the queue and check the reply.";
const SIGN: &str = "!line The draft covers my concern.\n!sign";
const REPAIR: &str = "!line The draft now specifies a delay.\n!replace S2 Reject excess work with a retry interval of ten seconds. | Callers need a specific delay.";
const INVALID: &str = "!line A bounded queue absorbs bursts.\n!point";

struct Provider {
    offer: Value,
    grant: Sender<()>,
    approved: Receiver<bool>,
    seen: Receiver<(String, Value)>,
    close: Box<dyn FnOnce()>,
    path: &'static str,
}

impl Provider {
    fn start(seat: &str, script: Vec<Say>) -> Self {
        let (grant, permits) = mpsc::channel();
        let (checked, approved) = mpsc::channel();
        let (url, seen, close) = watch_model(script, move |_, _, say| {
            let _ = checked.send(permits.try_recv().is_ok());
            say
        });
        let models = json!([
            {"id": provider_model(seat), "label": format!("Fixture {seat}"),
                "format": "openai-chat-completions", "contextWindow": 128_000},
            {"id": format!("{}-small", provider_model(seat)), "format": "openai-chat-completions", "contextWindow": 79_999}
        ]);
        let offer = account(
            &format!("fixture-{seat}"),
            &url,
            json!({"api-key": KEY}),
            models,
        );
        Self {
            offer,
            grant,
            approved,
            seen,
            close: Box::new(close),
            path: "/v1/chat/completions",
        }
    }

    /// The same member, paid for by a ChatGPT plan whose sign-in stands in `data`.
    fn on_plan(seat: &str, script: Vec<Say>, data: &Path) -> (Self, String) {
        let script = script.into_iter().map(|say| match say {
            Say::Events(events) => {
                let words = events[0]["choices"][0]["delta"]["content"].as_str();
                Say::Closed(text(words.unwrap()))
            }
            other => other,
        });
        let mut member = Self::start(seat, script.collect());
        let address = member.offer["baseUrl"].as_str().unwrap().to_owned();
        sign_in(data, &address, 3000);
        member.path = "/v1/responses";
        member.offer = json!({"providerId": member.offer["providerId"], "label": "ChatGPT plan",
            "plan": "chatgpt", "planDataHome": data, "models": [
                {"id": provider_model(seat), "format": "openai-responses", "contextWindow": 128_000}]});
        (member, address)
    }

    fn requests(self, seat: &str) -> Vec<Value> {
        (self.close)();
        let requests: Vec<_> = self
            .seen
            .into_iter()
            .map(|(head, body)| {
                assert!(head.starts_with(&format!("POST {} ", self.path)));
                assert_eq!(body["model"], provider_model(seat));
                body
            })
            .collect();
        assert_eq!(
            self.approved.into_iter().collect::<Vec<_>>(),
            vec![true; requests.len()],
            "Every HTTP request by Member {seat} needs a grant before it reaches the provider."
        );
        requests
    }
}

fn provider_model(seat: &str) -> String {
    format!("stand-in-{seat}")
}

fn model_id(seat: &str) -> String {
    format!("fixture-{seat}/{}", provider_model(seat))
}

fn providers(count: usize, script: impl Fn(&str) -> Vec<Say>) -> Vec<Provider> {
    SEATS[..count]
        .iter()
        .map(|seat| Provider::start(seat, script(seat)))
        .collect()
}

fn requests(providers: Vec<Provider>, expected: &[usize]) -> Vec<Vec<Value>> {
    let observed: Vec<_> = providers
        .into_iter()
        .zip(SEATS)
        .map(|(p, seat)| p.requests(seat))
        .collect();
    assert_eq!(observed.iter().map(Vec::len).collect::<Vec<_>>(), expected);
    observed
}

fn spec(project: &Path, count: usize) -> Value {
    let members: Vec<_> = SEATS[..count]
        .iter()
        .zip(
            ["openai", "mistral ai", "xai", "Moonshot AI"]
                .iter()
                .cycle(),
        )
        .map(|(seat, maker)| json!({"model": model_id(seat), "maker": maker}))
        .collect();
    json!({"cwd": project, "mcpServers": [], "_meta": {META: {
        "version": 1, "question": "How should the queue handle bursts?", "files": [], "members": members,
    }}})
}

struct Card {
    host: Host,
    session: String,
    events: Vec<Value>,
    calls: Vec<Value>,
}

impl Card {
    fn connect(home: &Path, providers: &[Provider]) -> Self {
        Self::connect_with(home, providers, &[])
    }

    fn connect_with(home: &Path, providers: &[Provider], more: &[(&str, &str)]) -> Self {
        let mut host = Host::spawn(home, None, more);
        let hello = host
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1, "clientCapabilities": {"_meta": {META: true}}
                }),
                "no",
            )
            .result;
        assert_eq!(
            hello["result"]["agentCapabilities"]["_meta"][META],
            json!({
                "version": 1, "leastMembers": 4, "leastToGoOn": 3, "rounds": 4,
                "moreRounds": 2, "questionBytes": 20_000, "filesBytes": 60_000,
            })
        );
        for provider in providers {
            assert!(set_account(&mut host, &provider.offer)["result"].is_object());
        }
        assert_eq!(host.wire.lines().count(), providers.len() + 1);
        Self {
            host,
            session: String::new(),
            events: Vec::new(),
            calls: Vec::new(),
        }
    }

    fn send(&mut self, method: &str, params: Value) {
        self.host
            .send(&json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params}));
    }

    fn new_result(&mut self, params: Value) -> Value {
        self.send("session/new", params);
        let reply = self.read();
        assert_eq!(
            reply["id"], "session/new",
            "The app receives its session ID before work starts."
        );
        reply
    }

    fn start(&mut self, params: Value) {
        let made = self.new_result(params);
        let session = made["result"]["sessionId"].as_str();
        self.session = session.unwrap_or_else(|| panic!("{made}")).to_owned();
    }

    fn load(&mut self, session: &str, project: &Path, events: &[Value]) {
        self.session = session.to_owned();
        self.send(
            "session/load",
            json!({"sessionId": session, "cwd": project, "mcpServers": []}),
        );
        for expected in events {
            assert_eq!(&self.event(), expected);
        }
        let reply = self.read();
        assert_eq!(reply["id"], "session/load");
        assert!(reply["result"].is_object());
        assert!(self.calls.is_empty());
    }

    fn metered(session: &str, message: &Value) -> Value {
        assert_eq!(message["method"], "_kaidera/usage");
        assert_eq!(message["params"]["sessionId"], session);
        let call = &message["params"]["call"];
        assert_eq!(call["purpose"], "council");
        call.clone()
    }

    fn read(&mut self) -> Value {
        loop {
            if self.host.output.buffer().is_empty() {
                let mut fds = [PollFd::new(self.host.output.get_ref(), PollFlags::IN)];
                let timeout = Timespec {
                    tv_sec: WAIT.as_secs() as _,
                    tv_nsec: 0,
                };
                assert_ne!(
                    poll(&mut fds, Some(&timeout)).unwrap(),
                    0,
                    "The council card stopped receiving updates."
                );
            }
            let message = next_message(&mut self.host);
            match message["method"].as_str() {
                Some("_kaidera/usage") => self.calls.push(Self::metered(&self.session, &message)),
                Some("_kaidera/allow") => {
                    assert!(message["id"].is_number());
                    assert_eq!(message["params"]["sessionId"], self.session);
                    assert_eq!(message["params"]["purpose"], "council");
                    return message;
                }
                Some("session/update") => {
                    assert_eq!(message["params"]["sessionId"], self.session);
                    assert_eq!(
                        message["params"]["update"]["sessionUpdate"],
                        "session_info_update"
                    );
                    let event = event(&message);
                    assert_eq!(event["number"], self.events.len() + 1);
                    self.events.push(event.clone());
                    return message;
                }
                None if message.get("id").is_some() => return message,
                _ => panic!("Unexpected ACP message kind: {}", message["method"]),
            }
        }
    }

    fn event(&mut self) -> Value {
        let message = self.read();
        assert_eq!(message["method"], "session/update");
        event(&message).clone()
    }

    fn expect(&mut self, mut expected: Value) {
        expected["number"] = json!(self.events.len() + 1);
        assert_eq!(self.event(), expected);
    }

    fn allowances(&mut self, seats: &[&str]) -> Vec<Value> {
        let mut asks: Vec<_> = seats
            .iter()
            .map(|_| {
                let ask = self.read();
                assert_eq!(ask["method"], "_kaidera/allow");
                ask
            })
            .collect();
        asks.sort_by(|a, b| {
            a["params"]["model"]
                .as_str()
                .cmp(&b["params"]["model"].as_str())
        });
        assert_eq!(
            asks.iter()
                .map(|ask| ask["params"]["model"].as_str().unwrap())
                .collect::<Vec<_>>(),
            seats.iter().map(|seat| model_id(seat)).collect::<Vec<_>>()
        );
        asks
    }

    fn answer_allowance(&mut self, ask: &Value, result: Value) {
        self.host
            .send(&json!({"jsonrpc": "2.0", "id": ask["id"], "result": result}));
    }

    fn approve(&mut self, ask: &Value, providers: &[Provider]) {
        let seat = SEATS
            .iter()
            .position(|seat| ask["params"]["model"] == model_id(seat))
            .unwrap();
        let provider = providers
            .get(seat)
            .expect("This council should spend nothing more.");
        provider.grant.send(()).unwrap();
        self.answer_allowance(ask, json!({"allow": true}));
    }

    fn until(&mut self, providers: &[Provider], kind: &str) -> Value {
        loop {
            let message = self.read();
            if message["method"] == "_kaidera/allow" {
                self.approve(&message, providers);
            } else {
                assert_eq!(message["method"], "session/update");
                let event = event(&message);
                if event["type"] == kind {
                    return event.clone();
                }
                assert_ne!(event["type"], "end", "The council ended before {kind}.");
                assert_ne!(
                    event["type"], "question",
                    "The council asked the person before {kind}."
                );
            }
        }
    }

    fn decide(&mut self, providers: &[Provider], question: &Value, words: &str) {
        let no = question["open"][0].as_u64().unwrap().to_string();
        let method = "_kaidera/council/decide";
        self.send(
            method,
            json!({
                "sessionId": self.session, "gate": question["gate"], "decisions": {no: words},
            }),
        );
        let mut pending = Vec::new();
        loop {
            let message = self.read();
            if message["id"] == method {
                assert_eq!(message["result"], json!({}));
                break;
            }
            if message["method"] == "_kaidera/allow" {
                pending.push(message);
            } else {
                assert_eq!(message["method"], "session/update");
            }
        }
        for ask in pending {
            self.approve(&ask, providers);
        }
    }

    fn close(mut self) -> Vec<Value> {
        let offset = self.host.wire.len();
        let wire = self.host.stop();
        for line in wire[offset..].lines() {
            self.calls.push(Self::metered(
                &self.session,
                &serde_json::from_str(line).unwrap(),
            ));
        }
        counted(&self.calls)
    }
}

fn event(message: &Value) -> &Value {
    &message["params"]["update"]["_meta"][META]
}

fn reopen_completed(card: Card, home: &Path, project: &Path, providers: &[Provider]) -> Vec<Value> {
    let (session, events) = (card.session.clone(), card.events.clone());
    let calls = card.close();
    let mut replay = Card::connect(home, providers);
    replay.load(&session, project, &events);
    assert!(replay.close().is_empty());
    calls
}

fn usage(calls: &[Value], totals: &[(usize, u64, u64)]) {
    assert_eq!(
        calls.len(),
        totals.iter().map(|(count, _, _)| count).sum::<usize>()
    );
    for (seat, &(count, input, output)) in SEATS.iter().zip(totals) {
        let tokens: Vec<_> = calls
            .iter()
            .filter(|call| call["model"] == model_id(seat))
            .map(|call| {
                (
                    call["inputTokens"].as_u64().unwrap(),
                    call["outputTokens"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(tokens, vec![(input, output); count], "Member {seat}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Debate {
    Agree,
    Settle,
    Block,
}

fn answer(words: &str) -> Say {
    Say::Events(vec![
        json!({"choices": [{"delta": {"content": words}, "finish_reason": "stop"}]}),
    ])
}

fn script(seat: &str, live: &[&str], debate: Debate) -> Vec<Say> {
    let mut attack = String::from("!line I checked the proposed queues.");
    for peer in live.iter().copied().filter(|peer| *peer != seat) {
        if debate != Debate::Agree && seat == "B" && peer == "C" {
            attack.push_str("\n!raise C1 The proposal leaves callers guessing when to retry.");
        } else {
            attack.push_str(&format!(
                "\n!holds {peer} I filled the queue | The queue stayed bounded."
            ));
        }
    }
    let mut answers = vec![answer(ANSWER), answer(&attack)];
    let rounds = match debate {
        Debate::Agree => 0,
        Debate::Settle => 1,
        Debate::Block => 2,
    };
    for _ in 0..rounds {
        if seat == "C" {
            answers.push(answer("!line The service rejects excess work.\n!defend 1 A full queue rejects new work promptly."));
        }
        // No text changed, so only B has something to judge and is asked.
        if seat == "B" {
            answers.push(answer(if debate == Debate::Settle {
                "!line That answers my concern.\n!close 1 Prompt rejection lets the caller try again."
            } else {
                "!line My concern still stands.\n!keep 1 Callers still need to know how long to wait."
            }));
        }
    }
    if seat == live[0] {
        answers.push(answer(DRAFT));
    }
    answers.push(answer(if seat == "B" && debate == Debate::Block {
        "!line Specify a delay callers can use.\n!object S2 The draft lacks a specific retry interval."
    } else {
        SIGN
    }));
    if seat == live[0] && debate == Debate::Block {
        answers.push(answer(REPAIR));
    }
    answers
}

fn member(seat: &str, part: &str, state: &str) -> Value {
    json!({"type": "member", "member": seat, "model": model_id(seat),
        "name": format!("Fixture {seat}"), "part": part, "state": state})
}

fn round(round: u64, part: &str, writer: &str, attacker: Option<&str>) -> Value {
    json!({"type": "round", "round": round, "part": part, "writer": writer, "attacker": attacker})
}

fn document(event: &Value, rev: u64, status: &str, words: &str) {
    assert_eq!(event["type"], "document");
    assert_eq!(event["status"], status);
    assert_eq!(event["rev"], rev);
    assert_eq!(event["writer"], "A");
    let text = event["text"].as_str().unwrap();
    assert!(text.contains(words));
    // Saved as a file it is read without the card: what was asked, and who the letters are.
    assert!(
        text.starts_with("# Question\n\n> How should the queue handle bursts?\n\n# Decision\n\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "\n## Members\n\n- Member A: Fixture A, wrote the document\n- Member B: Fixture B\n"
        ),
        "{text}"
    );
}

fn plain_sentence(text: &Value) -> &str {
    let text = text.as_str().unwrap();
    let sentence = text.strip_suffix('.').unwrap();
    assert!(sentence.starts_with(char::is_uppercase));
    assert!(!sentence.contains(['.', '!', '?', '\n', '\r']));
    text
}

#[test]
fn a_council_is_seen_and_opens_again_the_same() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[..4];
    let providers = providers(live.len(), |seat| script(seat, live, Debate::Settle));
    let mut card = Card::connect(home.path(), &providers);
    card.start(spec(project.path(), live.len()));

    for (n, part, seats) in [
        (1, "answer", live),
        (2, "attack", live),
        (3, "reply", &["C"]),
        (3, "review", &["B"]),
        (3, "write", &["A"]),
        (3, "sign", live),
    ] {
        card.expect(round(n, part, "A", (part == "attack").then_some("B")));
        for seat in seats {
            card.expect(member(seat, part, "asking"));
        }
        // Give each member its turn in order so the card can check the whole sequence.
        for (seat, ask) in seats.iter().zip(card.allowances(seats)) {
            card.approve(&ask, &providers);
            let line = card.event();
            assert_eq!(
                (line["type"].as_str(), line["part"].as_str()),
                (Some("line"), Some(part))
            );
            assert_eq!(line["round"], n);
            assert_eq!(line["member"], *seat);
            let full = line["full"].as_str().unwrap();
            assert_eq!(
                full.lines().next().unwrap().strip_prefix("!line "),
                line["line"].as_str()
            );
            if part == "answer" {
                assert_eq!(full, ANSWER);
            }
            if (part == "attack" && *seat == "B")
                || part == "reply"
                || (part == "review" && *seat == "B")
            {
                let issue = card.event();
                let (state, verbs): (_, &[_]) = match part {
                    "attack" => ("open", &["raise"]),
                    "reply" => ("open", &["raise", "defend"]),
                    _ => ("closed", &["raise", "defend", "close"]),
                };
                assert_eq!(issue["type"], "objection");
                assert_eq!(issue["no"], 1);
                assert_eq!(issue["by"], "B");
                assert_eq!(
                    issue["against"],
                    json!({"id": "C1", "by": "C", "words": "Keep a small bounded queue."})
                );
                assert_eq!(issue["state"], state);
                let trail = issue["trail"].as_array().unwrap();
                assert_eq!(
                    trail
                        .iter()
                        .map(|step| step["verb"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    verbs
                );
                assert_eq!(
                    issue["end"],
                    if state == "closed" {
                        trail.last().unwrap()["why"].clone()
                    } else {
                        Value::Null
                    }
                );
            }
            card.expect(member(
                seat,
                part,
                if part == "sign" { "signed" } else { "done" },
            ));
        }
        if part == "write" {
            document(&card.event(), 1, "draft", "Use a queue");
        }
    }
    document(&card.event(), 1, "final", "Use a queue");
    card.expect(json!({"type": "end", "reason": "agreed", "outstanding": [], "dropped": [], "signed": live}));
    let calls = reopen_completed(card, home.path(), project.path(), &providers);
    usage(&calls, &[(4, 10, 2), (4, 10, 2), (4, 10, 2), (3, 10, 2)]);
    requests(providers, &[4, 4, 4, 3]);
}

#[test]
fn the_person_decides_and_it_ends() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[..4];
    let providers = providers(live.len(), |seat| script(seat, live, Debate::Block));
    let mut card = Card::connect(home.path(), &providers);
    card.start(spec(project.path(), live.len()));

    let first = card.until(&providers, "question");
    assert_eq!(first["stage"], "beforeDraft");
    assert_eq!(first["open"], json!([1]));
    assert_eq!(first["more"], true);
    let open = card
        .events
        .iter()
        .rev()
        .find(|e| e["type"] == "objection")
        .unwrap();
    assert_eq!(open["state"], "open");
    assert_eq!(
        open["trail"].as_array().unwrap().last().unwrap()["verb"],
        "keep"
    );

    let instruction = "Repair the design by specifying a retry interval.";
    card.decide(&providers, &first, instruction);
    let second = card.until(&providers, "question");
    assert_eq!(second["stage"], "afterRepair");
    assert_eq!(second["open"], json!([2]));
    assert_ne!(second["gate"], first["gate"]);

    let after_first = &card.events[first["number"].as_u64().unwrap() as usize..];
    assert_eq!(after_first[0]["type"], "decision");
    assert_eq!(after_first[0]["gate"], first["gate"]);
    assert_eq!(after_first[0]["choice"], "decide");
    assert_eq!(after_first[1]["end"], instruction);
    let [draft, repaired]: [&Value; 2] = after_first
        .iter()
        .filter(|e| e["type"] == "document")
        .collect::<Vec<_>>()
        .try_into()
        .unwrap();
    document(
        draft,
        1,
        "draft",
        "Reject excess work with a retry interval",
    );
    document(
        repaired,
        2,
        "repaired",
        "Reject excess work with a retry interval of ten seconds",
    );
    let raised = after_first
        .iter()
        .find(|e| e["type"] == "objection" && e["no"] == 2)
        .unwrap();
    assert_eq!(raised["by"], "B");
    assert_eq!(raised["against"]["id"], "S2");
    assert!(draft["number"].as_u64() < raised["number"].as_u64());
    assert!(raised["number"].as_u64() < repaired["number"].as_u64());
    assert_eq!(&after_first[after_first.len() - 2], repaired);

    let ruling = "Keep the repaired draft as it stands.";
    card.decide(&[], &second, ruling);
    let after_second = &card.events[second["number"].as_u64().unwrap() as usize..];
    let [decision, ruled, final_doc, end] = after_second else {
        panic!("The person's word should finish the council.");
    };
    assert_eq!(decision["type"], "decision");
    assert_eq!(decision["gate"], second["gate"]);
    assert_eq!(decision["choice"], "decide");
    assert_eq!(ruled["type"], "objection");
    assert_eq!(ruled["no"], 2);
    assert_eq!(ruled["state"], "ruled");
    assert_eq!(ruled["end"], ruling);
    document(final_doc, 2, "final", ruling.trim_end_matches('.'));
    assert!(
        final_doc["text"]
            .as_str()
            .unwrap()
            .contains("retry interval of ten seconds")
    );
    assert_eq!(end["type"], "end");
    assert_eq!(end["reason"], "decided");
    assert_eq!(end["outstanding"], json!([]));
    assert_eq!(end["signed"], json!([]));
    card.close();
    requests(providers, &[5, 5, 5, 3]);
}

fn hold() -> (Say, Receiver<()>, Sender<()>) {
    let (ready, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let chunks = vec![json!({"choices": [{"delta": {"content": ANSWER}}]})];
    (Say::Gated(chunks, ready, gate), started, release)
}

fn initial(card: &mut Card, live: &[&str]) {
    card.expect(round(1, "answer", "A", None));
    for seat in live {
        card.expect(member(seat, "answer", "asking"));
    }
}

fn answered(card: &mut Card, seats: &[&str]) {
    let mut done: Vec<_> = seats
        .iter()
        .map(|_| {
            let line = card.event();
            let event = card.event();
            assert_eq!(line["type"], "line");
            assert_eq!(line["member"], event["member"]);
            assert_eq!(event["state"], "done");
            assert_eq!(event["part"], "answer");
            event["member"].as_str().unwrap().to_owned()
        })
        .collect();
    done.sort();
    assert_eq!(done, seats);
}

#[test]
fn closing_the_app_in_the_middle_goes_on_where_it_was() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[..4];
    let (held_c, started_c, release_c) = hold();
    let (held_d, started_d, release_d) = hold();
    let providers: Vec<_> = live
        .iter()
        .zip([None, None, Some(held_c), Some(held_d)])
        .map(|(seat, held)| {
            let mut script = script(seat, live, Debate::Agree);
            if let Some(held) = held {
                script.insert(0, held);
            }
            Provider::start(seat, script)
        })
        .collect();
    let mut card = Card::connect(home.path(), &providers);
    card.start(spec(project.path(), live.len()));
    initial(&mut card, live);
    for ask in card.allowances(live) {
        card.approve(&ask, &providers);
    }
    started_c.recv_timeout(WAIT).unwrap();
    started_d.recv_timeout(WAIT).unwrap();
    answered(&mut card, &live[..2]);

    card.host.child.kill().unwrap();
    assert_eq!(
        card.host.child.wait().unwrap().signal(),
        Some(libc::SIGKILL)
    );
    drop((release_c, release_d));

    let mut replay = Card::connect(home.path(), &providers);
    replay.load(&card.session, project.path(), &card.events);
    for ask in replay.allowances(&["C", "D"]) {
        replay.approve(&ask, &providers);
    }
    answered(&mut replay, &live[2..]);
    replay.expect(round(2, "attack", "A", Some("B")));
    assert_eq!(replay.until(&providers, "end")["reason"], "agreed");
    usage(
        &replay.close(),
        &[(3, 10, 2), (2, 10, 2), (3, 10, 2), (3, 10, 2)],
    );
    let seen = requests(providers, &[4, 3, 4, 4]);
    for member in &seen[2..] {
        assert_eq!(
            member[0], member[1],
            "The unfinished question is sent again as saved."
        );
    }
}

#[test]
fn a_council_on_a_full_disk_after_two_answers_goes_on_after_room() {
    super::small_disk::mounted(
        "council::a_council_on_a_full_disk_after_two_answers_goes_on_after_room",
        |home| {
            let project = tempfile::tempdir().unwrap();
            let live = &SEATS[..4];
            let (held_c, started_c, release_c) = hold();
            let (held_d, started_d, release_d) = hold();
            let providers: Vec<_> = live
                .iter()
                .zip([None, None, Some(held_c), Some(held_d)])
                .map(|(seat, held)| {
                    let mut script = script(seat, live, Debate::Agree);
                    if let Some(held) = held {
                        script.insert(0, held);
                    }
                    Provider::start(seat, script)
                })
                .collect();
            let mut card = Card::connect(home, &providers);
            card.start(spec(project.path(), live.len()));
            initial(&mut card, live);
            for ask in card.allowances(live) {
                card.approve(&ask, &providers);
            }
            started_c.recv_timeout(WAIT).unwrap();
            started_d.recv_timeout(WAIT).unwrap();
            answered(&mut card, &live[..2]);
            // Two answers are saved. Now the disk is full, and the third arrives.
            let filler = super::small_disk::fill(home);
            release_c.send(()).unwrap();
            drop(release_d);
            let said = |host: &mut Card| {
                loop {
                    let message = next_message(&mut host.host);
                    if message["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                        return message["params"]["update"]["content"]["text"]
                            .as_str()
                            .unwrap()
                            .to_owned();
                    }
                }
            };
            assert!(said(&mut card).contains("disk is full. Make room, then go on."));
            card.host.child.kill().unwrap();
            card.host.child.wait().unwrap();
            // Opened again: what was saved is shown, and with room the app is asked for its
            // allowance for the two members still open.
            let reopen = |host: &mut Card, open: usize| {
                host.session = card.session.clone();
                host.send(
                    "session/load",
                    json!({"sessionId": card.session, "cwd": project.path(), "mcpServers": []}),
                );
                let (mut shown, mut asks) = (0, Vec::new());
                while shown < card.events.len() || asks.len() < open {
                    let message = next_message(&mut host.host);
                    if message["method"] == "_kaidera/allow" {
                        asks.push(message);
                    } else if message["params"]["update"]["sessionUpdate"] == "session_info_update"
                    {
                        assert_eq!(event(&message), &card.events[shown], "{message}");
                        host.events.push(event(&message).clone());
                        shown += 1;
                    }
                }
                for ask in &asks {
                    host.approve(ask, &providers);
                }
                asks
            };
            let mut replay = Card::connect(home, &providers);
            reopen(&mut replay, 0);
            // No member is asked before NUVO knows it can save the answer; the person reads why.
            let mut paid = 0;
            let notice = loop {
                let message = next_message(&mut replay.host);
                if ["_kaidera/allow", "_kaidera/usage"]
                    .map(Some)
                    .contains(&message["method"].as_str())
                {
                    paid += 1;
                }
                if message["params"]["update"]["sessionUpdate"] == "agent_message_chunk" {
                    break message["params"]["update"]["content"]["text"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                }
            };
            assert_eq!(
                notice,
                "Check that the save folder is writable and reopen the council because NUVO could not save it. The disk is full. Make room, then go on."
            );
            assert_eq!(
                paid, 0,
                "members were asked on a disk that cannot keep their answers"
            );
            replay.host.child.kill().unwrap();
            replay.host.child.wait().unwrap();
            fs::remove_file(filler).unwrap();
            // After room the council goes on from the two answers that were saved.
            let mut again = Card::connect(home, &providers);
            reopen(&mut again, 2);
            answered(&mut again, &live[2..]);
            again.expect(round(2, "attack", "A", Some("B")));
            assert_eq!(again.until(&providers, "end")["reason"], "agreed");
            again.close();
            // The two whose answers were saved are not asked again for them.
            requests(providers, &[4, 3, 4, 4]);
        },
    );
}

#[test]
fn no_money_and_a_stop_end_with_words() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[..4];
    let stand_ins = providers(live.len(), |_| vec![answer(ANSWER)]);
    let mut card = Card::connect(home.path(), &stand_ins);
    card.start(spec(project.path(), live.len()));
    assert_eq!(card.until(&stand_ins, "round")["part"], "answer");
    let second = card.until(&stand_ins, "round");
    assert_eq!(second["part"], "attack");
    assert_eq!(second["round"], 2);
    for seat in live {
        card.expect(member(seat, "attack", "asking"));
    }
    let asks = card.allowances(live);
    card.answer_allowance(&asks[0], json!({"allow": false, "reason": "budget"}));
    let end = card.until(&[], "end");
    assert_eq!(end["reason"], "money");
    assert_eq!(
        plain_sentence(&end["message"]),
        "The money for this council is used up."
    );
    document(
        &card.events[card.events.len() - 2],
        0,
        "partial",
        "No decision was drafted.",
    );
    let calls = reopen_completed(card, home.path(), project.path(), &stand_ins);
    usage(&calls, &[(1, 10, 2); 4]);
    requests(stand_ins, &[1, 1, 1, 1]);

    let (held_a, started_a, release_a) = hold();
    let (held_b, started_b, release_b) = hold();
    let stand_ins: Vec<_> = live
        .iter()
        .zip([held_a, held_b, answer(ANSWER), answer(ANSWER)])
        .map(|(seat, say)| Provider::start(seat, vec![say]))
        .collect();
    let mut card = Card::connect(home.path(), &stand_ins);
    card.start(spec(project.path(), live.len()));
    initial(&mut card, live);
    let asks = card.allowances(live);
    for ask in &asks[..2] {
        card.approve(ask, &stand_ins);
    }
    started_a.recv_timeout(WAIT).unwrap();
    started_b.recv_timeout(WAIT).unwrap();
    card.host.send(&json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": card.session},
    }));
    // An approval already on its way from the app must not send another request after Stop.
    for ask in &asks[2..] {
        card.answer_allowance(ask, json!({"allow": true}));
    }
    let end = card.until(&[], "end");
    assert_eq!(end["reason"], "stopped");
    assert_eq!(
        plain_sentence(&end["message"]),
        "The council stopped and you can reopen its record."
    );
    let tail = &card.events[5..];
    for (seat, event) in live.iter().zip(tail) {
        let mut expected = member(seat, "answer", "cancelled");
        expected["number"] = event["number"].clone();
        assert_eq!(event, &expected);
    }
    assert_eq!(tail.len(), 6);
    document(&tail[4], 0, "partial", "No decision was drafted.");
    let calls = reopen_completed(card, home.path(), project.path(), &stand_ins);
    drop((release_a, release_b));
    // Both were taken and then stopped before the provider said its numbers: NUVO counts itself.
    let mut stopped: Vec<_> = calls.iter().map(|call| call["model"].clone()).collect();
    stopped.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    assert_eq!(stopped, [model_id("A"), model_id("B")]);
    for call in &calls {
        assert_eq!(call["estimated"], true);
        assert!(call["inputTokens"].as_u64().unwrap() > 0);
    }
    requests(stand_ins, &[1, 1, 0, 0]);
}

#[test]
fn a_start_that_cannot_work_costs_nothing() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let stand_ins = providers(4, |_| Vec::new());
    let mut card = Card::connect(home.path(), &stand_ins);
    let valid = spec(project.path(), 4);
    let mut one_maker = valid.clone();
    for member in one_maker["_meta"][META]["members"].as_array_mut().unwrap() {
        member["maker"] = json!("first");
    }
    let mut small = valid.clone();
    small["_meta"][META]["members"][0]["model"] = json!(format!("{}-small", model_id("A")));
    let mut missing = valid.clone();
    missing["_meta"][META]["files"] = json!(["missing.txt"]);
    let mut copied = valid.clone();
    fs::write(project.path().join(".env"), "KEY=brindlewort\n").unwrap();
    fs::write(project.path().join("copied.txt"), "KEY=brindlewort\n").unwrap();
    copied["_meta"][META]["files"] = json!(["copied.txt"]);
    let mut outside = valid;
    let private = home.path().join("outside.txt");
    fs::write(&private, "Outside the project.").unwrap();
    symlink(private, project.path().join("linked.txt")).unwrap();
    outside["_meta"][META]["files"] = json!(["linked.txt"]);
    for (start, clue) in [
        (spec(project.path(), 3), "at least 4"),
        (one_maker, "two makers"),
        (small, "window"),
        (missing, "readable"),
        (copied, "readable"),
        (outside, "inside"),
    ] {
        let reply = card.new_result(start);
        let message = plain_sentence(&reply["error"]["message"]);
        assert!(message.contains(clue), "{message}");
        assert!(reply.get("result").is_none());
    }
    assert!(card.events.is_empty());
    assert!(card.close().is_empty());
    requests(stand_ins, &[0; 4]);
}

#[test]
fn a_member_that_fails_does_not_end_it() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[2..5];
    let stand_ins = providers(5, |seat| match seat {
        // A fault that no second try can help.
        "A" => vec![Say::Refuse(400)],
        "B" => vec![answer(INVALID), answer(INVALID)],
        _ => script(seat, live, Debate::Agree),
    });
    let mut card = Card::connect(home.path(), &stand_ins);
    card.start(spec(project.path(), stand_ins.len()));
    let end = card.until(&stand_ins, "end");
    assert_eq!(end["reason"], "agreed");
    assert_eq!(end["dropped"], json!(["A", "B"]));
    assert_eq!(end["signed"], json!(live));

    let mut dropped: Vec<_> = card
        .events
        .iter()
        .filter(|e| e["state"] == "dropped")
        .cloned()
        .collect();
    assert_eq!(dropped.len(), 2);
    dropped.sort_by(|a, b| a["member"].as_str().cmp(&b["member"].as_str()));
    for ((seat, why), mut event) in [("A", "transport"), ("B", "invalid")]
        .into_iter()
        .zip(dropped)
    {
        event.as_object_mut().unwrap().remove("number");
        let mut expected = member(seat, "answer", "dropped");
        expected["reason"] = json!(why);
        assert_eq!(event, expected);
    }
    assert_eq!(
        card.events
            .iter()
            .filter(|e| e["state"] == "retrying")
            .map(|e| &e["member"])
            .collect::<Vec<_>>(),
        [&json!("B")]
    );
    let final_doc = &card.events[card.events.len() - 2];
    assert_eq!(final_doc["type"], "document");
    assert_eq!(final_doc["writer"], "C");
    assert_eq!(final_doc["status"], "final");
    usage(
        &card.close(),
        // The provider of A refused the request, so nothing was used there.
        &[(0, 0, 0), (2, 10, 2), (4, 10, 2), (3, 10, 2), (3, 10, 2)],
    );
    requests(stand_ins, &[1, 2, 4, 3, 3]);
}

/// The network of a laptop is away for a moment: nobody is out for that, before the answer or in
/// the middle of it. What the broken call may cost is counted.
#[test]
fn a_broken_connection_is_tried_again_and_nobody_is_out() {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let live = &SEATS[..4];
    let stand_ins = providers(4, |seat| {
        let mut says = script(seat, live, Debate::Agree);
        match seat {
            "A" => says.insert(0, Say::Bytes(Vec::new())),
            "B" => says.insert(
                1,
                cut(&[json!({"choices": [{"delta": {"content": "!line A bounded"}}]})]),
            ),
            "C" => says.insert(0, Say::Refuse(503)),
            _ => {}
        }
        says
    });
    let asked: usize = SEATS[..4]
        .iter()
        .map(|seat| script(seat, live, Debate::Agree).len())
        .sum();
    let mut card = Card::connect(home.path(), &stand_ins);
    card.start(spec(project.path(), stand_ins.len()));
    let end = card.until(&stand_ins, "end");
    assert_eq!(end["reason"], "agreed", "{end}");
    assert_eq!(end["dropped"], json!([]));
    assert_eq!(end["signed"], json!(live));
    assert!(card.events.iter().all(|event| event["state"] != "dropped"));
    let calls = card.close();
    assert_eq!(calls.len(), asked + 1, "the answers and the one that broke");
    let broken: Vec<_> = calls
        .iter()
        .filter(|call| call["estimated"] == true)
        .collect();
    assert_eq!(broken.len(), 1);
    assert_eq!(broken[0]["model"], model_id("B"));
    let made: usize = stand_ins
        .into_iter()
        .zip(SEATS)
        .map(|(member, seat)| member.requests(seat).len())
        .sum();
    assert_eq!(made, asked + 3);
}

/// A person's own plan takes the same questions, without the limit that OpenAI refuses there.
#[test]
fn a_member_on_the_chatgpt_plan_answers_like_the_others() {
    let (home, project, data) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let live = &SEATS[..4];
    let mut stand_ins = providers(4, |seat| script(seat, live, Debate::Agree));
    let (member, address) = Provider::on_plan("A", script("A", live, Debate::Agree), data.path());
    stand_ins[0] = member;
    let mut card = Card::connect_with(home.path(), &stand_ins, &[stand_in(&address)]);
    let file = data.path().join("nuvo/credentials-chatgpt.json");
    let good = fs::read_to_string(&file).unwrap();
    // As it stands after a sign-out, and after a sign-in without the right to the plan.
    for (field, value) in [("access_token", json!("")), ("scopes", json!(["openid"]))] {
        let mut record: Value = serde_json::from_str(&good).unwrap();
        record[field] = value;
        fs::write(&file, record.to_string()).unwrap();
        let refused = card.new_result(spec(project.path(), stand_ins.len()));
        let why = refused["error"]["message"].as_str().unwrap();
        assert!(why.contains("Sign in to the plan"), "{refused}");
    }
    fs::write(&file, good).unwrap();
    card.start(spec(project.path(), stand_ins.len()));
    let end = card.until(&stand_ins, "end");
    assert_eq!(end["reason"], "agreed", "{end}");
    assert_eq!(end["signed"], json!(live), "{end}");
    card.close();
    let asked = requests(stand_ins, &[4, 3, 3, 3]);
    for body in &asked[0] {
        fits(body);
        assert!(body.get("tools").is_none(), "{body}");
    }
}

/// The provider's filter stops a member at the signature. It is asked no second time, the others
/// sign without it, and the person reads what the provider said.
#[test]
fn the_person_reads_what_a_filter_or_a_model_said() {
    // The key stands where a message cut at 300 characters would show its first half.
    let long = |key: &str| {
        let words = "Response content blocked by label 'Jailbreak'. ";
        format!(
            "{words}{}{key} was used. Ask your administrator.",
            "x".repeat(245)
        )
    };
    let refusal = "I can’t help with that. Ask somebody else?".to_owned();
    for (reason, said, shown, before, who) in [
        (
            "filtered",
            long(KEY),
            long("[key removed]"),
            "the provider's filter stopped its answer",
            "The provider",
        ),
        (
            "refused",
            refusal.clone(),
            refusal,
            "it refused to answer",
            "The member",
        ),
    ] {
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let live = &SEATS[..4];
        let stand_ins = providers(4, |seat| {
            let mut answers = script(seat, live, Debate::Settle);
            if seat == "D" {
                let choice = if reason == "filtered" {
                    json!({"index": 0, "finish_reason": "content_filter",
                        "content_filter_results": {"error": {"code": "content_filter", "message": said}}})
                } else {
                    json!({"index": 0, "delta": {"refusal": said}, "finish_reason": "stop"})
                };
                *answers.last_mut().unwrap() = Say::Events(vec![json!({"choices": [choice]})]);
            }
            answers
        });
        let mut card = Card::connect(home.path(), &stand_ins);
        card.start(spec(project.path(), 4));
        let end = card.until(&stand_ins, "end");
        let safety = json!({"reason": "safety", "dropped": ["D"], "signed": [], "member": "D",
            "part": "sign", "round": 3, "why": reason});
        for (name, value) in safety.as_object().unwrap() {
            assert_eq!(&end[name], value, "{end}");
        }
        let mut dropped = card.events.iter().filter(|e| e["state"] == "dropped");
        let gone = dropped.next().unwrap();
        assert_eq!(
            (&gone["member"], &gone["reason"], &gone["message"]),
            (&json!("D"), &json!(reason), &json!(shown))
        );
        assert!(dropped.next().is_none());
        let document = &card.events[card.events.len() - 2];
        assert_eq!(document["status"], "stopped");
        let document = document["text"].as_str().unwrap();
        let line = format!(
            "Member D was stopped in round 3 while it read the draft to sign it: {before}. {who} said: “{shown}”"
        );
        assert!(document.contains(&line), "{document}");
        assert!(end["message"].as_str().unwrap().contains(&line), "{end}");
        card.close();
        // The others were asked to sign at the same moment, and nobody was asked behind the stop.
        let asked: Vec<_> = stand_ins
            .into_iter()
            .zip(SEATS)
            .map(|(p, seat)| p.requests(seat).len())
            .collect();
        assert!(asked[3] == 3 && asked.iter().all(|n| *n <= 4), "{asked:?}");
    }
}
