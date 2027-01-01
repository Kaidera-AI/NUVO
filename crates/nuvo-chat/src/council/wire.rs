// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A council as a session of its own on the pipe to the app.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::File,
    io::{self, ErrorKind, Read},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use rustix::fs::{Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    chatgpt::ChatGpt,
    client::{Allowance, Client, lock},
    compaction,
    config::Config,
    disk, fault, files, lanes,
    model::unique,
    options::{Accounts, Redactions, Selection},
    sandbox::OrderSecrets,
    store::Store,
};

use super::{
    engine,
    member::{Ask, Models},
    run::{self, Host, Record},
    text,
    types::{
        Choice, Effect, End, Event, Failure, Input, No, Phase, Rules, Seat, Status, Target, letter,
    },
};

const META: &str = "kaidera/council";
const VERSION: u32 = 1;
const QUESTION_BYTES: usize = 20_000;
const FILES_BYTES: usize = 60_000;
pub(super) const WINDOW: usize = compaction::UNNAMED;
const TITLE_CHARS: usize = 80;
const SIDECAR: &str = "council";
const ID_PREFIX: &str = "council-";
const NO_COUNCIL: &str = "NUVO has no saved council with that ID.";
const PRIVATE: &str = "Remove the private information before opening this council.";

pub(crate) fn initialize(client: &Client, mut result: Value) -> Value {
    if client.shows_council() {
        let rules = Rules::default();
        let capabilities = &mut result["agentCapabilities"];
        capabilities["_meta"][META] = json!({
            "version": VERSION, "leastMembers": rules.least_to_start,
            "leastToGoOn": rules.least_to_go_on, "rounds": rules.rounds,
            "moreRounds": rules.more_rounds, "questionBytes": QUESTION_BYTES, "filesBytes": FILES_BYTES,
        });
        capabilities["sessionCapabilities"]["list"] = json!({});
    }
    result
}

#[derive(Deserialize)]
struct Start {
    question: String,
    files: Vec<String>,
    members: Vec<Member>,
}

#[derive(Deserialize)]
struct Member {
    model: String,
    maker: String,
}

#[derive(Deserialize, Serialize)]
struct Saved<R = Record> {
    cwd: PathBuf,
    record: R,
}

impl<R: Serialize> Saved<R> {
    fn value(&self) -> Result<Value, String> {
        serde_json::to_value(self)
            .map_err(|_| "NUVO could not prepare this council for saving.".into())
    }
}

fn start(config: &Config, params: &Value) -> Result<Saved, String> {
    let spec = &params["_meta"][META];
    if spec["version"].as_u64() != Some(u64::from(VERSION)) {
        return Err(format!("Use council version {VERSION}."));
    }
    if params
        .get("mcpServers")
        .is_some_and(|servers| servers.as_array().is_none_or(|servers| !servers.is_empty()))
    {
        return Err("Open a council with an empty MCP server list.".into());
    }
    let start = Start::deserialize(spec)
        .map_err(|_| "Give the council a question, a file list and a member list.")?;
    if start.question.trim().is_empty() {
        return Err("Write a question for the council.".into());
    }
    let rules = Rules::default();
    if start.members.len() < rules.least_to_start {
        return Err(format!(
            "Choose at least {} different models for the council.",
            rules.least_to_start
        ));
    }
    if Seat::try_from(start.members.len() - 1).is_err() {
        return Err("Choose fewer council members.".into());
    }
    let mut makers = HashMap::new();
    let mut seats = Vec::new();
    for member in &start.members {
        // "Mistral AI" and "mistral  ai" are one maker.
        let words: Vec<_> = member.maker.split_whitespace().collect();
        let maker = words.join(" ").to_lowercase();
        if maker.is_empty() {
            return Err("Give each council member one maker name.".into());
        }
        let next = makers.len() as Seat;
        seats.push(*makers.entry(maker).or_insert(next));
    }
    if makers.len() < 2 {
        return Err("Choose models from at least two makers.".into());
    }

    let question_bytes = start.question.len();
    let question = config.accounts.redact(start.question);
    if question.len().max(question_bytes) > QUESTION_BYTES {
        return Err(format!(
            "Keep the council question within {QUESTION_BYTES} bytes."
        ));
    }
    let members = members(&config.accounts, &start.members)?;
    let cwd = project(params)?;
    let files = selected_files(
        &config.accounts,
        &files::real(&config.home.join("chats")),
        &cwd,
        start.files,
    )?;
    let (state, effects) =
        engine::begin(rules, seats).map_err(|_| "Choose a valid group of council members.")?;
    let record = Record::new(question, files, members, state, effects);
    let saved = Saved { cwd, record };
    if !config
        .accounts
        .read()
        .redactions()
        .scrub_value(&mut saved.value()?)
    {
        return Err(PRIVATE.into());
    }
    Ok(saved)
}

fn members(accounts: &Accounts, members: &[Member]) -> Result<Vec<(String, String)>, String> {
    let registry = accounts.read();
    let mut seen = HashSet::new();
    members
        .iter()
        .map(|member| {
            let model = &member.model;
            let known = "Choose council models from the configured model list.";
            if !model
                .split_once('/')
                .is_some_and(|(account, model)| !account.is_empty() && !model.is_empty())
            {
                return Err(known.into());
            }
            let selection = Selection {
                model: model.clone(),
                effort: None,
                auto: None,
            };
            let (provider, headers, _) = registry.resolve(Some(&selection)).map_err(|_| known)?;
            if provider.plan.is_some() {
                if !headers.chatgpt().is_some_and(ChatGpt::ready) {
                    return Err("Sign in to the plan of every council member first.".into());
                }
            } else if headers.values().next().is_none() {
                return Err("Set a key for every council member's account.".into());
            }
            if compaction::window(&provider).is_none_or(|window| window < WINDOW) {
                return Err(format!(
                    "Choose council models with a window of at least {WINDOW} tokens."
                ));
            }
            let path = provider.url.path();
            let path = path
                .strip_suffix(provider.format.endpoint())
                .unwrap_or(path);
            if !seen.insert((
                provider.url.authority().to_owned(),
                path.to_owned(),
                provider.model,
            )) {
                return Err("Choose a different model for each council member.".into());
            }
            let (_, label) = registry.reviewer(None, model).map_err(|_| known)?;
            Ok((model.clone(), registry.redact(label)))
        })
        .collect()
}

fn project(params: &Value) -> Result<PathBuf, String> {
    let path = Path::new(params["cwd"].as_str().unwrap_or_default());
    path.canonicalize()
        .ok()
        .filter(|cwd| path.is_absolute() && cwd.is_dir() && cwd.to_str().is_some())
        .ok_or_else(|| "Choose an existing project folder.".into())
}

/// Only what the person ticked is read, and never a saved chat.
fn selected_files(
    accounts: &Accounts,
    chats: &Path,
    cwd: &Path,
    names: Vec<String>,
) -> Result<Vec<(String, String)>, String> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let unusable = "Choose readable text files inside the project folder.";
    let too_large =
        || format!("Keep the selected council files within {FILES_BYTES} bytes in total.");
    // A copy of a private file has an ordinary name.
    let list = OrderSecrets::of_now(cwd, &|| false)?;
    let root = files::folder(cwd).map_err(|_| unusable)?;
    let mut left = FILES_BYTES;
    names
        .into_iter()
        .map(|name| {
            let path = Path::new(&name);
            if name.is_empty()
                || path.is_absolute()
                || path.components().any(|part| {
                    part == Component::ParentDir || part.as_os_str().eq_ignore_ascii_case(".git")
                })
                || lanes::private_path(path)
            {
                return Err(unusable.into());
            }
            let inside = files::inside(cwd, &cwd.join(path))
                .filter(|inside| {
                    !lanes::private_path(inside) && !cwd.join(inside).starts_with(chats)
                })
                .ok_or(unusable)?;
            let file = files::open_below(&root, &inside, OFlags::RDONLY, Mode::empty())
                .map_err(|_| unusable)?;
            if list.hides_host_path(&cwd.join(&inside)) {
                return Err(unusable.into());
            }
            let mut bytes = Vec::new();
            file.take((left + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| unusable)?;
            if bytes.len() > left {
                return Err(too_large());
            }
            let text = String::from_utf8(bytes).map_err(|_| unusable)?;
            if text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\r' | '\n' | '\t'))
            {
                return Err(unusable.into());
            }
            let bytes = text.len();
            let cleaned = accounts.redact(text);
            left = left
                .checked_sub(bytes.max(cleaned.len()))
                .ok_or_else(too_large)?;
            Ok((name, cleaned))
        })
        .collect()
}

fn append(record: &mut Record, effects: Vec<Effect>) {
    record
        .events
        .extend(effects.into_iter().filter_map(|effect| match effect {
            Effect::Show(event) => Some(event),
            _ => None,
        }));
}

