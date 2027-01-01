// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::*;

const TASK: &str =
    "Fix the wrong answer in answer.txt and run the project test to show that it is correct.";
const BEFORE: &str = "wrong\n";
const FIRST: &str = "almost\n";
const FIXED: &str = "correct\n";
const LEADER: &str = "a/lead";
const PARTNER: &str = "b/peer";
const MONEY: &str = "The money for this message is used up.";
const CHECKS: [&str; 3] = [
    "Asks for a repair.\n\nanswer.txt:1 still has the wrong value.",
    "Asks for a repair.\n\nanswer.txt:1 still fails the project test.",
    "Asks for a repair.\n\nanswer.txt:1 needs the exact expected value.",
];
const DRAFT: &str = "The first edit is ready.";
const REPAIRED: &str = "The corrected value passes the project test.";
const TAKEN: &str = "I restored the expected value and the test passes.";
const NEXT: &str = "The chat is ready for another task.";
const ACCEPTED: &str = "Found nothing that needs a repair.\n\nThe value is correct.";
const MAKEFILE: &str = "test:\n\t@cat answer.txt\n\t@grep -qx correct answer.txt\n\
                        check:\n\t@touch check-only.txt\n\t@cat answer.txt\n\t@grep -qx correct answer.txt\n";
const TIMEOUT: Duration = Duration::from_secs(10);

type Script = Vec<(&'static str, Say)>;

struct Grant {
    purpose: Value,
    arrived: mpsc::Sender<()>,
}

struct Provider {
    account: Value,
    id: &'static str,
    grants: mpsc::Sender<Grant>,
    seen: Receiver<(String, Value)>,
}

impl Provider {
    fn start(id: &'static str, script: Script, met: mpsc::Sender<()>, other: Receiver<()>) -> Self {
        let (account_id, model_id) = id.split_once('/').unwrap();
        let (grants, allowed) = mpsc::channel::<Grant>();
        let (mut purposes, mut answers): (Vec<_>, Vec<_>) = script.into_iter().unzip();
        // Keep listening for an extra request after the last expected one.
        purposes.push("unexpected");
        answers.push(Say::Refuse(400));
        let mut purposes = purposes.into_iter();
        let mut meeting = Some((met, other));
        let (url, seen) = scripted::model_with(answers, move |_, body, answer| {
            assert_eq!(body["model"], model_id);
            let purpose = purposes.next().unwrap();
            if purpose == "unexpected" {
                return answer;
            }
            if purpose != "solo" {
                let grant = allowed
                    .try_recv()
                    .expect("HTTP request before the app allowed it");
                assert_eq!(grant.purpose, purpose);
                grant.arrived.send(()).unwrap();
            } else {
                assert!(allowed.try_recv().is_err());
            }
            if purpose == "look"
                && let Some((met, other)) = meeting.take()
            {
                met.send(()).unwrap();
                other
                    .recv_timeout(TIMEOUT)
                    .expect("the other look must reach its provider");
            }
            answer
        });
        Self {
            account: account(
                account_id,
                &url,
                json!({}),
                json!([{"id":model_id,"label":model_id,"format":"openai-chat-completions"}]),
            ),
            id,
            grants,
            seen,
        }
    }

    fn requests(&self, count: usize) -> Vec<Value> {
        let requests = (0..count)
            .map(|_| self.seen.recv_timeout(TIMEOUT).unwrap().1)
            .collect();
        assert!(
            self.seen.try_recv().is_err(),
            "unexpected request to {}",
            self.id
        );
        requests
    }
}

struct App {
    home: tempfile::TempDir,
    project: tempfile::TempDir,
    host: Host,
    session: String,
    leader: Provider,
    partner: Provider,
}

impl App {
    fn new(leader: Script, partner: Script) -> Self {
        Self::new_as(leader, partner, Some("full"))
    }

    fn new_as(leader: Script, partner: Script, way: Option<&str>) -> Self {
        let (lead_met, lead_arrived) = mpsc::channel();
        let (peer_met, peer_arrived) = mpsc::channel();
        let leader = Provider::start(LEADER, leader, lead_met, peer_arrived);
        let partner = Provider::start(PARTNER, partner, peer_met, lead_arrived);
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let path = project.path();
        review_git(path, &["init", "--quiet"]);
        fs::write(path.join("answer.txt"), BEFORE).unwrap();
        fs::write(path.join("Makefile"), MAKEFILE).unwrap();
        review_git(path, &["add", "answer.txt", "Makefile"]);
        review_git(path, &["commit", "--quiet", "-m", "Start"]);
        fs::write(path.join("personal.txt"), "A private draft.\n").unwrap();
        fs::write(path.join(".env"), "# Fixture without credentials\n").unwrap();
        let mut host = Self::connect_as(home.path(), &leader, &partner, way);
        let session = host.open(path);
        assert!(choose_model(&mut host, &session, LEADER)["result"].is_object());
        Self {
            home,
            project,
            host,
            session,
            leader,
            partner,
        }
    }

    fn connect(home: &Path, leader: &Provider, partner: &Provider) -> Host {
        Self::connect_as(home, leader, partner, Some("full"))
    }

    fn connect_as(home: &Path, leader: &Provider, partner: &Provider, way: Option<&str>) -> Host {
        let way: Vec<_> = way.map(|way| ("NUVO_FUSION", way)).into_iter().collect();
        let mut host = Host::launch(home, None, &way);
        let hello = host.request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{"_meta":{
                "kaidera/partner":true,"kaidera/activity":true
            }}}),
            "no",
        );
        assert!(hello.result["result"].is_object());
        for provider in [leader, partner] {
            assert!(set_account(&mut host, &provider.account)["result"].is_object());
        }
        host
    }

    fn pair(&mut self) {
        let chosen = choose_partner(&mut self.host, &self.session, PARTNER);
        assert_eq!(
            chosen["result"]["configOptions"][1]["currentValue"],
            PARTNER
        );
    }

    fn prompt(&mut self, text: &str, interrupt: Interrupt<'_>) -> (Turn, Vec<Value>) {
        let mut asked = Vec::new();
        let mut arrivals = Vec::new();
        let mut at = 0;
        let params = json!({"sessionId":self.session,"prompt":[{"type":"text","text":text}]});
        let turn = self.host.request_with("session/prompt", params, "always", |host, msg| {
            if let Interrupt::Write(_, _, release) = interrupt
                && msg["id"] == "steer"
            {
                assert_eq!(msg["result"]["outcome"], "injected");
                release.send(()).unwrap();
                return true;
            }
            if msg["method"] != "_kaidera/allow" {
                return false;
            }
            let grant = &msg["params"];
            assert_eq!(grant["sessionId"], self.session);
            asked.push(grant.clone());
            let purpose = grant["purpose"].as_str().unwrap();
            let allow = !(matches!(interrupt, Interrupt::Budget) && purpose == "check");
            if allow {
                let provider = match grant["model"].as_str().unwrap() {
                    LEADER => &self.leader,
                    PARTNER => &self.partner,
                    other => panic!("unexpected model {other}"),
                };
                let (arrived, receive) = mpsc::channel();
                provider.grants.send(Grant { purpose: grant["purpose"].clone(), arrived }).unwrap();
                arrivals.push(receive);
            }
            let result = if allow { json!({"allow":true}) } else { json!({"allow":false,"reason":"budget"}) };
            host.send(&json!({"jsonrpc":"2.0","id":msg["id"],"result":result}));
            if let Interrupt::Write(words, ready, _) = interrupt
                && purpose == "answer"
                && at == 0
            {
                at += 1;
                ready.recv_timeout(TIMEOUT).unwrap();
                let prompt = json!([{"type":"text","text":words}]);
                host.send(&json!({"jsonrpc":"2.0","id":"steer","method":"_session/steering",
                    "params":{"sessionId":self.session,"prompt":prompt}}));
            }
            if let Interrupt::Stop(when, request, ready) = interrupt
                && when == purpose
            {
                at += 1;
                if at == request {
                    for arrival in arrivals.drain(..) {
                        arrival.recv_timeout(TIMEOUT).unwrap();
                    }
                    for stream in ready {
                        stream.recv_timeout(TIMEOUT).unwrap();
                    }
                    host.send(&json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}));
                }
            }
            true
        });
        // Every granted request reached its provider.
        for arrival in arrivals {
            arrival.recv_timeout(TIMEOUT).unwrap();
        }
        (turn, asked)
    }

    fn files(&self, answer: &str) {
        let path = self.project.path();
        assert_eq!(fs::read_to_string(path.join("answer.txt")).unwrap(), answer);
        assert_eq!(fs::read_to_string(path.join("Makefile")).unwrap(), MAKEFILE);
        assert_eq!(
            fs::read_to_string(path.join("personal.txt")).unwrap(),
            "A private draft.\n"
        );
        assert_eq!(
            fs::read_to_string(path.join(".env")).unwrap(),
            "# Fixture without credentials\n"
        );
        assert!(!path.join("check-only.txt").exists());
    }

    fn exchange(&mut self, session: &str) -> Value {
        self.host
            .request(
                "_kaidera/fusion/exchange",
                json!({"sessionId":session}),
                "no",
            )
            .result
    }

    fn reopen(self) -> Turn {
        self.host.stop();
        let mut host = Self::connect(self.home.path(), &self.leader, &self.partner);
        let replay = load(&mut host, &self.session, self.project.path());
        let options = &replay.result["result"]["configOptions"];
        assert_eq!(options[0]["currentValue"], LEADER);
        assert_eq!(options[1]["currentValue"], PARTNER);
        assert!(replay.calls.is_empty() && replay.asked.is_empty());
        assert!(!host.stop().contains("\"method\":\"_kaidera/allow\""));
        self.leader.requests(0);
        self.partner.requests(0);
        replay
    }
}

