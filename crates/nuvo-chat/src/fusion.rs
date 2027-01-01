// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Two models on one message: both look, they talk, the leading model works, the partner checks,
//! and takes over when the work does not hold.

pub(crate) mod copy;
pub(crate) mod keep;
pub(crate) mod partner;
pub(crate) mod steps;
#[cfg(test)]
mod tests;
pub(crate) mod twice;

use std::sync::{Mutex, atomic::AtomicBool};

use serde_json::{Value, json};

use crate::{
    agent::{Chat, Ended, Steering},
    client::{Client, lock},
    config::Config,
    model::{RequestError, unique},
    options::Selection,
    stopped::Stopped,
};
use keep::Change;
use partner::{Both, LIMIT, Scene};
use steps::{Step, Unchecked};
use twice::Seen;

/// How much of the work the two do together.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Way {
    /// Work and check.
    Check,
    /// Look, talk, work, check, for a measurement (`NUVO_FUSION=full`).
    Full,
}

/// The two models of a chat.
#[derive(Clone)]
pub(crate) struct Pair {
    pub leader: Selection,
    pub partner: Selection,
    pub way: Way,
}

/// A filter of its provider stopped the partner, or it refused.
pub(crate) struct PartnerStopped {
    /// For the person, at the head of the answer.
    pub line: String,
    /// The model and the fields of `Stopped`.
    pub data: Value,
}

/// A message shorter than this goes to the leading model alone ("thanks", "go on").
const SHORT: usize = 60;
/// What one model reads of the other's page, in characters.
const PAGE: usize = 2_000;
/// The findings of a check, and the output of a test that failed.
const LONG: usize = 8_000;
const REPAIRS: u32 = 2;
/// So often in one message the leading model gets advice. Then the partner takes over, or nobody.
const HELPS: u32 = 3;

const FROM_NUVO: &str = "[From NUVO, not the user] ";
const LOOK: &str = "Two models work on this message together. First read the task and the files that matter, each on its own. Change nothing. In at most a page: what is wanted or wrong, how you would do it, what could go wrong, which files matter.";
const TALK_PARTNER: &str = "Here is the page of the leading model. Say what is better there than in yours, what is wrong, and what you would change. Be short and name places in the files. Change nothing.";
const TALK_LEADER: &str = "Here are the partner's page and its answer to yours. Take what is better, say in a sentence why you do not take the rest, and write one short plan. You do the work, the partner checks it. Change nothing yet.";
const WORK: &str = "Now do the task along your plan and test it.";
const WORK_ALONE: &str = "Now do the task and test it.";
const CONTROL: &str = " If you are stuck, answer with one line only: HELP and your question. If you cannot do it, one line only: HANDOVER and the reason.";
const CONTROL_CHECK: &str =
    " If you cannot do it, answer with one line only: HANDOVER and the reason.";
const HELP: &str = "The leading model is stuck. Read the change, the test and the question. One short note: the likely cause and the next thing to try. Change nothing.";
const ADVICE: &str =
    "This is the advice of your partner. Judge it yourself, then go on with the task.";
const GO_ON: &str =
    "Nobody can help or take over now. Go on by yourself, and say at the end what is still open.";
const CHECK: &str =
    "Another model did this task. Judge the work against the task, not its words: read the change.";
const VERDICT: &str =
    "Say what is wrong, with file and line. The last line is one word: ACCEPT or REPAIR.";
const EARLIER: &str = " An earlier message was stopped before its check or ended without a clear verdict. The files may have changed since. Judge the project as it is now. The oldest changes are listed first. Look for changes that were left out.";
const ONLY_EARLIER: &str =
    " The newest message changed nothing: do not answer it, judge only that earlier work.";
const EARLIER_LEFT: &str = " Findings about the work of an earlier message may be left for the user: they are no reason for REPAIR now, unless the newest message asks for that work or goes on with it.";
const EARLIER_FOUND: &str = "A check found this in the work of an earlier message that had no check yet. Repair it only when the user asks for it or goes on with that work. The person gets your last answer.";
const REPAIR: &str = "A check found this. Repair what is right about it, say why the rest is not, and run the tests again.";
const EARLIER_TOO: &str = " Some of it may be about the work of an earlier message that was stopped. Repair that only when the user goes on with it or asks for it, otherwise name it in your answer.";
const AS_BEFORE: &str = " HELP and HANDOVER work as before.";
const TAKEOVER: &str = "The work of the other model did not hold. The files are again as they were at the start. Do the task yourself. Here are the plan and what the check found.";
const TAKEOVER_LOST: &str = "The other model cannot go on. The files are again as they were at the start. Do the task yourself. Here is the plan, as far as there is one.";

/// How a step is said to the model: NUVO's own words, and then as one JSON object what another
/// model or a program wrote, so that nothing in it can end the quote.
fn note(words: &str, data: Value) -> String {
    match data {
        Value::Null => format!("{FROM_NUVO}{words}"),
        data => format!("{FROM_NUVO}{words}\n{data}"),
    }
}

fn clip(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        None => text.to_owned(),
        Some(_) => text.chars().take(most - 1).chain(['…']).collect(),
    }
}

fn one_line(text: &str) -> String {
    clip(&text.split_whitespace().collect::<Vec<_>>().join(" "), 300)
}

