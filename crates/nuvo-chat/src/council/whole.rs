// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use serde_json::Value;

use crate::{client::lock, config::Provider};

use super::{
    engine,
    member::{self, AskError, Conversation, Message},
    run::{self, Host, Record},
    text::{self, SYSTEM},
    types::{
        Choice, End, Event, Failure, Gate, Key, Part, Phase, Rules, Seat, Status, Verb, letter,
    },
};

fn start(n: Seat) -> Record {
    let (state, effects) =
        engine::begin(Rules::default(), (0..n).map(|s| s % 2).collect()).unwrap();
    Record::new(
        "How should an import queue handle bursts without delaying the API?".into(),
        vec![(
            "import.txt".into(),
            "Imports are safe to retry by job ID.".into(),
        )],
        (0..n)
            .map(|s| (format!("account-{s}/model-{s}"), format!("Stand-in {s}")))
            .collect(),
        state,
        effects,
    )
}

#[derive(Default)]
struct Saved {
    count: usize,
    event_count: usize,
    shown: Vec<Event>,
    interruption: Option<Vec<u8>>,
}

#[derive(Default)]
struct Card {
    saved: Mutex<Saved>,
    interrupt_at: usize,
    stop_at: usize,
    stop: AtomicBool,
}

impl Host for Card {
    fn save(&self, record: &Record) -> std::io::Result<()> {
        let mut saved = lock(&self.saved);
        assert!(record.events.starts_with(&saved.shown));
        saved.count += 1;
        saved.event_count = record.events.len();
        if saved.count == self.stop_at {
            self.stop.store(true, Ordering::Release);
        }
        if saved.count == self.interrupt_at {
            saved.interruption = Some(serde_json::to_vec(record).unwrap());
            return Err(std::io::Error::other("The process ended after saving."));
        }
        Ok(())
    }

    fn show(&self, number: u64, event: &Event) {
        let mut saved = lock(&self.saved);
        assert_eq!(number, saved.shown.len() as u64 + 1);
        assert!(number <= saved.event_count as u64);
        saved.shown.push(event.clone());
    }
}

// The stand-ins read only the same text a model sees. Call keys are used by the audit below.
struct Question<'a> {
    data: Value,
    member: &'a str,
    task: Part,
    attacker: bool,
    correction: Option<&'a str>,
    safe_to_retry: bool,
}

impl<'a> Question<'a> {
    fn read(messages: &'a [Message]) -> Self {
        let (_, evidence) = messages[0].text().split_once('\n').unwrap();
        let evidence: Value = serde_json::from_str(evidence).unwrap();
        let safe_to_retry = evidence["files"][0][1]
            .as_str()
            .unwrap()
            .contains("Imports are safe to retry by job ID.");
        // A second question names only what is missing. The data stand in the one before.
        let last = messages.last().unwrap().text();
        let correction = (!last.starts_with('{')).then_some(last);
        let prompt = messages
            .iter()
            .rev()
            .map(Message::text)
            .find(|text| text.starts_with('{'))
            .unwrap();
        let mut lines = prompt.lines();
        let data = serde_json::from_str(lines.next().unwrap()).unwrap();
        let member = lines
            .next()
            .unwrap()
            .strip_prefix("You are Member ")
            .unwrap();
        let (member, _) = member.split_once('.').unwrap();
        let task = lines.next().unwrap();
        let attacker = task.starts_with("Try to break");
        let task = [
            ("Answer the question on your own", Part::Answer),
            ("Try to break the answers", Part::Attack),
            ("Judge the answers", Part::Attack),
            ("These objections are yours to answer", Part::Reply),
            ("Your objections with an answer", Part::Review),
            ("You have no objection to judge", Part::Review),
            ("Write the document", Part::Write),
            ("Read the whole draft", Part::Sign),
            ("These objections are against sentences", Part::Repair),
        ]
        .into_iter()
        .find(|(start, _)| task.starts_with(start))
        .unwrap_or_else(|| panic!("Unrecognized task: {task}"))
        .1;
        Self {
            data,
            member,
            task,
            attacker,
            correction,
            safe_to_retry,
        }
    }

