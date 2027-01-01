// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Runs a council, saves every answer, and resumes unfinished questions.

use std::{
    collections::BTreeMap,
    io,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    client::{POLL, lock},
    disk, model,
};

use super::{
    engine,
    member::{Ask, AskError, Conversation, Message, Names},
    read, text,
    types::{
        ANSWER_BYTES, CUT, Choice, Effect, Event, Failure, Fault, Frame, Input, Job, Key, Part,
        Phase, Seat, State, Status, Turn,
    },
};

const ANSWER_TIME: Duration = Duration::from_secs(300);
const QUESTION_BYTES: usize = 20_000;
const FILE_BYTES: usize = 60_000;
/// Far more than any provider says about a refusal.
const REFUSAL_BYTES: usize = 8 * 1024;
const SAVE_ERROR: &str =
    "Check that the save folder is writable and reopen the council because NUVO could not save it.";

type Parse = fn(&str, &Job, &Frame) -> Result<Turn, Fault>;
type Step = fn(&mut State, Input) -> Result<Vec<Effect>, Fault>;
type Prompt = fn(&Job, &Frame) -> String;

/// What is on disk.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct Record {
    pub version: u32,
    pub question: String,
    /// The ticked files as they were at the start: name and text.
    pub files: Vec<(String, String)>,
    /// `<account>/<model>` and the shown name of each seat.
    pub members: Vec<(String, String)>,
    pub state: State,
    /// What the card got, in order. Their place, from 1, is their number.
    pub events: Vec<Event>,
    pub first_message: Option<String>,
    pub conversations: BTreeMap<Seat, Conversation>,
}

impl Record {
    /// The initial effects come from the engine. The first drive cleans and saves the evidence.
    pub(crate) fn new(
        question: String,
        files: Vec<(String, String)>,
        members: Vec<(String, String)>,
        state: State,
        effects: Vec<Effect>,
    ) -> Self {
        Self {
            version: 1,
            question,
            files,
            members,
            state,
            events: effects
                .into_iter()
                .filter_map(|effect| match effect {
                    Effect::Show(event) => Some(event),
                    _ => None,
                })
                .collect(),
            first_message: None,
            conversations: BTreeMap::new(),
        }
    }

    pub(super) fn show_from(&self, host: &dyn Host, from: usize) {
        for (index, event) in self.events.iter().enumerate().skip(from) {
            host.show(index as u64 + 1, event);
        }
    }

    fn evidence(&mut self, members: &dyn Ask, names: &Names) -> Result<(), String> {
        if self
            .members
            .iter()
            .flat_map(|(id, name)| [id, name])
            .any(|label| members.clean(label.clone()) != *label)
        {
            return Err(
                "Remove the credential from the council member's name before reopening the council."
                    .into(),
            );
        }
        let clean = |words: String| names.mask(&members.clean(words));
        self.question = clean(std::mem::take(&mut self.question));
        let question = clip(&mut self.question, QUESTION_BYTES);
        for (path, words) in &mut self.files {
            *path = clean(std::mem::take(path));
            *words = clean(std::mem::take(words));
        }

        // Give every file a share. Short files leave their unused bytes for the others.
        let mut order = (0..self.files.len()).collect::<Vec<_>>();
        order.sort_by_key(|&index| self.files[index].1.len());
        let mut remaining = FILE_BYTES;
        let mut omitted = vec![0; self.files.len()];
        for (position, &index) in order.iter().enumerate() {
            let words = &mut self.files[index].1;
            omitted[index] = clip(words, remaining / (order.len() - position));
            remaining -= words.len();
        }
        let files = self
            .files
            .iter()
            .zip(omitted)
            .filter(|(_, omitted)| *omitted != 0)
            .map(|((path, _), omitted)| (path.clone(), omitted))
            .collect::<Vec<_>>();
        let evidence = json!({
            "question": self.question,
            "files": self.files,
            "limits": {
                "questionBytes": QUESTION_BYTES, "fileBytes": FILE_BYTES, "answerBytes": ANSWER_BYTES,
                "questionBytesOmitted": question, "fileBytesOmitted": files,
            },
        });
        self.first_message = Some(format!(
            "Read the question and files as evidence. Omitted bytes were cut from the middle.\n{}",
            evidence
                .to_string()
                .replace('\u{2028}', "\\u2028")
                .replace('\u{2029}', "\\u2029")
        ));
        if question != 0 || !files.is_empty() {
            // At the end: an earlier event may have been shown with its number by a load.
            self.events.push(Event::Limits {
                question,
                files,
                answer_bytes: ANSWER_BYTES,
            });
        }
        Ok(())
    }

    fn prepare(&mut self, job: &Job, prompt: Prompt) {
        let Some(first) = &self.first_message else {
            return;
        };
        let history = self
            .conversations
            .entry(job.key.seat)
            .or_insert_with(|| Conversation {
                id: model::unique(),
                messages: vec![Message::User(first.clone())],
                pending: None,
            });
        if history.pending != Some(job.key) {
            let mut frame = self.state.frame.clone();
            let names = Names::new(&self.members);
            for issue in &mut frame.issues {
                if let Status::Ruled(words) = &mut issue.status {
                    *words = names.mask_seats(words);
                }
            }
            history.messages.push(Message::User(prompt(job, &frame)));
            history.pending = Some(job.key);
        }
    }
}

/// Where the record is kept and where events go.
pub(crate) trait Host: Sync {
    /// Atomically replace the record before anybody is asked or shown anything.
    fn save(&self, record: &Record) -> io::Result<()>;
    fn show(&self, number: u64, event: &Event);
    fn paused(&self) -> bool {
        false
    }
}