enum Interrupt<'a> {
    None,
    Budget,
    Stop(&'static str, usize, &'a [Receiver<()>]),
    /// The person writes this while the first answer is under way.
    Write(&'static str, &'a Receiver<()>, &'a mpsc::Sender<()>),
}

fn opening() -> (Script, Script) {
    (
        vec![
            ("look", Say::Text("The value is in answer.txt.")),
            ("talk", Say::Text("Set the value and run the test.")),
        ],
        vec![
            ("look", Say::Text("The Makefile has a test target.")),
            (
                "talk",
                Say::Text("Use the exact value expected by the test."),
            ),
        ],
    )
}

fn edit(old: &str, new: &str) -> Say {
    Say::Call(
        "edit",
        json!({"path":"answer.txt","edits":[{"oldText":old,"newText":new}]}),
    )
}

fn bash(command: &str) -> Say {
    Say::Call("bash", json!({"command":command}))
}

fn work(old: &str, new: &str, answer: &'static str) -> Script {
    vec![
        ("answer", edit(old, new)),
        ("answer", bash("make test")),
        ("answer", Say::Text(answer)),
    ]
}

fn check(text: &'static str) -> Script {
    vec![("check", bash("make check")), ("check", Say::Text(text))]
}

fn step(update: &Value) -> Option<&Value> {
    update.get("_meta")?.get("kaidera/step")
}

fn begins(turn: &Turn) -> Vec<&Value> {
    turn.updates
        .iter()
        .filter(|u| step(u).is_some() && u["sessionUpdate"] == "tool_call")
        .collect()
}

fn stop_reason(turn: &Turn, reason: &str) {
    assert_eq!(
        turn.result["result"]["stopReason"], reason,
        "{}",
        turn.result
    );
}

fn expected_rows(turn: &Turn, expected: &[(&str, &str, u32, &str, &str)]) {
    let rows = begins(turn);
    assert_eq!(rows.len(), expected.len());
    let turn_id = rows[0]["_meta"]["kaidera/step"]["turn"].as_str().unwrap();
    assert!(!turn_id.is_empty());
    let mut ids = std::collections::HashSet::new();
    for (begin, &(name, model, attempt, status, text)) in rows.into_iter().zip(expected) {
        let id = begin["toolCallId"].as_str().unwrap();
        assert!(ids.insert(id));
        assert_eq!(begin["status"], "in_progress");
        assert_eq!(begin["kind"], "think");
        assert!(begin.get("name").is_none());
        let title = match name {
            "look" => "Look",
            "talk" => "Talk",
            "help" => "Help",
            "check" => "Check",
            "takeover" => "Takeover",
            "result" => "Result",
            _ => unreachable!(),
        };
        if name == "result" {
            assert_eq!(begin["title"], title);
        } else {
            let model_id = model.split_once('/').unwrap().1;
            assert_eq!(begin["title"], format!("{title} by {model_id}"));
        }
        let mark = json!({"turn":turn_id,"step":name,"model":model,"attempt":attempt});
        assert_eq!(step(begin).unwrap(), &mark);
        let later = |u: &&Value| u["toolCallId"] == id && u["sessionUpdate"] == "tool_call_update";
        let ends: Vec<_> = turn.updates.iter().filter(later).collect();
        assert_eq!(ends.len(), 1);
        let end = ends[0];
        assert_eq!(step(end).unwrap(), &mark);
        assert_eq!(end["status"], status);
        assert_eq!(end["content"][0]["content"]["text"], text);
        let start_at = turn.updates.iter().position(|u| u == begin).unwrap();
        let end_at = turn.updates.iter().position(|u| u == end).unwrap();
        assert!(start_at < end_at);
    }
    assert_eq!(
        turn.updates.iter().filter(|u| step(u).is_some()).count(),
        expected.len() * 2
    );
}