fn save_error(error: io::Error) -> String {
    // Snapshot errors carry their own message. Writes need only their error kind.
    error.get_ref().map_or_else(
        || disk::note("NUVO could not save this council.", &error),
        ToString::to_string,
    )
}

fn commit(host: &dyn Host, record: &Record, before: usize) -> Result<(), String> {
    host.save(record).map_err(save_error)?;
    for (index, event) in record.events.iter().enumerate().skip(before) {
        host.show(index as u64 + 1, event);
    }
    Ok(())
}

fn choice(record: &Record, params: &Value, accounts: &Accounts) -> Result<(u32, Choice), String> {
    let gate = params["gate"]
        .as_u64()
        .and_then(|gate| u32::try_from(gate).ok());
    let (gate, open, more) = record
        .events
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::Question {
                gate: id,
                open,
                more,
                ..
            } if Some(*id) == gate
                && *id == record.state.wave
                && matches!(record.state.phase, Phase::Person(_)) =>
            {
                Some((*id, open, *more))
            }
            _ => None,
        })
        .ok_or("This council question is no longer open.")?;

    match (params.get("decisions"), params.get("more")) {
        (None, Some(Value::Bool(true))) if more && !record.state.extended => {
            Ok((gate, Choice::More))
        }
        (None, Some(Value::Bool(true))) => Err("This council cannot add two more rounds.".into()),
        (Some(decisions), None) => {
            let decisions = decisions
                .as_object()
                .ok_or("Give one decision for every open objection.")?;
            let mut rulings = BTreeMap::<No, _>::new();
            for (key, words) in decisions {
                let no = key
                    .parse::<No>()
                    .ok()
                    .filter(|no| open.contains(no))
                    .ok_or("Decide only the objections that are still open.")?;
                let words = words
                    .as_str()
                    .filter(|words| !words.trim().is_empty())
                    .ok_or("Write a sentence for every open objection.")?;
                if rulings.insert(no, accounts.redact(words.into())).is_some() {
                    return Err("Give each open objection one decision.".into());
                }
            }
            if rulings.len() != open.len() {
                return Err("Give one decision for every open objection.".into());
            }
            Ok((gate, Choice::Decide(rulings)))
        }
        _ => Err("Send either one decision per open objection or ask for two more rounds.".into()),
    }
}

#[derive(Default)]
struct Signal {
    cancel: AtomicBool,
    pause: AtomicBool,
}

impl Signal {
    fn pause(&self) {
        self.pause.store(true, Ordering::Release);
        self.stop();
    }

    fn stop(&self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[derive(Default)]
struct Projection {
    number: u64,
    writer: Option<Seat>,
    against: HashMap<No, Seat>,
}

struct Pipe {
    client: Arc<Client>,
    session: String,
    cwd: PathBuf,
    home: PathBuf,
    store: Store,
    question: String,
    members: Vec<(String, String)>,
    accounts: Accounts,
    redactions: Redactions,
    projection: Mutex<Projection>,
    signal: Signal,
    failed: AtomicBool,
}

impl Pipe {
    /// What the card gets. The document is also saved as a file and read there without the card:
    /// it says what was asked and which model each letter is.
    fn project(&self, number: u64, event: &Event, projection: &mut Projection) -> Value {
        let mut data = project_event(number, event, &self.members, projection);
        if let Event::Document { writer, text, .. } = event {
            data["text"] = json!(text::alone(text, &self.question, &self.members, *writer));
        }
        data
    }

    fn check(&self, mut data: Value) -> Result<Value, String> {
        let old = self.redactions.scrub_value(&mut data);
        let now = self.accounts.read().redactions().scrub_value(&mut data);
        if old && now {
            Ok(data)
        } else {
            Err(PRIVATE.into())
        }
    }

    fn snapshot(&self, record: &Record) -> Result<Value, String> {
        self.check(
            Saved {
                cwd: self.cwd.clone(),
                record,
            }
            .value()?,
        )
    }

    fn replay(&self, events: &[Event], current: &mut Projection) -> Result<Vec<Value>, String> {
        let mut projection = Projection::default();
        let replay = events
            .iter()
            .enumerate()
            .map(|(index, event)| {
                self.check(self.project(index as u64 + 1, event, &mut projection))
            })
            .collect::<Result<_, _>>()?;
        *current = projection;
        Ok(replay)
    }

    fn update(&self, data: Value) {
        self.client.update(
            &self.session,
            json!({
                "sessionUpdate": "session_info_update", "_meta": {META: data},
            }),
        );
    }
}

impl Host for Pipe {
    fn save(&self, record: &Record) -> io::Result<()> {
        let value = self.snapshot(record).map_err(io::Error::other)?;
        self.store
            .remember_record(SIDECAR, &value)
            .map_err(|error| error.kind().into())
    }

    fn show(&self, number: u64, event: &Event) {
        let mut projection = lock(&self.projection);
        if number <= projection.number {
            return;
        }
        let mut data = self.project(number, event, &mut projection);
        self.redactions.scrub_value(&mut data);
        self.accounts.read().redactions().scrub_value(&mut data);
        self.update(data);
    }
}

/// Closing lets the next open continue from the last saved state.
struct Running<'a> {
    pipe: &'a Pipe,
}

impl Host for Running<'_> {
    fn save(&self, record: &Record) -> io::Result<()> {
        self.pipe.save(record)
    }

    fn show(&self, number: u64, event: &Event) {
        if !self.paused() {
            self.pipe.show(number, event);
        }
    }

    fn paused(&self) -> bool {
        self.pipe.signal.pause.load(Ordering::Acquire)
    }
}

fn project_event(
    number: u64,
    event: &Event,
    members: &[(String, String)],
    projection: &mut Projection,
) -> Value {
    let mut data = match event {
        Event::Limits {
            question,
            files,
            answer_bytes,
        } => json!({
            "type": "limits", "question": question, "answer": answer_bytes,
            "files": files.iter().map(|(path, bytes)| json!({"path": path, "bytes": bytes}))
                .collect::<Vec<_>>(),
        }),
        Event::AnswerClipped {
            seat,
            part,
            omitted,
        } => json!({
            "type": "clipped", "member": letter(*seat), "part": part, "omitted": omitted,
        }),
        Event::Round {
            round,
            part,
            writer,
            attacker,
        } => json!({
            "type": "round", "round": round, "part": part, "writer": letter(*writer),
            "attacker": attacker.map(letter),
        }),
        Event::Member {
            seat,
            state,
            part,
            reason,
            message,
        } => {
            let (model, name) = members
                .get(usize::from(*seat))
                .map_or(("", ""), |(model, name)| (model.as_str(), name.as_str()));
            let mut data = json!({
                "type": "member", "member": letter(*seat), "model": model, "name": name,
                "state": state, "part": part,
            });
            if let Some(reason) = reason {
                data["reason"] = json!(shown_reason(*reason));
            }
            if let Some(message) = message {
                data["message"] = json!(message);
            }
            data
        }
        Event::Line {
            round,
            seat,
            part,
            line,
            full,
        } => json!({
            "type": "line", "round": round, "member": letter(*seat), "part": part,
            "line": line, "full": full,
        }),
        Event::Objection { issue } => {
            let id = super::text::target(issue.against.target);
            let by = match issue.against.target {
                Target::Point(seat, _) => Some(letter(seat)),
                Target::Sentence(_) => projection
                    .writer
                    .map(|writer| letter(*projection.against.entry(issue.no).or_insert(writer))),
                Target::WholeAnswer => None,
            };
            let (state, end) = match &issue.status {
                Status::Open => ("open", None),
                Status::Referred => ("referred", None),
                Status::Closed(why) => ("closed", Some(why)),
                Status::Ruled(why) => ("ruled", Some(why)),
            };
            let trail: Vec<_> = issue.trail.iter().map(|entry| json!({
                "round": entry.round, "who": letter(entry.who), "verb": entry.verb, "why": entry.why,
                "words": entry.proposed.as_ref().map(|text| &text.words),
            })).collect();
            json!({
                "type": "objection", "no": issue.no, "by": letter(issue.by),
                "against": {"id": id, "words": issue.against.words, "by": by},
                "why": issue.why, "state": state, "end": end, "trail": trail,
            })
        }
        Event::Question {
            gate,
            stage,
            open,
            more,
        } => json!({
            "type": "question", "gate": gate, "stage": stage, "open": open, "more": more,
        }),
        Event::Decision { gate, choice } => json!({
            "type": "decision", "gate": gate,
            "choice": if matches!(choice, Choice::More) { "more" } else { "decide" },
        }),
        Event::Document {
            rev,
            writer,
            status,
            text,
        } => {
            projection.writer = Some(*writer);
            json!({
                "type": "document", "rev": rev, "writer": letter(*writer), "status": status,
                "text": text,
            })
        }
        Event::End {
            reason,
            outstanding,
            dropped,
            signed,
            safety,
        } => {
            let letters = |seats: &[Seat]| seats.iter().copied().map(letter).collect::<Vec<_>>();
            let mut data = json!({
                "type": "end", "reason": reason, "outstanding": outstanding,
                "dropped": letters(dropped), "signed": letters(signed),
            });
            let message = match reason {
                End::Money => Some("The money for this council is used up."),
                End::Stopped => Some("The council stopped and you can reopen its record."),
                _ => None,
            };
            if let Some(message) = message {
                data["message"] = json!(message);
            }
            if let Some((safety, message)) = safety {
                data["member"] = json!(letter(safety.seat));
                data["part"] = json!(safety.part);
                data["round"] = json!(safety.round);
                data["why"] = json!(shown_reason(safety.why));
                data["message"] = json!(message);
            }
            data
        }
    };
    projection.number = number;
    data["number"] = json!(number);
    data
}