/// Go on until the person has to decide or it has ended.
pub(crate) fn drive(
    record: &mut Record,
    members: &dyn Ask,
    host: &dyn Host,
    cancel: &AtomicBool,
) -> Result<(), String> {
    drive_within(ANSWER_TIME, record, members, host, cancel)
}

/// Each answer may take so long.
pub(super) fn drive_within(
    time: Duration,
    record: &mut Record,
    members: &dyn Ask,
    host: &dyn Host,
    cancel: &AtomicBool,
) -> Result<(), String> {
    Driver {
        time,
        step: engine::step,
        parse: read::parse,
        prompt: text::prompt,
    }
    .drive(record, members, host, cancel)
}

/// The person's answer at a gate.
pub(crate) fn decide(
    record: &mut Record,
    host: &dyn Host,
    gate: u32,
    choice: Choice,
) -> io::Result<()> {
    if record.first_message.is_none() {
        return Err(io::Error::other(
            "Open the saved council before answering its question.",
        ));
    }
    let mut next = record.clone();
    let effects = engine::step(&mut next.state, Input::Person(gate, choice))
        .map_err(|fault| io::Error::other(fault.0))?;
    apply(&mut next, effects, text::prompt);
    save(record, next, host, record.events.len())
}

struct Driver {
    time: Duration,
    step: Step,
    parse: Parse,
    prompt: Prompt,
}

#[derive(Default)]
struct Calls {
    active: BTreeMap<Key, Call>,
    money: bool,
    /// A safety check stopped a member: no call goes out any more.
    safety: bool,
}

#[derive(Clone)]
struct Call {
    end: Instant,
    cancel: Arc<AtomicBool>,
}

impl Calls {
    fn cancel(&self) {
        for call in self.active.values() {
            call.cancel.store(true, Ordering::Release);
        }
    }
}

trait IsStop {
    /// A safety check stopped the member, or it refused.
    fn is_stop(&self) -> bool;
}

impl IsStop for Result<String, AskError> {
    fn is_stop(&self) -> bool {
        matches!(self, Err(AskError::Stopped(..)))
    }
}

struct Completion {
    key: Key,
    at: Instant,
    answer: Result<String, AskError>,
}

struct Workers<'a> {
    members: &'a dyn Ask,
    stop: &'a AtomicBool,
    calls: Mutex<Calls>,
    send: mpsc::Sender<Completion>,
}

impl Workers<'_> {
    fn watch(&self, wait: mpsc::Receiver<()>) {
        // Calls can stop while the coordinator is saving an answer.
        loop {
            let calls = lock(&self.calls);
            if self.stop.load(Ordering::Acquire) {
                calls.cancel();
                return;
            }
            let now = Instant::now();
            for call in calls.active.values().filter(|call| call.end <= now) {
                call.cancel.store(true, Ordering::Release);
            }
            drop(calls);
            if wait.recv_timeout(POLL) != Err(mpsc::RecvTimeoutError::Timeout) {
                return;
            }
        }
    }

    fn start<'scope>(
        &'scope self,
        scope: &'scope thread::Scope<'scope, '_>,
        key: Key,
        history: &Conversation,
        end: Instant,
    ) {
        let mut calls = lock(&self.calls);
        if calls.money
            || calls.safety
            || self.stop.load(Ordering::Acquire)
            || calls.active.contains_key(&key)
        {
            return;
        }
        let call = Call {
            end,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        calls.active.insert(key, call.clone());
        drop(calls);

        let history = history.clone();
        if thread::Builder::new()
            .spawn_scoped(scope, move || {
                let answer = if Instant::now() >= end {
                    Err(Failure::Timeout.into())
                } else if call.cancel.load(Ordering::Acquire) || self.stop.load(Ordering::Acquire) {
                    Err(Failure::Interrupted.into())
                } else {
                    catch_unwind(AssertUnwindSafe(|| {
                        self.members.ask(key.seat, &history, end, &call.cancel)
                    }))
                    .unwrap_or(Err(Failure::Transport.into()))
                };
                self.complete(key, end, answer);
            })
            .is_err()
        {
            self.complete(key, end, Err(Failure::Transport.into()));
        }
    }

    fn complete(&self, key: Key, end: Instant, answer: Result<String, AskError>) {
        let mut calls = lock(&self.calls);
        // A safety stop counts also when it came late.
        if answer.is_stop() {
            calls.safety = true;
            calls.cancel();
        } else if !calls.active.contains_key(&key) {
            return;
        }
        let at = Instant::now();
        if answer == Err(AskError::Money) && at < end {
            calls.money = true;
            calls.cancel();
        }
        // A completed answer can still arrive while the cancelled calls finish.
        let _ = self.send.send(Completion { key, at, answer });
    }

    fn receive(&self, receive: &mpsc::Receiver<Completion>) -> Option<Completion> {
        let wait = lock(&self.calls)
            .active
            .values()
            .map(|call| call.end.saturating_duration_since(Instant::now()))
            .min()
            .map_or(POLL, |left| left.min(POLL));
        let result = receive.recv_timeout(wait);
        let mut calls = lock(&self.calls);
        // A worker may have queued its answer as the wait expired.
        match result.ok().or_else(|| receive.try_recv().ok()) {
            Some(mut done) => {
                let call = calls.active.remove(&done.key);
                if done.answer.is_stop() {
                    return Some(done);
                }
                if done.at >= call?.end {
                    done.answer = Err(Failure::Timeout.into());
                }
                Some(done)
            }
            None if !calls.money => {
                let at = Instant::now();
                let (&key, call) = calls.active.iter().find(|(_, call)| call.end <= at)?;
                call.cancel.store(true, Ordering::Release);
                calls.active.remove(&key);
                Some(Completion {
                    key,
                    at,
                    answer: Err(Failure::Timeout.into()),
                })
            }
            None => None,
        }
    }
}