const OPENING_ROWS: [(&str, &str, u32, &str, &str); 4] = [
    (
        "look",
        LEADER,
        1,
        "completed",
        "The value is in answer.txt.",
    ),
    (
        "look",
        PARTNER,
        1,
        "completed",
        "The Makefile has a test target.",
    ),
    (
        "talk",
        PARTNER,
        1,
        "completed",
        "Use the exact value expected by the test.",
    ),
    (
        "talk",
        LEADER,
        1,
        "completed",
        "Set the value and run the test.",
    ),
];

fn timeline(turn: &Turn) -> Vec<Value> {
    let mut visible = Vec::new();
    let mut takeover = false;
    for u in &turn.updates {
        if u["sessionUpdate"] == "tool_call" {
            takeover |= step(u).is_some_and(|mark| mark["step"] == "takeover");
            let end = turn
                .updates
                .iter()
                .find(|end| {
                    end["sessionUpdate"] == "tool_call_update"
                        && end["toolCallId"] == u["toolCallId"]
                        && matches!(end["status"].as_str(), Some("completed" | "failed"))
                })
                .unwrap();
            // Replay can deliver a row whole, even though its live updates overlapped another row.
            // An ordinary edit replays as a receipt. The takeover rows keep their displayed diff.
            if u["name"] == "edit" && !takeover {
                visible.push(json!([u, end["status"]]));
            } else {
                visible.push(json!([u, end]));
            }
        } else if u["sessionUpdate"] == "agent_message_chunk" {
            visible.push(u.clone());
        }
    }
    visible
}

fn assert_replay(live: &Turn, replay: &Turn, answer: &str) {
    assert_eq!(replay.text("user_message_chunk"), TASK);
    for turn in [live, replay] {
        assert_eq!(turn.text("agent_message_chunk"), answer);
        let transcript = serde_json::to_string(&turn.updates).unwrap();
        for private in ["[From NUVO", "HELP Which", "HANDOVER I", DRAFT] {
            assert!(
                !transcript.contains(private),
                "{private} appeared in the chat"
            );
        }
        assert_eq!(timeline(turn).last().unwrap()["content"]["text"], answer);
    }
    assert_eq!(timeline(replay), timeline(live));
}

fn usage(turn: &Turn, asked: &[Value], unpaid: usize) {
    let pair = |v: &Value| (v["model"].to_string(), v["purpose"].to_string());
    let mut granted: Vec<_> = asked[..asked.len() - unpaid].iter().map(pair).collect();
    let mut reported: Vec<_> = counted(&turn.calls).iter().map(pair).collect();
    granted.sort_unstable();
    reported.sort_unstable();
    assert_eq!(reported, granted);
    for call in &turn.calls {
        assert_eq!(call["inputTokens"], 10);
        assert_eq!(call["outputTokens"], 2);
    }
}

fn last_tool(request: &Value) -> &str {
    let message = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(message["role"], "tool");
    message["content"].as_str().unwrap()
}

#[test]
fn a_joint_message_is_seen_and_opens_again_the_same() {
    let (mut lead, mut peer) = opening();
    lead.push((
        "answer",
        Say::Text("HELP Which value should the test assert?"),
    ));
    lead.extend(work(BEFORE, FIRST, DRAFT));
    lead.extend(work(FIRST, FIXED, REPAIRED));
    peer.push((
        "help",
        Say::Text("Read the expected value in the Makefile."),
    ));
    peer.extend(check("answer.txt:1 still has the wrong value.\nREPAIR"));
    peer.extend(check("The exact value passes.\nACCEPT"));
    let mut app = App::new(lead, peer);
    app.pair();
    let (live, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&live, "end_turn");
    usage(&live, &asked, 0);
    let lead = app.leader.requests(9);
    let peer = app.partner.requests(7);
    assert!(last_tool(&lead[5]).starts_with("almost\n"));
    assert!(last_tool(&lead[5]).ends_with("[exit 2]"));
    assert_eq!(last_tool(&lead[8]), "correct");
    assert!(last_tool(&peer[4]).starts_with("almost\n"));
    assert!(last_tool(&peer[4]).ends_with("[exit 2]"));
    assert_eq!(last_tool(&peer[6]), "correct");
    assert!(!serde_json::to_string(&peer).unwrap().contains(DRAFT));
    assert!(!serde_json::to_string(&peer).unwrap().contains(REPAIRED));
    let findings = lead[6]["messages"].to_string();
    assert!(findings.contains("answer.txt:1 still has the wrong value."));
    assert!(!findings.contains("Asks for a repair."));
    app.files(FIXED);
    let mut rows = OPENING_ROWS.to_vec();
    rows.extend([
        (
            "help",
            PARTNER,
            1,
            "completed",
            "Read the expected value in the Makefile.",
        ),
        ("check", PARTNER, 1, "completed", CHECKS[0]),
        (
            "check",
            PARTNER,
            2,
            "completed",
            "Found nothing that needs a repair.\n\nThe exact value passes.",
        ),
    ]);
    expected_rows(&live, &rows);
    let events: Vec<_> = live.updates.iter().filter(|u| step(u).is_some()).collect();
    assert_eq!(events[0]["status"], "in_progress");
    assert_eq!(events[1]["status"], "in_progress");
    assert_eq!(events[2]["toolCallId"], events[0]["toolCallId"]);
    assert_eq!(events[3]["toolCallId"], events[1]["toolCallId"]);
    for pair in events[4..].as_chunks::<2>().0 {
        assert_eq!(pair[0]["toolCallId"], pair[1]["toolCallId"]);
    }
    assert_eq!(
        call_order(&live),
        [
            "look", "look", "talk", "talk", "help", "edit", "bash", "check", "edit", "bash",
            "check"
        ]
    );
    assert_replay(&live, &app.reopen(), REPAIRED);
}

fn call_order(turn: &Turn) -> Vec<&str> {
    turn.updates
        .iter()
        .filter(|update| update["sessionUpdate"] == "tool_call")
        .map(|update| {
            step(update)
                .map_or(&update["name"], |mark| &mark["step"])
                .as_str()
                .unwrap()
        })
        .collect()
}

fn takeover_scripts() -> (Script, Script) {
    let (mut lead, mut peer) = opening();
    for (old, new, test) in [
        (BEFORE, "first\n", "make test CASE=first"),
        ("first\n", "second\n", "make test CASE=second"),
        ("second\n", "third\n", "make test CASE=third"),
    ] {
        lead.extend([
            ("answer", edit(old, new)),
            ("answer", bash(test)),
            ("answer", Say::Text(DRAFT)),
        ]);
    }
    for red in [
        "answer.txt:1 still has the wrong value.\nREPAIR",
        "answer.txt:1 still fails the project test.\nREPAIR",
        "answer.txt:1 needs the exact expected value.\nREPAIR",
    ] {
        peer.extend(check(red));
    }
    peer.extend([
        ("takeover", edit(BEFORE, FIXED)),
        ("takeover", bash("make test")),
        ("takeover", Say::Text(TAKEN)),
    ]);
    (lead, peer)
}