/// The words with which a model refuses, as one more sentence for the person.
fn words_of_refusal(said: &str) -> String {
    match said.trim() {
        "" => String::new(),
        said => format!(" It says: “{}”", clip(said, PAGE)),
    }
}

/// Whether a message is worth two looks. A Chinese character says about as much as three letters,
/// a Japanese or Korean syllable as much as two: twenty of them can be a whole task.
fn is_long(text: &str) -> bool {
    let says = |c: char| match c {
        '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' | '\u{ac00}'..='\u{d7af}' => 2,
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' => 3,
        '\u{20000}'..='\u{3ffff}' => 3,
        _ => 1,
    };
    text.trim().chars().map(says).sum::<usize>() >= SHORT
}

/// What the leading model says to NUVO instead of an answer.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Word<'a> {
    Help(&'a str),
    HandOver(&'a str),
}

/// Such a word counts only at the start of a whole answer or as its last line.
pub(crate) fn word(answer: &str) -> Option<Word<'_>> {
    let answer = answer.trim();
    let last = answer.lines().last().unwrap_or_default();
    [answer, last].into_iter().find_map(|text| {
        let after = |name| {
            let rest = text.strip_prefix(name)?;
            (rest.is_empty() || rest.starts_with([' ', ':', '\n']))
                .then(|| rest.trim_start_matches(':').trim())
        };
        after("HELP")
            .map(Word::Help)
            .or_else(|| after("HANDOVER").map(Word::HandOver))
    })
}