/// Two of the reasons are for NUVO only. The sentence for the person tells them apart.
fn shown_reason(reason: Failure) -> Failure {
    match reason {
        Failure::Interrupted => Failure::Transport,
        Failure::Unexplained => Failure::Filtered,
        reason => reason,
    }
}

type Drive = fn(&mut Record, &Running<'_>) -> Result<(), String>;

fn drive(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
    let pipe = host.pipe;
    let cancel = &pipe.signal.cancel;
    let allowance = Allowance {
        client: &pipe.client,
        session: &pipe.session,
        cancel,
    };
    let members = models(&pipe.accounts, record, allowance)?;
    run::drive(record, members.as_ref(), host, cancel)
}

/// Keep the original seats and select a model for each member still taking part.
fn models<'a>(
    accounts: &'a Accounts,
    record: &Record,
    allowance: Allowance<'a>,
) -> Result<Box<dyn Ask + 'a>, String> {
    let registry = accounts.read();
    let selections = record
        .members
        .iter()
        .enumerate()
        .map(|(seat, (model, _))| {
            if record.state.dropped.contains_key(&(seat as Seat)) {
                Ok(None)
            } else {
                registry.select(None, "model", model).map(Some)
            }
        })
        .collect::<Result<_, _>>()
        .map_err(|_| "Restore the missing council model in settings, then reopen the council.")?;
    Ok(Box::new(Models {
        accounts,
        client: allowance.client,
        session: allowance.session,
        stop: allowance.cancel,
        selections,
    }))
}

struct Open {
    pipe: Arc<Pipe>,
    thread: Option<JoinHandle<()>>,
    _held: File,
}

impl Open {
    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn launch(&mut self, mut record: Record, driver: Drive) {
        if self.pipe.signal.cancel.load(Ordering::Acquire)
            || !matches!(record.state.phase, Phase::Wave(_))
        {
            return;
        }
        let pipe = Arc::clone(&self.pipe);
        pipe.failed.store(false, Ordering::Release);
        self.thread = Some(thread::spawn(move || {
            if pipe.signal.cancel.load(Ordering::Acquire) {
                return;
            }
            let _faults = fault::Turn {
                client: &pipe.client,
                session: &pipe.session,
                home: &pipe.home,
            };
            let host = Running { pipe: &pipe };
            let result = catch_unwind(AssertUnwindSafe(|| driver(&mut record, &host)))
                .unwrap_or_else(|_| {
                    Err(
                        "NUVO stopped the council unexpectedly, so reopen the council to continue."
                            .into(),
                    )
                });
            if let Err(why) = result {
                let _projection = lock(&pipe.projection);
                pipe.failed.store(true, Ordering::Release);
                pipe.client.notice(
                    &pipe.session,
                    &pipe.accounts.redact(pipe.redactions.redact(why)),
                );
            }
        }));
    }
}

struct Opening {
    open: Open,
    record: Record,
    replay: Vec<Value>,
}

impl Opening {
    fn prepare(
        config: &Config,
        client: &Arc<Client>,
        session: &str,
        fresh: Option<Saved>,
    ) -> Result<Self, String> {
        let store = Store::open(&config.home, session)?;
        let held = store.hold()?;
        let create = fresh.is_some();
        let Saved { cwd, mut record } = fresh
            .or_else(|| store.remembered(SIDECAR))
            .ok_or(NO_COUNCIL)?;
        if record.version != VERSION {
            return Err("NUVO cannot open this version of the saved council.".into());
        }
        if record.state.dropped_in.len() < record.state.dropped.len() {
            // Older saved councils recorded when a member left only in the card history.
            let mut round = 1;
            for event in &record.events {
                match event {
                    Event::Round { round: current, .. } => round = *current,
                    Event::Member { seat, state, .. } if state == "dropped" => {
                        record.state.dropped_in.entry(*seat).or_insert(round);
                    }
                    _ => {}
                }
            }
        }
        let pipe = Arc::new(Pipe {
            client: Arc::clone(client),
            session: session.into(),
            cwd,
            home: config.home.clone(),
            store,
            question: record.question.clone(),
            members: record.members.clone(),
            accounts: config.accounts.clone(),
            redactions: config.accounts.read().redactions(),
            projection: Mutex::default(),
            signal: Signal::default(),
            failed: AtomicBool::new(false),
        });
        let replay = pipe.replay(&record.events, &mut lock(&pipe.projection))?;
        if create {
            pipe.save(&record).map_err(save_error)?;
        } else {
            pipe.snapshot(&record)?;
        }
        let open = Open {
            pipe,
            thread: None,
            _held: held,
        };
        Ok(Self {
            open,
            record,
            replay,
        })
    }
}

pub(crate) struct Sessions {
    open: Mutex<HashMap<String, Open>>,
    pending: Mutex<HashMap<String, VecDeque<(Value, bool)>>>,
    closed: AtomicBool,
    driver: Drive,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            open: Mutex::default(),
            pending: Mutex::default(),
            closed: AtomicBool::new(false),
            driver: drive,
        }
    }
}