/// KOS offers the partner in the chat. Without a word more the two only work and check.
#[test]
fn a_partner_chosen_in_the_app_checks_and_does_not_look_or_talk_first() {
    for way in [None, Some("check")] {
        let mut app = App::new_as(
            work("wrong", "correct", DRAFT),
            check("The value is correct.\nACCEPT"),
            way,
        );
        app.pair();
        let (turn, asked) = app.prompt(TASK, Interrupt::None);
        stop_reason(&turn, "end_turn");
        let purposes: Vec<_> = asked.iter().map(|grant| &grant["purpose"]).collect();
        assert_eq!(
            purposes,
            ["answer", "answer", "answer", "check", "check"],
            "{way:?}"
        );
        expected_rows(&turn, &[("check", PARTNER, 1, "completed", ACCEPTED)]);
        app.files(FIXED);
        let work = &app.leader.requests(3)[0];
        assert!(!work.to_string().contains("HELP"), "{work}");
        app.partner.requests(2);
        app.host.stop();
    }
    // A word it does not know is said, and no model is asked.
    let mut app = App::new_as(vec![], vec![], Some("bogus"));
    app.pair();
    let (turn, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    assert!(asked.is_empty());
    assert!(
        turn.updates
            .iter()
            .any(|u| u.to_string().contains("Set NUVO_FUSION to check or full."))
    );
    app.leader.requests(0);
    app.partner.requests(0);
    app.files(BEFORE);
}

/// The project has a copy of a private file, and the leading model makes another one. The partner
/// gets neither: not in the change, not in its copy of the project, and not with a tool.
#[test]
fn a_partner_gets_no_copy_of_a_private_file() {
    let (mut leader, _) = opening();
    leader.push(("answer", edit("wrong", "correct")));
    leader.push(("answer", bash("bash prepare")));
    leader.push(("answer", Say::Text(DRAFT)));
    let partner = vec![
        ("look", Say::Call("read", json!({"path":"earlier.txt"}))),
        ("look", bash("cat earlier.txt")),
        ("look", Say::Text("The Makefile has a test target.")),
        ("talk", Say::Text("Use the exact value.")),
        ("check", bash("cat earlier.txt later.txt answer.txt")),
        ("check", Say::Text("The value is correct.\nACCEPT")),
    ];
    let mut app = App::new(leader, partner);
    let path = app.project.path();
    fs::copy(path.join(".env"), path.join("earlier.txt")).unwrap();
    fs::write(path.join("prepare"), "cp .env later.txt\n").unwrap();
    app.pair();
    let (turn, _) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    assert!(app.project.path().join("later.txt").exists());
    let asked = app.partner.requests(6);
    let check = asked[5]["messages"].to_string();
    assert!(check.contains("+correct"), "{check}");
    for body in asked {
        let body = body.to_string();
        assert!(!body.contains("Fixture without credentials"), "{body}");
    }
    app.leader.requests(5);
    app.host.stop();
}

/// A private file got an ordinary name. The partner that takes over works in the project itself, so
/// NUVO asks before it opens the file, and before each command as long as the file is there.
#[test]
fn a_partner_that_takes_over_asks_for_a_renamed_private_file() {
    takeover_with_a_renamed_file(false);
}

/// The same for a link that leads out of the project.
#[test]
fn a_partner_that_takes_over_asks_for_a_renamed_private_link() {
    takeover_with_a_renamed_file(true);
}

fn takeover_with_a_renamed_file(link: bool) {
    let (mut lead, mut peer) = takeover_scripts();
    lead.insert(0, ("solo", Say::Text("Ready.")));
    peer.truncate(8);
    peer.extend([
        ("takeover", Say::Call("read", json!({"path":"earlier.txt"}))),
        ("takeover", bash("cat earlier.txt")),
        ("takeover", bash("ls")),
        ("takeover", edit(BEFORE, FIXED)),
        ("takeover", Say::Text(TAKEN)),
    ]);
    let mut app = App::new(lead, peer);
    let outside = tempfile::tempdir().unwrap();
    if link {
        let private = app.project.path().join(".env");
        let place = outside.path().join("shared");
        fs::copy(&private, &place).unwrap();
        fs::remove_file(&private).unwrap();
        std::os::unix::fs::symlink(place, private).unwrap();
    }
    app.prompt("Hello.", Interrupt::None);
    let path = app.project.path();
    fs::rename(path.join(".env"), path.join("earlier.txt")).unwrap();
    app.pair();
    let (turn, _) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    let why = "a file with an ordinary name has the content of one that usually holds secrets";
    let asked: Vec<_> = turn
        .asked
        .iter()
        .filter(|question| question.to_string().contains(why))
        .collect();
    assert_eq!(asked.len(), 3, "{asked:?}");
    for question in asked {
        // The person can say yes once, and never for good.
        assert!(
            !question["options"].to_string().contains("always"),
            "{question}"
        );
    }
    let peer = app.partner.requests(13);
    // This app gave no yes.
    for at in [9, 10, 11] {
        assert!(
            !last_tool(&peer[at]).contains("earlier.txt"),
            "{}",
            peer[at]
        );
    }
    assert_eq!(last_tool(&peer[12]), "Saved answer.txt.\n1\tcorrect\n");
    for body in peer {
        assert!(
            !body.to_string().contains("Fixture without credentials"),
            "{body}"
        );
    }
    app.host.stop();
}

/// Zed and other editors know no partner. There the environment names one, as for an order.
#[test]
fn in_an_app_without_a_partner_the_environment_names_one() {
    for (way, looks) in [(None, false), (Some("check"), false), (Some("full"), true)] {
        let mut script = Vec::new();
        if looks {
            // Both looks are asked at the same time; the same words fit both.
            script.extend(["The value is wrong.", "The value is wrong."].map(Say::Text));
            script.extend(["Change the one word.", "Plan: change the word."].map(Say::Text));
        }
        script.extend([
            edit("wrong", "correct"),
            bash("make test"),
            Say::Text(DRAFT),
            Say::Text("The value is correct.\nACCEPT"),
        ]);
        let calls = script.len();
        let (url, seen) = model(script);
        let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(project.path().join("answer.txt"), BEFORE).unwrap();
        fs::write(project.path().join("Makefile"), MAKEFILE).unwrap();
        let models = json!([{"id":"work/peer","format":"chat_completions"}]).to_string();
        let mut more = vec![
            ("NUVO_MODELS", models.as_str()),
            ("NUVO_PARTNER", "work/peer"),
        ];
        more.extend(way.map(|way| ("NUVO_FUSION", way)));
        let mut host = Host::launch(home.path(), Some((&url, "lead")), &more);
        let session = host.open(project.path());
        let turn = host.prompt(&session, TASK, "once");
        stop_reason(&turn, "end_turn");
        // Such an app counts no money, so it is not asked for any.
        assert!(
            turn.asked
                .iter()
                .all(|asked| asked.get("purpose").is_none())
        );
        assert_eq!(
            fs::read_to_string(project.path().join("answer.txt")).unwrap(),
            FIXED
        );
        let asked: Vec<_> = (0..calls)
            .map(|_| seen.recv_timeout(TIMEOUT).unwrap().1["model"].clone())
            .collect();
        assert_eq!(asked.last().unwrap(), "peer");
        assert_eq!(
            asked.iter().filter(|model| *model == "peer").count(),
            if looks { 3 } else { 1 }
        );
        host.stop();
    }
    // A partner that is not in the list is said, and no model is asked.
    let (url, seen) = model(vec![Say::Refuse(400)]);
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut host = Host::launch(
        home.path(),
        Some((&url, "lead")),
        &[("NUVO_PARTNER", "peer")],
    );
    let session = host.open(project.path());
    let turn = host.prompt(&session, TASK, "allow");
    stop_reason(&turn, "end_turn");
    assert!(
        host.wire
            .contains("Choose a model from NUVO_MODELS for NUVO_PARTNER.")
    );
    assert!(seen.try_recv().is_err());
    host.stop();
}

#[test]
fn a_takeover_is_seen_and_opens_again_the_same() {
    let (lead, peer) = takeover_scripts();
    let mut app = App::new(lead, peer);
    app.pair();
    let (live, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&live, "end_turn");
    usage(&live, &asked, 0);
    let lead = app.leader.requests(11);
    let peer = app.partner.requests(11);
    for at in [4, 7, 10] {
        assert!(last_tool(&lead[at]).contains("[exit 2]"));
    }
    for at in [3, 5, 7] {
        assert!(last_tool(&peer[at]).contains("[exit 2]"));
    }
    assert_eq!(last_tool(&peer[9]), "Saved answer.txt.\n1\tcorrect\n");
    assert_eq!(last_tool(&peer[10]), "correct");
    assert!(
        !peer
            .iter()
            .any(|body| body["messages"].to_string().contains(DRAFT))
    );
    app.files(FIXED);
    let mut rows = OPENING_ROWS.to_vec();
    rows.extend(
        CHECKS
            .into_iter()
            .enumerate()
            .map(|(at, text)| ("check", PARTNER, at as u32 + 1, "completed", text)),
    );
    let result = "Tests that pass: 0 of 3 with lead, 3 of 3 with peer. The work of peer stays.";
    rows.extend([
        ("takeover", PARTNER, 1, "completed", TAKEN),
        ("result", PARTNER, 1, "completed", result),
    ]);
    expected_rows(&live, &rows);
    let takeover = begins(&live)[7];
    let during = live
        .updates
        .iter()
        .skip_while(|u| *u != takeover)
        .skip(1)
        .take_while(|u| u["toolCallId"] != takeover["toolCallId"]);
    let calls: Vec<_> = during
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .map(|u| u["name"].as_str().unwrap())
        .collect();
    assert_eq!(calls, ["edit", "bash"]);
    assert_eq!(
        call_order(&live),
        [
            "look", "look", "talk", "talk", "edit", "bash", "check", "edit", "bash", "check",
            "edit", "bash", "check", "takeover", "edit", "bash", "bash", "bash", "bash", "result"
        ]
    );
    assert_replay(&live, &app.reopen(), TAKEN);
}

#[test]
fn one_press_brings_the_other_result_and_another_one_brings_it_back() {
    let (lead, peer) = takeover_scripts();
    let mut app = App::new(lead, peer);
    app.pair();
    let (turn, _) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    app.files(FIXED);
    let session = app.session.clone();
    assert_eq!(app.exchange(&session)["result"], json!({"stays":LEADER}));
    app.files("third\n");

    app.host.stop();
    app.host = App::connect(app.home.path(), &app.leader, &app.partner);
    let replay = load(&mut app.host, &session, app.project.path());
    assert!(replay.result["result"].is_object());
    app.files("third\n");
    assert_eq!(app.exchange(&session)["result"], json!({"stays":PARTNER}));
    app.files(FIXED);
    app.host.stop();
    app.leader.requests(11);
    app.partner.requests(11);
}

#[test]
fn a_press_that_cannot_work_changes_nothing() {
    const NONE: &str = "There is no other result to take back.";
    const PERSON: &str = "The person's edit.\n";
    let (mut lead, peer) = takeover_scripts();
    let (release, gate) = mpsc::channel();
    lead.push(("answer", Say::GatedText(NEXT, gate)));
    let mut app = App::new(lead, peer);
    app.pair();
    let session = app.session.clone();
    assert_eq!(app.exchange(&session)["error"]["message"], NONE);
    app.files(BEFORE);

    let (turn, _) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    app.files(FIXED);
    let other = app.host.open(app.project.path());
    assert_eq!(app.exchange(&other)["error"]["message"], NONE);
    app.files(FIXED);

    fs::write(app.project.path().join("answer.txt"), PERSON).unwrap();
    assert_eq!(
        app.exchange(&session)["error"]["message"],
        "Files changed outside NUVO's calls, so NUVO stopped the exchange. (answer.txt)"
    );
    app.files(PERSON);
    fs::write(app.project.path().join("answer.txt"), FIXED).unwrap();

    app.host.send(
        &json!({"jsonrpc":"2.0","id":"busy-turn","method":"session/prompt",
        "params":{"sessionId":session,"prompt":[{"type":"text","text":"Go on."}]}}),
    );
    let allow = wait_for(&mut app.host, |message| {
        message["method"] == "_kaidera/allow"
    });
    assert_eq!(allow["params"]["model"], LEADER);
    assert_eq!(allow["params"]["purpose"], "answer");
    let (arrived, receive) = mpsc::channel();
    app.leader
        .grants
        .send(Grant {
            purpose: allow["params"]["purpose"].clone(),
            arrived,
        })
        .unwrap();
    app.host
        .send(&json!({"jsonrpc":"2.0","id":allow["id"],"result":{"allow":true}}));
    receive.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(
        app.exchange(&session)["error"]["message"],
        "NUVO is still answering in this chat."
    );
    app.files(FIXED);
    release.send(()).unwrap();
    let done = wait_for(&mut app.host, |message| message["id"] == "busy-turn");
    assert_eq!(done["result"]["stopReason"], "end_turn");
    assert_eq!(app.exchange(&session)["error"]["message"], NONE);
    app.files(FIXED);
    app.host.stop();
    app.leader.requests(12);
    app.partner.requests(11);
}

#[test]
fn both_models_are_told_whose_files_are_there_after_a_press() {
    const OWN: &str =
        "The person took the other result of the last message. The files are now as you left them.";
    const OTHER: &str = "The person took the other result of the last message. The files are now as the other model left them.";
    for partner_stays in [false, true] {
        let (mut lead, mut peer) = takeover_scripts();
        let (next_lead, next_peer) = opening();
        lead.extend(next_lead);
        lead.push(("answer", Say::Text(NEXT)));
        peer.extend(next_peer);
        let mut app = App::new(lead, peer);
        app.pair();
        let (turn, _) = app.prompt(TASK, Interrupt::None);
        stop_reason(&turn, "end_turn");
        app.leader.requests(11);
        app.partner.requests(11);
        let session = app.session.clone();
        assert_eq!(app.exchange(&session)["result"], json!({"stays":LEADER}));
        if partner_stays {
            assert_eq!(app.exchange(&session)["result"], json!({"stays":PARTNER}));
        }
        app.files(if partner_stays { FIXED } else { "third\n" });
        let (next, _) = app.prompt(TASK, Interrupt::None);
        stop_reason(&next, "end_turn");
        let lead = app.leader.requests(3);
        let peer = app.partner.requests(2);
        let lead_note = if partner_stays { OTHER } else { OWN };
        let peer_note = if partner_stays { OWN } else { OTHER };
        for (request, expected, previous) in [
            (&lead[0], lead_note, peer_note),
            (&peer[0], peer_note, lead_note),
        ] {
            let messages = request["messages"].to_string();
            let last = messages
                .rfind(expected)
                .expect("the current files are named");
            assert!(messages.rfind(previous).is_none_or(|at| at < last));
        }
        app.files(if partner_stays { FIXED } else { "third\n" });
        app.host.stop();
    }
}

#[test]
fn no_money_in_the_middle_ends_with_one_sentence() {
    let (mut lead, peer) = opening();
    lead.extend(work(BEFORE, FIXED, REPAIRED));
    let mut app = App::new(lead, peer);
    app.pair();
    let (turn, asked) = app.prompt(TASK, Interrupt::Budget);
    stop_reason(&turn, "end_turn");
    assert_eq!(
        turn.text("agent_message_chunk"),
        format!("{REPAIRED}\n\n{MONEY}\n")
    );
    assert_eq!(asked.len(), 8);
    assert_eq!(asked.last().unwrap()["purpose"], "check");
    assert_eq!(asked.last().unwrap()["model"], PARTNER);
    usage(&turn, &asked, 1);
    let mut rows = OPENING_ROWS.to_vec();
    rows.push(("check", PARTNER, 1, "failed", MONEY));
    expected_rows(&turn, &rows);
    app.files(FIXED);
    let wire = app.host.stop();
    assert_eq!(
        wire.matches("\"method\":\"_kaidera/allow\"").count(),
        asked.len()
    );
    app.leader.requests(5);
    app.partner.requests(2);
}

#[test]
fn a_partner_stopped_by_its_providers_filter_ends_the_message_with_the_providers_words() {
    let (mut ready, mut releases) = (Vec::new(), Vec::new());
    let lead = vec![
        ("look", hold(&mut ready, &mut releases)),
        ("answer", Say::Text(NEXT)),
    ];
    let error = json!({"error":{"code":"content_filter","message":"Filter fixture"}});
    let mut app = App::new(lead, vec![("look", Say::Error(400, error))]);
    app.pair();
    let (turn, asked) = app.prompt(TASK, Interrupt::None);
    // The leading model was still looking.
    stop_reason(&turn, "refusal");
    drop(releases);
    let said = "The provider declined to answer. The provider says: “Filter fixture” (HTTP 400, content_filter)";
    let cut = "This step was no longer needed because the partner’s provider stopped the turn.";
    expected_rows(
        &turn,
        &[
            ("look", LEADER, 1, "failed", cut),
            ("look", PARTNER, 1, "failed", said),
        ],
    );
    assert_eq!(asked.len(), 2);
    app.files(BEFORE);
    app.leader.requests(1);
    app.partner.requests(1);
    // The person reads it, and the app gets the mark.
    let name = PARTNER.split_once('/').unwrap().1;
    let line = format!(
        "NUVO: {name} was stopped by a filter of its provider, so this message ends here. This can be a false alarm. No model sees this message again. The provider says: “Filter fixture” (HTTP 400, content_filter)"
    );
    assert_eq!(turn.text("agent_message_chunk").trim(), line);
    let stop = json!({"model": PARTNER, "providerEvent": "HTTP 400",
        "providerCode": "content_filter", "providerWords": "Filter fixture", "safetyStop": true});
    let about = &turn.result["result"]["_meta"]["kaidera"];
    assert_eq!(about["partnerStopped"], stop);
    let record = app
        .home
        .path()
        .join(format!("chats/{}.stops.jsonl", app.session));
    let record: Value = serde_json::from_str(&fs::read_to_string(record).unwrap()).unwrap();
    assert_eq!(
        (&record["model"], &record["step"], &record["safetyStop"]),
        (&json!(PARTNER), &json!("look"), &json!(true))
    );
    // The chat goes on, and nobody hears of that message.
    let (next, _) = app.prompt("Can we go on?", Interrupt::None);
    stop_reason(&next, "end_turn");
    assert_eq!(next.text("agent_message_chunk"), NEXT);
    let request = app.leader.requests(1)[0]["messages"].to_string();
    assert!(!request.contains(TASK), "{request}");
    // Also when the chat is opened again.
    let replay = app.reopen().text("agent_message_chunk");
    assert_eq!(replay.matches(&line).count(), 1, "{replay}");
}

/// It had begun to write. NUVO says one thing about it, and nothing of the half work stays.
#[test]
fn a_partner_stopped_while_it_takes_over_is_named_once() {
    let half = json!({"choices": [{"index": 0, "delta": {"content": "Half a word"}}]});
    let filter = json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "content_filter"}]});
    let refusal = json!({"choices": [{"index": 0, "delta": {"refusal": "I will not."},
        "finish_reason": "stop"}]});
    let error = json!({"error": {"code": "content_filter", "message": "Filter fixture"}});
    for (events, what) in [
        (
            vec![half.clone(), filter],
            "was stopped by a filter of its provider",
        ),
        (vec![refusal], "refused to answer"),
        (vec![half, error], "was stopped by a filter of its provider"),
    ] {
        let (lead, mut peer) = takeover_scripts();
        peer.truncate(peer.len() - 2);
        peer.push(("takeover", Say::Events(events)));
        let mut app = App::new(lead, peer);
        app.pair();
        let (turn, _) = app.prompt(TASK, Interrupt::None);
        stop_reason(&turn, "end_turn");
        let said = turn.text("agent_message_chunk");
        let name = PARTNER.split_once('/').unwrap().1;
        assert!(said.starts_with(&format!("NUVO: {name} {what}")), "{said}");
        for other in ["Half a word", "the provider declined"] {
            assert!(!said.contains(other), "{said}");
        }
        // Only what a filter stopped is hidden, and that is said once.
        let hidden = said.matches("No model sees").count();
        assert_eq!(hidden, usize::from(what.contains("filter")), "{said}");
        app.files("third\n");
        app.leader.requests(11);
        app.partner.requests(10);
        assert_eq!(app.reopen().text("agent_message_chunk"), said);
    }
}