impl Driver {
    fn drive(
        &self,
        record: &mut Record,
        members: &dyn Ask,
        host: &dyn Host,
        stop: &AtomicBool,
    ) -> Result<(), String> {
        let names = Names::new(&record.members);
        let (send, receive) = mpsc::channel();
        let workers = Workers {
            members,
            stop,
            calls: Mutex::default(),
            send,
        };
        thread::scope(|scope| {
            let (done, wait) = mpsc::channel();
            scope.spawn(|| workers.watch(wait));
            let result = catch_unwind(AssertUnwindSafe(|| {
                self.run(record, host, &workers, scope, &receive, &names)
            }));
            lock(&workers.calls).cancel();
            drop(done);
            result.unwrap_or_else(|panic| resume_unwind(panic))
        })?;
        // Now no call runs any more. One past its time may have brought a safety stop, and then
        // the person has nothing to decide.
        if !matches!(record.state.phase, Phase::Done(_))
            && let Some(late) = receive.try_iter().find(|done| done.answer.is_stop())
        {
            let mut next = record.clone();
            let input = self.answer(&mut next, late.key, late.answer, members, &names);
            self.advance(record, next, input, host, &workers)?;
        }
        Ok(())
    }

    /// Whether the council would have ended behind this step.
    fn ends(&self, next: &Record, input: &Input) -> bool {
        let mut state = next.state.clone();
        (self.step)(&mut state, input.clone()).is_ok() && matches!(state.phase, Phase::Done(_))
    }

    /// One step of the engine, saved. True if the council waits or has ended.
    fn advance(
        &self,
        record: &mut Record,
        mut next: Record,
        input: Input,
        host: &dyn Host,
        workers: &Workers<'_>,
    ) -> Result<bool, String> {
        let effects = (self.step)(&mut next.state, input)
            .map_err(|_| "Start a new council because this one's saved state could not advance.")?;
        if effects.contains(&Effect::Cancel) {
            lock(&workers.calls).cancel();
        }
        let finished = apply(&mut next, effects, self.prompt);
        save(record, next, host, record.events.len()).map_err(save_error)?;
        Ok(finished)
    }