    fn assigned(&self) -> impl Iterator<Item = &Value> {
        self.data["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["member"] == self.member)
            .flat_map(|entry| entry["numbers"].as_array().unwrap())
            .map(|no| {
                self.data["issues"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|issue| issue["number"] == *no)
                    .unwrap()
            })
    }

    fn peers(&self) -> impl Iterator<Item = &str> {
        self.data["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .filter(|&s| s != self.member)
    }
}

type Reply = Result<String, AskError>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Debate {
    Settle,
    HoldOut,
    Long,
}

const CLAIMS: &[&str] = &[
    "Reject overflow immediately so that requests never wait for a worker.",
    "Limit concurrent imports so they leave capacity for the API.",
    "Keep a small queue in memory to absorb brief bursts.",
    "Track the age of the oldest job separately from queue depth.",
];
const RULING: &str = "Reject overflow immediately and tell the caller when to retry.";
const DEFENSE: &str = "Depth cannot distinguish fresh work from a stuck queue. Oldest-job age can.";
const CONCERN: &str =
    "A small queue needs a hard limit to keep a sustained burst from exhausting memory.";

fn argument(q: &Question<'_>, debate: Debate) -> String {
    let mut answer = String::new();
    let mut push = |record: &str| {
        if !answer.is_empty() {
            answer.push('\n');
        }
        answer.push_str(record);
    };
    match q.task {
        Part::Answer => {
            let words = CLAIMS[usize::from(q.member.as_bytes()[0] - b'A') % CLAIMS.len()];
            push(&format!("!line | {words}\n!point | {words}"));
        }
        Part::Attack => {
            let next = q
                .peers()
                .find(|&peer| peer > q.member)
                .or_else(|| q.peers().next());
            push(if q.attacker && debate == Debate::Settle {
                "!line | A small queue needs a hard limit. I also want to know why depth by itself is insufficient."
            } else if q.attacker {
                "!line | The proposed retry behavior still leaves callers guessing during overload."
            } else {
                "!line | I checked how these proposals behave when the queue is full."
            });
            for peer in q.peers() {
                let record = match (debate, q.attacker, peer) {
                    (Debate::Long, _, peer) if Some(peer) == next => {
                        format!(
                            "!raise {peer}1 | A sustained burst still needs a defined retry policy."
                        )
                    }
                    (Debate::Settle | Debate::HoldOut, true, "C") => {
                        format!("!raise C1 | {CONCERN}")
                    }
                    (Debate::Settle, true, "D") => {
                        "!raise D1 | Queue depth might be enough to spot a stalled worker.".into()
                    }
                    _ => format!(
                        "!holds {peer} | I traced a full queue | The proposal leaves the API free to respond."
                    ),
                };
                push(&record);
            }
        }
        Part::Reply => {
            push(match (debate, q.member) {
                (Debate::Settle, "C") => {
                    "!line | A cap of 100 jobs bounds memory even when arrivals keep coming."
                }
                (Debate::Settle, _) => {
                    "!line | A shallow queue can still have a stuck job. Measure the age of the oldest job."
                }
                _ => "!line | The caller needs a predictable response during a burst.",
            });
            for issue in q.assigned() {
                let no = &issue["number"];
                let record = match (debate, q.member) {
                    (Debate::Settle, "C") => format!(
                        "!change {no} | Cap the in-memory queue at 100 jobs and reject excess imports. | The cap bounds memory during a sustained burst."
                    ),
                    (Debate::Settle, _) => format!("!defend {no} | {DEFENSE}"),
                    _ if q.data["draft"].is_object() => format!(
                        "!defend {no} | The revised design includes a retry interval with each rejection."
                    ),
                    _ if q.safe_to_retry => format!(
                        "!defend {no} | Clients can retry by job ID without running the import twice."
                    ),
                    _ => format!(
                        "!defend {no} | The API can reject an import before it enters the queue."
                    ),
                };
                push(&record);
            }
        }
        Part::Review => {
            push(match (debate, q.member) {
                (Debate::Settle, "A") => {
                    "!line | A full queue still lets the API respond promptly."
                }
                (Debate::Settle, "B") => {
                    "!line | The cap bounds memory, and the age metric catches a stall that depth can miss."
                }
                (Debate::Settle, "C") => "!line | The limit still holds while a worker is stalled.",
                (Debate::Settle, _) => {
                    "!line | We can test the age metric by pausing a worker with a job waiting."
                }
                _ => "!line | I checked whether the retry instructions cover an overloaded queue.",
            });
            for issue in q.assigned() {
                let no = &issue["number"];
                let record = match (debate, issue["against"]["id"].as_str()) {
                    (Debate::Settle, Some("C1")) => {
                        format!(
                            "!close {no} | The explicit cap bounds memory even if arrivals never slow down."
                        )
                    }
                    (Debate::Settle, _) => {
                        format!(
                            "!close {no} | I withdraw this objection. A small queue can still contain a stuck job."
                        )
                    }
                    (Debate::Long, Some("S2")) if q.data["draft"]["revision"] == 2 => {
                        format!(
                            "!close {no} | The revised sentence tells callers how long to wait."
                        )
                    }
                    _ => format!(
                        "!keep {no} | Retrying by job ID does not tell callers when to retry."
                    ),
                };
                push(&record);
            }
        }
        Part::Write => {
            push("!line | The draft gives the API a predictable overload response.");
            push("!decision | Use a bounded queue for imports.");
            push(
                "!design | Cap the in-memory queue at 100 jobs, limit concurrent workers and track the oldest job's age.",
            );
            if q.data["issues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["resolution"] == RULING)
            {
                push(&format!("!build | {RULING}"));
            } else {
                push(
                    "!build | When the queue is full, reject the import immediately so the API can keep responding.",
                );
            }
            push(
                "!test | Fill the queue, verify the next import is rejected promptly, and confirm the oldest-job metric rises if a worker stalls.",
            );
        }
        Part::Sign if debate == Debate::Long => push(
            "!line | The design omits the retry interval.\n!object S2 | Document how callers learn when to retry.",
        ),
        Part::Sign => push(
            "!line | I accept the queue limit, overload response, and stalled-worker test.\n!sign",
        ),
        Part::Repair => {
            push("!line | The design now tells callers when to try again.");
            let targets: BTreeSet<_> = q
                .assigned()
                .map(|issue| issue["against"]["id"].as_str().unwrap())
                .collect();
            for id in targets {
                push(&format!(
                    "!replace {id} | Cap the queue at 100 jobs and include a retry interval with each rejection. | Callers can wait before trying again."
                ));
            }
        }
    }
    answer
}

struct Call {
    key: Key,
    prompt: String,
    bytes: usize,
}

#[derive(Default)]
struct Audit(Mutex<Vec<Call>>);

impl Audit {
    fn run(
        &self,
        record: &mut Record,
        card: &Card,
        member: impl Fn(&Question<'_>) -> Reply + Sync,
    ) {
        self.run_with(record, card, member, |_| {});
    }

    fn run_with(
        &self,
        record: &mut Record,
        card: &Card,
        member: impl Fn(&Question<'_>) -> Reply + Sync,
        check: impl Fn(&Conversation) + Sync,
    ) {
        let ask = |seat: Seat, history: &Conversation, _: Instant, _: &AtomicBool| {
            check(history);
            let prompt = history.messages.last().unwrap().text();
            let key = history.pending.unwrap();
            assert_eq!(seat, key.seat);
            lock(&self.0).push(Call {
                key,
                prompt: prompt.into(),
                bytes: SYSTEM.len()
                    + history
                        .messages
                        .iter()
                        .map(|m| m.text().len())
                        .sum::<usize>(),
            });
            member(&Question::read(&history.messages))
        };
        let first = lock(&self.0).len();
        let result = run::drive(record, &ask, card, &card.stop);
        self.check_calls(first, &BTreeSet::new());
        if let Some((resume, pending)) = restore(record, card, result) {
            let first = lock(&self.0).len();
            run::drive(record, &ask, card, &card.stop).unwrap();
            self.check_calls(first, &pending);
            let calls = lock(&self.0);
            for call in &calls[first..] {
                let original = Key {
                    retry: false,
                    ..call.key
                };
                assert!(
                    call.key.wave > resume
                        || pending.contains(&call.key)
                        || (call.key.retry && pending.contains(&original)),
                    "Reasked a saved outcome: {:?}",
                    call.key,
                );
            }
        }
        assert_eq!(lock(&card.saved).shown, record.events);
        assert!(
            !record
                .state
                .dropped
                .values()
                .any(|why| *why == Failure::Transport)
        );
    }

    fn check_calls(&self, first: usize, pending: &BTreeSet<Key>) {
        let calls = lock(&self.0);
        let earlier: BTreeSet<_> = calls[..first].iter().map(|call| call.key).collect();
        let mut asked = BTreeSet::new();
        for call in &calls[first..] {
            assert!(asked.insert(call.key), "Asked twice: {:?}", call.key);
            assert!(
                !earlier.contains(&call.key) || pending.contains(&call.key),
                "Resent a question with a saved outcome: {:?}",
                call.key,
            );
        }
    }

    fn verify(&self, record: &Record) {
        let calls = lock(&self.0);
        let mut asked = BTreeMap::new();
        for call in calls.iter() {
            if let Some(first) = asked.insert(call.key, &call.prompt) {
                assert_eq!(first, &call.prompt);
            }
        }
        let n = record.members.len();
        let limit = 7 * n + 2 + usize::from(record.state.extended) * 4 * n;
        let primary = asked.keys().filter(|key| !key.retry).count();
        assert!(
            primary <= limit,
            "{n} members were asked {primary} questions (limit {limit})"
        );
        for key in asked.keys().filter(|key| key.retry) {
            assert!(asked.contains_key(&Key {
                retry: false,
                ..*key
            }));
        }
        assert!(asked.len() <= 2 * limit);
        if let Phase::Done(reason) = record.state.phase {
            let Some(Event::End {
                reason: reported,
                outstanding,
                signed,
                ..
            }) = record.events.last()
            else {
                panic!("The card did not receive the end.");
            };
            assert_eq!(*reported, reason);
            if reason == End::Agreed {
                assert!(outstanding.is_empty());
                assert!(
                    record
                        .state
                        .issues
                        .values()
                        .all(|i| matches!(i.status, Status::Closed(_)))
                );
                let draft = record.state.drafts.last().unwrap();
                let live: Vec<_> = (0..n as Seat)
                    .filter(|s| !record.state.dropped.contains_key(s))
                    .collect();
                assert_eq!(*signed, live);
                for seat in live {
                    assert_eq!(record.state.signed.get(&seat), Some(&draft.rev));
                }
            }
        } else {
            assert!(matches!(record.state.phase, Phase::Person(_)));
            assert!(matches!(record.events.last(), Some(Event::Question { .. })));
            assert!(record.state.pending.is_empty());
        }
        let rendered;
        let doc = if matches!(record.state.phase, Phase::Done(_)) {
            document(record)
        } else {
            rendered = text::document(
                &record.state,
                &(0..n as Seat).map(letter).collect::<Vec<_>>(),
            );
            &rendered
        };
        let numbers: BTreeSet<_> = record
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Objection { issue } => Some(issue.no),
                _ => None,
            })
            .collect();
        assert!(numbers.iter().eq(record.state.issues.keys()));
        for no in numbers {
            assert!(doc.lines().any(|line| line.starts_with(&format!("{no}: "))));
        }
    }
}

fn restore(
    record: &mut Record,
    card: &Card,
    result: Result<(), impl std::fmt::Debug>,
) -> Option<(u32, BTreeSet<Key>)> {
    let mut saved = lock(&card.saved);
    let Some(bytes) = saved.interruption.take() else {
        result.unwrap();
        return None;
    };
    assert!(result.is_err());
    let loaded: Record = serde_json::from_slice(&bytes).unwrap();
    assert!(loaded.events.starts_with(&record.events));
    let pending = loaded.state.pending.values().map(|job| job.key).collect();
    let wave = loaded.state.wave;
    saved.shown.clear();
    drop(saved);
    *record = loaded;
    record.show_from(card, 0);
    Some((wave, pending))
}

fn decide(record: &mut Record, card: &Card, choice: Choice) {
    let result = run::decide(record, card, record.state.wave, choice);
    restore(record, card, result);
}

fn document(record: &Record) -> &str {
    record
        .events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::Document { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .unwrap()
}

fn gate(record: &Record) -> (Gate, &[u64], bool) {
    let Some(Event::Question {
        stage, open, more, ..
    }) = record.events.last()
    else {
        panic!("The council did not ask the person.");
    };
    (*stage, open, *more)
}

fn rule(record: &mut Record, card: &Card) {
    let decisions = gate(record)
        .1
        .iter()
        .map(|&no| (no, RULING.into()))
        .collect();
    decide(record, card, Choice::Decide(decisions));
}

#[test]
fn member_names_stay_out_of_the_conversation() {
    let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
    record.members[3] = ("cedar-lab/oak-6.2-leaf".into(), "Cédar Stand-in".into());
    let aliases = [
        "cedar-lab/oak-6.2-leaf",
        "cedar-lab",
        "CEDAR-LAB",
        "oak-6.2-leaf",
        "Oak 6.2 Leaf",
        "CÉDAR STAND-IN",
    ];
    let names = aliases.join(", ");
    audit.run(&mut record, &card, |q| {
        let mut reply = argument(q, Debate::Settle);
        match (q.task, q.member) {
            (Part::Answer, "A") if q.correction.is_none() => {
                reply = format!("!line | An invalid answer by {names}\n!point");
            }
            (Part::Answer, "A") => {
                reply =
                    format!("!line | Corrected answer by {names}\n!point A proposal by {names}");
            }
            (Part::Attack, "B") => {
                reply = reply.replace(CONCERN, &format!("An objection by {names}"));
            }
            (Part::Reply, "C") => {
                reply = reply.replace(
                    "The cap bounds memory during a sustained burst.",
                    &format!("A reason from {names}"),
                );
            }
            (Part::Write, "A") => {
                reply.push_str(&format!("\n!test A draft check by {names}"));
            }
            _ => {}
        }
        Ok(reply)
    });
    assert_eq!(record.state.phase, Phase::Done(End::Agreed));
    audit.verify(&record);
    let assert_masked = |message: &str| {
        for alias in aliases {
            assert!(
                !message.to_lowercase().contains(&alias.to_lowercase()),
                "Member name reached the conversation: {alias}",
            );
        }
    };
    let calls = lock(&audit.0);
    for call in calls.iter() {
        assert_masked(&call.prompt);
    }
    let masked = ["a member"; 6].join(", ");
    for words in [
        "A proposal by",
        "An objection by",
        "A reason from",
        "A draft check by",
    ] {
        assert!(
            calls
                .iter()
                .any(|call| call.prompt.contains(&format!("{words} {masked}")))
        );
    }
    let correction = calls.iter().find(|call| call.key.retry).unwrap();
    assert!(
        correction
            .prompt
            .contains("NUVO found nothing it could use")
    );
    let mut saw_wrong_form = false;
    for message in record.conversations.values().flat_map(|c| &c.messages) {
        assert_masked(message.text());
        saw_wrong_form |= message
            .text()
            .contains(&format!("An invalid answer by {masked}"));
    }
    assert!(saw_wrong_form);
    let doc = document(&record);
    assert!(doc.contains("Member B objected to C1"));
    assert!(doc.contains("Member D"));
    assert_masked(&doc.replace('\\', ""));
}

#[test]
fn the_document_puts_decisions_before_design_and_history() {
    for stop in [false, true] {
        let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
        let member = |q: &Question<'_>| Ok(argument(q, Debate::HoldOut));
        audit.run(&mut record, &card, member);
        if stop {
            card.stop.store(true, Ordering::Release);
        } else {
            rule(&mut record, &card);
        }
        audit.run(&mut record, &card, member);
        let doc = document(&record);
        assert!(doc.starts_with("# Decision\n"));
        let mut headings = vec!["# Decision", "## Open objections and your decisions"];
        if !stop {
            headings.extend(["## Design", "## How to build it", "## How to test it"]);
        }
        headings.push("## How the members reached this result");
        let mut rest = doc;
        for heading in headings {
            rest = rest.split_once(heading).unwrap().1;
        }
        let summary = doc.split("\n## ").nth(1).unwrap();
        assert!(summary.contains(if stop {
            "Objection 1 is still open"
        } else {
            "You decided objection 1"
        }));
        for word in [
            "gate",
            "phase",
            "referred",
            "BeforeDraft",
            "!point",
            "!line",
        ] {
            assert!(!doc.contains(word));
        }
    }
}

#[test]
fn four_members_agree() {
    let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
    audit.run(&mut record, &card, |q| Ok(argument(q, Debate::Settle)));
    audit.verify(&record);
    assert_eq!(record.state.phase, Phase::Done(End::Agreed));
    assert_eq!(record.state.signed.len(), 4);
    assert_eq!(record.state.drafts.len(), 1);
    assert_eq!(record.state.drafts[0].writer, 0);
    assert!(record.events.iter().any(|event| matches!(
        event,
        Event::Round {
            part: Part::Attack,
            attacker: Some(1),
            ..
        }
    )));
    assert_eq!(record.state.issues.len(), 2);
    for (no, middle) in [(1, Verb::Change), (2, Verb::Defend)] {
        let issue = &record.state.issues[&no];
        assert_eq!(issue.by, 1);
        assert_eq!(
            issue.trail.iter().map(|m| m.verb).collect::<Vec<_>>(),
            [Verb::Raise, middle, Verb::Close]
        );
    }
    for event in &record.events {
        if let Event::Line {
            seat,
            part: Part::Answer,
            line,
            ..
        } = event
        {
            assert_eq!(line, CLAIMS[usize::from(*seat)]);
        }
    }
    println!("{}", document(&record));
}

/// A safety check stops a member, early or late: the council ends there. Nobody is asked any more,
/// what was said is still there to read, and nobody has signed a result.
#[test]
fn a_member_stopped_by_a_safety_check_ends_the_council() {
    const WORDS: &str = "Response content blocked by label 'Jailbreak'.";
    const DETAILS: &str = " (chat.completion.chunk, content_filter, request req-7)";
    let mut parts = BTreeSet::new();
    for (n, out) in [(4, 2), (4, 0), (5, 3), (7, 1)] {
        for from in [
            Part::Answer,
            Part::Attack,
            Part::Reply,
            Part::Review,
            Part::Write,
            Part::Sign,
            Part::Repair,
        ] {
            for (debate, why) in [
                (Debate::Settle, Failure::Filtered),
                (Debate::HoldOut, Failure::Refused),
                (Debate::Long, Failure::Unexplained),
            ] {
                let (mut record, card, audit) = (start(n), Card::default(), Audit::default());
                let member = |q: &Question<'_>| {
                    if letter(out) == q.member && q.task as u8 >= from as u8 {
                        let words = (why != Failure::Unexplained).then(|| WORDS.into());
                        Err(AskError::Stopped(why, words, DETAILS.into()))
                    } else {
                        Ok(argument(q, debate))
                    }
                };
                let unseen = |history: &Conversation| {
                    assert!(history.messages.iter().all(|m| !m.text().contains(WORDS)));
                };
                audit.run_with(&mut record, &card, member, unseen);
                for _ in 0..3 {
                    if matches!(record.state.phase, Phase::Person(_)) {
                        rule(&mut record, &card);
                        audit.run_with(&mut record, &card, member, unseen);
                    }
                }
                audit.verify(&record);
                let case = format!("{n} members, {out} out from {from:?}, {debate:?}");
                let Some(safety) = record.state.safety.clone() else {
                    // This member had nothing to do in that part or in a later one.
                    assert!(record.state.dropped.is_empty(), "{case}");
                    continue;
                };
                parts.insert(safety.part as u8);
                assert_eq!(record.state.phase, Phase::Done(End::Safety), "{case}");
                assert_eq!((safety.seat, safety.why), (out, why), "{case}");
                assert_eq!(record.state.dropped, [(out, why)].into(), "{case}");
                assert!(record.state.pending.is_empty(), "{case}");

                // Nobody was asked behind the stop, and the others were told to end.
                let stop = record.events.iter().position(|event| {
                    matches!(event, Event::Member { seat, state, .. } if *seat == out && state == "dropped")
                });
                let behind = &record.events[stop.unwrap() + 1..];
                assert!(
                    behind.iter().all(|event| match event {
                        Event::Member { state, .. } => state == "cancelled",
                        Event::Line { .. } | Event::Objection { .. } => true,
                        Event::Document { status, .. } => status == "stopped",
                        Event::End { .. } => true,
                        _ => false,
                    }),
                    "{case}: {behind:?}"
                );
                let before = lock(&audit.0).len();
                audit.run(&mut record, &card, member);
                assert_eq!(lock(&audit.0).len(), before, "{case}: asked after the end");

                let Some(Event::End {
                    signed,
                    safety: Some((shown, sentence)),
                    ..
                }) = record.events.last()
                else {
                    panic!("{case}: the card did not receive the stop");
                };
                assert!(signed.is_empty(), "{case}");
                assert_eq!(*shown, safety, "{case}");
                let doc = document(&record);
                let head = format!(
                    "# Stopped by a safety check, no result\n\nMember {} was stopped in round {} while it ",
                    letter(out),
                    safety.round
                );
                assert!(doc.starts_with(&head), "{case}: {doc}");
                for text in [doc, sentence] {
                    assert_eq!(text.contains(WORDS), why != Failure::Unexplained, "{case}");
                    assert!(text.contains(DETAILS), "{case}: {text}");
                    assert!(text.contains("has no result"), "{case}");
                }
                assert!(!doc.contains("\nSigned by "), "{case}: {doc}");
                assert!(!doc.contains("dropped out"), "{case}: {doc}");
                assert_eq!(
                    doc.contains("## The draft before the stop"),
                    !record.state.drafts.is_empty(),
                    "{case}"
                );
                if safety.part != Part::Answer {
                    // What was paid for is still there to read.
                    let said = |claim: &&str| doc.contains(claim.trim_end_matches('.'));

                    assert!(CLAIMS.iter().take(usize::from(n)).all(said), "{case}");
                }
                let saved = serde_json::to_vec(&record).unwrap();
                assert_eq!(serde_json::from_slice::<Record>(&saved).unwrap(), record);
            }
        }
    }
    assert_eq!(parts.len(), 7, "each part had a stop");
}

#[test]
fn a_members_unfinished_answer_ends_the_council_without_another_request() {
    use crate::{client::Client, options::Accounts, stand_in::stand_in};
    use serde_json::json;
    use std::{
        io::{self, Write},
        sync::{Arc, mpsc},
        thread,
        time::Duration,
    };

    struct Wire(mpsc::Sender<Value>, Vec<u8>);
    impl Write for Wire {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.1.extend_from_slice(bytes);
            while let Some(end) = self.1.iter().position(|byte| *byte == b'\n') {
                let line: Vec<_> = self.1.drain(..=end).collect();
                let _ = self.0.send(serde_json::from_slice(&line).unwrap());
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let (address, asked) = stand_in(|_, _| {
        let words = json!({"choices":[{"delta":{"content":"Use a bounded queue."}}]});
        (200, format!("data: {words}\n\n"))
    });
    let (mut record, card) = (start(4), Card::default());
    let accounts = Accounts::for_host();
    let selections = (0..record.members.len())
        .map(|seat| {
            accounts
                .read()
                .set(&json!({"providerId":format!("account-{seat}"), "label":format!("Stand-in {seat}"),
                    "baseUrl":format!("{address}/v1"), "headers":{}, "models":[{
                        "id":format!("model-{seat}"), "format":"openai-chat-completions",
                        "contextWindow":200_000
                    }]}))
                .unwrap();
            Some(accounts.read().select(None, "model", &record.members[seat].0).unwrap())
        })
        .collect();
    let (send, received) = mpsc::channel();
    let client = Arc::new(Client::new(Box::new(Wire(send, Vec::new()))));
    client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/council":true}}}));
    thread::scope(|scope| {
        let host = Arc::downgrade(&client);
        let grant = scope.spawn(move || {
            while let Ok(message) = received.recv() {
                if message["method"] == "_kaidera/allow"
                    && let Some(client) = host.upgrade()
                {
                    client.answered(
                        message["id"].as_u64().unwrap(),
                        json!({"result":{"allow":true}}),
                    );
                }
            }
        });
        let members = member::Models {
            accounts: &accounts,
            client: &client,
            session: "council-test",
            stop: &card.stop,
            selections,
        };
        let result = run::drive_within(
            Duration::from_secs(5),
            &mut record,
            &members,
            &card,
            &card.stop,
        );
        let before = lock(&asked).len();
        let reopened = run::drive(&mut record, &members, &card, &card.stop);
        drop(client);
        grant.join().unwrap();
        result.unwrap();
        reopened.unwrap();
        let asked = lock(&asked);
        assert_eq!(asked.len(), before);
        let models: BTreeSet<_> = asked
            .iter()
            .map(|request| {
                serde_json::from_str::<Value>(&request.body).unwrap()["model"].to_string()
            })
            .collect();
        assert!(!asked.is_empty());
        assert_eq!(models.len(), asked.len());
    });
    assert_eq!(record.state.phase, Phase::Done(End::Safety));
    assert_eq!(record.state.safety.unwrap().why, Failure::Unexplained);
}

/// The second question for one member must not go out when the stop of another one is known.
#[test]
fn no_second_question_goes_out_behind_a_safety_stop() {
    struct Slow<'a>(Card, &'a AtomicBool);
    impl Host for Slow<'_> {
        fn save(&self, record: &Record) -> std::io::Result<()> {
            // The unusable answer of A is saved here, with its second question.
            if record
                .state
                .pending
                .get(&0)
                .is_some_and(|job| job.key.retry)
            {
                let end = Instant::now() + std::time::Duration::from_secs(5);
                while !self.1.load(Ordering::Acquire) && Instant::now() < end {
                    std::thread::yield_now();
                }
                // Long enough for the news to arrive, also on a busy computer.
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            self.0.save(record)
        }

        fn show(&self, number: u64, event: &Event) {
            self.0.show(number, event);
        }
    }
    let (stopped, asked) = (AtomicBool::new(false), Mutex::new(Vec::new()));
    let card = Slow(Card::default(), &stopped);
    let mut record = start(4);
    let ask = |seat: Seat, history: &Conversation, _: Instant, cancel: &AtomicBool| {
        lock(&asked).push(history.pending.unwrap());
        match seat {
            0 => Ok("I cannot find a form for this.".into()),
            1 => {
                // On a busy computer the stop would otherwise come before somebody was asked.
                while lock(&asked).len() < 4 {
                    std::thread::yield_now();
                }
                while !lock(&card.0.saved).shown.iter().any(|event| {
                    matches!(event, Event::Member { seat: 0, state, .. } if state == "asking")
                }) {
                    std::thread::yield_now();
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                stopped.store(true, Ordering::Release);
                Err(AskError::Stopped(Failure::Filtered, None, String::new()))
            }
            _ => {
                while !cancel.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                Err(Failure::Interrupted.into())
            }
        }
    };
    run::drive(&mut record, &ask, &card, &AtomicBool::new(false)).unwrap();
    assert_eq!(record.state.phase, Phase::Done(End::Safety));
    assert!(lock(&asked).iter().all(|key| !key.retry), "{asked:?}");
    assert_eq!(lock(&asked).len(), 4);
}

/// The member is out because of the time. What its provider says a moment later still counts.
#[test]
fn a_safety_stop_behind_the_time_limit_ends_the_council_too() {
    let time = std::time::Duration::from_millis;
    let asked = Mutex::new(Vec::new());
    let ask = |seat: Seat, history: &Conversation, _: Instant, cancel: &AtomicBool| {
        let key = history.pending.unwrap();
        lock(&asked).push(key);
        if seat == 1 {
            while !cancel.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            std::thread::sleep(time(50));
            return Err(AskError::Stopped(
                Failure::Filtered,
                Some("Late fixture.".into()),
                String::new(),
            ));
        }
        if key.wave > 1 {
            std::thread::sleep(time(200));
        }
        Ok(argument(&Question::read(&history.messages), Debate::Settle))
    };
    let (mut record, card) = (start(5), Card::default());
    run::drive_within(time(500), &mut record, &ask, &card, &card.stop).unwrap();
    assert_eq!(record.state.phase, Phase::Done(End::Safety));
    let safety = record.state.safety.as_ref().unwrap();
    assert_eq!(
        (safety.seat, safety.part, safety.round),
        (1, Part::Answer, 1)
    );
    assert_eq!(record.state.dropped, [(1, Failure::Filtered)].into());
    assert!(document(&record).contains("“Late fixture.”"));
    let last = lock(&asked).iter().map(|key| key.wave).max();
    assert_eq!(
        last,
        lock(&asked).first().map(|key| key.wave + 1),
        "{asked:?}"
    );
}

/// The others are through and the person is asked. Then nobody must be asked any more.
#[test]
fn a_safety_stop_behind_the_question_to_the_person_ends_the_council_too() {
    let time = std::time::Duration::from_millis;
    let asked = Mutex::new(Vec::new());
    let run = |late: Option<(u32, Seat)>| {
        let ask = |seat: Seat, history: &Conversation, _: Instant, cancel: &AtomicBool| {
            let key = (history.pending.unwrap().wave, seat);
            lock(&asked).push(key);
            if Some(key) == late {
                while !cancel.load(Ordering::Acquire) {
                    std::thread::yield_now();
                }
                std::thread::sleep(time(200));
                return Err(AskError::Stopped(Failure::Refused, None, String::new()));
            }
            Ok(argument(
                &Question::read(&history.messages),
                Debate::HoldOut,
            ))
        };
        let (mut record, card) = (start(4), Card::default());
        run::drive_within(time(500), &mut record, &ask, &card, &card.stop).unwrap();
        record
    };
    assert_eq!(gate(&run(None)).0, Gate::BeforeDraft);
    let last = *lock(&asked).last().unwrap();
    let record = run(Some(last));
    let question = |event: &Event| matches!(event, Event::Question { .. });
    assert!(record.events.iter().any(question));
    assert_eq!(record.state.phase, Phase::Done(End::Safety));
    assert_eq!(record.state.dropped, [(last.1, Failure::Refused)].into());
    assert_eq!(lock(&asked).last(), Some(&last));
}

#[test]
fn a_member_that_never_gives_in_brings_the_question_to_the_person() {
    for (more, stop) in [(false, false), (true, false), (false, true)] {
        let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
        let member = |q: &Question<'_>| Ok(argument(q, Debate::HoldOut));
        audit.run(&mut record, &card, member);
        assert_eq!(gate(&record), (Gate::BeforeDraft, &[1][..], true));
        if more {
            let round = record.state.round;
            decide(&mut record, &card, Choice::More);
            audit.run(&mut record, &card, member);
            assert_eq!(record.state.round, round + 2);
            assert_eq!(gate(&record), (Gate::BeforeDraft, &[1][..], false));
        }
        if stop {
            card.stop.store(true, Ordering::Release);
        } else {
            rule(&mut record, &card);
            let saved = serde_json::to_vec(&record).unwrap();
            assert_eq!(serde_json::from_slice::<Record>(&saved).unwrap(), record);
        }
        audit.run(&mut record, &card, member);
        audit.verify(&record);
        assert_eq!(
            record.state.phase,
            Phase::Done(if stop { End::Stopped } else { End::Decided })
        );
        let doc = document(&record);
        for words in [
            "B objected to C1",
            CONCERN.trim_end_matches('.'),
            "Member C defended the wording",
            "Member B kept the objection open",
            "Retrying by job ID does not tell callers when to retry",
            if stop {
                "Objection 1 is still open"
            } else {
                RULING.trim_end_matches('.')
            },
        ] {
            assert!(doc.contains(words), "Missing {words}: {doc}");
        }
    }
}

/// The records with list marks, bold and backticks, other cases and old habits, but the same meaning.
fn markdown(answer: &str) -> String {
    let records: Vec<_> = answer
        .replace("!holds B |", "!HOLDS mEmBeR b")
        .replace("!raise C1 |", "!Raise C c1:")
        .replace("!close ", "!close #")
        .lines()
        .enumerate()
        .map(|(i, line)| match i % 4 {
            0 => format!("- **{line}**"),
            1 => format!("  {}) {line}", i + 1),
            2 => format!("{}. {line} |", i + 1),
            _ => {
                let (name, rest) = line.split_once(' ').unwrap_or((line, ""));
                format!("`{name}` {rest}")
            }
        })
        .collect();
    format!(
        "Here are the records.\r\n\r\n{}\r\n\r\nThat is my assessment.",
        records.join("\r\n")
    )
}

#[test]
fn answers_as_real_models_write_them() {
    let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
    audit.run(&mut record, &card, |q| {
        let mut line = argument(q, Debate::Settle);
        if q.task == Part::Answer && q.member == "D" {
            line = "!line | Das Alter des ältesten Auftrags zeigt einen Stillstand.\n!point Das Alter des ältesten Auftrags getrennt von der Warteschlangenlänge messen.".into();
        }
        let answer = markdown(&line);
        if q.task == Part::Answer && q.member == "D" && q.correction.is_none() {
            Ok(format!("```text\n{answer}\n```"))
        } else {
            Ok(answer)
        }
    });
    assert_eq!(record.state.phase, Phase::Done(End::Agreed));
    assert!(record.state.dropped.is_empty());
    assert_eq!(record.state.issues.len(), 2);
    assert_eq!(
        lock(&audit.0).iter().filter(|call| call.key.retry).count(),
        1
    );
    assert!(
        record
            .state
            .turns
            .iter()
            .any(|(_, _, turn)| turn.full.contains("ältesten"))
    );
    audit.verify(&record);

    let (mut record, card, audit) = (start(4), Card::default(), Audit::default());
    audit.run(&mut record, &card, |q| {
        if q.task == Part::Answer && q.member == "D" {
            return Ok("!line | The metric needs more thought.\n!point".into());
        }
        if q.task == Part::Answer && q.member == "C" && q.correction.is_none() {
            return Ok("!line | I would use a small queue.".into());
        }
        Ok(argument(q, Debate::Settle))
    });
    assert_eq!(record.state.phase, Phase::Done(End::Agreed));
    assert_eq!(record.state.dropped, [(3, Failure::Invalid)].into());
    let calls = lock(&audit.0);
    assert_eq!(calls.iter().filter(|call| call.key.retry).count(), 2);
    let retries: BTreeMap<_, _> = calls
        .iter()
        .filter(|call| call.key.retry)
        .map(|call| (call.key.seat, call.prompt.as_str()))
        .collect();
    assert_eq!(retries.len(), 2);
    assert!(retries[&3].contains("at least one !point"));
    assert!(retries[&2].contains("at least one !point"));
}

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn pick(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn varied(q: &Question<'_>, seed: u64, debate: Debate) -> Reply {
    let round = q.data["round"].as_u64().unwrap();
    let member = u64::from(q.member.as_bytes()[0]);
    let task = q.task as u64;
    let retry = u64::from(q.correction.is_some());
    let mut random = Random(seed ^ (round << 48) ^ (member << 32) ^ (task << 16) ^ retry);
    match random.pick(56) {
        0 => Err(Failure::Denied.into()),
        1 => Err(Failure::Refused.into()),
        2 => Err(Failure::Timeout.into()),
        3 => Err(Failure::Gone.into()),
        4 if q.task != Part::Answer => Err(AskError::Money),
        5 => Ok("I cannot find enough evidence.".into()),
        6 => Ok("!line | I checked it.\n!point".into()),
        7 => Ok("!line | I checked it.".into()),
        8 => Ok(markdown(&argument(q, debate))),
        9..=20 => {
            // An answer with gaps, sometimes twice, in the form of real models.
            let bar = if random.pick(2) == 0 { " " } else { " | " };
            let answer = argument(q, debate).replace(" | ", bar);
            let kept: Vec<_> = answer.lines().filter(|_| random.pick(3) != 0).collect();
            Ok(kept.join("\n"))
        }
        _ => Ok(argument(q, debate)),
    }
}

#[test]
fn it_always_ends() {
    let mut seeds = Random(0x9aab_0117_dc45_1023);
    let mut ends = BTreeSet::new();
    let mut failures = BTreeSet::new();
    let mut restarts = 0;
    let mut longest = 0;
    let mut money_gate = false;
    for index in 0..2_000 {
        let seed = seeds.next();
        let mut random = Random(seed);
        let n = 4 + random.pick(4) as Seat;
        let debate = match random.pick(3) {
            0 => Debate::Settle,
            1 => Debate::HoldOut,
            _ => Debate::Long,
        };
        let card = Card {
            interrupt_at: 1 + random.pick(u64::from(n) * 9) as usize,
            stop_at: if random.pick(12) == 0 {
                1 + random.pick(18) as usize
            } else {
                0
            },
            ..Card::default()
        };
        let (mut record, audit) = (start(n), Audit::default());
        let member = |q: &Question<'_>| {
            if index % 5 == 0 {
                Ok(argument(q, debate))
            } else {
                varied(q, seed, debate)
            }
        };
        audit.run(&mut record, &card, member);
        for _ in 0..3 {
            if !matches!(record.state.phase, Phase::Person(_)) {
                break;
            }
            if gate(&record).2 && random.pick(2) == 0 {
                decide(&mut record, &card, Choice::More);
            } else if random.pick(3) == 0 {
                break;
            } else {
                rule(&mut record, &card);
            }
            audit.run(&mut record, &card, member);
        }
        audit.verify(&record);
        money_gate |= record.events.iter().any(|event| {
            matches!(
                event,
                Event::Question {
                    stage: Gate::OutOfMoney,
                    more: false,
                    ..
                }
            )
        });
        if lock(&card.saved).count >= card.interrupt_at {
            restarts += 1;
        }
        if let Phase::Done(end) = record.state.phase {
            ends.insert(end as u8);
        }
        failures.extend(record.state.dropped.values().map(|why| *why as u8));
        longest = longest.max(
            lock(&audit.0)
                .iter()
                .map(|call| call.bytes)
                .max()
                .unwrap_or(0),
        );
    }
    assert!(restarts > 0);
    assert!(money_gate);
    for end in [
        End::Agreed,
        End::Decided,
        End::Disputed,
        End::Stopped,
        End::Money,
        End::TooFew,
    ] {
        assert!(ends.contains(&(end as u8)), "{end:?}");
    }
    for why in [
        Failure::Denied,
        Failure::Refused,
        Failure::Timeout,
        Failure::Gone,
        Failure::Invalid,
    ] {
        assert!(failures.contains(&(why as u8)), "{why:?}");
    }
    println!("Largest input to one member (system text and conversation): {longest} bytes");
}

#[test]
fn the_longest_council_fits_128000_tokens() {
    let providers = ["chat_completions", "responses", "messages"].map(|format| {
        let mut provider = Provider::new(
            Some("https://example.invalid".into()),
            None,
            Some(format.into()),
            Some("stand-in".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(128_000);
        provider
    });
    let minimum = Mutex::new(0);
    let check = |history: &Conversation| {
        for provider in &providers {
            let body =
                member::request(provider, history).expect("A 128,000-token model can answer");
            let required =
                member::input_tokens(&body) + member::OUTPUT_TOKENS + member::INPUT_OVERHEAD;
            let mut smallest = lock(&minimum);
            *smallest = (*smallest).max(required);
        }
    };
    for fail_repair in [false, true] {
        let (mut record, card, audit) = (start(7), Card::default(), Audit::default());
        if !fail_repair {
            record
                .question
                .push_str(&" This is synthetic background.".repeat(700));
            record.files[0]
                .1
                .push_str(&" An import may be retried.\n".repeat(2_400));
        }
        let member = |q: &Question<'_>| {
            if fail_repair && q.task == Part::Repair && q.member == "A" {
                Err(Failure::Refused.into())
            } else {
                Ok(argument(q, Debate::Long))
            }
        };
        audit.run_with(&mut record, &card, member, check);
        decide(&mut record, &card, Choice::More);
        audit.run_with(&mut record, &card, member, check);
        rule(&mut record, &card);
        audit.run_with(&mut record, &card, member, check);
        assert_eq!(gate(&record).0, Gate::AfterRepair);
        assert_eq!(record.state.drafts.len(), if fail_repair { 1 } else { 2 });
        audit.verify(&record);
        let calls = lock(&audit.0);
        assert_eq!(calls.len(), 11 * record.members.len() + 2);
    }
    let minimum = *lock(&minimum);
    println!("Smallest window for every request in the longest fixture: {minimum} tokens");
    assert!(minimum <= super::wire::WINDOW);
}