/// Also when the leading model's own provider fails in the same moment.
#[test]
fn the_mark_of_a_stopped_partner_is_there_without_an_answer() {
    let error = json!({"error":{"code":"content_filter","message":"Filter fixture"}});
    let wrong = json!({"error":{"code":"invalid_api_key","message":"Key fixture"}});
    let mut app = App::new(
        vec![("look", Say::Error(401, wrong))],
        vec![("look", Say::Error(400, error))],
    );
    app.pair();
    let (turn, _) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "refusal");
    let stop = &turn.result["result"]["_meta"]["kaidera"]["partnerStopped"];
    assert_eq!(
        (&stop["model"], &stop["safetyStop"]),
        (&json!(PARTNER), &json!(true)),
        "{:?}",
        turn.result
    );
    assert!(turn.text("agent_message_chunk").contains("Filter fixture"));
    app.leader.requests(1);
    app.partner.requests(1);
}

/// The line stays at the head of the answer it belongs to, not before the words in the middle.
#[test]
fn words_in_the_middle_do_not_move_the_line_about_the_partner() {
    let (started, ready) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let first = json!({"choices": [{"delta": {"content": "The first is done."}}]});
    let (mut lead, mut peer) = opening();
    lead.extend([
        ("answer", Say::Gated(vec![first], started, gate)),
        ("answer", edit(BEFORE, FIXED)),
        ("answer", Say::Text("Both are done.")),
    ]);
    let error = json!({"error":{"code":"content_filter","message":"Filter fixture"}});
    peer.push(("check", Say::Error(400, error)));
    let mut app = App::new(lead, peer);
    app.pair();
    let words = Interrupt::Write("And this too.", &ready, &release);
    let (turn, _) = app.prompt(TASK, words);
    stop_reason(&turn, "end_turn");
    let live = turn.text("agent_message_chunk");
    assert!(live.starts_with("The first is done.NUVO: "), "{live}");
    assert!(live.ends_with("\n\nBoth are done."), "{live}");
    app.leader.requests(5);
    app.partner.requests(3);
    let replay = app.reopen();
    assert_eq!(replay.text("agent_message_chunk"), live);
    let order = replay
        .updates
        .iter()
        .filter_map(|update| update["content"]["text"].as_str());
    let order: Vec<_> = order.collect();
    let at = |words: &str| order.iter().position(|text| text.contains(words)).unwrap();
    assert!(at("And this too.") < at("Filter fixture"), "{order:?}");
}