impl Sessions {
    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        for open in lock(&self.open).values() {
            open.pipe.signal.pause();
        }
    }

    pub(crate) fn cancel(&self, params: &Value) {
        if let Some(session) = params["sessionId"].as_str()
            && let Some(open) = lock(&self.open).get(session)
        {
            open.pipe.signal.stop();
        }
    }

    pub(crate) fn join(&self) {
        let open = std::mem::take(&mut *lock(&self.open));
        for mut open in open.into_values() {
            open.join();
        }
    }

    fn close(&self, session: &str) {
        let open = lock(&self.open).remove(session);
        if let Some(mut open) = open {
            open.pipe.signal.pause();
            open.join();
        }
    }

    fn reply_open(
        &self,
        client: &Client,
        id: &Value,
        fresh: bool,
        result: Result<Opening, String>,
    ) {
        let Opening {
            mut open,
            record,
            replay,
        } = match result {
            Ok(opening) => opening,
            Err(why) => return client.reply(id, Err(why)),
        };
        if fresh {
            client.reply(id, Ok(json!({"sessionId": open.pipe.session})));
        }
        for data in replay {
            open.pipe.update(data);
        }
        if !fresh {
            client.reply(id, Ok(json!({"configOptions": []})));
        }
        let mut sessions = lock(&self.open);
        if !self.closed.load(Ordering::Acquire) {
            open.launch(record, self.driver);
        }
        sessions.insert(open.pipe.session.clone(), open);
    }

    // Include saved events still waiting to be sent. The worker skips those after the reply.
    fn replay_open(&self, pipe: &Pipe, id: &Value) -> Result<(), String> {
        let mut projection = lock(&pipe.projection);
        let saved = load(&pipe.store)?;
        pipe.snapshot(&saved.record)?;
        for data in pipe.replay(&saved.record.events, &mut projection)? {
            pipe.update(data);
        }
        pipe.client.reply(id, Ok(json!({"configOptions": []})));
        let retry = pipe.failed.load(Ordering::Acquire);
        drop(projection);
        if retry
            && let Some(open) = lock(&self.open).get_mut(&pipe.session)
            && !self.closed.load(Ordering::Acquire)
        {
            open.join();
            open.launch(saved.record, self.driver);
        }
        Ok(())
    }

    pub(crate) fn dispatch<'scope>(
        &'scope self,
        config: &'scope Config,
        client: &'scope Arc<Client>,
        scope: &'scope thread::Scope<'scope, '_>,
        rpc: &Value,
    ) -> bool {
        let params = &rpc["params"];
        let session = params["sessionId"].as_str().unwrap_or_default();
        let council = session.starts_with(ID_PREFIX);
        let capable = client.shows_council();
        let id = rpc.get("id");
        let method = rpc["method"].as_str().unwrap_or_default();
        let decision = method == "_kaidera/council/decide" && capable && id.is_some();
        let ordered = decision
            || council
                && match method {
                    "session/cancel" => true,
                    "session/close" | "session/load" | "session/resume" => id.is_some(),
                    "session/delete" => capable && id.is_some(),
                    _ => false,
                };
        let running = || {
            lock(&self.open)
                .get(session)
                .and_then(|open| open.thread.as_ref())
                .is_some_and(|thread| !thread.is_finished())
        };
        let waits = lock(&self.pending).contains_key(session);
        let mut checked = None;
        if let Some(id) = id.filter(|_| decision && (waits || running())) {
            match self.check_decision(session, params) {
                Ok(pipe) => checked = Some((id, pipe)),
                Err(why) => {
                    client.reply(id, Err(why));
                    return true;
                }
            }
        }
        if ordered && let Some(queue) = lock(&self.pending).get_mut(session) {
            queue.push_back((rpc.clone(), capable));
            return true;
        }
        let Some((id, pipe)) = checked else {
            return self.handle(config, client, rpc, capable);
        };

        // Keep requests for this council in order while its last wave winds down.
        lock(&self.pending).insert(session.into(), VecDeque::new());
        let (id, params) = (id.clone(), params.clone());
        scope.spawn(move || {
            client.reply(&id, self.finish_decision(&pipe, &params));
            loop {
                let (rpc, capable) = {
                    let mut pending = lock(&self.pending);
                    let queue = pending.get_mut(&pipe.session).unwrap();
                    let Some(next) = queue.pop_front() else {
                        pending.remove(&pipe.session);
                        break;
                    };
                    next
                };
                self.handle(config, client, &rpc, capable);
            }
        });
        true
    }

    fn handle(&self, config: &Config, client: &Arc<Client>, rpc: &Value, capable: bool) -> bool {
        let params = &rpc["params"];
        let session = params["sessionId"].as_str().unwrap_or_default();
        let council = session.starts_with(ID_PREFIX);
        let method = rpc["method"].as_str().unwrap_or_default();
        let Some(id) = rpc.get("id") else {
            if council && method == "session/cancel" {
                let _ = self.stop(session);
                return true;
            }
            return false;
        };
        let result = match method {
            "session/new" if params["_meta"].get(META).is_some() => {
                let prepared = if capable {
                    start(config, params).and_then(|saved| {
                        let session = format!("{ID_PREFIX}{}", unique());
                        Opening::prepare(config, client, &session, Some(saved))
                    })
                } else {
                    Err("Enable council support before opening a council.".into())
                };
                self.reply_open(client, id, true, prepared);
                return true;
            }
            "session/load" | "session/resume" if council => {
                let pipe = lock(&self.open)
                    .get(session)
                    .map(|open| Arc::clone(&open.pipe));
                if !capable {
                    client.reply(
                        id,
                        Err("Enable council support before opening a council.".into()),
                    );
                } else if let Some(pipe) = pipe {
                    if let Err(why) = self.replay_open(&pipe, id) {
                        client.reply(id, Err(why));
                    }
                } else {
                    self.reply_open(
                        client,
                        id,
                        false,
                        Opening::prepare(config, client, session, None),
                    );
                }
                return true;
            }
            "session/list" if capable => list(config, params),
            "session/close" if council => {
                self.close(session);
                Ok(json!({}))
            }
            "session/delete" if council && capable => self.delete(config, session),
            "session/cancel" if council => self.stop(session),
            "_kaidera/council/decide" if capable => self.decide(session, params),
            "session/prompt"
            | "session/set_mode"
            | "session/set_config_option"
            | "_session/steering"
                if council =>
            {
                Err("Use the council controls for this session.".into())
            }
            _ => return false,
        };
        client.reply(id, result);
        true
    }

    fn stop(&self, session: &str) -> Result<Value, String> {
        let open = lock(&self.open).remove(session);
        let Some(mut open) = open else {
            return Err("NUVO has no open council with that ID.".into());
        };
        open.pipe.signal.stop();
        open.join();
        let result = load(&open.pipe.store).and_then(|mut saved| {
            if !matches!(saved.record.state.phase, Phase::Done(_)) {
                let before = saved.record.events.len();
                let effects = engine::step(&mut saved.record.state, Input::Stop)
                    .map_err(|_| "NUVO could not stop this council.")?;
                append(&mut saved.record, effects);
                commit(open.pipe.as_ref(), &saved.record, before)?;
            }
            Ok(json!({}))
        });
        lock(&self.open).insert(session.into(), open);
        result
    }

    fn decide(&self, session: &str, params: &Value) -> Result<Value, String> {
        let pipe = self.check_decision(session, params)?;
        self.finish_decision(&pipe, params)
    }

    fn check_decision(&self, session: &str, params: &Value) -> Result<Arc<Pipe>, String> {
        let pipe = lock(&self.open)
            .get(session)
            .map(|open| Arc::clone(&open.pipe))
            .ok_or("Open this council before deciding its objections.")?;
        choice(&load(&pipe.store)?.record, params, &pipe.accounts)?;
        Ok(pipe)
    }

    fn finish_decision(&self, pipe: &Pipe, params: &Value) -> Result<Value, String> {
        // Keep the council in the map so Stop can reach it while the previous wave winds down.
        let thread = lock(&self.open)
            .get_mut(&pipe.session)
            .and_then(|open| open.thread.take());
        if let Some(thread) = thread {
            let _ = thread.join();
        }
        let mut saved = load(&pipe.store)?;
        let (gate, choice) = choice(&saved.record, params, &pipe.accounts)?;
        if pipe.signal.cancel.load(Ordering::Acquire) {
            return Err("This council is stopping.".into());
        }
        run::decide(&mut saved.record, pipe, gate, choice)
            .map_err(|error| disk::note("NUVO could not record this council decision.", &error))?;
        if let Some(open) = lock(&self.open).get_mut(&pipe.session)
            && !self.closed.load(Ordering::Acquire)
        {
            open.launch(saved.record, self.driver);
        }
        Ok(json!({}))
    }

    fn delete(&self, config: &Config, session: &str) -> Result<Value, String> {
        self.close(session);
        let store = Store::open(&config.home, session)?;
        let _held = store.hold()?;
        store.forget(SIDECAR).map_err(|error| match error.kind() {
            ErrorKind::NotFound => NO_COUNCIL.into(),
            _ => disk::note("NUVO could not delete this council.", &error),
        })?;
        Ok(json!({}))
    }
}

fn load(store: &Store) -> Result<Saved, String> {
    store.remembered(SIDECAR).ok_or_else(|| NO_COUNCIL.into())
}