/// Whether a check is green, and what it found. Its last line is the one word, however it is set.
fn verdict(answer: &str) -> Option<(bool, String)> {
    let answer = answer.trim();
    let (findings, last) = answer.rsplit_once('\n').unwrap_or(("", answer));
    let green = match last.trim_matches(|c: char| c.is_whitespace() || "*_`.".contains(c)) {
        "ACCEPT" => true,
        "REPAIR" => false,
        _ => return None,
    };
    Some((green, findings.trim().to_owned()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Who {
    Leader,
    Partner,
}

/// What a model is asked for, and with that what it may do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Job {
    /// Only looking: "look", "talk" or "help".
    Look(&'static str),
    Check,
    /// The leading model works. `stops`: when the same test failed twice.
    Work {
        stops: bool,
    },
    Takeover,
}

#[derive(Debug, Default)]
struct Said {
    text: String,
    /// "end_turn", or why the answer is not a whole one.
    reason: &'static str,
    /// The test that failed twice, which is why the model was stopped.
    test: Option<String>,
}

type Answered = Result<Said, RequestError>;

/// What the order of the steps needs from outside: the two models, the files and the person.
trait World {
    /// The model as the host calls it, and as the person reads it.
    fn who(&self, who: Who) -> (&str, &str);
    fn clean(&self, text: &str) -> String;
    fn stopped(&self) -> bool;

    /// Both at the same time, the leading model first in the answer.
    fn look(&mut self, note: &str) -> [Answered; 2];
    fn ask(&mut self, who: Who, job: Job, note: Option<&str>) -> Answered;
    /// Prepares the place where the next check works, and says it for the model.
    fn bench(&mut self) -> String;
    /// Prepares a copy for a check that cannot work with reading tools alone.
    fn copy_bench(&mut self) -> Option<String>;

    /// What is different since the message came. None: nothing.
    fn change(&mut self) -> Option<Change>;
    fn earlier(&self) -> &Unchecked;
    fn keep_unchecked(&mut self, checked: Option<String>);
    fn clear_unchecked(&mut self);
    /// Keeps the leader's result, and puts the files back as they were at the start.
    fn set_aside(&mut self) -> Result<(), String>;
    /// The partner received its first reply to the takeover task.
    fn takeover_started(&self) -> bool;
    /// Puts the leader's result back in the place of the partner's.
    fn first_back(&mut self) -> Result<(), String>;
    /// The person can take the other result, until the next message.
    fn offer(&mut self, stays: Who);

    /// The tests of the leading model.
    fn seen(&self) -> Vec<Seen>;
    /// The last one that failed, with what it printed.
    fn failed(&self) -> Option<(String, String)>;
    fn helped(&mut self);
    /// Runs these tests on the files as they are now. One that did not start is left out.
    fn again(&mut self, tests: &[Seen]) -> Vec<Seen>;

    /// How many items the chat has.
    fn place(&self) -> usize;
    fn show(&mut self, row: Step);
    fn busy(&mut self, now: &str);
    /// The person reads an answer. With a note it also joins the chat, behind that note.
    fn say(&mut self, answer: &str, note: Option<String>) -> Result<(), String>;
    fn answered(&mut self, who: Who);
    /// A line of NUVO that stands under the answer.
    fn tell(&mut self, line: &str);
    /// A line of NUVO that stands at the head of the answer that comes now.
    fn head(&mut self, line: &str);
    /// The app and the record of the chat get to know why the partner is out.
    fn partner_stopped(&mut self, step: &str, line: &str, why: &RequestError);
    /// No word of the person is accepted any more. False: one is still unread.
    fn close(&mut self) -> bool;
    /// Once for each message, on every way out.
    fn finish(
        &mut self,
        ended: Result<(&'static str, Who), RequestError>,
    ) -> Result<Ended, RequestError>;
}

/// Answer the message that `chat` has just taken, with two models.
pub(crate) fn turn(
    config: &Config,
    client: &Client,
    chat: &mut Chat,
    partner: &Mutex<Option<partner::Partner>>,
    pair: &Pair,
    cancel: &AtomicBool,
    steering: &Steering,
) -> Result<Ended, RequestError> {
    chat.partner_stopped = None;
    let mut partner = lock(partner);
    let scene = Scene::new(config, client, pair, &chat.id, cancel, steering, LIMIT);
    let mut both = Both::new(&scene, chat, &mut partner);
    let long = is_long(&both.task());
    message(&mut both, pair.way, long)
}

fn message(world: &mut dyn World, way: Way, long: bool) -> Result<Ended, RequestError> {
    let mut message = Message {
        world,
        way,
        long,
        id: unique(),
        alone: false,
        no_pen: false,
        lost: None,
        answer: None,
        answerer: None,
        hidden: false,
        offered: false,
        refusals: 0,
        helps: 0,
        helped: Vec::new(),
        checks: 0,
        green: None,
        checked: None,
        unchecked: false,
        with_earlier: false,
        only_earlier: false,
        discarded: false,
        plan: String::new(),
        findings: String::new(),
        exchanged: false,
        restore_failed: false,
        head: None,
    };
    let ended = message.steps().or_else(|exit| message.leave(exit));
    if message.unchecked && !message.discarded {
        message.world.keep_unchecked(message.checked);
    }
    // There was no answer to put it at the head of.
    if let Some(line) = message.head.take() {
        message.world.tell(&line);
    }
    if let Ok(("end_turn", who)) = ended
        && message.answerer == Some(who)
    {
        message.world.answered(who);
    }
    message.world.finish(ended)
}

const NOT_NEEDED: &str = "not_needed";

/// Why a message ends before its last step.
enum Exit {
    Stopped,
    /// The money for both models is used up.
    Budget(RequestError),
    /// The provider stopped the partner, or the partner refused. No model is asked again.
    PartnerStopped,
    /// The leading model's answer ended as it can in any chat: declined, or too long.
    Broken(&'static str),
    /// No model is left.
    Failed(RequestError),
}

impl From<String> for Exit {
    fn from(why: String) -> Self {
        Self::Failed(why.into())
    }
}

struct Message<'a> {
    world: &'a mut dyn World,
    way: Way,
    long: bool,
    /// The same for all rows of this message.
    id: String,
    /// The partner dropped out.
    alone: bool,
    /// Nobody can take over: NUVO cannot put the files back.
    no_pen: bool,
    /// Why the leading model dropped out.
    lost: Option<RequestError>,
    /// The leader's last whole answer. The person has not read it yet.
    answer: Option<String>,
    /// The model whose answer the person read during this message.
    answerer: Option<Who>,
    /// The last item of the chat is no answer for the person: the next row covers it.
    hidden: bool,
    /// The leading model knows the words HELP and HANDOVER.
    offered: bool,
    /// So often it got no for an answer to them.
    refusals: u32,
    helps: u32,
    /// The tests for which there was advice.
    helped: Vec<String>,
    checks: u32,
    /// The change that was found good.
    green: Option<String>,
    /// The last change that got a clear verdict.
    checked: Option<String>,
    unchecked: bool,
    /// A check of this message also looked at the work of earlier ones.
    with_earlier: bool,
    /// The last check looked at nothing else: this message changed nothing.
    only_earlier: bool,
    /// A refusal or an exchange ended the check of the old work.
    discarded: bool,
    plan: String,
    /// What the last check found. Empty: nothing that is still open.
    findings: String,
    /// The files are the partner's, and the leader's result is kept aside.
    exchanged: bool,
    restore_failed: bool,
    /// Why the partner stopped, until the person reads it.
    head: Option<String>,
}

impl Message<'_> {
    /// All steps in their order. Says whose work stays.
    fn steps(&mut self) -> Result<(&'static str, Who), Exit> {
        let both_look = self.way == Way::Full && self.long;
        let mut lost = if both_look { self.look()? } else { None };
        // A short word is answered as in any chat.
        let mut next = self.long.then(|| self.work());
        let mut repairs = 0;
        loop {
            if lost.is_none() {
                lost = self.lead(next.take())?;
            }
            if let Some(why) = lost.take() {
                if let Some(who) = self.takeover(&why, true)? {
                    return Ok(("end_turn", who));
                }
                if let Some(why) = self.lost.take() {
                    return Err(Exit::Failed(why));
                }
                next = Some(note(GO_ON, Value::Null));
                continue;
            }
            match self.check()? {
                Some(findings) if self.only_earlier => {
                    self.findings = findings;
                    let closed = self.world.close();
                    self.leader_stays()?;
                    if closed {
                        return Ok(("end_turn", Who::Leader));
                    }
                }
                Some(findings) => {
                    self.findings = findings;
                    if repairs < REPAIRS {
                        repairs += 1;
                        next = Some(self.repair());
                        continue;
                    }
                    let why = "The check was still red after two repairs.";
                    if let Some(who) = self.takeover(why, false)? {
                        return Ok(("end_turn", who));
                    }
                    self.leader_stays()?;
                    return Ok(("end_turn", Who::Leader));
                }
                None => {
                    self.findings.clear();
                    let closed = self.world.close();
                    if let Some(answer) = self.answer.take() {
                        self.say_answer(Who::Leader, &answer, None)?;
                    }
                    if closed {
                        return Ok(("end_turn", Who::Leader));
                    }
                    // The person wrote something during the check. The leading model reads it now.
                }
            }
        }
    }

    /// Ends a message before its last step and puts the first result back when needed.
    fn leave(&mut self, exit: Exit) -> Result<(&'static str, Who), RequestError> {
        let partner = self.name(Who::Partner);
        if self.exchanged && matches!(exit, Exit::Failed(_) | Exit::Broken(_)) {
            let line = self.restore_line();
            self.world.tell(&line);
        }
        let (reason, line) = match exit {
            // A finished answer stays. The line about the stop stands at its head.
            Exit::PartnerStopped if self.answer.is_some() => ("end_turn", None),
            Exit::PartnerStopped => ("refusal", None),
            Exit::Failed(why) => return Err(why),
            Exit::Broken(reason) => return Ok((reason, Who::Leader)),
            Exit::Budget(why) => {
                let sentence = self.world.clean(&why.message);
                if self.exchanged && self.world.takeover_started() {
                    let line = format!(
                        "{sentence}\n\nNUVO: {partner} was at work. The files are as it left them, and not finished."
                    );
                    let told = note(
                        "The money for this message is used up. The partner had begun the task anew: the files are as it left them, not as you did.",
                        Value::Null,
                    );
                    self.say(&line, Some(told))?;
                    return Ok(("end_turn", Who::Partner));
                }
                let line = if self.exchanged {
                    format!("{sentence}\n\n{}", self.restore_line())
                } else {
                    sentence
                };
                ("end_turn", Some(line))
            }
            Exit::Stopped if self.exchanged => ("cancelled", Some(self.restore_line())),
            Exit::Stopped => ("cancelled", None),
        };
        if !self.findings.is_empty() && reason == "end_turn" {
            self.leader_stays()?;
        } else if let Some(answer) = self.answer.take().filter(|_| self.findings.is_empty()) {
            self.say_answer(Who::Leader, &answer, None)?;
        }
        if let Some(line) = line {
            self.world.tell(&line);
        }
        Ok((reason, Who::Leader))
    }

    fn restore_line(&mut self) -> String {
        match self.restore_first() {
            Ok(()) => format!(
                "NUVO: The files are again as {} left them.",
                self.name(Who::Leader)
            ),
            Err(why) => format!("NUVO: {why}"),
        }
    }

    fn restore_first(&mut self) -> Result<(), String> {
        self.exchanged = false;
        let restored = self.world.first_back();
        self.restore_failed = restored.is_err();
        restored
    }

    /// The person reads an answer, and at its head what became of the partner.
    fn say(&mut self, answer: &str, note: Option<String>) -> Result<(), String> {
        if let Some(line) = self.head.take() {
            self.world.head(&line);
        }
        self.world.say(answer, note)
    }

    fn say_answer(&mut self, who: Who, answer: &str, note: Option<String>) -> Result<(), String> {
        self.say(answer, note)?;
        if !answer.trim().is_empty() {
            self.answerer = Some(who);
        }
        Ok(())
    }

    fn name(&self, who: Who) -> String {
        self.world.who(who).1.to_owned()
    }

    /// What goes to the other model or into a row.
    fn page(&self, text: &str) -> String {
        clip(&self.world.clean(text), PAGE)
    }

    fn work(&mut self) -> String {
        let words = if self.way == Way::Full {
            WORK
        } else {
            WORK_ALONE
        };
        note(&format!("{words}{}", self.offer("")), Value::Null)
    }

    fn repair(&mut self) -> String {
        let earlier = if self.with_earlier { EARLIER_TOO } else { "" };
        let words = format!("{REPAIR}{earlier}{}", self.offer(AS_BEFORE));
        note(&words, json!({"findings": self.findings}))
    }

    /// The words HELP and HANDOVER, the first time in full.
    fn offer(&mut self, again: &'static str) -> &'static str {
        match self.way {
            _ if self.alone => "",
            _ if std::mem::replace(&mut self.offered, true) => again,
            Way::Full => CONTROL,
            Way::Check => CONTROL_CHECK,
        }
    }

    /// A new row for a step that begins.
    fn begin(&mut self, who: Who, step: &'static str) -> Step {
        let (model, name) = self.world.who(who);
        let (title, does) = match step {
            "look" => ("Look", "looks at the project"),
            "talk" => ("Talk", "compares both looks"),
            "help" => ("Help", "helps"),
            "check" => ("Check", "checks the work"),
            "takeover" => ("Takeover", "does the task anew"),
            _ => ("Result", "has the better result"),
        };
        let hides = usize::from(std::mem::take(&mut self.hidden));
        let row = Step {
            id: unique(),
            turn: self.id.clone(),
            step: step.into(),
            model: model.into(),
            title: match step {
                "result" => title.into(),
                _ => format!("{title} by {name}"),
            },
            attempt: if step == "check" { self.checks } else { 1 },
            status: String::new(),
            text: String::new(),
            at: self.world.place().saturating_sub(hides),
            hides,
            commands: Vec::new(),
            tests: Vec::new(),
            head: String::new(),
            answer: None,
        };
        let busy = format!("{name} {does}");
        self.world.show(row.clone());
        if step != "result" {
            self.world.busy(&busy);
        }
        row
    }

    fn end(&mut self, mut row: Step, status: &str, text: &str) {
        row.status = status.into();
        row.text = clip(&self.world.clean(text), LONG);
        self.world.show(row);
    }

    /// What came of a step. A model that failed is out for this message, and then there is no
    /// answer. The row stays open only when there is one.
    fn hear(&mut self, who: Who, row: &mut Step, said: Answered) -> Result<Option<String>, Exit> {
        self.clear_if_refused(&said);
        // Its own pages stand in the chat for the leading model. The person has the row.
        if who == Who::Leader {
            row.hides = self.world.place().saturating_sub(row.at);
        }
        if matches!(&said, Ok(said) if said.reason == NOT_NEEDED) {
            let other = match who {
                Who::Leader => "partner",
                Who::Partner => "leader",
            };
            let why = format!(
                "This step was no longer needed because the {other}’s provider stopped the turn."
            );
            self.end(row.clone(), "failed", &why);
            return Ok(None);
        }
        // First of all: a Stop or the end of the time does not hide it.
        if who == Who::Partner
            && let Err(why) = &said
            && let Some((_, stopped)) = why.stopped().filter(|(_, stopped)| stopped.is_final())
        {
            let restored = self.after_takeover(row);
            let line = self.stopped_partner(why, &stopped, restored);
            self.world.partner_stopped(&row.step, &line, why);
            row.head.clone_from(&line);
            self.head = Some(line);
            self.end(row.clone(), "failed", &why.message);
            return Err(Exit::PartnerStopped);
        }
        match self.sort(said) {
            Err(exit) => {
                let why = match &exit {
                    Exit::Budget(why) | Exit::Failed(why) => why.message.clone(),
                    _ => "Stopped.".into(),
                };
                self.end(row.clone(), "failed", &why);
                Err(exit)
            }
            // A filter's no holds for the partner too: it does not take the task over.
            Ok(Err(why)) if who == Who::Leader && why.is_final() => {
                self.end(row.clone(), "failed", &why.message);
                Err(Exit::Failed(why))
            }
            Ok(Err(why)) => {
                let restored = self.after_takeover(row);
                if who == Who::Partner {
                    let line = self.partner_out(&row.step, &why.message, restored);
                    row.head.clone_from(&line);
                    self.head = Some(line);
                }
                self.end(row.clone(), "failed", &why.message);
                match who {
                    Who::Leader => self.lost = Some(why),
                    Who::Partner => self.alone = true,
                }
                Ok(None)
            }
            Ok(Ok(said)) => Ok(Some(said.text)),
        }
    }

    /// After a takeover that failed the leader's files come back. False: they did not, or there
    /// was no takeover.
    fn after_takeover(&mut self, row: &Step) -> bool {
        if row.step != "takeover" {
            return false;
        }
        let back = self.restore_first();
        if let Err(why) = &back {
            self.world.tell(&format!("NUVO: {why}"));
        }
        back.is_ok()
    }

    fn clear_if_refused(&mut self, said: &Answered) {
        let refused = match said {
            Ok(said) => said.reason == "refusal",
            Err(why) => why.is_final(),
        };
        if refused {
            self.discard_unchecked();
        }
    }

    fn discard_unchecked(&mut self) {
        if !std::mem::replace(&mut self.discarded, true) {
            self.world.clear_unchecked();
        }
    }

    /// The person ordered two models. When only one worked, the answer says so.
    fn partner_out(&self, step: &str, why: &str, restored: bool) -> String {
        let (leader, partner) = (self.name(Who::Leader), self.name(Who::Partner));
        let what = match step {
            _ if self.lost.is_some() => "could not take over.".into(),
            "takeover" if restored => format!(
                "dropped out while it did the task anew. The files are again as {leader} left them."
            ),
            "takeover" => "dropped out while it did the task anew.".into(),
            "check" if self.checks > 1 => {
                format!("dropped out. Nobody checked the last repair of {leader}.")
            }
            _ => format!("dropped out. Nobody checked the work of {leader}."),
        };
        let why = one_line(&self.world.clean(why));
        format!("NUVO: {partner} {what} {why}")
    }

    /// What the person reads when the message ends because of the partner, in the provider's own
    /// words.
    fn stopped_partner(&self, why: &RequestError, stopped: &Stopped, restored: bool) -> String {
        let what = if stopped.refused {
            "refused to answer"
        } else if stopped.safety_stop {
            "was stopped by a filter of its provider"
        } else {
            "was stopped by its provider without a reason, possibly by a filter"
        };
        let files = if restored {
            format!(
                " The files are again as {} left them.",
                self.name(Who::Leader)
            )
        } else {
            String::new()
        };
        let hidden = if stopped.safety_stop {
            " No model sees this message again."
        } else {
            ""
        };
        let line = format!(
            "NUVO: {} {what}, so this message ends here.{files} This can be a false alarm.{hidden}{}{}",
            self.name(Who::Partner),
            why.said,
            stopped.sentence()
        );
        self.world.clean(&line)
    }

    /// The outer error ends the message, the inner one puts only this model out.
    fn sort(&self, said: Answered) -> Result<Answered, Exit> {
        if matches!(&said, Ok(said) if said.reason == "refusal") {
            return Err(Exit::Broken("refusal"));
        }
        if self.world.stopped() {
            return Err(Exit::Stopped);
        }
        match said {
            Ok(said) if said.reason == "cancelled" => Err(Exit::Stopped),
            Err(why)
                if why
                    .data
                    .as_ref()
                    .is_some_and(|data| data["reason"] == "budget") =>
            {
                Err(Exit::Budget(why))
            }
            said => Ok(said),
        }
    }

    /// A step that only looks, with its row. None: this model is out.
    fn step(
        &mut self,
        who: Who,
        step: &'static str,
        words: &str,
        data: Value,
    ) -> Result<Option<String>, Exit> {
        let mut row = self.begin(who, step);
        let said = self
            .world
            .ask(who, Job::Look(step), Some(&note(words, data)));
        let text = self.hear(who, &mut row, said)?;
        Ok(text.map(|text| {
            let page = self.page(&text);
            self.end(row, "completed", &page);
            page
        }))
    }

    /// Both read the project, then they compare and the leading model writes the plan. Gives back
    /// why the leading model is out, if it is.
    fn look(&mut self) -> Result<Option<String>, Exit> {
        let mut rows = [Who::Leader, Who::Partner].map(|who| (who, self.begin(who, "look")));
        let (leader, partner) = (self.name(Who::Leader), self.name(Who::Partner));
        self.world
            .busy(&format!("{leader} and {partner} look at the project"));
        let said = self.world.look(&note(LOOK, Value::Null));
        let mut pages = Vec::new();
        // Both rows get their end before one of them ends the message.
        for ((who, row), said) in rows.iter_mut().zip(said) {
            let heard = self.hear(*who, row, said);
            pages.push(heard.map(|text| {
                text.map(|text| {
                    let page = self.page(&text);
                    self.end(row.clone(), "completed", &page);
                    page
                })
            }));
        }
        // Whatever the leading model met meanwhile, a money limit for example.
        if matches!(pages.last(), Some(Err(Exit::PartnerStopped))) {
            return Err(Exit::PartnerStopped);
        }
        let pages = pages.into_iter().collect::<Result<Vec<_>, _>>()?;
        let [own, other] = &pages[..] else {
            return Ok(None);
        };
        let Some(own) = own else {
            return Ok(self.why_lost());
        };
        self.plan.clone_from(own);
        let Some(other) = other else {
            return Ok(None);
        };
        let answer = self.step(Who::Partner, "talk", TALK_PARTNER, json!({"page": own}))?;
        let Some(answer) = answer else {
            return Ok(None);
        };
        let data = json!({"page": other, "answer": answer});
        match self.step(Who::Leader, "talk", TALK_LEADER, data)? {
            Some(plan) => self.plan = plan,
            None => return Ok(self.why_lost()),
        }
        Ok(None)
    }

    fn why_lost(&self) -> Option<String> {
        let why = self.lost.as_ref()?;
        Some(self.world.clean(&why.message))
    }

    /// The leading model works until it has an answer. Otherwise why somebody else has to go on.
    fn lead(&mut self, mut next: Option<String>) -> Result<Option<String>, Exit> {
        self.unchecked = true;
        self.world
            .busy(&format!("{} works on the task", self.name(Who::Leader)));
        loop {
            let stops =
                self.way == Way::Full && !self.alone && (self.helps < HELPS || !self.no_pen);
            let said = self
                .world
                .ask(Who::Leader, Job::Work { stops }, next.as_deref());
            self.clear_if_refused(&said);
            let said = match self.sort(said)? {
                Ok(said) => said,
                Err(why) if why.is_final() => return Err(Exit::Failed(why)),
                Err(why) => {
                    self.lost = Some(why);
                    return Ok(self.why_lost());
                }
            };
            next = Some(if let Some(test) = said.test {
                if self.helped.contains(&test) && !self.no_pen {
                    return Ok(Some(format!(
                        "The same test failed twice again after the help: {test}"
                    )));
                }
                self.help(Some(test), "")?
            } else if said.reason != "end_turn" {
                return Err(Exit::Broken(said.reason));
            } else {
                let word = word(&said.text).filter(|_| self.offered);
                let Some(word) = word else {
                    // A new answer. What the last check found is either repaired or found again.
                    self.findings.clear();
                    self.answer = Some(said.text);
                    return Ok(None);
                };
                self.hidden = true;
                let (Word::Help(why) | Word::HandOver(why)) = word;
                if self.refusals > 2 {
                    return Err(self.stuck(why));
                }
                if matches!(word, Word::HandOver(_)) {
                    return Ok(Some(why.to_owned()));
                }
                self.help(None, why)?
            });
        }
    }

    /// It asks again and again although nobody is there. The person gets the question.
    fn stuck(&mut self, why: &str) -> Exit {
        // This row covers its last word, which was for NUVO, also when the chat is opened again.
        let row = self.begin(Who::Partner, "help");
        self.end(row, "failed", "It cannot help any more with this message.");
        let line = format!(
            "NUVO: {} is stuck: {}",
            self.name(Who::Leader),
            one_line(&self.world.clean(why))
        );
        let told = note("The person got your question.", Value::Null);
        self.findings.clear();
        self.answer = None;
        match self.say(&line, Some(told)) {
            Ok(()) => Exit::Broken("end_turn"),
            Err(why) => why.into(),
        }
    }

    /// The partner's advice as the next note for the leading model.
    fn help(&mut self, test: Option<String>, question: &str) -> Result<String, Exit> {
        if self.alone || self.way == Way::Check || self.helps == HELPS {
            self.refusals += 1;
            if test.is_none() {
                let row = self.begin(Who::Partner, "help");
                self.end(row, "failed", "It cannot help any more with this message.");
            }
            return Ok(note(GO_ON, Value::Null));
        }
        self.helps += 1;
        let change = self.world.change().unwrap_or_default();
        let (command, output) = self.world.failed().unwrap_or_default();
        let data = json!({
            "question": self.page(question),
            "test": self.page(test.as_ref().unwrap_or(&command)),
            // The end of the output says what went wrong.
            "output": crate::files::shorten_to(self.world.clean(&output), LONG),
            "change": change.text,
            "not shown": change.left_out,
        });
        let advice = self.step(Who::Partner, "help", HELP, data)?;
        self.world.helped();
        let test = test.unwrap_or(command);
        if !test.is_empty() {
            self.helped.push(test);
        }
        Ok(match advice {
            Some(advice) => note(ADVICE, json!({"advice": advice})),
            None => note(GO_ON, Value::Null),
        })
    }

    /// What the partner finds wrong with the leader's work. None: nothing, or nobody looked.
    fn check(&mut self) -> Result<Option<String>, Exit> {
        if self.alone {
            return Ok(None);
        }
        let change = self.world.change();
        if self.world.stopped() {
            return Err(Exit::Stopped);
        }
        // Without a list of files nobody knows whether it is the same change.
        let change = change
            .filter(|change| change.files.is_empty() || self.green.as_ref() != Some(&change.id));
        self.unchecked = change.is_some();
        let earlier = !self.world.earlier().is_empty();
        self.with_earlier |= earlier;
        self.only_earlier = change.is_none();
        if self.only_earlier && !earlier {
            return Ok(None);
        }
        let id = change.as_ref().map(|change| change.id.clone());
        let tests = self.world.seen();
        let Some((green, findings)) =
            self.judge(Who::Partner, change.unwrap_or_default(), &tests)?
        else {
            return Ok(None);
        };
        self.world.clear_unchecked();
        self.unchecked = false;
        self.checked.clone_from(&id);
        if green {
            self.green = id;
        }
        Ok((!green).then_some(findings))
    }

    /// One model judges the work of the other. It gets the change and the facts, not the report.
    fn judge(
        &mut self,
        who: Who,
        change: Change,
        tests: &[Seen],
    ) -> Result<Option<(bool, String)>, Exit> {
        let earlier = who == Who::Partner && !self.world.earlier().is_empty();
        let place = if change.files.is_empty() && !(earlier && self.world.earlier().has_files()) {
            let Some(place) = self.world.copy_bench() else {
                if self.world.stopped() {
                    return Err(Exit::Stopped);
                }
                self.world.tell("NUVO did not check this answer because it could neither copy the project nor list the changes, so review the changes yourself.");
                return Ok(None);
            };
            Some(place)
        } else {
            None
        };
        self.checks += 1;
        let mut row = self.begin(who, "check");
        if who == Who::Partner {
            // The leader's answer stands last in the chat. The person reads it below this row.
            row.at = row.at.saturating_sub(1);
        }
        let place = place.unwrap_or_else(|| self.world.bench());
        let ran: Vec<_> = tests
            .iter()
            .map(|test| json!({"folder": test.folder, "command": self.page(&test.command), "passed": test.passed}))
            .collect();
        let mut data = json!({
            "files": change.files, "change": change.text, "not shown": change.left_out, "tests": ran,
        });
        let (mut context, mut only) = ("", "");
        if earlier {
            data["earlier unchecked changes"] = json!(self.world.earlier());
            context = EARLIER;
            if self.only_earlier {
                only = ONLY_EARLIER;
            }
        } else if self.with_earlier && who == Who::Partner {
            context = EARLIER_LEFT;
        }
        let words = note(&format!("{CHECK} {place}{context}{only} {VERDICT}"), data);
        let said = self.world.ask(who, Job::Check, Some(&words));
        let Some(text) = self.hear(who, &mut row, said)? else {
            return Ok(None);
        };
        let Some((green, findings)) = verdict(&text) else {
            if who == Who::Partner {
                let line = format!(
                    "NUVO: The check by {} ended without a clear word. Nobody checked the work of {}.",
                    self.name(who),
                    self.name(Who::Leader)
                );
                row.head.clone_from(&line);
                self.head = Some(line);
            }
            self.end(row, "failed", "The check ended without a clear word.");
            return Ok(None);
        };
        let findings = clip(&self.world.clean(&findings), LONG);
        let outcome = if green {
            "Found nothing that needs a repair."
        } else {
            "Asks for a repair."
        };
        if !green && who == Who::Partner {
            // Another answer comes in the place of this one.
            row.hides = 1;
        }
        row.status = "completed".into();
        row.text = if findings.is_empty() {
            outcome.into()
        } else {
            format!("{outcome}\n\n{findings}")
        };
        self.world.show(row);
        let findings = if !green && findings.is_empty() {
            "It is not content, and did not say why.".to_owned()
        } else {
            findings
        };
        Ok(Some((green, findings)))
    }

    /// The partner does the task anew, and the better result stays. None: nobody can take over.
    /// `unfinished`: the leading model has no answer for what is in the files now.
    fn takeover(&mut self, why: &str, unfinished: bool) -> Result<Option<Who>, Exit> {
        let mut row = self.begin(Who::Partner, "takeover");
        let ready = if self.alone {
            Err("It dropped out of this message.".into())
        } else if self.no_pen {
            Err("NUVO cannot put the files back.".into())
        } else {
            self.world.set_aside()
        };
        if ready.is_ok() {
            self.discard_unchecked();
        }
        if self.world.stopped() {
            self.exchanged = ready.is_ok();
            self.end(row, "failed", "Stopped.");
            return Err(Exit::Stopped);
        }
        if let Err(why) = ready {
            self.no_pen = true;
            self.refusals += 1;
            self.end(row, "failed", &why);
            return Ok(None);
        }
        self.exchanged = true;
        let first = self.world.seen();
        let words = if self.lost.is_some() {
            TAKEOVER_LOST
        } else {
            TAKEOVER
        };
        let data = json!({
            "why": self.page(why), "plan": self.page(&self.plan), "findings": self.findings,
        });
        let said = self
            .world
            .ask(Who::Partner, Job::Takeover, Some(&note(words, data)));
        let Some(answer) = self.hear(Who::Partner, &mut row, said)? else {
            return Ok(None);
        };
        self.end(row, "completed", &self.page(&answer));
        // What the person writes from now on is the next message.
        self.world.close();
        let second = self.world.again(&first);
        if self.world.stopped() {
            return Err(Exit::Stopped);
        }
        // Only what ran on both results tells them apart.
        let ran = |test: &Seen| {
            second
                .iter()
                .any(|other| other.folder == test.folder && other.command == test.command)
        };
        let first: Vec<_> = first.into_iter().filter(ran).collect();
        let mut stays =
            twice::better(&first, &second) || unfinished && !twice::better(&second, &first);
        if !stays && !unfinished && first == second {
            stays = match self.world.change() {
                Some(change) => self
                    .judge(Who::Leader, change, &second)?
                    .is_some_and(|(green, _)| green),
                None => false,
            };
        }
        let mut refused = String::new();
        if !stays && let Err(why) = self.restore_first() {
            stays = true;
            refused = format!(" {why}");
        }
        self.exchanged = false;
        let who = if stays { Who::Partner } else { Who::Leader };
        let count = |tests: &[Seen]| tests.iter().filter(|test| test.passed).count();
        let (leader, partner) = (self.name(Who::Leader), self.name(Who::Partner));
        let mut text = String::new();
        if unfinished {
            let why = one_line(&self.world.clean(why));
            let end = if why.ends_with(['.', '!', '?', '…']) {
                ""
            } else {
                "."
            };
            text = format!("{leader} did not finish: {why}{end} ");
        }
        match first.len() {
            0 if unfinished => {}
            0 => text.push_str("No test ran on both results. "),
            all => text.push_str(&format!(
                "Tests that pass: {} of {all} with {leader}, {} of {all} with {partner}. ",
                count(&first),
                count(&second)
            )),
        }
        text.push_str(&format!("The work of {} stays.", self.name(who)));
        if stays && self.lost.is_some() {
            text.push_str(" Nobody checked it.");
        }
        text.push_str(&refused);
        let row = self.begin(who, "result");
        self.world.offer(who);
        self.end(row, "completed", &text);
        match who {
            Who::Partner => self.partner_stays(&answer, &second)?,
            Who::Leader if unfinished => {
                let line = format!("NUVO: {leader} did not finish this: {}", one_line(why));
                let told = note(
                    "Your partner did the task anew. Its result passed fewer tests, so the files are again as you left them.",
                    Value::Null,
                );
                self.say(&line, Some(told))?;
            }
            Who::Leader => self.leader_stays()?,
        }
        Ok(Some(who))
    }

    fn partner_stays(&mut self, answer: &str, tests: &[Seen]) -> Result<(), Exit> {
        let red: Vec<_> = tests.iter().filter(|test| !test.passed).collect();
        let mut text = answer.to_owned();
        if !red.is_empty() {
            let red: Vec<_> = red.iter().map(|test| test.command.as_str()).collect();
            text.push_str(&format!(
                "\n\nNUVO: Still red: {}",
                one_line(&red.join(", "))
            ));
        }
        let files = self.world.change().unwrap_or_default().files;
        let told = note(
            "Your partner did the task anew from the start, and its work stays: the files are as it left them, not as you did. What follows is its answer to the person.",
            json!({"files": files}),
        );
        Ok(self.say_answer(Who::Partner, &text, Some(told))?)
    }

    /// The leader's last whole answer, although the check found something that is still open.
    fn leader_stays(&mut self) -> Result<(), String> {
        let Some(answer) = self.answer.take() else {
            return Ok(());
        };
        let open = std::mem::take(&mut self.findings);
        let partner = self.name(Who::Partner);
        let (text, told) = if self.only_earlier {
            (
                format!(
                    "{answer}\n\nNUVO: {partner} checked the work of an earlier message that had no check yet. Nothing was changed for it. Write what NUVO should do. The check found:\n\n{}",
                    open.trim()
                ),
                EARLIER_FOUND.to_owned(),
            )
        } else {
            let files = if self.restore_failed {
                "NUVO could not put the files back as you left them."
            } else {
                "The files are as you left them."
            };
            (
                format!(
                    "{answer}\n\nNUVO: {partner} still finds: {}",
                    one_line(&open)
                ),
                format!(
                    "{files} This is what the last check still found. The person gets your last answer."
                ),
            )
        };
        let told = note(&told, json!({"findings": open}));
        self.say_answer(Who::Leader, &text, Some(told))
    }
}