/// The refusal comes at the end, when the leading model has its answer.
#[test]
fn a_partner_that_refuses_the_check_is_named_above_the_finished_answer() {
    let (mut lead, mut peer) = opening();
    lead.extend(work("wrong", "correct", "The value is right now."));
    let refusal = json!({"choices": [{"index": 0, "delta": {"refusal": "I will not judge this."},
        "finish_reason": "stop"}]});
    peer.push(("check", Say::Events(vec![refusal])));
    let mut app = App::new(lead, peer);
    app.pair();
    let (turn, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    assert_eq!(asked.last().unwrap()["purpose"], "check");
    let about = &turn.result["result"]["_meta"]["kaidera"];
    assert_eq!(about["partnerStopped"]["refused"], true, "{about}");
    let said = turn.text("agent_message_chunk");
    let name = PARTNER.split_once('/').unwrap().1;
    let head = format!(
        "NUVO: {name} refused to answer, so this message ends here. This can be a false alarm."
    );
    assert!(said.starts_with(&head), "{said}");
    assert!(said.contains("“I will not judge this.”"), "{said}");
    assert!(said.ends_with("\n\nThe value is right now."), "{said}");
    app.leader.requests(5);
    app.partner.requests(3);
    assert_eq!(app.reopen().text("agent_message_chunk"), said);
}

#[test]
fn a_partner_that_is_gone_is_out_and_the_chat_goes_on() {
    let lead = vec![
        ("look", Say::Text(OPENING_ROWS[0].4)),
        ("answer", Say::Text("I can continue on my own.")),
        ("answer", Say::Text(NEXT)),
    ];
    let peer = vec![
        ("look", Say::RetryAfter(503, json!({}), 0)),
        ("look", Say::Refuse(404)),
    ];
    let mut app = App::new(lead, peer);
    app.pair();
    let (turn, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&turn, "end_turn");
    let name = |model: &str| model.split_once('/').unwrap().1.to_owned();
    let head = format!(
        "NUVO: {} dropped out. Nobody checked the work of {}. The provider does not know this model, or this account may not use it. Choose another model.",
        name(PARTNER),
        name(LEADER)
    );
    let said = turn.text("agent_message_chunk");
    assert_eq!(said, format!("{head}\n\nI can continue on my own."));
    // A fault of the provider is no safety stop.
    let about = &turn.result["result"]["_meta"]["kaidera"];
    assert!(about["partnerStopped"].is_null(), "{about}");
    assert_eq!(asked.len(), 4);
    assert_eq!(asked[3]["model"], LEADER);
    assert_eq!(asked[3]["purpose"], "answer");
    assert_eq!(
        asked
            .iter()
            .filter(|grant| grant["model"] == PARTNER)
            .count(),
        2
    );
    let failed = turn
        .updates
        .iter()
        .find(|u| step(u).is_some() && u["status"] == "failed")
        .unwrap();
    let reason = failed["content"][0]["content"]["text"].as_str().unwrap();
    assert_eq!(
        reason,
        "The provider does not know this model, or this account may not use it. Choose another model."
    );
    expected_rows(
        &turn,
        &[OPENING_ROWS[0], ("look", PARTNER, 1, "failed", reason)],
    );
    let disabled = app.host.request(
        "_kaidera/providers/disable",
        json!({
            "providerId": PARTNER.split_once('/').unwrap().0, "reason":"removed"
        }),
        "no",
    );
    assert!(disabled.result["result"].is_object());
    let (next, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&next, "end_turn");
    assert_eq!(
        next.text("agent_message_chunk"),
        format!(
            "The partner model is unavailable, so the leading model will answer alone.\n{NEXT}"
        )
    );
    assert_eq!(asked.len(), 1);
    assert!(begins(&next).is_empty());
    usage(&next, &asked, 0);
    app.files(BEFORE);
    app.leader.requests(3);
    app.partner.requests(2);
    // It stands there too when the chat is opened again.
    let read = app.reopen().text("agent_message_chunk");
    assert!(read.starts_with(&said), "{read}");
}

#[test]
fn choosing_the_partner_in_the_middle_of_a_chat() {
    const EARLIER: &str = "The expected value belongs in answer.txt.";
    const ANSWER: &str = "I will remember which file holds the value.";
    let (mut lead, peer) = opening();
    lead.insert(0, ("solo", Say::Text(ANSWER)));
    lead.push(("answer", Say::Text("The value has not changed yet.")));
    let mut app = App::new(lead, peer);
    let (first, asked) = app.prompt(EARLIER, Interrupt::None);
    stop_reason(&first, "end_turn");
    assert!(asked.is_empty() && begins(&first).is_empty());
    assert_eq!(first.text("agent_message_chunk"), ANSWER);
    app.pair();
    let (joint, asked) = app.prompt(TASK, Interrupt::None);
    stop_reason(&joint, "end_turn");
    expected_rows(&joint, &OPENING_ROWS);
    usage(&joint, &asked, 0);
    assert_eq!(
        joint.text("agent_message_chunk"),
        "The value has not changed yet."
    );
    let peer = app.partner.requests(2);
    let messages = peer[0]["messages"].as_array().unwrap();
    let recap = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .find(|text| text.contains("oldest first"))
        .expect("the partner's first look has the earlier exchange");
    let history = recap
        .lines()
        .skip_while(|line| !line.contains("oldest first"))
        .nth(1)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(history).unwrap(),
        json!({"said":[
            {"person":EARLIER},{"answer":ANSWER}
        ]})
    );
    assert!(recap.split("\n\n").any(|text| text == TASK));
    app.host.stop();
    app.leader.requests(4);
}