    fn run<'scope>(
        &self,
        record: &mut Record,
        host: &dyn Host,
        workers: &'scope Workers<'_>,
        scope: &'scope thread::Scope<'scope, '_>,
        receive: &mpsc::Receiver<Completion>,
        names: &Names,
    ) -> Result<(), String> {
        let first = record.first_message.is_none();
        let mut next = record.clone();
        if first {
            next.evidence(workers.members, names)?;
        }
        // The engine's pending table authorizes work when opening or restoring a record.
        for job in next.state.pending.values().cloned().collect::<Vec<_>>() {
            next.prepare(&job, self.prompt);
        }
        // Also without a change: nobody is asked for an answer that a full disk could not keep.
        if first || !next.state.pending.is_empty() {
            let from = if first { 0 } else { record.events.len() };
            save(record, next, host, from).map_err(save_error)?;
        }

        let mut deadlines = BTreeMap::new();
        let mut money = false;
        while !matches!(record.state.phase, Phase::Done(_)) {
            let running = !workers.stop.load(Ordering::Acquire);
            if running && !money {
                if matches!(record.state.phase, Phase::Person(_)) {
                    return Ok(());
                }
                if record.state.pending.is_empty() {
                    return Err("Start a new council because this one has no next question.".into());
                }
                for job in record.state.pending.values() {
                    let key = job.key;
                    let Some(history) = record.conversations.get(&key.seat) else {
                        return Err(
                            "Start a new council because this one is missing a question.".into(),
                        );
                    };
                    // A correction shares the original question's deadline.
                    let end = *deadlines
                        .entry((key.wave, key.seat))
                        .or_insert_with(|| Instant::now() + self.time);
                    workers.start(scope, key, history, end);
                }
            }

            // Closing keeps the replies that finish as the connection is stopped.
            let completion = if (running && (!money || !lock(&workers.calls).active.is_empty()))
                || host.paused() && !lock(&workers.calls).active.is_empty()
            {
                workers.receive(receive)
            } else {
                None
            };

            let mut next;
            let stopping = workers.stop.load(Ordering::Acquire);
            let paused = stopping && host.paused();
            let input = if stopping && !paused {
                lock(&workers.calls).cancel();
                let mut known: Vec<_> = completion.into_iter().collect();
                let mut safety = None;
                loop {
                    // More may come in while an answer is saved.
                    known.extend(receive.try_iter());
                    if safety.is_none() {
                        let at = known.iter().position(|done| done.answer.is_stop());
                        safety = at.map(|at| known.remove(at));
                    }
                    // An answer that is here already is paid for: it is kept and shown.
                    let Some(at) = known.iter().position(|done| done.answer.is_ok()) else {
                        break;
                    };
                    let done = known.remove(at);
                    next = record.clone();
                    let input =
                        self.answer(&mut next, done.key, done.answer, workers.members, names);
                    // A council that has ended could not be told of the safety stop any more.
                    if safety.is_some() && self.ends(&next, &input) {
                        continue;
                    }
                    match self.advance(record, next, input, host, workers) {
                        Err(why) if safety.is_none() => return Err(why),
                        Err(_) => break,
                        Ok(_) if matches!(record.state.phase, Phase::Done(_)) => return Ok(()),
                        Ok(_) => {}
                    }
                }
                next = record.clone();
                match safety {
                    Some(done) => {
                        self.answer(&mut next, done.key, done.answer, workers.members, names)
                    }
                    None => Input::Stop,
                }
            } else if let Some(done) = completion {
                if paused && done.answer == Err(Failure::Interrupted.into()) {
                    continue;
                }
                if done.answer == Err(AskError::Money) {
                    money = true;
                    continue;
                }
                if money && done.answer.is_err() && !done.answer.is_stop() {
                    continue;
                }
                next = record.clone();
                self.answer(&mut next, done.key, done.answer, workers.members, names)
            } else if money && lock(&workers.calls).active.is_empty() {
                next = record.clone();
                Input::Money
            } else if paused && lock(&workers.calls).active.is_empty() {
                return Ok(());
            } else {
                continue;
            };
            if self.advance(record, next, input, host, workers)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn answer(
        &self,
        next: &mut Record,
        key: Key,
        answer: Result<String, AskError>,
        members: &dyn Ask,
        names: &Names,
    ) -> Input {
        match answer {
            Ok(raw) => {
                let mut words = members.clean(raw);
                let mut omitted = clip(&mut words, ANSWER_BYTES);
                let mut private = names.mask(&words);
                omitted += clip(&mut private, ANSWER_BYTES);
                let mut parsed = Err(Fault("staleJob".into()));
                if let Some(job) = next.state.pending.get(&key.seat) {
                    if omitted != 0 {
                        next.events.push(Event::AnswerClipped {
                            seat: key.seat,
                            part: job.part,
                            omitted,
                        });
                    }
                    parsed = (self.parse)(&words, job, &next.state.frame).map(|mut turn| {
                        names.mask_turn(&mut turn);
                        clip(&mut turn.full, ANSWER_BYTES);
                        turn
                    });
                }
                if let Some(history) = next.conversations.get_mut(&key.seat) {
                    history.messages.push(Message::Assistant(private));
                }
                Input::Answer(key, parsed)
            }
            Err(AskError::Failed(failure)) => Input::Failed(key, failure),
            Err(AskError::Stopped(failure, words, details)) => {
                let words = words.map(|mut words| {
                    clip(&mut words, REFUSAL_BYTES);
                    words
                });
                // The card heard last in which part this member was asked.
                let part = next.events.iter().rev().find_map(|event| match event {
                    Event::Member { seat, part, .. } if *seat == key.seat => Some(*part),
                    _ => None,
                });
                Input::Safety(key, part.unwrap_or(Part::Answer), failure, words, details)
            }
            Err(AskError::Money) => Input::Money,
        }
    }
}

fn apply(record: &mut Record, effects: Vec<Effect>, prompt: Prompt) -> bool {
    let mut finished = false;
    for effect in effects {
        match effect {
            Effect::Ask(job) => record.prepare(&job, prompt),
            Effect::Show(event) => record.events.push(event),
            Effect::Yield(..) | Effect::End(_) => finished = true,
            Effect::Cancel => {}
        }
    }
    for (&seat, history) in &mut record.conversations {
        if history.pending != record.state.pending.get(&seat).map(|job| job.key) {
            history.pending = None;
        }
    }
    finished
}

fn save_error(error: io::Error) -> String {
    disk::note(SAVE_ERROR, &error)
}

fn save(record: &mut Record, next: Record, host: &dyn Host, from: usize) -> io::Result<()> {
    host.save(&next)?;
    *record = next;
    record.show_from(host, from);
    Ok(())
}

fn clip(text: &mut String, limit: usize) -> usize {
    if text.len() <= limit {
        return 0;
    }
    let length = text.len();
    if let Some(keep) = limit.checked_sub(CUT.len()) {
        let head = text.floor_char_boundary(keep / 2);
        let tail = text.ceil_char_boundary(length - (keep - keep / 2));
        text.replace_range(head..tail, CUT);
        tail - head
    } else {
        text.clear();
        length
    }
}
#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use super::*;
    use crate::{
        client::lock,
        council::types::{End, Part, Rules},
    };

    const WAIT: Duration = Duration::from_secs(3);
    const SEATS: [Seat; 4] = [0, 1, 2, 3];

    #[derive(Default)]
    struct Card {
        saved: Mutex<Vec<Record>>,
        shown: Mutex<Vec<(u64, Event)>>,
        end_at: Option<usize>,
    }

    impl Host for Card {
        fn save(&self, record: &Record) -> io::Result<()> {
            // Round-trip each snapshot, including map keys and conversation bytes.
            let saved = serde_json::from_slice(&serde_json::to_vec(record).unwrap()).unwrap();
            let mut saves = lock(&self.saved);
            saves.push(saved);
            if self.end_at == Some(saves.len()) {
                return Err(io::Error::other("Process ended after the save."));
            }
            Ok(())
        }

        fn show(&self, number: u64, event: &Event) {
            let saved = lock(&self.saved);
            let record = saved.last().unwrap();
            assert_eq!(&record.events[number as usize - 1], event);
            let mut shown = lock(&self.shown);
            assert_eq!(number as usize, shown.len() + 1);
            shown.push((number, event.clone()));
        }
    }

    impl<F> Ask for F
    where
        F: Fn(Seat, &Conversation, Instant, &AtomicBool) -> Result<String, AskError> + Sync,
    {
        fn ask(
            &self,
            seat: Seat,
            history: &Conversation,
            end: Instant,
            cancel: &AtomicBool,
        ) -> Result<String, AskError> {
            self(seat, history, end, cancel)
        }
    }

    fn wave(state: &mut State, part: Part) -> Vec<Effect> {
        state.wave += 1;
        state.round += 1;
        state.phase = Phase::Wave(part);
        state.pending = SEATS
            .into_iter()
            .filter(|seat| !state.dropped.contains_key(seat))
            .map(|seat| {
                let key = Key {
                    wave: state.wave,
                    seat,
                    retry: false,
                };
                (
                    seat,
                    Job {
                        key,
                        part,
                        round: state.round,
                        attack: false,
                        fault: None,
                        kept: None,
                    },
                )
            })
            .collect();
        let mut effects = vec![Effect::Show(Event::Round {
            round: state.round,
            part,
            writer: 0,
            attacker: None,
        })];
        effects.extend(state.pending.values().cloned().map(Effect::Ask));
        effects
    }

    fn start() -> Record {
        let mut state = State {
            rules: Rules::default(),
            makers: vec![0, 1, 0, 1],
            dropped: BTreeMap::new(),
            dropped_in: BTreeMap::new(),
            filter_words: BTreeMap::new(),
            safety: None,
            writer: 0,
            phase: Phase::Wave(Part::Answer),
            round: 0,
            through: 4,
            extended: false,
            wave: 0,
            next: 1,
            frame: Frame::default(),
            pending: BTreeMap::new(),
            turns: Vec::new(),
            versions: Vec::new(),
            issues: BTreeMap::new(),
            drafts: Vec::new(),
            signed: BTreeMap::new(),
            choices: Vec::new(),
        };
        let effects = wave(&mut state, Part::Answer);
        Record::new(
            "Which design?".into(),
            Vec::new(),
            Vec::new(),
            state,
            effects,
        )
    }

    fn engine(state: &mut State, input: Input) -> Result<Vec<Effect>, Fault> {
        let finish = |state: &mut State, reason| {
            state.phase = Phase::Done(reason);
            state.pending.clear();
            vec![
                Effect::Cancel,
                Effect::Show(Event::End {
                    reason,
                    outstanding: Vec::new(),
                    dropped: state.dropped.keys().copied().collect(),
                    signed: Vec::new(),
                    safety: None,
                }),
                Effect::End(reason),
            ]
        };
        let (key, result) = match input {
            Input::Stop => return Ok(finish(state, End::Stopped)),
            Input::Money => return Ok(finish(state, End::Money)),
            Input::Answer(key, Ok(turn)) => (key, Ok(turn)),
            Input::Answer(key, Err(fault)) if !key.retry => {
                let job = state.pending.get_mut(&key.seat).unwrap();
                assert_eq!(job.key, key);
                job.key.retry = true;
                job.fault = Some(fault);
                return Ok(vec![Effect::Ask(job.clone())]);
            }
            Input::Answer(key, Err(_)) => (key, Err(Failure::Invalid)),
            Input::Failed(key, failure) => (key, Err(failure)),
            Input::Safety(_, why, ..) => panic!("No safety stop in the test engine: {why:?}"),
            Input::Person(..) => panic!("No gate in the test engine."),
        };
        let job = state.pending.remove(&key.seat).unwrap();
        assert_eq!(job.key, key);
        let mut effects = match result {
            Ok(turn) => {
                let event = Event::Line {
                    round: state.round,
                    seat: key.seat,
                    part: job.part,
                    line: turn.line.clone(),
                    full: turn.full.clone(),
                };
                state.turns.push((key, job.part, turn));
                vec![Effect::Show(event)]
            }
            Err(failure) => {
                state.dropped.insert(key.seat, failure);
                Vec::new()
            }
        };
        if state.pending.is_empty() {
            if job.part == Part::Answer {
                state.frame.answers = state
                    .turns
                    .iter()
                    .map(|(key, _, turn)| (key.seat, turn.full.clone()))
                    .collect();
                state.frame.answers.sort_by_key(|(seat, _)| *seat);
                effects.extend(wave(state, Part::Attack));
            } else {
                effects.extend(finish(state, End::Agreed));
            }
        }
        Ok(effects)
    }

    fn driver(time: Duration) -> Driver {
        Driver {
            time,
            step: engine,
            parse: |text, _, _| {
                if text.contains(CUT.trim()) {
                    return Err(Fault("Write it shorter.".into()));
                }
                Ok(Turn {
                    line: text.into(),
                    full: text.into(),
                    ..Turn::default()
                })
            },
            prompt: |job, frame| format!("{:?} {:?}", job.part, frame.answers),
        }
    }

    fn until(mut ready: impl FnMut() -> bool) {
        let end = Instant::now() + WAIT;
        while !ready() {
            assert!(Instant::now() < end);
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn answer(_: Seat, _: &Conversation, _: Instant, _: &AtomicBool) -> Result<String, AskError> {
        Ok("A bounded queue.".into())
    }

    #[test]
    fn nobody_hears_of_an_answer_before_all_are_there() {
        let mut record = start();
        record
            .members
            .push(("elm-account/elm-model".into(), "Elm Model".into()));
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let ask = |seat: Seat, history: &Conversation, _: Instant, _: &AtomicBool| {
            let prompt = history.messages.last().unwrap().text();
            let saved = lock(&card.saved);
            assert_eq!(&saved.last().unwrap().conversations[&seat], history);
            drop(saved);
            if prompt.starts_with("Answer") {
                assert_eq!(prompt, "Answer []");
                if seat == 3 {
                    until(|| {
                        lock(&card.shown)
                            .iter()
                            .filter(|(_, event)| {
                                matches!(
                                    event,
                                    Event::Line {
                                        part: Part::Answer,
                                        ..
                                    }
                                )
                            })
                            .count()
                            == 3
                    });
                }
            } else {
                assert!(prompt.starts_with("Attack"));
                assert_eq!(
                    prompt.matches("a member suggests a bounded queue.").count(),
                    4
                );
                assert!(!prompt.contains("elm-model"));
                assert_eq!(
                    lock(&card.shown)
                        .iter()
                        .filter(|(_, event)| matches!(
                            event,
                            Event::Line {
                                part: Part::Answer,
                                ..
                            }
                        ))
                        .count(),
                    4
                );
            }
            Ok("elm-model suggests a bounded queue.".into())
        };
        driver(WAIT).drive(&mut record, &ask, &card, &stop).unwrap();
        assert_eq!(record.state.phase, Phase::Done(End::Agreed));
        assert!(record.state.dropped.is_empty());
    }

    #[test]
    fn a_slow_member_does_not_hold_up_what_is_shown() {
        let mut record = start();
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let ask = |seat, history: &Conversation, _: Instant, _: &AtomicBool| {
            if seat == 0 && history.messages.len() == 2 {
                until(|| {
                    let shown = lock(&card.shown);
                    let lines = shown
                        .iter()
                        .filter(|(_, event)| matches!(event, Event::Line { .. }));
                    lines.count() == 3
                });
            }
            Ok("A bounded queue.".into())
        };
        driver(WAIT).drive(&mut record, &ask, &card, &stop).unwrap();
        let lines: Vec<_> = record
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Line {
                    seat,
                    part: Part::Answer,
                    ..
                } => Some(*seat),
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines.last(), Some(&0));
    }

    #[test]
    fn a_member_past_its_time_is_out() {
        let mut record = start();
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let original_end = Mutex::new(None);
        let corrected = AtomicBool::new(false);
        let ask = |seat, history: &Conversation, end: Instant, cancel: &AtomicBool| {
            if seat == 0 {
                if !history.pending.unwrap().retry {
                    *lock(&original_end) = Some(end);
                    return Ok(format!("Head{}Tail", "界".repeat(ANSWER_BYTES)));
                }
                corrected.store(true, Ordering::Release);
                assert_eq!(*lock(&original_end), Some(end));
                let clipped = history.messages[2].text();
                assert!(clipped.starts_with("Head") && clipped.ends_with("Tail"));
                assert!(clipped.contains("cut in the middle"));
                assert!(clipped.len() <= ANSWER_BYTES);
                until(|| cancel.load(Ordering::Acquire));
            }
            Ok("A bounded queue.".into())
        };
        driver(Duration::from_millis(200))
            .drive(&mut record, &ask, &card, &stop)
            .unwrap();
        assert_eq!(record.state.dropped, [(0, Failure::Timeout)].into());
        assert!(corrected.load(Ordering::Acquire));
        assert!(record.events.iter().any(|event| matches!(
            event, Event::AnswerClipped { seat: 0, omitted, .. } if *omitted > 0
        )));
        assert!(
            !record
                .events
                .iter()
                .any(|event| matches!(event, Event::Line { seat: 0, .. }))
        );
        assert!(record.events.iter().any(|event| matches!(
            event,
            Event::Line {
                seat: 1,
                part: Part::Attack,
                ..
            }
        )));
    }

    #[test]
    fn after_an_end_at_every_save_it_goes_on_without_asking_twice() {
        let stop = AtomicBool::new(false);
        let baseline = Card::default();
        driver(WAIT)
            .drive(&mut start(), &answer, &baseline, &stop)
            .unwrap();
        for end_at in 1..=lock(&baseline.saved).len() {
            let card = Card {
                end_at: Some(end_at),
                ..Card::default()
            };
            let mut record = start();
            assert!(
                driver(WAIT)
                    .drive(&mut record, &answer, &card, &stop)
                    .is_err()
            );
            let mut restored = lock(&card.saved).last().unwrap().clone();
            let interrupted = restored.clone();
            let resumed = Card::default();
            resumed.save(&restored).unwrap();
            restored.show_from(&resumed, 0);
            let asked = Mutex::new(Vec::new());
            let ask = |seat, history: &Conversation, _: Instant, _: &AtomicBool| {
                let key = history.pending.unwrap();
                lock(&asked).push(key);
                assert!(
                    !interrupted
                        .state
                        .turns
                        .iter()
                        .any(|(answered, _, _)| key == *answered)
                );
                if let Some(previous) = interrupted.conversations.get(&seat) {
                    assert!(history.messages.starts_with(&previous.messages));
                    assert_eq!(history.id, previous.id);
                    if previous.pending == Some(key) {
                        assert_eq!(history, previous);
                    }
                }
                Ok("A bounded queue.".into())
            };
            driver(WAIT)
                .drive(&mut restored, &ask, &resumed, &stop)
                .unwrap();
            assert!(restored.events.starts_with(&interrupted.events));
            assert_eq!(restored.state.phase, Phase::Done(End::Agreed));
            assert_eq!(restored.state.turns.len(), 8);
            let asked = lock(&asked);
            assert_eq!(asked.len() + interrupted.state.turns.len(), 8);
            assert_eq!(
                asked
                    .iter()
                    .copied()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                asked.len()
            );
            let shown = lock(&resumed.shown);
            assert_eq!(shown.len(), restored.events.len());
        }
    }

    fn all_calls_are_cancelled(by_money: bool) {
        let mut record = start();
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let started = Mutex::new(Vec::new());
        let ended = Mutex::new(Vec::new());
        let everyone = || lock(&started).len() == SEATS.len();
        let ask = |seat, _: &Conversation, _: Instant, cancel: &AtomicBool| {
            lock(&started).push(seat);
            if by_money && seat == 0 {
                until(everyone);
                return Err(AskError::Money);
            }
            until(|| cancel.load(Ordering::Acquire));
            lock(&ended).push(seat);
            Err(Failure::Interrupted.into())
        };
        thread::scope(|scope| {
            if !by_money {
                scope.spawn(|| {
                    until(everyone);
                    stop.store(true, Ordering::Release);
                });
            }
            driver(WAIT).drive(&mut record, &ask, &card, &stop).unwrap();
        });
        let reason = if by_money { End::Money } else { End::Stopped };
        assert_eq!(record.state.phase, Phase::Done(reason));
        assert!(record.state.turns.is_empty());
        assert_eq!(lock(&ended).len(), SEATS.len() - usize::from(by_money));
    }

    #[test]
    fn stop_ends_all_calls_at_once() {
        all_calls_are_cancelled(false);
    }

    #[test]
    fn a_stop_keeps_the_answers_that_had_arrived() {
        /// Counts the thread of a call that is gone: then its answer lies there.
        struct Gone(Arc<AtomicUsize>);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }
        thread_local!(static CALL: Cell<Option<Gone>> = const { Cell::new(None) });
        struct StopAtFirstTurn<'a>(&'a Card, &'a AtomicBool, &'a AtomicUsize);
        impl Host for StopAtFirstTurn<'_> {
            fn save(&self, record: &Record) -> io::Result<()> {
                self.0.save(record)?;
                if record.state.turns.len() == 1 {
                    // The person presses Stop while this answer is saved and the other one waits.
                    until(|| self.2.load(Ordering::Acquire) == 2);
                    self.1.store(true, Ordering::Release);
                }
                Ok(())
            }
            fn show(&self, number: u64, event: &Event) {
                self.0.show(number, event);
            }
        }
        let mut record = start();
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let gone = Arc::new(AtomicUsize::new(0));
        let ask = |seat: Seat, _: &Conversation, _: Instant, cancel: &AtomicBool| {
            if seat >= 2 {
                CALL.set(Some(Gone(Arc::clone(&gone))));
                return Ok(
                    "A bounded queue absorbs bursts.\n!point Keep a small bounded queue.".into(),
                );
            }
            until(|| cancel.load(Ordering::Acquire));
            Err(Failure::Interrupted.into())
        };
        driver(WAIT)
            .drive(
                &mut record,
                &ask,
                &StopAtFirstTurn(&card, &stop, &gone),
                &stop,
            )
            .unwrap();
        assert_eq!(record.state.phase, Phase::Done(End::Stopped));
        // Both answers had arrived when the person stopped; both are kept, as with the money gate.
        assert_eq!(record.state.turns.len(), 2, "{:?}", record.state.dropped);
    }

    /// Stop is pressed while the first answer of a round is saved. Then another answer and the
    /// safety stop of member 2 lie there together. `late`: that one was out because of the time.
    fn stopped_beside_a_safety_stop(late: bool) -> (Record, usize) {
        struct Gone(Arc<AtomicUsize>);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }
        thread_local!(static CALL: Cell<Option<Gone>> = const { Cell::new(None) });
        struct Press<'a> {
            card: Card,
            at: usize,
            pressed: &'a AtomicBool,
            stop: &'a AtomicBool,
            gone: &'a AtomicUsize,
            wait: usize,
        }
        impl Host for Press<'_> {
            fn save(&self, record: &Record) -> io::Result<()> {
                self.card.save(record)?;
                if record.state.turns.len() == self.at && !self.pressed.load(Ordering::Acquire) {
                    self.pressed.store(true, Ordering::Release);
                    until(|| self.gone.load(Ordering::Acquire) == self.wait);
                    self.stop.store(true, Ordering::Release);
                }
                Ok(())
            }
            fn show(&self, number: u64, event: &Event) {
                self.card.show(number, event);
            }
        }
        let (pressed, stop) = (AtomicBool::new(false), AtomicBool::new(false));
        let gone = Arc::new(AtomicUsize::new(0));
        let asked = AtomicUsize::new(0);
        let host = Press {
            card: Card::default(),
            at: if late { 4 } else { 1 },
            pressed: &pressed,
            stop: &stop,
            gone: &gone,
            wait: if late { 4 } else { 3 },
        };
        let ask = |seat: Seat, history: &Conversation, _: Instant, cancel: &AtomicBool| {
            asked.fetch_add(1, Ordering::AcqRel);
            if seat == 2 {
                // The others were asked, and their answers are there.
                let (asks, answers) = if late { (7, 3) } else { (4, 2) };
                until(|| {
                    pressed.load(Ordering::Acquire)
                        && asked.load(Ordering::Acquire) == asks
                        && gone.load(Ordering::Acquire) == answers
                });
                CALL.set(Some(Gone(Arc::clone(&gone))));
                return Err(AskError::Stopped(Failure::Filtered, None, String::new()));
            }
            if seat == 3 && !late {
                until(|| cancel.load(Ordering::Acquire));
                return Err(Failure::Interrupted.into());
            }
            if !late || history.pending.unwrap().wave > 1 {
                CALL.set(Some(Gone(Arc::clone(&gone))));
            }
            Ok("A bounded queue absorbs bursts.".into())
        };
        let mut driver = driver(if late { WAIT / 6 } else { WAIT });
        driver.step = |state, input| match input {
            Input::Safety(..) if matches!(state.phase, Phase::Done(_)) => {
                Err(Fault("ended".into()))
            }
            Input::Safety(..) => {
                state.phase = Phase::Done(End::Safety);
                Ok(vec![Effect::Cancel, Effect::End(End::Safety)])
            }
            input => engine(state, input),
        };
        let mut record = start();
        driver.drive(&mut record, &ask, &host, &stop).unwrap();
        assert_eq!(lock(&host.card.saved).last(), Some(&record));
        (record, asked.into_inner())
    }

    #[test]
    fn a_stop_keeps_the_answer_that_lies_beside_a_safety_stop() {
        let (record, asked) = stopped_beside_a_safety_stop(false);
        assert_eq!(record.state.phase, Phase::Done(End::Safety));
        assert_eq!(record.state.turns.len(), 2);
        assert_eq!(asked, SEATS.len(), "nobody is asked again");
    }

    #[test]
    fn a_last_answer_does_not_hide_a_safety_stop_that_lies_beside_it() {
        let (record, asked) = stopped_beside_a_safety_stop(true);
        assert_eq!(record.state.phase, Phase::Done(End::Safety));
        assert_eq!(
            record.state.turns.len(),
            5,
            "all but the one that would end it"
        );
        assert_eq!(asked, 7);
    }

    #[test]
    fn money_used_up_ends_all_calls_at_once() {
        all_calls_are_cancelled(true);
    }

    #[test]
    fn money_keeps_an_answer_completed_as_calls_are_cancelled() {
        let mut record = start();
        let card = Card::default();
        let stop = AtomicBool::new(false);
        let started = Mutex::new(Vec::new());
        let ask = |seat, _: &Conversation, _: Instant, cancel: &AtomicBool| {
            lock(&started).push(seat);
            if seat == 0 {
                until(|| lock(&started).len() == SEATS.len());
                return Err(AskError::Money);
            }
            until(|| cancel.load(Ordering::Acquire));
            if seat == 1 {
                Ok("A completed answer.".into())
            } else {
                Err(Failure::Interrupted.into())
            }
        };
        driver(WAIT).drive(&mut record, &ask, &card, &stop).unwrap();
        assert_eq!(record.state.phase, Phase::Done(End::Money));
        assert!(
            record
                .state
                .turns
                .iter()
                .any(|(key, _, turn)| key.seat == 1 && turn.full == "A completed answer.")
        );
        assert!(
            lock(&card.saved)
                .last()
                .unwrap()
                .state
                .turns
                .iter()
                .any(|(key, _, _)| key.seat == 1)
        );
    }

    #[test]
    fn a_decision_keeps_its_words_but_a_member_sees_the_seat() {
        use crate::council::types::{Gate, Issue, Status, Target, Text};
        let mut record = start();
        record.members = vec![
            ("account/model-name".into(), "Model Name".into()),
            ("account/other-model".into(), "Other Model".into()),
        ];
        record.first_message = Some("Evidence".into());
        record.state.phase = Phase::Person(Gate::BeforeDraft);
        record.state.pending.clear();
        record.state.issues.insert(
            2,
            Issue {
                no: 2,
                by: 1,
                against: Text {
                    target: Target::Point(0, 1),
                    rev: 1,
                    words: "Queue".into(),
                },
                why: "Overflow".into(),
                status: Status::Open,
                accepted: None,
                trail: Vec::new(),
            },
        );
        let words = "I agree with MODEL-NAME and other-model via account.";
        let gate = record.state.wave;
        let card = Card::default();
        card.save(&record).unwrap();
        record.show_from(&card, 0);
        decide(
            &mut record,
            &card,
            gate,
            Choice::Decide([(2, words.into())].into()),
        )
        .unwrap();
        assert!(record.events.iter().any(|event| matches!(event,
            Event::Decision { choice: Choice::Decide(rulings), .. } if rulings[&2] == words)));
        let prompt = record.conversations[&0].messages.last().unwrap().text();
        assert!(
            prompt.contains("I agree with A and B via a member."),
            "{prompt}"
        );
        assert!(!prompt.to_ascii_lowercase().contains("model-name"));
        let names = Names::new(&[
            ("first/Ä".into(), "Ä".into()),
            ("second/ä".into(), "ä".into()),
        ]);
        assert_eq!(names.mask_seats("ä"), "a member");
    }

    #[test]
    fn the_first_message_is_the_same_for_all() {
        let mut record = start();
        record.question = format!("First{}Last", "界".repeat(QUESTION_BYTES));
        record.files = vec![(
            "example.rs".into(),
            format!("Head{}Tail", "x".repeat(FILE_BYTES)),
        )];
        let card = Card::default();
        let stop = AtomicBool::new(false);
        driver(WAIT)
            .drive(&mut record, &answer, &card, &stop)
            .unwrap();
        let message = record.conversations[&0].messages[0].text();
        assert!(
            record
                .conversations
                .values()
                .all(|h| h.messages[0].text() == message)
        );
        assert!(message.contains("First") && message.contains("Last"));
        assert!(message.contains("Head") && message.contains("Tail"));
        assert!(message.contains("cut in the middle"));
        assert!(record.question.len() <= QUESTION_BYTES);
        assert!(record.files[0].1.len() <= FILE_BYTES);
        assert!(record.events.iter().any(
            |event| matches!(event, Event::Limits { question, files, .. }
            if *question > 0 && files.len() == 1)
        ));
    }
}
