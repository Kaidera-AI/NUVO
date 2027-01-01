// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The order of the steps is played here from a script, without a model. After that the real parts
//! work together, with two models that answer from this computer.

use std::{
    collections::VecDeque,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use super::*;
use crate::{model::Usage, options::Accounts, stopped::Stopped, store::Item};

/// What a model does in one step of the script.
#[derive(Clone, Copy)]
enum Does {
    Says(&'static str),
    /// Leaves the files like this, then says that.
    Writes(&'static str, &'static str),
    /// This test failed twice.
    Twice(&'static str),
    /// Its answer ends for this reason.
    Ends(&'static str),
    Fails(&'static str),
    /// A filter of its provider stops it, with these words.
    Filtered(&'static str),
    Refuses,
    NoMoney,
    RefusalThenStop,
}
use Does::{Ends, Fails, Filtered, NoMoney, Says, Twice, Writes};

#[derive(Clone)]
struct Play {
    script: VecDeque<(&'static str, Does)>,
    asked: Vec<(&'static str, String)>,
    /// How often the order of the steps has asked for something, and when the person stops it.
    calls: usize,
    stop_at: usize,
    files: String,
    first: Option<String>,
    takeover_started: bool,
    /// NUVO can put files back.
    copies: bool,
    change_unrecorded: bool,
    check_copy_unavailable: bool,
    earlier: Unchecked,
    restore_error: Option<&'static str>,
    /// The tests on the first result and on the second.
    tests: [Vec<Seen>; 2],
    rows: Vec<Step>,
    said: Vec<String>,
    notes: Vec<String>,
    told: Vec<String>,
    /// The lines at the head of an answer, each with how many answers came before it.
    heads: Vec<(usize, String)>,
    /// How many answers of the script were a filter's, and the steps NUVO took down for them.
    filtered: usize,
    stops: Vec<String>,
    busy: Vec<String>,
    helped: usize,
    /// The person writes something during the first check.
    words: bool,
    finished: Vec<Result<(&'static str, Who), String>>,
}

impl Play {
    fn new(script: &[(&'static str, Does)]) -> Self {
        Self {
            script: script.iter().copied().collect(),
            asked: Vec::new(),
            calls: 0,
            stop_at: usize::MAX,
            files: "start".into(),
            first: None,
            takeover_started: false,
            copies: true,
            change_unrecorded: false,
            check_copy_unavailable: false,
            earlier: Default::default(),
            restore_error: None,
            tests: Default::default(),
            rows: Vec::new(),
            said: Vec::new(),
            notes: Vec::new(),
            told: Vec::new(),
            heads: Vec::new(),
            filtered: 0,
            stops: Vec::new(),
            busy: Vec::new(),
            helped: 0,
            words: false,
            finished: Vec::new(),
        }
    }

    /// Plays one message and holds what is true of every one.
    fn run(mut self, way: Way, long: bool) -> Self {
        let ended = message(&mut self, way, long);
        assert_eq!(self.finished.len(), 1, "the end comes once");
        assert_eq!(ended.is_ok(), self.finished[0].is_ok());
        let mut open: Vec<&str> = Vec::new();
        for row in &self.rows {
            if row.status.is_empty() {
                open.push(&row.id);
            } else {
                open.retain(|id| *id != row.id);
            }
        }
        assert!(open.is_empty(), "every row has an end");
        for said in &self.said {
            assert!(!said.starts_with("HELP") && !said.starts_with("HANDOVER"));
        }
        self
    }

    /// The whole way for a long message. Every line of the script is used.
    fn full(self) -> Self {
        let play = self.run(Way::Full, true);
        assert!(play.script.is_empty(), "left over: {}", play.script.len());
        play
    }

    /// The next message starts with the files left by the last one.
    fn next(mut self, script: &[(&'static str, Does)]) -> Self {
        self.script = script.iter().copied().collect();
        self.asked.clear();
        self.rows.clear();
        self.finished.clear();
        self.files = "start".into();
        self.stop_at = usize::MAX;
        self.run(Way::Check, false)
    }

    fn steps(&self) -> Vec<&str> {
        self.asked.iter().map(|(step, _)| *step).collect()
    }

    fn note(&self, step: &str) -> &str {
        let asked = self.asked.iter().rev().find(|(asked, _)| *asked == step);
        &asked.unwrap().1
    }

    /// The titles of all rows with how they ended.
    fn shown(&self) -> Vec<String> {
        let ended = self.rows.iter().filter(|row| !row.status.is_empty());
        ended
            .map(|row| format!("{}: {}", row.title, row.status))
            .collect()
    }

    fn row(&self, title: &str) -> &Step {
        self.rows
            .iter()
            .rev()
            .find(|row| row.title == title)
            .unwrap()
    }

    fn does(&mut self, step: &'static str, note: Option<&str>) -> Answered {
        self.asked.push((step, note.unwrap_or_default().to_owned()));
        let (wanted, does) = self.script.pop_front().unwrap_or((step, Says("?")));
        assert_eq!(wanted, step, "after {:?}", self.steps());
        let said = |text: &str, reason| Said {
            text: text.to_owned(),
            reason,
            test: None,
        };
        if self.stopped() {
            if let Writes(..) = does {
                self.files = "half".into();
            }
            return Ok(said("", "cancelled"));
        }
        match does {
            Says(text) => Ok(said(text, "end_turn")),
            Writes(files, text) => {
                self.files = files.into();
                Ok(said(text, "end_turn"))
            }
            Twice(test) => Ok(Said {
                test: Some(test.into()),
                ..said("", "halted")
            }),
            Ends(reason) => Ok(said("", reason)),
            Fails(why) => Err(why.into()),
            Filtered(words) => {
                self.filtered += 1;
                let stopped = Stopped {
                    provider_event: "error".into(),
                    provider_words: Some(words.into()),
                    safety_stop: true,
                    ..Stopped::default()
                };
                Err(RequestError::halted("Stopped.".into(), "b/two", &stopped))
            }
            Does::Refuses => {
                let stopped = Stopped {
                    refused: true,
                    ..Stopped::default()
                };
                Err(RequestError::halted("Declined.".into(), "b/two", &stopped))
            }
            NoMoney => {
                let mut why = RequestError::from("The budget is used up.");
                why.data = Some(json!({"reason": "budget"}).into());
                Err(why)
            }
            Does::RefusalThenStop => {
                self.stop_at = self.calls;
                Ok(said("", "refusal"))
            }
        }
    }
}

#[test]
fn leader_refusal_takes_precedence_over_a_later_stop() {
    let play = Play::new(&[("one works", Does::RefusalThenStop)]).run(Way::Check, true);
    assert_eq!(play.finished, [Ok(("refusal", Who::Leader))]);
}

impl World for Play {
    fn who(&self, who: Who) -> (&str, &str) {
        match who {
            Who::Leader => ("a/one", "One"),
            Who::Partner => ("b/two", "Two"),
        }
    }
    fn clean(&self, text: &str) -> String {
        text.replace("secret-key", "[key]")
    }
    fn stopped(&self) -> bool {
        self.calls >= self.stop_at
    }
    fn look(&mut self, note: &str) -> [Answered; 2] {
        self.calls += 1;
        ["one looks", "two looks"].map(|step| self.does(step, Some(note)))
    }
    fn ask(&mut self, who: Who, job: Job, note: Option<&str>) -> Answered {
        self.calls += 1;
        let step = match (who, job) {
            (Who::Leader, Job::Work { .. }) => "one works",
            (Who::Leader, Job::Look("talk")) => "one talks",
            (Who::Leader, Job::Check) => "one checks",
            (Who::Partner, Job::Look("talk")) => "two talks",
            (Who::Partner, Job::Look("help")) => "two helps",
            (Who::Partner, Job::Check) => "two checks",
            (Who::Partner, Job::Takeover) => "two takes over",
            other => panic!("{other:?}"),
        };
        let result = self.does(step, note);
        if job == Job::Takeover {
            self.takeover_started = result.is_ok();
        }
        result
    }
    fn bench(&mut self) -> String {
        self.calls += 1;
        "A place.".into()
    }
    fn copy_bench(&mut self) -> Option<String> {
        (!self.check_copy_unavailable).then(|| self.bench())
    }
    fn change(&mut self) -> Option<Change> {
        self.calls += 1;
        (self.files != "start").then(|| {
            if self.change_unrecorded {
                Change::default()
            } else {
                Change {
                    id: self.files.clone(),
                    files: vec!["a.txt".into()],
                    text: format!("now {}", self.files),
                    ..Change::default()
                }
            }
        })
    }
    fn earlier(&self) -> &Unchecked {
        &self.earlier
    }
    fn keep_unchecked(&mut self, checked: Option<String>) {
        if let Some(change) = self.change()
            && Some(&change.id) != checked.as_ref()
        {
            self.earlier.add(change, usize::MAX);
        }
    }
    fn clear_unchecked(&mut self) {
        self.earlier = Unchecked::default();
    }
    fn set_aside(&mut self) -> Result<(), String> {
        self.calls += 1;
        if !self.copies {
            return Err("No copies.".into());
        }
        self.first = Some(std::mem::replace(&mut self.files, "start".into()));
        Ok(())
    }
    fn first_back(&mut self) -> Result<(), String> {
        self.calls += 1;
        if let Some(why) = self.restore_error {
            return Err(why.into());
        }
        self.files = self.first.take().expect("nothing was set aside");
        Ok(())
    }
    fn takeover_started(&self) -> bool {
        self.takeover_started
    }
    fn offer(&mut self, _stays: Who) {}
    fn seen(&self) -> Vec<Seen> {
        self.tests[0].clone()
    }
    fn failed(&self) -> Option<(String, String)> {
        Some(("cargo test".into(), "one is not two".into()))
    }
    fn helped(&mut self) {
        self.helped += 1;
    }
    fn again(&mut self, _: &[Seen]) -> Vec<Seen> {
        self.calls += 1;
        self.tests[1].clone()
    }
    fn place(&self) -> usize {
        10 + self.asked.len()
    }
    fn show(&mut self, row: Step) {
        self.calls += 1;
        self.rows.push(row);
    }
    fn busy(&mut self, now: &str) {
        self.busy.push(now.to_owned());
    }
    fn say(&mut self, answer: &str, note: Option<String>) -> Result<(), String> {
        self.said.push(answer.to_owned());
        self.notes.extend(note);
        Ok(())
    }
    fn tell(&mut self, line: &str) {
        self.told.push(line.to_owned());
    }
    fn answered(&mut self, _: Who) {}
    fn head(&mut self, line: &str) {
        self.heads.push((self.said.len(), line.to_owned()));
    }
    fn partner_stopped(&mut self, step: &str, _: &str, _: &RequestError) {
        self.stops.push(step.to_owned());
    }
    fn close(&mut self) -> bool {
        !std::mem::take(&mut self.words)
    }
    fn finish(
        &mut self,
        ended: Result<(&'static str, Who), RequestError>,
    ) -> Result<Ended, RequestError> {
        let kept = ended.as_ref().map(|ended| *ended);
        self.finished.push(kept.map_err(|why| why.message.clone()));
        ended.map(|(reason, who)| Ended {
            reason,
            usage: Usage::default(),
            model: Some(json!(self.who(who).0)),
        })
    }
}

/// Both pages and the plan.
const START: [(&str, Does); 4] = [
    ("one looks", Says("page one")),
    ("two looks", Says("page two")),
    ("two talks", Says("answer two")),
    ("one talks", Says("the plan")),
];
const RED: Does = Says("a.txt:1 is wrong\nREPAIR");

fn play(rest: &[(&'static str, Does)]) -> Play {
    Play::new(&[&START, rest].concat())
}

/// Red three times, so that the partner begins anew.
fn to_takeover(rest: &[(&'static str, Does)]) -> Play {
    let red = [
        ("one works", Writes("A", "report one")),
        ("two checks", RED),
        ("one works", Writes("A2", "report two")),
        ("two checks", RED),
        ("one works", Writes("A3", "report three")),
        ("two checks", RED),
    ];
    play(&[&red, rest].concat())
}

fn test(name: &str, passed: bool) -> Seen {
    Seen {
        folder: PathBuf::from("/project"),
        command: name.into(),
        passed,
    }
}

const ONE: Result<(&str, Who), String> = Ok(("end_turn", Who::Leader));
const TWO: Result<(&str, Who), String> = Ok(("end_turn", Who::Partner));

#[test]
fn both_look_and_talk_one_works_and_a_green_check_ends_the_message() {
    let play = play(&[
        ("one works", Writes("A", "the report")),
        ("two checks", Says("Tested it.\n\n**ACCEPT**")),
    ])
    .full();
    assert_eq!(play.said, ["the report"]);
    assert_eq!(play.finished, [ONE]);
    assert_eq!(play.files, "A");
    assert_eq!(
        play.shown(),
        [
            "Look by One: completed",
            "Look by Two: completed",
            "Talk by Two: completed",
            "Talk by One: completed",
            "Check by Two: completed",
        ]
    );
    // Both rows of the look stand there before the first of them ends.
    assert!(play.rows[0].status.is_empty() && play.rows[1].status.is_empty());
    assert_eq!(
        play.row("Check by Two").text,
        "Found nothing that needs a repair.\n\nTested it."
    );
    assert!(
        play.busy
            .contains(&"One and Two look at the project".into())
    );
    assert!(play.busy.contains(&"One works on the task".into()));
    assert!(play.busy.contains(&"Two checks the work".into()));
    assert!(play.note("two talks").contains(r#"{"page":"page one"}"#));
    let compared = json!({"page": "page two", "answer": "answer two"});
    assert!(play.note("one talks").ends_with(&compared.to_string()));
    for (_, note) in &play.asked {
        assert!(note.starts_with(FROM_NUVO));
    }
}

#[test]
fn what_one_model_wrote_is_quoted_without_keys_and_not_longer_than_a_page() {
    let long: &'static str = format!("secret-key \"}}\n{}", "é".repeat(3000)).leak();
    let play = Play::new(&[
        ("one looks", Says(long)),
        ("two looks", Says("page two")),
        ("two talks", Says("answer two")),
        ("one talks", Says("the plan")),
        ("one works", Says("nothing to do")),
    ])
    .full();
    let (words, quoted) = play.note("two talks").split_once('\n').unwrap();
    assert!(words.starts_with(FROM_NUVO));
    let quoted: Value = serde_json::from_str(quoted).unwrap();
    let page = quoted["page"].as_str().unwrap();
    assert!(page.starts_with("[key] \"}\n"));
    assert_eq!(page.chars().count(), PAGE);
    assert_eq!(play.row("Look by One").text, page);
}

#[test]
fn the_leaders_report_is_not_in_what_the_partner_gets_at_the_check() {
    let mut play = play(&[
        ("one works", Writes("A", "all is perfect")),
        ("two checks", RED),
        ("one works", Writes("A2", "now it is perfect")),
        ("two checks", Says("ACCEPT")),
    ]);
    play.tests[0] = vec![test("cargo test", true)];
    let play = play.full();
    for (step, note) in &play.asked {
        assert!(!note.contains("perfect"), "{step}");
    }
    let check = play.note("two checks");
    assert!(check.contains("now A2") && check.contains("a.txt"));
    assert!(check.contains(r#""command":"cargo test""#) && check.contains(r#""passed":true"#));
}

#[test]
fn a_red_check_is_repaired_and_checked_again() {
    let play = play(&[
        ("one works", Writes("A", "first report")),
        ("two checks", RED),
        ("one works", Writes("A2", "second report")),
        ("two checks", Says("ACCEPT")),
    ])
    .full();
    assert!(play.note("one works").contains("a.txt:1 is wrong"));
    // One answer for the person: the last one. The first stays behind the row that found it wrong.
    assert_eq!(play.said, ["second report"]);
    assert_eq!(play.finished, [ONE]);
    let checks: Vec<_> = play.rows.iter().filter(|row| row.step == "check").collect();
    assert_eq!(checks[1].text, "Asks for a repair.\n\na.txt:1 is wrong");
    assert_eq!((checks[1].attempt, checks[1].hides), (1, 1));
    assert_eq!((checks[3].attempt, checks[3].hides), (2, 0));
    assert_eq!(
        play.row("Check by Two").text,
        "Found nothing that needs a repair."
    );
}

#[test]
fn the_same_change_is_not_checked_twice_after_green() {
    let mut play = play(&[
        ("one works", Writes("A", "the report")),
        ("two checks", Says("ACCEPT")),
        ("one works", Says("an answer to your question")),
    ]);
    play.words = true;
    let play = play.full();
    // What the person wrote during the check gets its own answer.
    assert_eq!(play.said, ["the report", "an answer to your question"]);
    assert_eq!(play.note("one works"), "");
    assert_eq!(play.finished, [ONE]);
}

#[test]
fn after_three_red_checks_the_partner_begins_anew_and_its_better_result_stays() {
    let mut play = to_takeover(&[("two takes over", Writes("B", "report of two"))]);
    play.tests = [
        vec![test("a", true), test("b", false)],
        vec![test("a", true), test("b", true)],
    ];
    let play = play.full();
    assert_eq!(play.finished, [TWO]);
    assert_eq!(play.files, "B");
    assert_eq!(play.said, ["report of two"]);
    let takeover = play.note("two takes over");
    assert!(takeover.contains("the plan") && takeover.contains("a.txt:1 is wrong"));
    assert_eq!(
        play.row("Result").text,
        "Tests that pass: 1 of 2 with One, 2 of 2 with Two. The work of Two stays."
    );
    // The leading model learns that the files are not its own.
    assert!(play.notes[0].contains("its work stays") && play.notes[0].contains("a.txt"));
}

#[test]
fn after_three_red_checks_the_leaders_better_result_comes_back() {
    let mut play = to_takeover(&[("two takes over", Writes("B", "report of two"))]);
    play.tests = [vec![test("a", true)], vec![test("a", false)]];
    let play = play.full();
    assert_eq!(play.finished, [ONE]);
    assert_eq!(play.files, "A3");
    assert_eq!(
        play.said,
        ["report three\n\nNUVO: Two still finds: a.txt:1 is wrong"]
    );
    assert!(play.row("Result").text.ends_with("The work of One stays."));
}

#[test]
fn a_tie_keeps_the_first_unless_the_leading_model_accepts_the_second() {
    let tests = [Vec::new(), vec![test("a", true)], vec![test("a", false)]];
    for tests in tests {
        let words = [
            (Says("ACCEPT"), "B", TWO),
            (RED, "A3", ONE),
            (Says("I cannot say."), "A3", ONE),
            (Fails("No answer."), "A3", ONE),
        ];
        for (word, files, ended) in words {
            let mut play = to_takeover(&[
                ("two takes over", Writes("B", "report of two")),
                ("one checks", word),
            ]);
            play.tests = [tests.clone(), tests.clone()];
            let play = play.full();
            assert_eq!(play.files, files);
            assert_eq!(play.finished, [ended]);
            assert!(!play.note("one checks").contains("report of two"));
            assert_eq!(play.said.len(), 1);
        }
    }
}

#[test]
fn a_refusal_during_the_takeover_check_restores_the_leaders_files() {
    let play = to_takeover(&[
        ("two takes over", Writes("B", "report of two")),
        ("one checks", Does::RefusalThenStop),
    ])
    .full();
    assert_eq!(play.finished, [Ok(("refusal", Who::Leader))]);
    assert_eq!(play.files, "A3");
    assert_eq!(play.told, ["NUVO: The files are again as One left them."]);
}

#[test]
fn a_result_that_loses_a_test_never_stays() {
    let mut play = to_takeover(&[("two takes over", Writes("B", "report of two"))]);
    play.tests = [
        vec![test("a", true), test("b", false)],
        vec![test("a", false), test("b", true)],
    ];
    let play = play.full();
    assert_eq!((play.files.as_str(), &play.finished[0]), ("A3", &ONE));
}

#[test]
fn the_same_test_failed_twice_brings_help_and_then_the_partner() {
    let mut play = play(&[
        ("one works", Twice("cargo test")),
        ("two helps", Says("try the other end")),
        ("one works", Twice("cargo test")),
        ("two takes over", Writes("B", "report of two")),
    ]);
    play.tests = [vec![test("a", false)], vec![test("a", true)]];
    let play = play.full();
    let asked = play.note("two helps");
    assert!(asked.contains("cargo test") && asked.contains("one is not two"));
    let notes: Vec<_> = play
        .asked
        .iter()
        .filter(|(step, _)| *step == "one works")
        .collect();
    assert!(notes[1].1.contains(r#"{"advice":"try the other end"}"#));
    assert_eq!(play.helped, 1);
    assert!(play.note("two takes over").contains("failed twice again"));
    assert_eq!(play.finished, [TWO]);
}

#[test]
fn after_help_the_leading_model_goes_on_to_its_answer() {
    let play = play(&[
        ("one works", Twice("cargo test")),
        ("two helps", Says("try the other end")),
        ("one works", Writes("A", "it works now")),
        ("two checks", Says("ACCEPT")),
    ])
    .full();
    assert_eq!(play.said, ["it works now"]);
    assert!(play.shown().contains(&"Help by Two: completed".into()));
}

#[test]
fn help_is_a_question_to_the_partner_and_no_answer() {
    let play = play(&[
        ("one works", Says("HELP which port is it?")),
        ("two helps", Says("8080")),
        ("one works", Says("I looked.\nHELP and now?")),
        ("two helps", Fails("The service is away.")),
        ("one works", Says("done")),
    ])
    .full();
    assert!(play.asked[5].1.contains("which port is it?"));
    assert_eq!(play.said, ["done"]);
    // The row stands in the place of the word.
    assert_eq!(play.row("Help by Two").hides, 1);
    assert_eq!(play.row("Help by Two").status, "failed");
}

#[test]
fn handover_gives_the_task_to_the_partner() {
    let mut play = play(&[
        (
            "one works",
            Writes("A", "HANDOVER I do not know this language"),
        ),
        ("two takes over", Writes("B", "report of two")),
    ]);
    play.tests = [vec![test("a", true)], vec![test("a", true)]];
    let play = play.full();
    assert!(
        play.note("two takes over")
            .contains("I do not know this language")
    );
    // The leading model has no answer for its half work, so a tie is enough.
    assert_eq!((play.files.as_str(), &play.finished[0]), ("B", &TWO));
    assert_eq!(play.said, ["report of two"]);
}

#[test]
fn half_work_that_passes_more_tests_comes_back_with_a_line() {
    let mut play = play(&[
        ("one works", Writes("A", "HANDOVER it is too much")),
        ("two takes over", Writes("B", "report of two")),
    ]);
    play.tests = [vec![test("a", true)], vec![test("a", false)]];
    let play = play.full();
    assert_eq!((play.files.as_str(), &play.finished[0]), ("A", &ONE));
    assert_eq!(play.said, ["NUVO: One did not finish this: it is too much"]);
}

#[test]
fn a_short_message_goes_to_the_leading_model_alone() {
    let play = Play::new(&[("one works", Says("You are welcome."))]).run(Way::Full, false);
    assert_eq!(play.asked, [("one works", String::new())]);
    assert!(play.rows.is_empty());
    assert_eq!(play.said, ["You are welcome."]);
    // But what it changes is checked.
    let play = Play::new(&[
        ("one works", Writes("A", "done")),
        ("two checks", Says("ACCEPT")),
    ])
    .run(Way::Full, false);
    assert_eq!(play.steps(), ["one works", "two checks"]);
}

#[test]
fn a_whole_task_in_chinese_japanese_or_korean_is_not_short() {
    for short in [
        "",
        "thanks",
        "go on",
        "Yes, please do that now.",
        "谢谢,请继续",
        "ありがとう、続けて",
    ] {
        assert!(!is_long(short), "{short}");
    }
    for long in [
        "Repair the date in the report: it is one day early in every March.",
        "请修复报告里的日期错误:每年三月的日期都早了一天。",
        "レポートの日付を直してください。三月だけ一日早く表示されます。",
        "보고서의 날짜를 고쳐 주세요. 삼월에만 하루 빠르게 표시됩니다.",
    ] {
        assert!(is_long(long), "{long}");
    }
}

#[test]
fn without_a_change_nobody_checks() {
    let play = play(&[("one works", Says("It is in main.rs."))]).full();
    assert_eq!(play.said, ["It is in main.rs."]);
    assert!(!play.shown().iter().any(|row| row.starts_with("Check")));
}

#[test]
fn a_check_row_starts_with_the_verdict_and_repairs_get_only_findings() {
    for (answer, row, findings) in [
        (
            "**Checked.**\nACCEPT",
            "Found nothing that needs a repair.\n\n**Checked.**",
            None,
        ),
        (
            "**Read this.**\nREPAIR",
            "Asks for a repair.\n\n**Read this.**",
            Some("**Read this.**"),
        ),
        ("ACCEPT", "Found nothing that needs a repair.", None),
        (
            "REPAIR",
            "Asks for a repair.",
            Some("It is not content, and did not say why."),
        ),
    ] {
        let mut script = vec![
            ("one works", Writes("A", "report")),
            ("two checks", Says(answer)),
        ];
        if findings.is_some() {
            script.extend([
                ("one works", Writes("B", "repaired")),
                ("two checks", Says("ACCEPT")),
            ]);
        }
        let play = Play::new(&script).run(Way::Check, true);
        let shown = play
            .rows
            .iter()
            .find(|row| row.step == "check" && row.status == "completed")
            .unwrap();
        assert_eq!(shown.text, row, "{answer}");
        if let Some(findings) = findings {
            let data: Value =
                serde_json::from_str(play.note("one works").split_once('\n').unwrap().1).unwrap();
            assert_eq!(data, json!({"findings": findings}));
        }
    }
}

fn stopped_with_changes() -> Play {
    let mut play = Play::new(&[("one works", Writes("A", "report"))]);
    play.stop_at = 1;
    let play = play.run(Way::Check, false);
    assert_eq!(play.finished, [Ok(("cancelled", Who::Leader))]);
    assert_eq!(play.steps(), ["one works"]);
    play
}

#[test]
fn a_stop_leaves_one_check_for_the_next_message_even_without_new_changes() {
    let play = stopped_with_changes().next(&[
        ("one works", Says("continued")),
        ("two checks", Says("ACCEPT")),
    ]);
    assert_eq!(play.steps(), ["one works", "two checks"]);
    let (words, data) = play.note("two checks").split_once('\n').unwrap();
    assert!(words.contains("stopped before its check") && words.contains("as it is now"));
    let data: Value = serde_json::from_str(data).unwrap();
    assert!(
        data["earlier unchecked changes"]
            .to_string()
            .contains("now half")
    );
    assert_eq!(data["change"], "");
    let play = play.next(&[("one works", Says("an answer"))]);
    assert_eq!(play.steps(), ["one works"]);
}

#[test]
fn a_question_after_a_stop_is_answered_and_repairs_nothing_unasked() {
    let play =
        stopped_with_changes().next(&[("one works", Says("the answer")), ("two checks", RED)]);
    assert_eq!(play.steps(), ["one works", "two checks"]);
    assert_eq!(
        play.said,
        [
            "the answer\n\nNUVO: Two checked the work of an earlier message that had no check yet. Nothing was changed for it. Write what NUVO should do. The check found:\n\na.txt:1 is wrong"
        ]
    );
    assert!(play.note("two checks").contains("do not answer it"));
    let [told] = &play.notes[..] else {
        panic!("{:?}", play.notes);
    };
    assert!(
        told.contains("a.txt:1 is wrong") && told.contains("Repair it only when the user asks")
    );
    // The leading model knows it when the person asks for the repair, and the partner does not say it twice.
    let play = play.next(&[("one works", Says("an answer"))]);
    assert_eq!(play.steps(), ["one works"]);
}

#[test]
fn a_word_during_the_check_of_stopped_work_is_still_read() {
    let mut play = stopped_with_changes();
    play.words = true;
    let play = play.next(&[
        ("one works", Says("the answer")),
        ("two checks", RED),
        ("one works", Says("the answer to the word")),
    ]);
    assert_eq!(play.steps(), ["one works", "two checks", "one works"]);
    assert_eq!(play.said.len(), 2);
    assert_eq!(play.said[1], "the answer to the word");
}

#[test]
fn a_message_that_goes_on_after_a_stop_is_repaired_as_always() {
    let play = stopped_with_changes().next(&[
        ("one works", Writes("B", "went on")),
        ("two checks", RED),
        ("one works", Writes("B2", "repaired")),
        ("two checks", RED),
        ("one works", Writes("B3", "repaired again")),
        ("two checks", Says("ACCEPT")),
    ]);
    assert_eq!(play.said, ["repaired again"]);
    // The leading model decides each time what of it the person wants repaired now.
    for repair in [2, 4] {
        let (_, words) = &play.asked[repair];
        assert!(words.contains("an earlier message that was stopped"));
    }
    assert!(!play.asked[1].1.contains("left for the user"));
    assert!(play.asked[3].1.contains("left for the user"));
    let play = play.next(&[
        ("one works", Writes("C", "more")),
        ("two checks", RED),
        ("one works", Writes("C2", "repaired")),
        ("two checks", Says("ACCEPT")),
    ]);
    assert!(!play.asked[2].1.contains("an earlier message"));
}

#[test]
fn a_partner_refusal_does_not_leave_another_check() {
    let play = stopped_with_changes().next(&[
        ("one works", Writes("B", "report")),
        ("two checks", Does::Refuses),
    ]);
    assert_eq!(play.steps(), ["one works", "two checks"]);
    assert!(
        play.note("two checks")
            .contains("earlier unchecked changes")
    );
    assert_eq!(play.stops, ["check"]);
    let play = play.next(&[("one works", Says("an answer"))]);
    assert_eq!(play.steps(), ["one works"]);
}

#[test]
fn a_check_without_a_copy_or_a_change_list_is_skipped() {
    let mut play = Play::new(&[("one works", Writes("A", "the report"))]);
    play.change_unrecorded = true;
    play.check_copy_unavailable = true;
    let play = play.run(Way::Check, true);
    assert_eq!(play.steps(), ["one works"]);
    assert_eq!(play.said, ["the report"]);
    assert!(play.rows.iter().all(|row| row.step != "check"));
    assert_eq!(
        play.told,
        [
            "NUVO did not check this answer because it could neither copy the project nor list the changes, so review the changes yourself."
        ]
    );
}

#[test]
fn the_short_way_works_and_checks_only() {
    let play = Play::new(&[
        ("one works", Writes("A", "first")),
        ("two checks", RED),
        ("one works", Writes("A2", "second")),
        ("two checks", Says("ACCEPT")),
    ])
    .run(Way::Check, true);
    assert_eq!(play.said, ["second"]);
    assert!(!play.asked[0].1.contains("HELP"));
}

#[test]
fn a_partner_that_drops_out_leaves_the_leading_model_to_go_on() {
    let work = ("one works", Writes("A", "the report"));
    let out = Fails("The provider refused this model.");
    let nobody =
        "NUVO: Two dropped out. Nobody checked the work of One. The provider refused this model.";
    let repair = "NUVO: Two dropped out. Nobody checked the last repair of One. The provider refused this model.";
    let red = [
        ("one works", Writes("A1", "report one")),
        ("two checks", RED),
        work,
        ("two checks", out),
    ];
    let scripts: [(&[(&str, Does)], &str); 5] = [
        (
            &[("one looks", Says("page")), ("two looks", out), work],
            nobody,
        ),
        (&[START[0], START[1], ("two talks", out), work], nobody),
        (
            &[
                &START[..],
                &[("one works", Says("HELP me")), ("two helps", out), work],
            ]
            .concat(),
            nobody,
        ),
        (&[&START[..], &[work, ("two checks", out)]].concat(), nobody),
        (&[&START[..], &red].concat(), repair),
    ];
    for (script, line) in scripts {
        let play = Play::new(script).full();
        assert_eq!(play.said, ["the report"]);
        assert_eq!(play.finished, [ONE]);
        // The person reads it at the head of the answer. It is no safety stop.
        assert_eq!(play.heads, [(0, line.to_owned())]);
        assert!(play.told.is_empty() && play.stops.is_empty());
        let failed = play
            .rows
            .iter()
            .rfind(|row| row.status == "failed")
            .unwrap();
        assert_eq!(failed.text, "The provider refused this model.");
        assert_eq!(
            (failed.model.as_str(), failed.head.as_str()),
            ("b/two", line)
        );
    }
    // During a takeover the leader's result comes back.
    let play = to_takeover(&[("two takes over", out)]).full();
    assert_eq!((play.files.as_str(), &play.finished[0]), ("A3", &ONE));
    assert!(play.said[0].starts_with("report three"));
    let line = "NUVO: Two dropped out while it did the task anew. The files are again as One left them. The provider refused this model.";
    assert_eq!(play.heads, [(0, line.to_owned())]);
}

#[test]
fn a_check_without_a_clear_word_is_no_check_for_the_person() {
    let work = ("one works", Writes("A", "the report"));
    let play = play(&[work, ("two checks", Says("Well, perhaps."))]).full();
    let line = "NUVO: The check by Two ended without a clear word. Nobody checked the work of One.";
    assert_eq!(play.said, ["the report"]);
    assert_eq!(play.heads, [(0, line.to_owned())]);
    let row = play.row("Check by Two");
    assert_eq!((row.status.as_str(), row.head.as_str()), ("failed", line));
}

#[test]
fn a_stop_is_no_fault_of_the_partner() {
    let work = ("one works", Writes("A", "the report"));
    let whole = play(&[work, ("two checks", Says("ACCEPT"))]);
    for at in 1..60 {
        let mut play = whole.clone();
        play.stop_at = at;
        let play = play.run(Way::Full, true);
        assert!(play.heads.is_empty() && play.told.is_empty(), "{at}");
    }
}

/// A stop of the partner's provider holds for the whole message. The leading model is not asked
/// again, what it had finished stays, and the person reads once what happened.
#[test]
fn a_partner_stopped_by_a_filter_ends_the_message_in_every_step() {
    let filter = "NUVO: Two was stopped by a filter of its provider, so this message ends here. This can be a false alarm. No model sees this message again. The provider says: “Blocked by label.” (error)";
    let refusal =
        "NUVO: Two refused to answer, so this message ends here. This can be a false alarm.";
    let work = ("one works", Writes("A", "the report"));
    let hands_over = ("one works", Writes("A", "HANDOVER I cannot"));
    for (no, line) in [
        (Filtered("Blocked by label."), filter),
        (Does::Refuses, refusal),
    ] {
        let start = line.split_once(',').unwrap().0;
        let red = [
            ("one works", Writes("A", "report one")),
            ("two checks", RED),
            ("one works", Writes("A2", "report two")),
            ("two checks", RED),
            ("one works", Writes("A3", "report three")),
            ("two checks", RED),
            ("two takes over", no),
        ];
        let stopped = [
            (Way::Full, "look", Play::new(&[START[0], ("two looks", no)])),
            (
                Way::Full,
                "talk",
                Play::new(&[START[0], START[1], ("two talks", no)]),
            ),
            (
                Way::Full,
                "help",
                play(&[("one works", Says("HELP me")), ("two helps", no)]),
            ),
            (Way::Full, "check", play(&[work, ("two checks", no)])),
            (
                Way::Full,
                "takeover",
                play(&[hands_over, ("two takes over", no)]),
            ),
            (Way::Full, "takeover", play(&red)),
            (Way::Check, "check", Play::new(&[work, ("two checks", no)])),
            (
                Way::Check,
                "takeover",
                Play::new(&[hands_over, ("two takes over", no)]),
            ),
            (Way::Check, "takeover", Play::new(&red)),
        ];
        for (way, step, play) in stopped {
            let whole = play.script.len();
            // A Stop at any moment after it hides neither the line nor the mark.
            for at in 1..60 {
                let mut play = play.clone();
                play.stop_at = at;
                let play = play.run(way, true);
                let lines = play.heads.iter().map(|(_, head)| head).chain(&play.told);
                let lines = lines.filter(|told| told.starts_with(start)).count();
                assert_eq!(lines, play.stops.len(), "{way:?} {step} {at}");
            }
            let play = play.run(way, true);
            assert_eq!(
                play.asked.len(),
                whole,
                "{way:?} {step}: {:?}",
                play.steps()
            );
            assert_eq!(play.stops, [step], "{way:?}");
            assert!(play.earlier.is_empty(), "{way:?} {step}");
            let answer = match (step, whole) {
                ("check", _) => vec!["the report"],
                ("takeover", 7 | 11) => {
                    vec!["report three\n\nNUVO: Two still finds: a.txt:1 is wrong"]
                }
                _ => Vec::new(),
            };
            assert_eq!(play.said, answer, "{way:?} {step}");
            let mut line = line.to_owned();
            if step == "takeover" {
                // The leader's files come back first.
                assert_eq!(play.files, if answer.is_empty() { "A" } else { "A3" });
                line = line.replace(
                    "ends here.",
                    "ends here. The files are again as One left them.",
                );
            }
            if answer.is_empty() {
                assert_eq!(
                    play.finished,
                    [Ok(("refusal", Who::Leader))],
                    "{way:?} {step}"
                );
                assert_eq!(
                    (play.told.as_slice(), play.heads.len()),
                    (&[line.clone()][..], 0)
                );
            } else {
                assert_eq!(play.finished, [ONE], "{way:?} {step}");
                assert_eq!(
                    (play.told.len(), &play.heads),
                    (0, &vec![(0, line.clone())])
                );
            }
            let row = play.rows.iter().rfind(|row| row.step == step).unwrap();
            assert_eq!((row.status.as_str(), &row.head), ("failed", &line));
        }
        // The end of the money at the leading model does not hide it either.
        let play = Play::new(&[("one looks", NoMoney), ("two looks", no)]).full();
        assert_eq!(play.finished, [Ok(("refusal", Who::Leader))]);
        assert_eq!(
            (play.stops.as_slice(), play.told),
            (&["look".to_owned()][..], vec![line.to_owned()])
        );
    }
}

/// No model gets a message later that a filter stopped at the partner: not the same two, not
/// another one, and not after the chat was opened again.
#[test]
fn what_a_filter_stopped_at_the_partner_reaches_no_model_later() {
    // In the look both work at once: the leading model has read its page to the end by then.
    let filter = json!({"finish_reason": "content_filter", "after": 500});
    let page = |text: &str| json!(text);
    let later = "Which program of this project reads the settings, and where does it say so?";
    let secret = [
        "stands there",
        "marker-one",
        "marker-two",
        "Your work does not stay",
    ];
    let begun = [page("marker-one page"), page("marker-one plan")];
    let heard = [page("marker-two page"), page("marker-two answer")];
    let edit = writes("a.txt", "marker-one\n");
    let cases: [(&str, Way, Vec<Value>, Vec<Value>); 7] = [
        ("look", Way::Full, vec![begun[0].clone()], vec![]),
        (
            "talk",
            Way::Full,
            vec![begun[0].clone()],
            vec![heard[0].clone()],
        ),
        (
            "help",
            Way::Full,
            [&begun[..], &[page("HELP marker-one")]].concat(),
            heard.to_vec(),
        ),
        (
            "check",
            Way::Full,
            [&begun[..], &[edit.clone(), page("marker-one report")]].concat(),
            heard.to_vec(),
        ),
        (
            "takeover",
            Way::Full,
            [&begun[..], &[edit.clone(), page("HANDOVER marker-one")]].concat(),
            heard.to_vec(),
        ),
        (
            "check",
            Way::Check,
            vec![edit.clone(), page("marker-one report")],
            vec![],
        ),
        (
            "takeover",
            Way::Check,
            vec![edit, page("HANDOVER marker-one")],
            vec![],
        ),
    ];
    for (step, way, one, two) in cases {
        for reopened in [false, true] {
            let what = format!("{step} {way:?} {reopened}");
            let (first, second) = (one.len(), two.len() + 1);
            // The next message has the two in each other's place.
            let one = [&one[..], &[page("page"), page("answer")]].concat();
            let two = [
                &two[..],
                &[
                    filter.clone(),
                    page("page"),
                    page("plan"),
                    page("It is main."),
                ],
            ]
            .concat();
            let mut desk = Desk::new(&one, &two);
            desk.pair.way = way;
            let ended = desk.turn(TASK).unwrap();
            let done = step == "check";
            assert_eq!(
                ended.reason,
                if done { "end_turn" } else { "refusal" },
                "{what}"
            );
            let stopped = &ended.model.unwrap()["partnerStopped"];
            assert_eq!(stopped["safetyStop"], true, "{what}");
            assert_eq!(desk.requests(Who::Leader).len(), first, "{what}");
            assert_eq!(desk.requests(Who::Partner).len(), second, "{what}");
            let read = desk.read();
            assert_eq!(
                read.matches("was stopped by a filter").count(),
                1,
                "{what}: {read}"
            );
            assert_eq!(read.contains("marker-one report"), done, "{what}: {read}");
            assert!(
                Unchecked::open(desk.chat.store.as_ref()).is_empty(),
                "{what}"
            );

            if reopened {
                let (id, folder) = (desk.chat.id.clone(), desk.chat.folder().to_owned());
                desk.chat = Chat::open(&desk.config, folder.clone(), None).unwrap().0;
                desk.chat = Chat::open(&desk.config, folder, Some(&id)).unwrap().0;
                desk.steering = Arc::new(desk.chat.steering());
                *lock(&desk.partner) = None;
            }
            fs::write(desk.dir.path().join("project/a.txt"), "one\n").unwrap();
            desk.pair.way = Way::Full;
            let pair = &mut desk.pair;
            std::mem::swap(&mut pair.leader, &mut pair.partner);
            assert_eq!(desk.turn(later).unwrap().reason, "end_turn", "{what}");
            let requests = [
                &desk.requests(Who::Leader)[first..],
                &desk.requests(Who::Partner)[second..],
            ]
            .concat();
            assert_eq!(requests.len(), 5, "{what}");
            for request in requests {
                let request = request["messages"].to_string();
                assert!(request.contains(later), "{what}");
                for words in secret {
                    assert!(!request.contains(words), "{what}: {words} in {request}");
                }
            }
        }
    }
}

#[test]
fn a_leading_model_that_drops_out_is_followed_by_the_partner() {
    let away = Fails("The service is away.");
    let anew = ("two takes over", Writes("B", "report of two"));
    let scripts: [&[(&str, Does)]; 3] = [
        &[("one looks", away), START[1], anew],
        &[START[0], START[1], START[2], ("one talks", away), anew],
        &[&START[..], &[("one works", away), anew]].concat(),
    ];
    for script in scripts {
        let play = Play::new(script).full();
        assert_eq!((play.files.as_str(), &play.finished[0]), ("B", &TWO));
        assert_eq!(play.said, ["report of two"]);
        assert!(play.note("two takes over").contains("The service is away."));
        assert_eq!(
            play.row("Result").text,
            "One did not finish: The service is away. The work of Two stays. Nobody checked it."
        );
    }
}

#[test]
fn when_both_are_out_the_message_ends_with_the_words_of_the_leading_provider() {
    let scripts: [&[(&str, Does)]; 2] = [
        &[
            ("one looks", Fails("One is away.")),
            ("two looks", Fails("Two is away.")),
        ],
        &[
            &START[..],
            &[
                ("one works", Fails("One is away.")),
                ("two takes over", Fails("Two is away.")),
            ],
        ]
        .concat(),
    ];
    for script in scripts {
        let play = Play::new(script).full();
        assert_eq!(play.finished, [Err("One is away.".into())]);
        assert!(play.said.is_empty() && play.heads.is_empty());
        assert_eq!(play.told, ["NUVO: Two could not take over. Two is away."]);
    }
}

/// Every step there is, in one message.
fn everything() -> Vec<(&'static str, Does)> {
    let middle = [
        ("one works", Twice("cargo test")),
        ("two helps", Says("advice")),
        ("one works", Writes("A", "report one")),
        ("two checks", RED),
        ("one works", Writes("A2", "report two")),
        ("two checks", RED),
        ("one works", Writes("A3", "report three")),
        ("two checks", RED),
        ("two takes over", Writes("B", "report of two")),
        ("one checks", Says("ACCEPT")),
    ];
    [&START[..], &middle].concat()
}

#[test]
fn used_up_money_ends_the_message_in_the_middle_of_any_step() {
    let all = everything();
    for at in 0..all.len() {
        let mut script = all.clone();
        script[at].1 = NoMoney;
        let play = Play::new(&script).run(Way::Full, true);
        // Both looks run at once. After every other step nobody is asked again.
        assert_eq!(play.asked.len(), (at + 1).max(2));
        let (step, _) = all[at];
        let partner = step == "one checks";
        assert_eq!(play.finished, [if partner { TWO } else { ONE }], "{step}");
        let words = play.said.iter().chain(&play.told);
        let sentence = words.filter(|line| line.contains("The budget is used up."));
        assert_eq!(sentence.count(), 1, "{step}");
        let files = match step {
            "two takes over" => {
                assert!(
                    play.told
                        .iter()
                        .any(|line| line.contains("The files are again as One left them."))
                );
                "A3"
            }
            "one checks" => "B",
            _ => &play.files,
        };
        assert_eq!(play.files, files);
    }
}

#[test]
fn a_filter_during_the_deciding_check_brings_the_leaders_files_back() {
    for (stop, ended) in [
        (Filtered("Blocked by label."), Err("Stopped.".into())),
        (Ends("refusal"), Ok(("refusal", Who::Leader))),
    ] {
        let play = to_takeover(&[
            ("two takes over", Writes("B", "report of two")),
            ("one checks", stop),
        ])
        .full();
        assert_eq!(play.finished, [ended]);
        assert_eq!(play.files, "A3");
        assert_eq!(play.told, ["NUVO: The files are again as One left them."]);
    }
}

#[test]
fn a_failed_takeover_reports_when_the_leaders_files_could_not_be_restored() {
    let mut play = to_takeover(&[("two takes over", Fails("The service is away."))]);
    let why = "NUVO could not restore a.txt. The saved result is in /saved.";
    play.restore_error = Some(why);
    let play = play.full();
    assert_eq!(play.files, "start");
    assert!(!play.heads[0].1.contains("files are again as One left them"));
    assert!(play.told.iter().any(|line| line.contains(why)));
}

#[test]
fn a_stop_ends_the_message_at_every_moment_and_leaves_no_half_exchange() {
    let whole = Play::new(&everything()).full();
    assert_eq!(whole.finished, [TWO]);
    for at in 1..whole.calls {
        let mut play = Play::new(&everything());
        play.stop_at = at;
        let play = play.run(Way::Full, true);
        let asked = play.steps();
        if play.finished == [TWO] {
            // It came after the last step.
            assert_eq!(asked.len(), whole.asked.len());
            continue;
        }
        assert_eq!(play.finished, [Ok(("cancelled", Who::Leader))], "{at}");
        // The partner's half work never stays.
        assert!(play.first.is_none(), "{at}");
        if asked.contains(&"two takes over") {
            assert_eq!(play.files, "A3");
            assert_eq!(play.told, ["NUVO: The files are again as One left them."]);
        }
        assert!(asked.len() <= whole.asked.len());
    }
}

#[test]
fn without_copies_of_the_files_nobody_takes_over() {
    let mut play = to_takeover(&[]);
    play.copies = false;
    let play = play.full();
    assert_eq!((play.files.as_str(), &play.finished[0]), ("A3", &ONE));
    assert!(play.said[0].contains("still finds: a.txt:1 is wrong"));
    assert_eq!(play.row("Takeover by Two").status, "failed");
    // It hears that it has to go on by itself. When it asks on and on, the person gets the question.
    let again = ("one works", Says("HANDOVER I cannot"));
    let mut stuck = Play::new(&[START.as_slice(), &[again, again, again, again]].concat());
    stuck.copies = false;
    let stuck = stuck.full();
    assert!(stuck.note("one works").contains(GO_ON));
    assert_eq!(stuck.said, ["NUVO: One is stuck: I cannot"]);
    // Its last word was for NUVO: a row covers it.
    assert_eq!(stuck.rows.last().unwrap().hides, 1);
    assert_eq!(stuck.finished, [ONE]);
}

#[test]
fn an_answer_that_the_leading_provider_declines_or_cuts_off_ends_the_message_as_in_any_chat() {
    for reason in ["refusal", "max_tokens"] {
        let play = play(&[("one works", Ends(reason))]).full();
        assert_eq!(play.finished, [Ok((reason, Who::Leader))]);
    }
}

#[test]
fn a_check_without_a_clear_word_counts_as_no_check() {
    let play = play(&[
        ("one works", Writes("A", "the report")),
        ("two checks", Says("I would ACCEPT this, but")),
    ])
    .full();
    assert_eq!(play.said, ["the report"]);
    assert_eq!(play.row("Check by Two").status, "failed");
}

#[test]
fn only_the_exact_words_are_a_word_to_nuvo() {
    assert_eq!(word("HELP why?"), Some(Word::Help("why?")));
    assert_eq!(word("HELP: why?\n"), Some(Word::Help("why?")));
    assert_eq!(word("HELP"), Some(Word::Help("")));
    assert_eq!(
        word("I looked.\nHANDOVER too big"),
        Some(Word::HandOver("too big"))
    );
    for text in ["", "Help me", "HELPER", "I need HELP", "> HELP a"] {
        assert_eq!(word(text), None, "{text}");
    }
    assert_eq!(verdict("ACCEPT"), Some((true, String::new())));
    assert_eq!(verdict("a\nb\n`REPAIR`."), Some((false, "a\nb".into())));
    assert_eq!(verdict("a\nI ACCEPT"), None);
    assert_eq!(verdict("ACCEPT\nthe rest is fine"), None);
}

/// What a stand-in for a provider answers: words, a call of a tool, or null for nothing at all.
fn stand_in(answers: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
    stand_in_with(answers, |answer| answer)
}

pub(super) fn stand_in_with(
    answers: Vec<Value>,
    mut respond: impl FnMut(Value) -> Value + Send + 'static,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let asked = Arc::<Mutex<Vec<Value>>>::default();
    let requests = Arc::clone(&asked);
    std::thread::spawn(move || {
        for (index, answer) in answers.into_iter().enumerate() {
            let (mut socket, mut reader, body) = loop {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let (mut head, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse().unwrap();
                    }
                    head += &line;
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if !head.starts_with("GET /api/version ") {
                    break (socket, reader, body);
                }
                // This is not Ollama.
                write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            };
            lock(&requests).push(serde_json::from_slice(&body).unwrap());
            let usage = json!({"prompt_tokens": 10, "completion_tokens": 1});
            let answer = respond(answer);
            if let Some(text) = answer["unfinished"].as_str() {
                let event = json!({"choices":[{"delta":{"content":text}}]});
                write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {event}\n\n").unwrap();
                continue;
            }
            let (delta, reason) = match &answer {
                Value::Null => {
                    // Until the other side gives up.
                    let _ = reader.read(&mut [0]);
                    continue;
                }
                Value::String(text) => (json!({"content": text}), "stop"),
                filter if filter["finish_reason"] == "content_filter" => {
                    let after = filter["after"].as_u64().unwrap_or_default();
                    std::thread::sleep(Duration::from_millis(after));
                    (json!({}), "content_filter")
                }
                call => {
                    let function =
                        json!({"name": call["name"], "arguments": call["arguments"].to_string()});
                    let call =
                        json!({"index": 0, "id": format!("call{index}"), "function": function});
                    (json!({"tool_calls": [call]}), "tool_calls")
                }
            };
            let event =
                json!({"choices": [{"delta": delta, "finish_reason": reason}], "usage": usage});
            write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {event}\n\ndata: [DONE]\n\n").unwrap();
        }
    });
    (address, asked)
}

fn bash(command: &str) -> Value {
    json!({"name": "bash", "arguments": {"command": command}})
}

fn writes(path: &str, content: &str) -> Value {
    json!({"name": "write", "arguments": {"path": path, "content": content}})
}

struct Wire(mpsc::Sender<Vec<u8>>);
impl Write for Wire {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let _ = self.0.send(bytes.to_vec());
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A project, an app that counts the money and says yes to every question, and a chat in it.
struct Desk {
    dir: tempfile::TempDir,
    config: Config,
    client: Arc<Client>,
    wire: Arc<Mutex<Vec<Value>>>,
    /// The app says no to the request with this number, and that the money is used up.
    last: Arc<Mutex<usize>>,
    chat: Chat,
    steering: Arc<Steering>,
    partner: Mutex<Option<partner::Partner>>,
    pair: Pair,
    asked: [Arc<Mutex<Vec<Value>>>; 2],
}

const TASK: &str = "Write the word two into the file a.txt, and test that it stands there.";

impl Desk {
    fn new(one: &[Value], two: &[Value]) -> Self {
        Self::with_partner_window(one, two, None)
    }

    fn with_partner_window(one: &[Value], two: &[Value], window: Option<usize>) -> Self {
        Self::build(one, two, window, None)
    }

    /// NUVO's own folder lies elsewhere, for example on a disk of its own.
    fn with_state(one: &[Value], two: &[Value], home: &Path) -> Self {
        Self::build(one, two, None, Some(home))
    }

    fn build(one: &[Value], two: &[Value], window: Option<usize>, home: Option<&Path>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap().join("project");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("a.txt"), "one\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "."],
            &["commit", "-q", "-m", "start"],
        ] {
            let git = std::process::Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&folder)
                .args([
                    "-c",
                    "user.name=Example",
                    "-c",
                    "user.email=example@example.invalid",
                ])
                .args(args)
                .status();
            assert!(git.unwrap().success());
        }
        let config = Config {
            accounts: Accounts::for_host(),
            home: home.map_or_else(|| folder.with_file_name("state"), Path::to_path_buf),
            emx_file: None,
            cortex: None,
        };
        let asked = [("a", "one", one), ("b", "two", two)].map(|(account, model, answers)| {
            let (url, asked) = stand_in(answers.to_vec());
            let account = json!({
                "providerId": account, "label": account, "baseUrl": url, "headers": {},
                "models": [{"id": model, "label": format!("Model {model}"), "format": "openai-chat-completions",
                    "contextWindow": if account == "b" { window } else { None }}],
            });
            config.accounts.read().set(&account).unwrap();
            asked
        });
        let (send, written) = mpsc::channel();
        let client = Arc::new(Client::new(Box::new(Wire(send))));
        client.meet(&json!({"clientCapabilities": {"_meta": {"kaidera/partner": true, "kaidera/activity": true}}}));
        let (wire, last) = (
            Arc::<Mutex<Vec<Value>>>::default(),
            Arc::new(Mutex::new(usize::MAX)),
        );
        let (app, seen, end) = (
            Arc::downgrade(&client),
            Arc::clone(&wire),
            Arc::clone(&last),
        );
        std::thread::spawn(move || {
            let (mut text, mut allowed) = (Vec::new(), 0);
            for bytes in written {
                text.extend(bytes);
                while let Some(line) = text.iter().position(|byte| *byte == b'\n') {
                    let message: Value =
                        serde_json::from_slice(&text.drain(..=line).collect::<Vec<_>>()).unwrap();
                    lock(&seen).push(message.clone());
                    let (Some(id), Some(app)) = (message["id"].as_u64(), app.upgrade()) else {
                        continue;
                    };
                    let answer = if message["method"] == "_kaidera/allow" {
                        allowed += 1;
                        if allowed < *lock(&end) {
                            json!({"allow": true})
                        } else {
                            json!({"allow": false, "reason": "budget", "message": "The budget is used up."})
                        }
                    } else {
                        json!({"outcome": {"outcome": "selected", "optionId": "once"}})
                    };
                    app.answered(id, json!({"result": answer}));
                }
            }
        });
        let (chat, _) = Chat::open(&config, folder, None).unwrap();
        let model = |id: &str| config.accounts.read().partner(id).unwrap();
        Self {
            pair: Pair {
                leader: model("a/one"),
                partner: model("b/two"),
                way: Way::Full,
            },
            steering: Arc::new(chat.steering()),
            chat,
            config,
            client,
            wire,
            last,
            partner: Mutex::default(),
            asked,
            dir,
        }
    }

    fn turn(&mut self, words: &str) -> Result<Ended, RequestError> {
        self.within(words, LIMIT)
    }

    fn within(&mut self, words: &str, limit: Duration) -> Result<Ended, RequestError> {
        let cancel = AtomicBool::new(false);
        self.chat
            .take(Item::user(words.into()), &self.steering)
            .unwrap();
        let mut partner = lock(&self.partner);
        let scene = Scene::new(
            &self.config,
            &self.client,
            &self.pair,
            &self.chat.id,
            &cancel,
            &self.steering,
            limit,
        );
        let mut both = Both::new(&scene, &mut self.chat, &mut partner);
        let long = is_long(&both.task());
        message(&mut both, self.pair.way, long)
    }

    fn file(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.dir.path().join("project").join(name)).ok()
    }

    /// All that the person read as an answer.
    fn read(&self) -> String {
        self.updates("agent_message_chunk")
            .iter()
            .filter_map(|update| update["content"]["text"].as_str())
            .collect()
    }

    fn updates(&self, kind: &str) -> Vec<Value> {
        // The other end of the wire may need a moment: this sign has to arrive behind the rest.
        let sign = json!({"method": "seen", "params": {"number": lock(&self.wire).len()}});
        self.client.send(&sign);
        let end = Instant::now() + LIMIT;
        while !lock(&self.wire).contains(&sign) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        let wire = lock(&self.wire);
        let updates = wire.iter().map(|message| &message["params"]["update"]);
        updates
            .filter(|update| update["sessionUpdate"] == kind)
            .cloned()
            .collect()
    }

    fn purposes(&self) -> Vec<String> {
        let wire = lock(&self.wire);
        let asked = wire
            .iter()
            .filter(|line| line["method"] == "_kaidera/allow");
        asked
            .map(|line| {
                let text = |name: &str| line["params"][name].as_str().unwrap();
                format!("{} {}", text("model"), text("purpose"))
            })
            .collect()
    }

    fn requests(&self, who: Who) -> Vec<Value> {
        lock(&self.asked[who as usize]).clone()
    }
}

/// Everything that the person or NUVO said to the model in this request.
fn told(request: &Value) -> String {
    let messages = request["messages"].as_array().unwrap().iter();
    let told = messages.filter(|message| message["role"] == "user");
    told.map(|message| message["content"].to_string()).collect()
}

/// Two models that only talk: the leader looks, plans and reports, the partner looks and answers.
fn talking(turns: usize) -> (Vec<Value>, Vec<Value>) {
    let said = |lines: &[&str]| {
        std::iter::repeat_n(
            lines.iter().map(|text| json!(text)).collect::<Vec<_>>(),
            turns,
        )
        .flatten()
        .collect()
    };
    (
        said(&["page of one", "the plan", "Report of one: it is done."]),
        said(&["page of two", "answer of two"]),
    )
}

const FULL_DISK_NOTICE: &str = "NUVO keeps no copy of the files as they were at the start, so the other result cannot be taken over this time. The work goes on. The disk is full. Make room, then go on.\n\n";

/// A desk whose folder of NUVO lies on a disk that is full except for a few pages, which the
/// chat's own next line needs. The first message was played outside Git, so no copies of an
/// earlier state take room away. The test disk holds one megabyte in all, so every failure there
/// counts as a full disk; what the first message said is dropped. Gives the filler to remove when
/// the person makes room.
fn desk_on_a_full_disk(home: &Path, turns: usize) -> (Desk, PathBuf) {
    let (one, two) = talking(turns);
    let mut desk = Desk::with_state(&one, &two, home);
    fs::remove_dir_all(desk.dir.path().join("project/.git")).unwrap();
    assert_eq!(desk.turn(TASK).unwrap().reason, "end_turn");
    // Read first: it waits until the last words are here, or they would count as the next answer.
    assert_eq!(desk.read().matches("Report of one: it is done.").count(), 1);
    lock(&desk.wire).clear();
    let project = desk.dir.path().join("project");
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-q", "-m", "start"],
    ] {
        assert!(
            std::process::Command::new("git")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&project)
                .args([
                    "-c",
                    "user.name=Example",
                    "-c",
                    "user.email=example@example.invalid"
                ])
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let filler = crate::small_disk::fill(home);
    let full = fs::metadata(&filler).unwrap().len();
    let file = fs::OpenOptions::new().write(true).open(&filler).unwrap();
    file.set_len(full - 4 * 4096).unwrap();
    (desk, filler)
}

fn notices(desk: &Desk) -> Vec<String> {
    desk.updates("agent_message_chunk")
        .iter()
        .filter(|update| {
            update["content"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("disk is full"))
        })
        .map(|update| update["content"]["text"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_full_disk_keeps_no_copies_and_the_person_reads_it_once() {
    crate::small_disk::mounted(
        "fusion::tests::a_full_disk_keeps_no_copies_and_the_person_reads_it_once",
        |home| {
            let (mut desk, filler) = desk_on_a_full_disk(home, 2);
            let ended = desk.turn(TASK).unwrap();
            assert_eq!(ended.reason, "end_turn", "the work goes on");
            assert_eq!(desk.read().matches("Report of one: it is done.").count(), 1);
            assert_eq!(notices(&desk), [FULL_DISK_NOTICE]);
            fs::remove_file(filler).unwrap();
        },
    );
}

#[test]
fn the_message_after_room_is_made_says_nothing_about_the_disk() {
    crate::small_disk::mounted(
        "fusion::tests::the_message_after_room_is_made_says_nothing_about_the_disk",
        |home| {
            let (mut desk, filler) = desk_on_a_full_disk(home, 3);
            desk.turn(TASK).unwrap();
            fs::remove_file(filler).unwrap();
            assert_eq!(desk.turn(TASK).unwrap().reason, "end_turn");
            assert_eq!(desk.read().matches("Report of one: it is done.").count(), 2);
            assert_eq!(notices(&desk).len(), 1, "only the notice of the full disk");
            assert!(
                fs::read_dir(home)
                    .unwrap()
                    .flatten()
                    .any(|entry| { entry.file_name().to_string_lossy().starts_with(".fusion-") })
            );
        },
    );
}

#[test]
fn another_reason_for_no_copies_says_nothing_new() {
    let (one, two) = talking(1);
    let mut desk = Desk::new(&one, &two);
    fs::remove_dir_all(desk.dir.path().join("project/.git")).unwrap();
    assert_eq!(desk.turn(TASK).unwrap().reason, "end_turn");
    assert_eq!(desk.read().trim(), "Report of one: it is done.");
    assert!(notices(&desk).is_empty());
}

#[test]
fn two_real_conversations_work_on_one_message() {
    let mut desk = Desk::new(
        &[
            json!("page of one"),
            json!("the plan"),
            writes("a.txt", "two\n"),
            json!("Report of one: it is done."),
        ],
        &[
            // It may not write while it looks.
            writes("a.txt", "no\n"),
            json!("page of two"),
            json!("answer of two"),
            // In a check what it writes is gone afterwards.
            bash("echo test > made-by-a-test.txt && grep two a.txt"),
            json!("It holds.\nACCEPT"),
        ],
    );
    let ended = desk.turn(TASK).unwrap();
    assert_eq!(ended.reason, "end_turn");
    // Nine answers of both together.
    assert_eq!((ended.usage.input, ended.usage.output), (90, 9));
    assert_eq!(ended.model.unwrap()["model"], "a/one");
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    assert!(desk.file("made-by-a-test.txt").is_none());
    assert_eq!(desk.read().trim(), "Report of one: it is done.");
    let purposes = desk.purposes();
    let of = |model: &str| -> Vec<_> {
        let mine = purposes.iter().filter(|line| line.starts_with(model));
        mine.map(|line| line.split(' ').nth(1).unwrap()).collect()
    };
    assert_eq!(of("a/one"), ["look", "talk", "answer", "answer"]);
    assert_eq!(of("b/two"), ["look", "look", "talk", "check", "check"]);
    let two = desk.requests(Who::Partner);
    let last = told(two.last().unwrap());
    assert!(last.contains(TASK) && last.contains("page of one"));
    assert_eq!(last.matches(TASK).count(), 1);
    assert!(!two.last().unwrap().to_string().contains("it is done"));
    // What it reads at the start is the same in every step, so that the provider knows it again.
    for request in &two {
        assert_eq!(request["tools"], two[0]["tools"]);
        assert_eq!(request["messages"][0], two[0]["messages"][0]);
    }
    let refused = two[1]["messages"].to_string();
    assert!(
        refused.contains("only look") || refused.contains("not allowed"),
        "{refused}"
    );
    let titles: Vec<_> = desk
        .updates("tool_call")
        .iter()
        .map(|row| row["title"].as_str().unwrap().to_owned())
        .filter(|title| title.contains(" by "))
        .collect();
    assert_eq!(
        titles,
        [
            "Look by Model one",
            "Look by Model two",
            "Talk by Model two",
            "Talk by Model one",
            "Check by Model two",
        ]
    );
}

#[test]
fn answers_name_the_copied_shells_jobs_only_in_its_models_chat() {
    let mut desk = Desk::new(
        &[
            json!("page of one"),
            json!("the plan"),
            bash("sleep 91 &"),
            writes("a.txt", "two\n"),
            json!("Report of one."),
        ],
        &[
            json!("page of two"),
            json!("answer of two"),
            bash("sleep 92 &"),
            json!("ACCEPT"),
        ],
    );
    assert_eq!(desk.turn(TASK).unwrap().reason, "end_turn");
    let partner = lock(&desk.partner);
    let chat = &partner.as_ref().unwrap().chat;
    let notice = chat
        .said()
        .find_map(|item| match item {
            Item::Note { text, .. } if text.contains("discarded the check's copy") => Some(text),
            _ => None,
        })
        .unwrap();
    assert!(notice.contains("sleep 92"));
    assert!(!notice.contains("sleep 91"));
    assert!(
        !desk
            .chat
            .said()
            .any(|item| matches!(item, Item::Note { text, .. } if text.contains("sleep 92")))
    );
    assert!(desk.read().contains("Model two.\n- sleep 92"));
    assert_eq!(desk.chat.end_shell(), ["sleep 91"]);
}

#[test]
fn the_partner_keeps_its_conversation_and_hears_each_message_once() {
    let mut desk = Desk::new(
        &[
            json!("You are welcome."),
            json!("page"),
            json!("plan"),
            json!("It says one."),
            json!("page"),
            json!("plan"),
            json!("It still says one."),
        ],
        &["page", "answer", "page", "answer"].map(Value::from),
    );
    desk.turn("Thanks!").unwrap();
    assert!(desk.requests(Who::Partner).is_empty());
    let question = "What does the file a.txt say, and which program of the project reads it?";
    desk.turn(question).unwrap();
    let first = told(&desk.requests(Who::Partner)[1]);
    // What was said before it came stands in one note.
    assert!(first.contains("Thanks!") && first.contains("You are welcome."));
    // The chat was closed in between: the partner reads its own file.
    *lock(&desk.partner) = None;
    let again = "Look once more please: what does the file a.txt say now, and who reads it?";
    desk.turn(again).unwrap();
    let last = desk.requests(Who::Partner).pop().unwrap();
    for words in ["Thanks!", question, again] {
        assert_eq!(told(&last).matches(words).count(), 1, "{words}");
    }
    assert!(
        desk.config
            .home
            .join("chats")
            .join(format!("{}-partner.jsonl", desk.chat.id))
            .exists()
    );
}

#[test]
fn a_partner_that_takes_too_long_is_out_and_the_leading_model_goes_on() {
    let mut desk = Desk::new(&[json!("page"), json!("It says one.")], &[Value::Null]);
    let task = "What does the file a.txt say, and which program of the project reads it?";
    let ended = desk.within(task, Duration::from_millis(300)).unwrap();
    assert_eq!(ended.reason, "end_turn");
    assert_eq!(
        desk.read().trim(),
        "NUVO: Model two dropped out. Nobody checked the work of Model one. It needed more than five minutes for one answer.\n\nIt says one."
    );
    let rows = desk.updates("tool_call_update");
    let failed = rows.iter().find(|row| row["status"] == "failed").unwrap();
    assert!(failed.to_string().contains("more than five minutes"));
}

#[test]
fn an_unfinished_fusion_leader_answer_does_not_start_a_takeover() {
    let mut desk = Desk::new(
        &[
            json!("Page of the leader."),
            json!("The plan."),
            json!({"unfinished":"I began."}),
        ],
        &[
            json!("Page of the partner."),
            json!("The reply."),
            json!("I took over."),
        ],
    );
    let error = desk.turn(TASK).err().unwrap();
    assert_eq!(desk.requests(Who::Leader).len(), 3);
    assert_eq!(desk.requests(Who::Partner).len(), 2);
    assert!(error.stopped().unwrap().1.unexplained);
}

#[test]
fn an_unfinished_fusion_partner_check_ends_without_another_request() {
    let mut desk = Desk::new(
        &[
            json!("Page of the leader."),
            json!("The plan."),
            writes("a.txt", "two\n"),
            json!("Done."),
        ],
        &[
            json!("Page of the partner."),
            json!("The reply."),
            json!({"unfinished":"I checked."}),
            json!("ACCEPT"),
        ],
    );
    assert_eq!(desk.turn(TASK).unwrap().reason, "end_turn");
    assert_eq!(desk.requests(Who::Leader).len(), 4);
    assert_eq!(desk.requests(Who::Partner).len(), 3);
    let stopped = desk.chat.partner_stopped.as_ref().unwrap();
    assert_eq!(stopped.data["unexplained"], true);
    assert!(
        desk.read()
            .contains("stopped by its provider without a reason")
    );
}

#[test]
fn a_takeover_begins_with_the_files_as_they_were_and_its_result_stays() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            writes("a.txt", "wrong\n"),
            writes("new.txt", "of one\n"),
            json!("HANDOVER I cannot do it"),
        ],
        &[
            json!("page"),
            json!("answer"),
            bash("cat a.txt; ls"),
            writes("a.txt", "two\n"),
            json!("Report of two."),
        ],
    );
    let ended = desk.turn(TASK).unwrap();
    assert_eq!(ended.model.unwrap()["model"], "b/two");
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    assert!(desk.file("new.txt").is_none());
    assert_eq!(desk.read().trim(), "Report of two.");
    let seen = desk.requests(Who::Partner)[3]["messages"].to_string();
    assert!(
        seen.contains("one\\\\na.txt") || seen.contains("one\\na.txt"),
        "{seen}"
    );
    // The leading model finds the answer in its chat, behind a note that says whose it is.
    let [
        ..,
        Item::Note { text, .. },
        Item::Assistant { text: answer, .. },
    ] = &desk.chat.items[..]
    else {
        panic!("no note and answer at the end");
    };
    assert!(text.contains("its work stays") && answer == "Report of two.");
}

#[test]
fn the_person_takes_the_other_result_and_gives_it_back_until_the_next_message() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            writes("a.txt", "of one\n"),
            json!("HANDOVER I cannot do it"),
            json!("Good."),
        ],
        &[
            json!("page"),
            json!("answer"),
            writes("a.txt", "of two\n"),
            writes("new.txt", "of two\n"),
            json!("Report of two."),
        ],
    );
    let none = || Err("There is no other result to take back.".to_owned());
    assert_eq!(partner::exchange(&mut desk.chat, &desk.config), none());
    desk.turn(TASK).unwrap();
    let stays = |model: &str| Ok(json!({"stays": model}));
    assert_eq!(
        partner::exchange(&mut desk.chat, &desk.config),
        stays("a/one")
    );
    assert_eq!(desk.file("a.txt").unwrap(), "of one\n");
    assert!(desk.file("new.txt").is_none());

    // The chat was closed and is opened again.
    let (id, folder) = (desk.chat.id.clone(), desk.chat.folder().to_owned());
    desk.chat = Chat::open(&desk.config, folder.clone(), None).unwrap().0;
    assert_eq!(partner::exchange(&mut desk.chat, &desk.config), none());
    desk.chat = Chat::open(&desk.config, folder.clone(), Some(&id))
        .unwrap()
        .0;
    *lock(&desk.partner) = None;
    assert_eq!(
        partner::exchange(&mut desk.chat, &desk.config),
        stays("b/two")
    );
    assert_eq!(desk.file("a.txt").unwrap(), "of two\n");
    assert_eq!(desk.file("new.txt").unwrap(), "of two\n");
    let Some(Item::Note { text, .. }) = desk.chat.items.last() else {
        panic!("the leading model does not know it");
    };
    assert!(text.contains("as the other model left them"), "{text}");

    fs::write(folder.join("a.txt"), "of the person\n").unwrap();
    let refused = partner::exchange(&mut desk.chat, &desk.config).unwrap_err();
    assert!(refused.contains("(a.txt)"), "{refused}");
    assert_eq!(desk.file("a.txt").unwrap(), "of the person\n");
    assert_eq!(desk.file("new.txt").unwrap(), "of two\n");

    desk.steering = Arc::new(desk.chat.steering());
    desk.turn("Thanks!").unwrap();
    assert_eq!(partner::exchange(&mut desk.chat, &desk.config), none());
}

#[test]
fn used_up_money_ends_a_real_message_with_one_sentence() {
    let mut desk = Desk::new(
        &[json!("page"), json!("plan"), writes("a.txt", "two\n")],
        &[json!("page"), json!("answer")],
    );
    *lock(&desk.last) = 6;
    let ended = desk.turn(TASK).unwrap();
    assert_eq!(ended.reason, "end_turn");
    // The files stay, and the answers so far are counted.
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    assert_eq!(ended.usage.output, 5);
    assert_eq!(desk.read().matches("The budget is used up.").count(), 1);
}

#[test]
fn first_takeover_request_denied_restores_the_leader_but_later_denial_keeps_the_partner() {
    for (denied, files, model) in [(7, "leader\n", "a/one"), (8, "partner\n", "b/two")] {
        let mut desk = Desk::new(
            &[
                json!("page"),
                json!("plan"),
                writes("a.txt", "leader\n"),
                json!("HANDOVER I cannot do the rest"),
            ],
            &[json!("page"), json!("answer"), writes("a.txt", "partner\n")],
        );
        *lock(&desk.last) = denied;
        let ended = desk.turn(TASK).unwrap();
        assert_eq!(ended.reason, "end_turn");
        assert_eq!(ended.model.unwrap()["model"], model);
        assert_eq!(desk.file("a.txt").unwrap(), files);
        let visible = desk.read();
        assert_eq!(visible.matches("The budget is used up.").count(), 1);
        let work = if denied == 7 {
            "The files are again as Model one left them."
        } else {
            "Model two was at work. The files are as it left them"
        };
        assert!(visible.contains(work), "{visible}");
    }
}

#[test]
fn shortening_before_a_denied_takeover_restores_the_leaders_files() {
    let window = crate::compaction::MIN_WINDOW;
    let mut desk = Desk::with_partner_window(
        &[
            writes("a.txt", "leader\n"),
            json!("HANDOVER I cannot do the rest"),
        ],
        &[json!("Summary of an earlier turn.")],
        Some(window),
    );
    desk.pair.way = Way::Check;
    let store =
        crate::store::Store::open(&desk.config.home, &format!("{}-partner", desk.chat.id)).unwrap();
    store.remember("model", &desk.pair.partner).unwrap();
    store
        .append_all(&[
            Item::user("The previous task.".into()),
            Item::Assistant {
                text: "Done. ".repeat(window),
                calls: Vec::new(),
                reasoning: None,
            },
        ])
        .unwrap();
    *lock(&desk.last) = 4;

    let ended = desk.turn(TASK).unwrap();
    assert_eq!(
        desk.purposes(),
        [
            "a/one answer",
            "a/one answer",
            "b/two shorten",
            "b/two takeover"
        ]
    );
    assert_eq!(desk.requests(Who::Partner).len(), 1);
    assert_eq!(ended.reason, "end_turn");
    assert_eq!(desk.file("a.txt").unwrap(), "leader\n");
    assert_eq!(ended.model.unwrap()["model"], "a/one");
    let visible = desk.read();
    assert_eq!(visible.matches("The budget is used up.").count(), 1);
    assert!(visible.contains("The files are again as Model one left them."));
}

#[test]
fn the_persons_words_during_the_work_reach_both() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            bash("sleep 1; echo two > a.txt"),
            json!("Report of one."),
        ],
        &[json!("page"), json!("answer"), json!("ACCEPT")],
    );
    let (steering, asked) = (Arc::clone(&desk.steering), Arc::clone(&desk.asked[0]));
    let person = std::thread::spawn(move || {
        while lock(&asked).len() < 3 {
            std::thread::sleep(Duration::from_millis(10));
        }
        steering.inject("And no blank line please.".into()).unwrap()
    });
    desk.turn(TASK).unwrap();
    assert!(person.join().unwrap());
    for who in [Who::Leader, Who::Partner] {
        let last = desk.requests(who).pop().unwrap();
        assert_eq!(told(&last).matches("And no blank line please.").count(), 1);
    }
}

#[test]
fn a_stop_during_a_real_check_ends_the_message() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            writes("a.txt", "two\n"),
            json!("Report of one."),
        ],
        &[json!("page"), json!("answer"), Value::Null],
    );
    let cancel = AtomicBool::new(false);
    let asked = Arc::clone(&desk.asked[1]);
    desk.chat
        .take(Item::user(TASK.into()), &desk.steering)
        .unwrap();
    let ended = std::thread::scope(|scope| {
        scope.spawn(|| {
            while lock(&asked).len() < 3 {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.store(true, Ordering::Relaxed);
        });
        turn(
            &desk.config,
            &desk.client,
            &mut desk.chat,
            &desk.partner,
            &desk.pair,
            &cancel,
            &desk.steering,
        )
    })
    .unwrap();
    assert_eq!(ended.reason, "cancelled");
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    // The whole answer that was there is not lost.
    assert_eq!(desk.read().trim(), "Report of one.");
    // The chat goes on afterwards.
    assert!(!desk.steering.inject("late".into()).unwrap());
}

#[test]
fn a_reopened_chat_checks_the_change_left_by_stop_once() {
    let mut desk = Desk::new(
        &[
            writes("a.txt", "two\n"),
            writes("b.txt", "new\n"),
            Value::Null,
            json!("Continued."),
            json!("An answer."),
        ],
        &[json!("ACCEPT")],
    );
    desk.pair.way = Way::Check;
    let cancel = AtomicBool::new(false);
    desk.chat
        .take(Item::user(TASK.into()), &desk.steering)
        .unwrap();
    let ended = std::thread::scope(|scope| {
        scope.spawn(|| {
            let end = Instant::now() + LIMIT;
            while lock(&desk.asked[0]).len() < 3 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.store(true, Ordering::Relaxed);
        });
        turn(
            &desk.config,
            &desk.client,
            &mut desk.chat,
            &desk.partner,
            &desk.pair,
            &cancel,
            &desk.steering,
        )
    })
    .unwrap();
    assert_eq!(ended.reason, "cancelled");
    assert_eq!(desk.file("a.txt").as_deref(), Some("two\n"));
    assert_eq!(desk.file("b.txt").as_deref(), Some("new\n"));
    assert!(desk.requests(Who::Partner).is_empty());
    let id = desk.chat.id.clone();
    let folder = desk.chat.folder().to_owned();
    drop(desk.chat);
    (desk.chat, _) = Chat::open(&desk.config, folder, Some(&id)).unwrap();
    desk.steering = Arc::new(desk.chat.steering());
    desk.turn("Go on where you stopped.").unwrap();
    let checked = desk.requests(Who::Partner);
    assert_eq!(checked.len(), 1);
    let check = told(&checked[0]);
    for text in [
        "earlier unchecked changes",
        "a.txt",
        "b.txt",
        "+two",
        "+new",
    ] {
        assert!(check.contains(text), "{text}");
    }
    desk.turn("What changed?").unwrap();
    assert_eq!(desk.requests(Who::Partner).len(), 1);
}

const MAKE: &str = "test:\n\tgrep two a.txt\n";

#[test]
fn the_leaders_files_come_back_when_its_own_test_fails_on_the_partners() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            writes("a.txt", "two\n"),
            bash("make test"),
            json!("HANDOVER the rest is too much"),
        ],
        &[
            json!("page"),
            json!("answer"),
            writes("a.txt", "three\n"),
            writes("other.txt", "of the partner\n"),
            json!("Report of two."),
        ],
    );
    fs::write(desk.dir.path().join("project/Makefile"), MAKE).unwrap();
    let ended = desk.turn(TASK).unwrap();
    assert_eq!(ended.model.unwrap()["model"], "a/one");
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    assert!(desk.file("other.txt").is_none());
    let read = desk.read();
    assert!(read.contains("Model one did not finish this: the rest is too much"));
    assert!(!read.contains("Report of two."));
    let rows = desk.updates("tool_call_update");
    let result = rows.last().unwrap().to_string();
    assert!(
        result.contains("1 of 1 with Model one, 0 of 1 with Model two"),
        "{result}"
    );
    // The partner's result can still be had.
    let taken = partner::exchange(&mut desk.chat, &desk.config);
    assert_eq!(taken, Ok(json!({"stays": "b/two"})));
    assert_eq!(desk.file("a.txt").unwrap(), "three\n");
    assert_eq!(desk.file("other.txt").unwrap(), "of the partner\n");
}

#[test]
fn a_test_that_fails_twice_stops_the_real_leader_for_advice() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            bash("make test"),
            // Behind `tail` it still ends as red.
            bash("make test | tail -1"),
            writes("a.txt", "two\n"),
            json!("Report of one."),
        ],
        &[
            json!("page"),
            json!("answer"),
            json!("The file still says one."),
            json!("ACCEPT"),
        ],
    );
    fs::write(desk.dir.path().join("project/Makefile"), MAKE).unwrap();
    desk.turn(TASK).unwrap();
    let asked = told(&desk.requests(Who::Partner)[2]);
    assert!(asked.contains("The leading model is stuck") && asked.contains("Error 1"));
    let after = &desk.requests(Who::Leader)[4]["messages"];
    // The call has its result, and the advice stands behind it.
    let after = after.as_array().unwrap();
    assert_eq!(after[after.len() - 2]["role"], "tool");
    assert!(
        after[after.len() - 1]
            .to_string()
            .contains("The file still says one.")
    );
    assert_eq!(desk.read().trim(), "Report of one.");
    assert_eq!(
        desk.purposes()
            .iter()
            .filter(|line| *line == "b/two help")
            .count(),
        1
    );
}

#[test]
fn a_check_without_a_copy_leaves_the_project_as_it_was() {
    let mut desk = Desk::new(
        &[],
        &[
            bash("echo test > ignored.txt && echo test > made.txt && echo no > a.txt"),
            writes("more.txt", "x"),
            json!({"name": "read", "arguments": {"path": "a.txt"}}),
            json!("ACCEPT"),
        ],
    );
    let project = desk.dir.path().join("project");
    fs::write(project.join(".gitignore"), "ignored.txt\n").unwrap();
    fs::write(project.join("ignored.txt"), "keep\n").unwrap();
    desk.chat
        .take(Item::user(TASK.into()), &desk.steering)
        .unwrap();
    let cancel = AtomicBool::new(false);
    let scene = Scene::new(
        &desk.config,
        &desk.client,
        &desk.pair,
        &desk.chat.id,
        &cancel,
        &desk.steering,
        LIMIT,
    );
    let mut partner = None;
    let mut both = Both::new(&scene, &mut desk.chat, &mut partner);
    let words = both.bench_in(None);
    assert!(words.contains("only read"));
    let said = both.ask(Who::Partner, Job::Check, Some(&words)).unwrap();
    assert_eq!(said.text, "ACCEPT");
    let requests = lock(&desk.asked[1]);
    for request in requests.iter() {
        let tools = request["tools"].as_array().unwrap();
        let names: Vec<_> = tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["read"]);
    }
    let messages = requests.last().unwrap()["messages"].as_array().unwrap();
    let sent = serde_json::to_string(messages).unwrap();
    assert!(sent.contains("There is no tool named bash"), "{sent}");
    assert!(sent.contains("There is no tool named write"), "{sent}");
    assert!(
        messages.iter().any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|text| text.trim() == "one")
        }),
        "{sent}"
    );
    assert_eq!(
        fs::read_to_string(project.join("ignored.txt")).unwrap(),
        "keep\n"
    );
    assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "one\n");
    assert!(!project.join("made.txt").exists() && !project.join("more.txt").exists());
    both.finish(Ok(("end_turn", Who::Leader))).unwrap();
    assert_eq!(
        desk.read()
            .matches("The check ran no tests because NUVO could not make a copy of the project.")
            .count(),
        1
    );
}

#[test]
fn in_an_order_both_work_and_no_chat_is_saved() {
    let mut desk = Desk::new(
        &[
            json!("page"),
            json!("plan"),
            writes("a.txt", "two\n"),
            json!("Report of one."),
        ],
        &[json!("page"), json!("answer"), json!("ACCEPT")],
    );
    let folder = desk.chat.folder().to_path_buf();
    let chats = || {
        fs::read_dir(desk.config.home.join("chats"))
            .unwrap()
            .count()
    };
    let before = chats();
    let tools = crate::tools::Tools::new(folder.clone(), crate::shell::Shell::new(&folder));
    let mut order = Chat::order(&desk.config, tools);
    let (send, _wire) = mpsc::channel();
    desk.client = Arc::new(Client::for_order(Box::new(Wire(send))));
    let steering = order.steering();
    order.take(Item::user(TASK.into()), &steering).unwrap();
    let cancel = AtomicBool::new(false);
    let ended = turn(
        &desk.config,
        &desk.client,
        &mut order,
        &desk.partner,
        &desk.pair,
        &cancel,
        &steering,
    );
    assert_eq!(ended.unwrap().reason, "end_turn");
    assert_eq!(order.last_text(), Some("Report of one."));
    assert_eq!(desk.file("a.txt").unwrap(), "two\n");
    assert_eq!(chats(), before);
}

#[test]
fn during_a_takeover_words_reach_the_partner_and_a_stop_brings_the_leaders_files_back() {
    for stops in [false, true] {
        let mut desk = Desk::new(
            &[
                json!("page"),
                json!("plan"),
                writes("a.txt", "of one\n"),
                json!("HANDOVER I cannot do it"),
            ],
            &[
                json!("page"),
                json!("answer"),
                bash("echo two > a.txt; echo half > half.txt; sleep 1"),
                json!("Report of two."),
            ],
        );
        let project = desk.dir.path().join("project");
        let steering = Arc::clone(&desk.steering);
        let cancel = AtomicBool::new(false);
        desk.chat
            .take(Item::user(TASK.into()), &desk.steering)
            .unwrap();
        let ended = std::thread::scope(|scope| {
            scope.spawn(|| {
                let begun = std::time::Instant::now();
                while !project.join("half.txt").exists() {
                    if begun.elapsed() > Duration::from_secs(60) {
                        cancel.store(true, Ordering::Relaxed);
                        panic!("the partner never took over");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if stops {
                    cancel.store(true, Ordering::Relaxed);
                } else {
                    assert!(steering.inject("In small letters please.".into()).unwrap());
                }
            });
            turn(
                &desk.config,
                &desk.client,
                &mut desk.chat,
                &desk.partner,
                &desk.pair,
                &cancel,
                &desk.steering,
            )
        })
        .unwrap();
        if stops {
            assert_eq!(ended.reason, "cancelled");
            assert_eq!(desk.file("a.txt").unwrap(), "of one\n");
            assert!(desk.file("half.txt").is_none());
            assert!(
                desk.read()
                    .contains("The files are again as Model one left them.")
            );
            continue;
        }
        assert_eq!(desk.file("a.txt").unwrap(), "two\n");
        let last = told(&desk.requests(Who::Partner)[3]);
        assert_eq!(last.matches("In small letters please.").count(), 1);
        let said = |item: &&Item| matches!(item, Item::User { text, .. } if text.contains("small"));
        assert_eq!(desk.chat.items.iter().filter(said).count(), 1);
    }
}