fn hold(ready: &mut Vec<Receiver<()>>, releases: &mut Vec<mpsc::SyncSender<()>>) -> Say {
    let (started, entered) = mpsc::channel();
    let (report, receive) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let (finish, waiting) = mpsc::sync_channel(0);
    std::thread::spawn(move || {
        if entered.recv().is_ok() {
            let _ = report.send(());
            let _ = waiting.recv_timeout(TIMEOUT);
            // Disconnect the finish channel before the provider can finish on timeout.
            drop(waiting);
            let _ = release.send(());
        }
    });
    ready.push(receive);
    releases.push(finish);
    Say::Gated(Vec::new(), started, gate)
}

#[test]
fn stop_in_each_step() {
    for purpose in ["look", "talk", "answer", "check", "takeover"] {
        let (mut ready, mut releases) = (Vec::new(), Vec::new());
        let (mut lead, mut peer) = opening();
        let (at, files) = match purpose {
            "look" => {
                lead = vec![("look", hold(&mut ready, &mut releases))];
                peer = vec![("look", hold(&mut ready, &mut releases))];
                (2, BEFORE)
            }
            "talk" => {
                lead.truncate(1);
                peer[1] = ("talk", hold(&mut ready, &mut releases));
                (1, BEFORE)
            }
            "answer" => {
                lead.extend([
                    ("answer", edit(BEFORE, FIRST)),
                    ("answer", hold(&mut ready, &mut releases)),
                ]);
                (2, FIRST)
            }
            "check" => {
                lead.extend(work(BEFORE, FIXED, REPAIRED));
                peer.push(("check", hold(&mut ready, &mut releases)));
                (1, FIXED)
            }
            "takeover" => {
                lead.extend(work(
                    BEFORE,
                    FIRST,
                    "HANDOVER I could not make the test pass.",
                ));
                peer.extend([
                    ("takeover", edit(BEFORE, FIXED)),
                    ("takeover", hold(&mut ready, &mut releases)),
                ]);
                (2, FIRST)
            }
            _ => unreachable!(),
        };
        let (leader_calls, partner_calls) = (lead.len(), peer.len());
        lead.push(("answer", Say::Text(NEXT)));
        // Files that nobody checked before the stop are checked with the next message.
        let unchecked = matches!(purpose, "answer" | "check");
        if unchecked {
            peer.push(("check", Say::Text("The value is correct.\nACCEPT")));
        }
        let mut app = App::new(lead, peer);
        app.pair();
        let (stopped, asked) = app.prompt(TASK, Interrupt::Stop(purpose, at, &ready));
        stop_reason(&stopped, "cancelled");
        for release in releases {
            release
                .send(())
                .expect("Stop must return cancelled while the provider is still held");
        }
        assert_eq!(asked.len(), leader_calls + partner_calls, "{purpose}");
        let mut rows = match purpose {
            "look" => vec![
                ("look", LEADER, 1, "failed", "Stopped."),
                ("look", PARTNER, 1, "failed", "Stopped."),
            ],
            "talk" => vec![
                OPENING_ROWS[0],
                OPENING_ROWS[1],
                ("talk", PARTNER, 1, "failed", "Stopped."),
            ],
            _ => OPENING_ROWS.to_vec(),
        };
        if matches!(purpose, "check" | "takeover") {
            rows.push((purpose, PARTNER, 1, "failed", "Stopped."));
        }
        expected_rows(&stopped, &rows);
        match purpose {
            "check" => assert_eq!(stopped.text("agent_message_chunk"), REPAIRED),
            "takeover" => assert_eq!(
                stopped.text("agent_message_chunk"),
                "\n\nNUVO: The files are again as lead left them.\n"
            ),
            _ => assert!(stopped.text("agent_message_chunk").is_empty()),
        }
        app.files(files);
        app.leader.requests(leader_calls);
        let peer = app.partner.requests(partner_calls);
        if purpose == "takeover" {
            assert_eq!(
                last_tool(peer.last().unwrap()),
                "Saved answer.txt.\n1\tcorrect\n"
            );
        }
        let id = stopped.result["id"].clone();
        let (next, asked) = app.prompt("Can we go on?", Interrupt::None);
        stop_reason(&next, "end_turn");
        assert_eq!(next.text("agent_message_chunk"), NEXT);
        if unchecked {
            expected_rows(&next, &[("check", PARTNER, 1, "completed", ACCEPTED)]);
        } else {
            assert!(begins(&next).is_empty());
        }
        let more = usize::from(unchecked);
        assert_eq!(asked.len(), 1 + more);
        assert_eq!(asked[0]["model"], LEADER);
        app.files(files);
        let wire = app.host.stop();
        assert_eq!(
            wire.lines()
                .filter(|line| serde_json::from_str::<Value>(line).unwrap()["id"] == id)
                .count(),
            1
        );
        assert_eq!(
            wire.matches("\"method\":\"_kaidera/allow\"").count(),
            leader_calls + partner_calls + 1 + more
        );
        app.leader.requests(1);
        app.partner.requests(more);
        if purpose == "takeover" {
            let mut host = App::connect(app.home.path(), &app.leader, &app.partner);
            let replay = load(&mut host, &app.session, app.project.path());
            assert!(replay.result["result"].is_object());
            let visible = serde_json::to_string(&replay.updates).unwrap();
            assert!(!visible.contains("HANDOVER I"));
            assert!(!visible.contains("[From NUVO"));
            host.stop();
        }
    }
}

#[test]
fn the_partner_does_not_take_over_when_the_leaders_provider_ends_without_a_reason() {
    let (mut lead, partner) = opening();
    lead.push(("answer", Say::Events(vec![json!({"error":{}})])));
    let mut app = App::new(lead, partner);
    app.pair();
    let (turn, _) = app.prompt(TASK, Interrupt::None);
    let said = turn.result["error"]["message"].as_str().unwrap();
    assert!(said.contains("It may have been a filter"), "{said}");
    app.leader.requests(3);
    app.partner.requests(2);
    app.files(BEFORE);
    app.host.stop();
}