fn list(config: &Config, params: &Value) -> Result<Value, String> {
    let cwd = params["cwd"]
        .as_str()
        .map(|cwd| Path::new(cwd).canonicalize());
    let mut sessions = Vec::new();
    for id in
        Store::sidecars(&config.home, SIDECAR).map_err(|_| "NUVO could not list its councils.")?
    {
        if !id.starts_with(ID_PREFIX) {
            continue;
        }
        let store = Store::open(&config.home, &id)?;
        let Some(saved) = store.remembered::<Saved>(SIDECAR) else {
            continue;
        };
        if cwd
            .as_ref()
            .is_some_and(|cwd| !cwd.as_ref().is_ok_and(|cwd| *cwd == saved.cwd))
        {
            continue;
        }
        let title: String = config
            .accounts
            .redact(saved.record.question)
            .trim()
            .chars()
            .take(TITLE_CHARS)
            .collect();
        let mut data = json!({"sessionId": id, "cwd": saved.cwd, "title": title});
        if config.accounts.read().redactions().scrub_value(&mut data) {
            sessions.push(data);
        }
    }
    Ok(json!({"sessions": sessions}))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Write,
        os::unix::fs::symlink,
        sync::mpsc::{self, Receiver, Sender},
        time::{Duration, Instant},
    };

    use crate::{
        model::{Gate as _, Usage},
        server,
        store::Item,
    };

    use super::{
        super::member::{AskError, Conversation},
        super::types::{Gate, Issue, Move, Part, Text, Verb},
        *,
    };

    const WORDS: &str = "Which queue should we use?";
    const GATE: u32 = 7;

    struct Output(Vec<u8>, Sender<String>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let _ = self
                .1
                .send(String::from_utf8(std::mem::take(&mut self.0)).unwrap());
            Ok(())
        }
    }

    struct Fixture {
        _folder: tempfile::TempDir,
        config: Config,
        project: PathBuf,
        sessions: Sessions,
        client: Arc<Client>,
        received: Receiver<String>,
    }

    impl Fixture {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let project = folder.path().join("project");
            fs::create_dir(&project).unwrap();
            let config = Config {
                home: folder.path().join("state"),
                accounts: Accounts::for_host(),
                emx_file: None,
                cortex: None,
            };
            let catalog = |model, window| {
                json!({
                    "id": model, "label": model, "format": "openai-responses", "contextWindow": window,
                })
            };
            config.accounts.read().set(&json!({
                "providerId": "test", "label": "Fixture", "baseUrl": "https://example.invalid/v1",
                "headers": {"fixture-header": "configured"},
                "models": [
                    catalog("one", Some(WINDOW)), catalog("two", Some(WINDOW)),
                    catalog("three", Some(WINDOW)), catalog("four", Some(WINDOW)),
                    catalog("small", Some(WINDOW - 1)), catalog("unsized", None),
                ],
            })).unwrap();
            config.accounts.read().set(&json!({
                "providerId": "own", "label": "Fixture", "baseUrl": "http://127.0.0.1:9/v1",
                "headers": {"fixture-header": "configured"}, "models": [catalog("unsized", None)],
            })).unwrap();
            config.accounts.read().set(&json!({
                "providerId": "empty", "label": "Fixture", "baseUrl": "https://example.invalid/v1",
                "headers": {}, "models": [catalog("unkeyed", Some(WINDOW))],
            })).unwrap();
            let (out, received) = mpsc::channel();
            let client = Arc::new(Client::new(Box::new(Output(Vec::new(), out))));
            client.meet(&json!({"clientCapabilities": {"_meta": {META: true}}}));
            let sessions = Sessions {
                driver: fake_drive,
                ..Sessions::default()
            };
            Self {
                _folder: folder,
                config,
                project,
                sessions,
                client,
                received,
            }
        }

        fn params(&self) -> Value {
            json!({
                "cwd": self.project, "mcpServers": [],
                "_meta": {META: {"version": VERSION, "question": WORDS, "files": [], "members": [
                    {"model": "test/one", "maker": "first"},
                    {"model": "test/two", "maker": "second"},
                    {"model": "test/three", "maker": "first"},
                    {"model": "test/four", "maker": "second"}
                ]}},
            })
        }

        fn call(&self, id: u32, method: &str, params: Value) {
            assert!(self.sessions.handle(
                &self.config,
                &self.client,
                &request(id, method, params),
                self.client.shows_council(),
            ));
        }

        fn read(&self) -> Value {
            let line = self.received.recv_timeout(Duration::from_secs(3)).unwrap();
            serde_json::from_str(&line).unwrap()
        }

        fn started(&self, params: Value) -> String {
            self.call(1, "session/new", params);
            let reply = self.read();
            assert_eq!(reply["id"], 1);
            reply["result"]["sessionId"].as_str().unwrap().to_owned()
        }

        fn asking(&self, params: Value) -> (String, Vec<Value>, Value) {
            let session = self.started(params);
            let mut events = Vec::new();
            for number in 1..=5 {
                let event = self.read();
                assert_eq!(council_event(&event)["number"], number);
                events.push(event);
            }
            let allow = self.read();
            assert_eq!(allow["method"], "_kaidera/allow");
            assert_eq!(
                allow["params"],
                json!({"sessionId":session,"model":"test/one","purpose":"council"})
            );
            (session, events, allow)
        }

        fn answer(&self, allow: &Value, events: &mut Vec<Value>) {
            self.client.answered(
                allow["id"].as_u64().unwrap(),
                json!({"result": {"allow":true}}),
            );
            let usage = self.read();
            assert_eq!(usage["method"], "_kaidera/usage");
            assert_eq!(usage["params"]["call"]["purpose"], "council");
            for number in 6..=10 {
                let event = self.read();
                assert_eq!(council_event(&event)["number"], number);
                events.push(event);
            }
        }

        fn created(&self, params: Value) -> (String, Vec<Value>) {
            let (session, mut events, allow) = self.asking(params);
            self.answer(&allow, &mut events);
            (session, events)
        }

        fn saved(&self, session: &str) -> Saved {
            Store::open(&self.config.home, session)
                .unwrap()
                .remembered(SIDECAR)
                .unwrap()
        }

        fn remaining_members(&self) {
            let models: HashSet<_> = (0..3)
                .map(|_| {
                    let call = self.read();
                    assert_eq!(call["method"], "_kaidera/allow");
                    call["params"]["model"].as_str().unwrap().to_owned()
                })
                .collect();
            assert_eq!(
                models,
                ["test/two", "test/three", "test/four"]
                    .map(String::from)
                    .into()
            );
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.sessions.shutdown();
            self.sessions.join();
        }
    }

    fn request(id: u32, method: &str, params: Value) -> Value {
        json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params})
    }

    fn council_event(message: &Value) -> &Value {
        assert_eq!(message["method"], "session/update");
        assert_eq!(
            message["params"]["update"]["sessionUpdate"],
            "session_info_update"
        );
        &message["params"]["update"]["_meta"][META]
    }

    struct StandIn(fn(Seat) -> String);

    impl Ask for StandIn {
        fn ask(
            &self,
            seat: Seat,
            _: &Conversation,
            _: Instant,
            _: &AtomicBool,
        ) -> Result<String, AskError> {
            Ok((self.0)(seat))
        }
    }

    fn fake_drive(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        let pipe = host.pipe;
        let allowance = Allowance {
            client: &pipe.client,
            session: &pipe.session,
            cancel: &pipe.signal.cancel,
        };
        if allowance.allow(&record.members[0].0, "council").is_err() {
            if host.paused() {
                return Ok(());
            }
            let effects = engine::step(&mut record.state, Input::Stop).unwrap();
            let before = record.events.len();
            append(record, effects);
            return commit(host, record, before);
        }
        let member = StandIn(|seat| format!("{} proposes a queue.", letter(seat)));
        pipe.client.call_usage(
            &pipe.session,
            "council",
            &record.members[0].0,
            None,
            (Usage::default(), false),
            None,
        );
        let before = record.events.len();
        for seat in 0..4 {
            let line = member
                .ask(
                    seat,
                    &Conversation {
                        id: String::new(),
                        messages: Vec::new(),
                        pending: None,
                    },
                    Instant::now(),
                    allowance.cancel,
                )
                .unwrap();
            record.events.push(Event::Line {
                seat,
                round: 1,
                part: Part::Answer,
                full: line.clone(),
                line,
            });
        }
        record.state.wave = GATE;
        record.state.phase = Phase::Person(Gate::BeforeDraft);
        record.state.extended = true;
        record.state.pending.clear();
        record.events.push(Event::Question {
            gate: GATE,
            stage: Gate::BeforeDraft,
            open: vec![2],
            more: false,
        });
        commit(host, record, before)
    }

    #[test]
    fn a_council_is_answered_before_its_first_event() {
        let fixture = Fixture::new();
        let (session, mut events, allow) = fixture.asking(fixture.params());
        assert_eq!(
            council_event(&events[0]),
            &json!({
                "number":1, "type":"round", "round":1, "part":"answer", "writer":"A", "attacker":null,
            })
        );
        assert_eq!(
            council_event(&events[1]),
            &json!({
                "number":2, "type":"member", "member":"A", "model":"test/one", "name":"one",
                "state":"asking", "part":"answer",
            })
        );
        fixture.call(2, "session/load", json!({"sessionId":session}));
        for event in &events {
            assert_eq!(fixture.read(), *event);
        }
        assert_eq!(fixture.read()["id"], 2);
        fixture.answer(&allow, &mut events);
        assert_eq!(fixture.saved(&session).record.events.len(), events.len());
    }

    #[test]
    fn a_council_can_start_above_nuvos_store_but_reads_no_saved_chat() {
        let mut fixture = Fixture::new();
        fixture.config.home = fixture.project.join("state");
        let chats = fixture.config.home.join("chats");
        fs::create_dir_all(&chats).unwrap();
        fs::write(chats.join("old.json"), "words of another chat").unwrap();
        let mut params = fixture.params();
        params["_meta"][META]["files"] = json!(["state/chats/old.json"]);
        fixture.call(1, "session/new", params);
        let error = fixture.read()["error"]["message"].to_string();
        assert!(error.contains("readable text files"), "{error}");
        fixture.asking(fixture.params());
    }

    #[test]
    fn a_start_that_cannot_work_costs_nothing() {
        let fixture = Fixture::new();
        let other = fixture.project.with_file_name("out");
        fs::write(&other, "outside").unwrap();
        symlink(&other, fixture.project.join("out-link")).unwrap();
        fs::write(fixture.project.join("binary"), [0, 1, 2]).unwrap();
        fs::write(fixture.project.join("large"), "x".repeat(FILES_BYTES + 1)).unwrap();
        fs::write(
            fixture.project.join("part"),
            "x".repeat(FILES_BYTES / 2 + 1),
        )
        .unwrap();
        let refuse = |params, message| {
            fixture.call(1, "session/new", params);
            let reply = fixture.read();
            assert_eq!(reply["id"], 1);
            let error = reply["error"]["message"].as_str().unwrap();
            assert!(error.ends_with('.') && error.contains(message), "{error}");
            assert!(fixture.received.try_recv().is_err());
            assert!(!fixture.config.home.exists());
        };
        for (field, bad, message) in [
            ("/mcpServers", json!([{}]), "empty MCP"),
            ("/_meta/kaidera~1council", Value::Null, "version"),
            ("/cwd", json!("."), "project folder"),
        ] {
            let mut params = fixture.params();
            *params.pointer_mut(field).unwrap() = bad;
            refuse(params, message);
        }
        for (field, bad, message) in [
            ("/version", json!(2), "version"),
            ("/question", json!(9), "question"),
            ("/question", json!(" \n"), "Write a question"),
            (
                "/question",
                json!("é".repeat(QUESTION_BYTES / 2 + 1)),
                "bytes",
            ),
            ("/members", json!([]), "at least"),
            ("/members/1/model", json!("test/one"), "different model"),
            ("/members/0/model", json!("test/missing"), "configured"),
            ("/members/0/model", json!("empty/unkeyed"), "key"),
            ("/members/0/model", json!("test/small"), "window"),
            ("/members/0/model", json!("own/unsized"), "window"),
            ("/members/1/maker", json!(""), "maker name"),
            ("/files", json!([""]), "readable text"),
            ("/files", json!(["missing"]), "readable text"),
            ("/files", json!(["."]), "readable text"),
            ("/files", json!(["binary"]), "readable text"),
            ("/files", json!(["../out"]), "inside"),
            ("/files", json!([other]), "inside"),
            ("/files", json!(["out-link"]), "inside"),
            ("/files", json!([".env"]), "readable text"),
            ("/files", json!(["large"]), "bytes"),
            ("/files", json!(["part", "part"]), "total"),
        ] {
            let mut params = fixture.params();
            *params["_meta"][META].pointer_mut(field).unwrap() = bad;
            refuse(params, message);
        }
        let mut params = fixture.params();
        for member in params["_meta"][META]["members"].as_array_mut().unwrap() {
            member["maker"] = json!("same");
        }
        refuse(params, "two makers");
        // One maker is one maker, however an app writes the name.
        let mut params = fixture.params();
        let ways = [
            "Moonshot AI",
            "moonshot ai",
            " moonshot  AI ",
            "MOONSHOT AI",
        ];
        let list = params["_meta"][META]["members"].as_array_mut().unwrap();
        for (member, maker) in list.iter_mut().zip(ways) {
            member["maker"] = json!(maker);
        }
        refuse(params, "two makers");
        fixture.client.meet(&Value::Null);
        refuse(
            fixture.params(),
            "Enable council support before opening a council.",
        );
    }

    /// Most apps know no window for a model of a big provider.
    #[test]
    fn a_member_without_a_listed_window_takes_part() {
        let fixture = Fixture::new();
        let mut params = fixture.params();
        params["_meta"][META]["members"][3]["model"] = json!("test/unsized");
        let (session, _) = fixture.created(params);
        let members = fixture.saved(&session).record.members;
        assert_eq!(members[3].0, "test/unsized");
    }

    #[test]
    fn loading_brings_the_same_events_with_the_same_numbers() {
        let fixture = Fixture::new();
        fs::write(fixture.project.join("file"), "A queue.").unwrap();
        symlink("file", fixture.project.join("link")).unwrap();
        let mut params = fixture.params();
        params["_meta"][META]["files"] = json!(["link"]);
        let (session, events) = fixture.created(params);
        assert_eq!(
            fixture.saved(&session).record.files,
            [("link".into(), "A queue.".into())]
        );
        let params = json!({"sessionId":session});
        fixture.call(2, "session/close", params.clone());
        assert_eq!(fixture.read()["result"], json!({}));
        fs::remove_file(fixture.project.join("file")).unwrap();
        for method in ["session/load", "session/resume"] {
            fixture.call(3, method, params.clone());
            for event in &events {
                assert_eq!(fixture.read(), *event);
            }
            assert_eq!(fixture.read()["id"], 3);
            assert_eq!(fixture.saved(&session).record.events.len(), events.len());
            assert!(fixture.received.try_recv().is_err());
        }
        fixture.call(4, "session/list", json!({"cwd": fixture.project}));
        assert_eq!(fixture.read()["result"]["sessions"][0]["title"], WORDS);
        fixture.call(5, "session/delete", params.clone());
        assert_eq!(fixture.read()["result"], json!({}));
        fixture.call(6, "session/load", params);
        assert_eq!(fixture.read()["error"]["message"], NO_COUNCIL);
        fixture.call(7, "session/list", json!({}));
        assert_eq!(fixture.read()["result"]["sessions"], json!([]));
    }

    #[test]
    fn reopening_asks_surviving_members_after_a_dropped_model_is_removed() {
        let mut fixture = Fixture::new();
        fixture.sessions.driver = drive;
        let mut saved = start(&fixture.config, &fixture.params()).unwrap();
        let key = saved.record.state.pending[&0].key;
        let effects = engine::step(
            &mut saved.record.state,
            Input::Failed(key, Failure::Timeout),
        )
        .unwrap();
        append(&mut saved.record, effects);
        let session = format!("{ID_PREFIX}{}", unique());
        let store = Store::open(&fixture.config.home, &session).unwrap();
        store.remember(SIDECAR, &saved.value().unwrap()).unwrap();
        let models = ["two", "three", "four"].map(|id| {
            json!({"id": id, "label": id, "format": "openai-responses", "contextWindow": WINDOW})
        });
        fixture
            .config
            .accounts
            .read()
            .set(&json!({
                "providerId": "test", "label": "Fixture", "baseUrl": "https://example.invalid/v1",
                "headers": {"fixture-header": "configured"},
                "models": models,
            }))
            .unwrap();

        fixture.call(1, "session/load", json!({"sessionId":session}));
        for number in 1..=saved.record.events.len() {
            assert_eq!(council_event(&fixture.read())["number"], number);
        }
        assert_eq!(fixture.read()["result"], json!({"configOptions":[]}));
        fixture.remaining_members();
        assert_eq!(fixture.saved(&session).record.members, saved.record.members);
    }

    #[test]
    fn closing_the_pipe_leaves_pending_questions_on_disk() {
        let fixture = Fixture::new();
        let (session, events, _) = fixture.asking(fixture.params());
        fixture.sessions.shutdown();
        fixture.sessions.join();
        let record = fixture.saved(&session).record;
        assert_eq!(record.state.phase, Phase::Wave(Part::Answer));
        assert_eq!(record.state.pending.len(), 4);
        assert_eq!(record.events.len(), events.len());
        assert!(fixture.received.try_recv().is_err());
    }

    #[test]
    fn a_driver_error_or_panic_can_be_reopened_without_repeating_a_saved_call() {
        for panic in [false, true] {
            let mut fixture = Fixture::new();
            fixture.sessions.driver = if panic { panic_driver } else { error_driver };
            let session = fixture.started(fixture.params());
            let events: Vec<_> = (0..6).map(|_| fixture.read()).collect();
            assert_eq!(fixture.read()["method"], "_kaidera/usage");
            let notice = fixture.read();
            assert_eq!(
                notice["params"]["update"]["sessionUpdate"],
                "agent_message_chunk"
            );
            let words = notice["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap();
            assert!(words.contains("reopen the council"), "{words}");
            assert!(
                words.contains(if panic { "unexpectedly" } else { "missing" }),
                "{words}"
            );
            fixture.call(2, "session/load", json!({"sessionId":session}));
            for event in events {
                assert_eq!(fixture.read(), event);
            }
            assert_eq!(fixture.read()["id"], 2);
            fixture.remaining_members();
        }
    }

    fn checkpoint(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        record.first_message = Some("Saved evidence.".into());
        record.state.pending.remove(&0).unwrap();
        let before = record.events.len();
        record.events.push(Event::Line {
            seat: 0,
            part: Part::Answer,
            round: 1,
            line: "Use a queue.".into(),
            full: "Use a queue.".into(),
        });
        commit(host, record, before)?;
        host.pipe.client.call_usage(
            &host.pipe.session,
            "council",
            "test/one",
            None,
            (Usage::default(), false),
            None,
        );
        Ok(())
    }

    fn error_driver(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        if record.first_message.is_some() {
            return drive(record, host);
        }
        checkpoint(record, host)?;
        Err("Restore the missing council model in settings, then reopen the council.".into())
    }

    fn panic_driver(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        if record.first_message.is_some() {
            return drive(record, host);
        }
        checkpoint(record, host)?;
        panic!("Stand-in driver stopped.");
    }

    #[test]
    fn a_duplicate_decision_is_refused_while_the_worker_runs() {
        let fixture = Fixture::new();
        let session = format!("{ID_PREFIX}{}", unique());
        let saved = start(&fixture.config, &fixture.params()).unwrap();
        let Opening {
            mut open,
            mut record,
            ..
        } = Opening::prepare(&fixture.config, &fixture.client, &session, Some(saved)).unwrap();
        save_gate(&mut record, open.pipe.as_ref()).unwrap();
        let params = json!({"sessionId":session, "gate":GATE, "decisions":{"2":"Cap the queue."}});
        let (gate, ruling) = choice(&record, &params, &fixture.config.accounts).unwrap();
        run::decide(&mut record, open.pipe.as_ref(), gate, ruling).unwrap();
        assert!(matches!(record.state.phase, Phase::Wave(_)));

        let (finish, wait) = mpsc::channel::<()>();
        open.thread = Some(thread::spawn(move || {
            let _ = wait.recv();
        }));
        let sessions = &fixture.sessions;
        lock(&sessions.open).insert(session.clone(), open);
        let (reply, received) = mpsc::channel();
        let refused = thread::scope(|scope| {
            scope.spawn(|| reply.send(sessions.decide(&session, &params)).unwrap());
            let refused = received.recv_timeout(Duration::from_secs(2));
            drop(finish);
            refused
        });
        assert_eq!(
            refused.unwrap(),
            Err("This council question is no longer open.".into())
        );
        assert!(lock(&sessions.open)[&session].thread.is_some());
    }

    #[test]
    fn a_waiting_decision_keeps_other_requests_moving() {
        let mut fixture = Fixture::new();
        fixture.sessions.driver = wait_at_gate;
        let session = format!("{ID_PREFIX}{}", unique());
        let saved = start(&fixture.config, &fixture.params()).unwrap();
        let Opening {
            mut open,
            mut record,
            ..
        } = Opening::prepare(&fixture.config, &fixture.client, &session, Some(saved)).unwrap();
        save_gate(&mut record, open.pipe.as_ref()).unwrap();
        fixture.received.try_iter().for_each(drop);
        let (finish, wait) = mpsc::channel::<()>();
        open.thread = Some(thread::spawn(move || {
            let _ = wait.recv();
        }));
        let (sessions, client, config) = (&fixture.sessions, &fixture.client, &fixture.config);
        lock(&sessions.open).insert(session.clone(), open);
        let params = json!({"sessionId":session, "gate":GATE, "decisions":{"2":"Cap the queue."}});

        let mut other_gate = params.clone();
        other_gate["gate"] = json!(GATE - 1);
        let (refused, first) = thread::scope(|scope| {
            scope.spawn(|| {
                for rpc in [
                    request(1, "_kaidera/council/decide", params.clone()),
                    request(2, "_kaidera/council/decide", params),
                    request(4, "_kaidera/council/decide", other_gate),
                    request(3, "session/list", json!({})),
                ] {
                    assert!(sessions.dispatch(config, client, scope, &rpc));
                }
            });
            let refused = fixture.received.recv_timeout(Duration::from_secs(2));
            let first = fixture.received.recv_timeout(Duration::from_secs(2));
            drop(finish);
            (refused, first)
        });
        let refused: Value = serde_json::from_str(&refused.unwrap()).unwrap();
        assert_eq!(refused["id"], 4);
        assert_eq!(
            refused["error"]["message"],
            "This council question is no longer open."
        );
        let first: Value = serde_json::from_str(&first.unwrap()).unwrap();
        assert_eq!(first["id"], 3);
        assert_eq!(first["result"]["sessions"][0]["sessionId"], session);
        let replies: Vec<Value> = fixture
            .received
            .try_iter()
            .map(|line| serde_json::from_str(&line).unwrap())
            .filter(|rpc: &Value| rpc.get("id").is_some())
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["id"], 1);
        assert_eq!(replies[0]["result"], json!({}));
        assert_eq!(replies[1]["id"], 2);
        assert_eq!(
            replies[1]["error"]["message"],
            "This council question is no longer open."
        );
    }

    #[test]
    fn stop_reaches_the_council_while_a_decision_waits() {
        let mut fixture = Fixture::new();
        fixture.sessions.driver = wait_at_gate;
        let session = fixture.started(fixture.params());
        for _ in 0..6 {
            fixture.read();
        }
        let pipe = Arc::clone(&lock(&fixture.sessions.open)[&session].pipe);
        let params = json!({"sessionId":session, "gate":GATE, "decisions":{"2":"Cap the queue."}});
        thread::scope(|scope| {
            let decision = scope.spawn(|| fixture.sessions.decide(&session, &params));
            let end = Instant::now() + Duration::from_secs(2);
            loop {
                if lock(&fixture.sessions.open)
                    .get(&session)
                    .is_none_or(|open| open.thread.is_none())
                {
                    break;
                }
                assert!(Instant::now() < end);
                thread::yield_now();
            }
            fixture.sessions.cancel(&json!({"sessionId":session}));
            let stopped = pipe.signal.cancel.load(Ordering::Acquire);
            pipe.signal.stop();
            assert!(stopped);
            assert_eq!(
                decision.join().unwrap(),
                Err("This council is stopping.".into())
            );
        });
        fixture.sessions.stop(&session).unwrap();
        assert_eq!(
            fixture.saved(&session).record.state.phase,
            Phase::Done(super::super::types::End::Stopped)
        );
        while let Ok(line) = fixture.received.try_recv() {
            let event: Value = serde_json::from_str(&line).unwrap();
            assert_ne!(event["method"], "_kaidera/usage");
        }
    }

    #[test]
    fn a_late_safety_stop_survives_a_council_decision() {
        let mut fixture = Fixture::new();
        fixture.sessions.driver = wait_at_gate;
        let session = format!("{ID_PREFIX}{}", unique());
        let saved = start(&fixture.config, &fixture.params()).unwrap();
        let key = saved.record.state.pending[&0].key;
        let Opening {
            mut open,
            mut record,
            ..
        } = Opening::prepare(&fixture.config, &fixture.client, &session, Some(saved)).unwrap();
        let effects =
            engine::step(&mut record.state, Input::Failed(key, Failure::Timeout)).unwrap();
        append(&mut record, effects);
        save_gate(&mut record, open.pipe.as_ref()).unwrap();

        let (finish, wait) = mpsc::channel();
        let pipe = Arc::clone(&open.pipe);
        open.thread = Some(thread::spawn(move || {
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            let before = record.events.len();
            let effects = engine::step(
                &mut record.state,
                Input::Safety(key, Part::Answer, Failure::Filtered, None, String::new()),
            )
            .unwrap();
            append(&mut record, effects);
            commit(pipe.as_ref(), &record, before).unwrap();
        }));
        lock(&fixture.sessions.open).insert(session.clone(), open);

        let params = json!({"sessionId":session, "gate":GATE, "decisions":{"2":"Cap the queue."}});
        thread::scope(|scope| {
            let decision = scope.spawn(|| fixture.sessions.decide(&session, &params));
            let end = Instant::now() + Duration::from_secs(2);
            while lock(&fixture.sessions.open)[&session].thread.is_some() {
                assert!(Instant::now() < end);
                thread::yield_now();
            }
            finish.send(()).unwrap();
            let _ = decision.join().unwrap();
        });
        fixture.sessions.join();
        let record = fixture.saved(&session).record;
        assert_eq!(record.state.phase, Phase::Done(End::Safety));
        assert!(record.state.choices.is_empty());
        let mut stopped_text = None;
        while let Ok(line) = fixture.received.try_recv() {
            let message: Value = serde_json::from_str(&line).unwrap();
            let event = council_event(&message);
            if event["status"] == "stopped" {
                stopped_text = event["text"].as_str().map(String::from);
            }
        }
        assert!(stopped_text.unwrap().contains("It may overflow."));
    }

    fn wait_at_gate(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        if record.first_message.is_some() {
            host.pipe.client.call_usage(
                &host.pipe.session,
                "council",
                "test/one",
                None,
                (Usage::default(), false),
                None,
            );
            return Ok(());
        }
        save_gate(record, host)?;
        let end = Instant::now() + Duration::from_secs(3);
        while !host.pipe.signal.cancel.load(Ordering::Acquire) && Instant::now() < end {
            thread::yield_now();
        }
        Ok(())
    }

    fn save_gate(record: &mut Record, host: &dyn Host) -> Result<(), String> {
        record.first_message = Some("Saved evidence.".into());
        record.state.wave = GATE;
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
                    words: "Use a queue.".into(),
                },
                why: "It may overflow.".into(),
                status: Status::Open,
                accepted: None,
                trail: Vec::new(),
            },
        );
        let before = record.events.len();
        record.events.push(Event::Question {
            gate: GATE,
            stage: Gate::BeforeDraft,
            open: vec![2],
            more: false,
        });
        commit(host, record, before)
    }

    #[test]
    fn closing_keeps_a_completed_reply_for_the_next_open() {
        let mut fixture = Fixture::new();
        fixture.sessions.driver = finish_while_closing;
        let session = fixture.started(fixture.params());
        for _ in 0..5 {
            fixture.read();
        }
        assert_eq!(fixture.read()["method"], "_kaidera/usage");
        let params = json!({"sessionId":session});
        fixture.call(2, "session/close", params.clone());
        assert_eq!(fixture.read()["id"], 2);
        let saved = fixture.saved(&session).record;
        assert_eq!(saved.state.turns.len(), 1);
        assert_eq!(saved.state.pending.len(), 3);
        assert!(!saved.state.pending.contains_key(&0));
        fixture.call(3, "session/load", params);
        let events: Vec<_> = (0..saved.events.len()).map(|_| fixture.read()).collect();
        assert!(
            events
                .iter()
                .any(|event| council_event(event)["type"] == "line")
        );
        assert_eq!(fixture.read()["id"], 3);
        fixture.remaining_members();
    }

    fn finish_while_closing(record: &mut Record, host: &Running<'_>) -> Result<(), String> {
        let pipe = host.pipe;
        if !record.state.turns.is_empty() {
            return drive(record, host);
        }
        let finish = |seat, _: &Conversation, end: Instant, cancel: &AtomicBool| {
            if seat == 0 {
                pipe.client.call_usage(
                    &pipe.session,
                    "council",
                    "test/one",
                    None,
                    (Usage::default(), false),
                    None,
                );
            }
            while !cancel.load(Ordering::Acquire) && Instant::now() < end {
                thread::sleep(Duration::from_millis(1));
            }
            if seat == 0 {
                Ok("!line Bound the queue.\n!point A bounded queue limits memory use.".into())
            } else {
                Err(Failure::Interrupted.into())
            }
        };
        run::drive(record, &finish, host, &pipe.signal.cancel)
    }

    #[test]
    fn a_repaired_document_keeps_the_objections_original_author() {
        let mut projection = Projection::default();
        let document = |rev, writer| Event::Document {
            rev,
            writer,
            status: "draft".into(),
            text: "Use a queue.".into(),
        };
        let mut issue = Issue {
            no: 2,
            by: 1,
            against: Text {
                target: Target::Sentence(1),
                rev: 1,
                words: "Use a queue.".into(),
            },
            why: "It may overflow.".into(),
            status: Status::Open,
            accepted: None,
            trail: vec![Move {
                round: 2,
                who: 1,
                verb: Verb::Raise,
                why: "It may overflow.".into(),
                proposed: None,
            }],
        };
        project_event(1, &document(1, 0), &[], &mut projection);
        project_event(
            2,
            &Event::Objection {
                issue: issue.clone(),
            },
            &[],
            &mut projection,
        );
        project_event(3, &document(2, 2), &[], &mut projection);
        issue.status = Status::Ruled("Reject overflow.".into());
        let data = project_event(4, &Event::Objection { issue }, &[], &mut projection);
        assert_eq!(
            data,
            json!({
                "number":4, "type":"objection", "no":2, "by":"B",
                "against":{"id":"S1","words":"Use a queue.","by":"A"}, "why":"It may overflow.",
                "state":"ruled", "end":"Reject overflow.",
                "trail":[{"round":2,"who":"B","verb":"raise","why":"It may overflow.","words":null}],
            })
        );
    }

    #[test]
    fn a_decision_for_a_closed_gate_is_refused() {
        let fixture = Fixture::new();
        let (session, events) = fixture.created(fixture.params());
        for (gate, decisions, message) in [
            (
                GATE - 1,
                json!({"decisions":{"2":"Keep the queue."}}),
                "no longer open",
            ),
            (
                GATE,
                json!({"decisions":{"3":"Keep the queue."}}),
                "still open",
            ),
            (GATE, json!({"decisions":{"2":" "}}), "Write a sentence"),
            (GATE, json!({"decisions":{}}), "every open objection"),
            (GATE, json!({"more":true}), "cannot add two more rounds"),
            (
                GATE,
                json!({"more":true,"decisions":{"2":"Keep the queue."}}),
                "either",
            ),
        ] {
            let mut params = json!({"sessionId":session, "gate":gate});
            params
                .as_object_mut()
                .unwrap()
                .extend(decisions.as_object().unwrap().clone());
            fixture.call(2, "_kaidera/council/decide", params);
            assert!(
                fixture.read()["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(message)
            );
            assert_eq!(fixture.saved(&session).record.events.len(), events.len());
        }
        let params = json!({"sessionId":session, "gate":GATE, "decisions":{"2":"Keep the queue."}});
        assert!(
            choice(
                &fixture.saved(&session).record,
                &params,
                &fixture.config.accounts
            )
            .is_ok()
        );
        fixture.call(3, "session/cancel", params.clone());
        let document = fixture.read();
        assert_eq!(council_event(&document)["status"], "partial");
        assert_eq!(council_event(&fixture.read())["reason"], "stopped");
        assert_eq!(fixture.read()["id"], 3);
        fixture.call(4, "_kaidera/council/decide", params);
        assert_eq!(
            fixture.read()["error"]["message"],
            "This council question is no longer open."
        );
    }

    fn serve(config: &Config, messages: &[Value]) -> String {
        let (out, received) = mpsc::channel();
        let input: String = messages
            .iter()
            .map(|message| format!("{message}\n"))
            .collect();
        server::serve(
            config.clone(),
            input.as_bytes(),
            Box::new(Output(Vec::new(), out)),
        );
        received.into_iter().collect()
    }

    fn meet() -> Value {
        json!({"clientCapabilities":{"_meta":{META:true}}})
    }

    #[test]
    fn a_chat_never_becomes_a_council_and_the_other_way_round() {
        let fixture = Fixture::new();
        let mut params = fixture.params();
        params["sessionId"] = json!("chat");
        let store = Store::open(&fixture.config.home, "chat").unwrap();
        store.append(&Item::user("A chat message.".into())).unwrap();
        let (session, _) = fixture.created(params.clone());
        fixture.call(2, "session/close", json!({"sessionId":session}));
        assert!(fixture.read()["result"].is_object());
        let council = json!({"sessionId":session, "cwd":fixture.project});
        let raw = serve(
            &fixture.config,
            &[
                request(1, "initialize", meet()),
                request(2, "session/load", params.clone()),
                request(3, "_kaidera/council/decide", params.clone()),
                request(4, "session/delete", params),
                request(5, "session/load", council.clone()),
                request(6, "session/set_config_option", council.clone()),
                request(7, "session/set_mode", council.clone()),
                request(8, "session/prompt", council),
            ],
        );
        let messages: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let reply = |id| messages.iter().find(|message| message["id"] == id).unwrap();
        assert!(reply(2)["result"].is_object());
        assert_eq!(
            reply(3)["error"]["message"],
            "Open this council before deciding its objections."
        );
        assert_eq!(reply(4)["error"]["code"], -32601);
        assert!(reply(5)["result"].is_object());
        for id in [6, 7, 8] {
            assert_eq!(
                reply(id)["error"]["message"],
                "Use the council controls for this session."
            );
        }
        assert_eq!(
            store.load().unwrap(),
            [Item::user("A chat message.".into())]
        );
        assert!(store.remembered::<Saved>(SIDECAR).is_none());
        assert!(
            Store::open(&fixture.config.home, &session)
                .unwrap()
                .load()
                .is_err()
        );
    }

    #[test]
    fn without_the_word_nothing_changes() {
        let fixture = Fixture::new();
        let bare = json!({
            "protocolVersion":1, "_meta":{"steering":{"supported":true}},
            "agentCapabilities":{
                "_meta":{"kaidera":{"providers":{"version":1},"instructions":{"version":1}}}, "loadSession":true,
                "mcpCapabilities":{"http":true,"sse":false},
                "promptCapabilities":{"embeddedContext":true,"image":true},
                "sessionCapabilities":{"resume":{},"close":{}},
            },
            "authMethods":[],
            "agentInfo":{"name":"nuvo","title":"NUVO","version":env!("CARGO_PKG_VERSION")},
        });
        let expected = format!("{}\n", json!({"jsonrpc":"2.0","id":1,"result":bare}));
        for capabilities in [
            json!({}),
            json!({"clientCapabilities":{"_meta":{META:false}}}),
        ] {
            assert_eq!(
                serve(&fixture.config, &[request(1, "initialize", capabilities)]),
                expected
            );
        }
        let raw = serve(&fixture.config, &[request(1, "initialize", meet())]);
        let reply: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            reply["result"]["agentCapabilities"]["_meta"][META],
            json!({
                "version":1,"leastMembers":4,"leastToGoOn":3,"rounds":4,"moreRounds":2,
                "questionBytes":20000,"filesBytes":60000,
            })
        );
    }
}
