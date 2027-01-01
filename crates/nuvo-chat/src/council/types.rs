// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the parts of a council say to each other. Members are only known by their seat; the names
//! of the models stay with the part that asks them.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, de::Error};

/// The place in the order in which the person ticked them. Shown as A, B, ... Z, AA.
pub(crate) type Seat = u16;
/// The number of an objection. Only the engine gives numbers.
pub(crate) type No = u64;
pub(crate) type Rev = u32;

/// What of one answer the others read at most.
pub(crate) const ANSWER_BYTES: usize = 6_000;
/// Stands where the middle of a longer answer was.
pub(crate) const CUT: &str = "\n[Text cut in the middle.]\n";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Rules {
    pub least_to_start: usize,
    pub least_to_go_on: usize,
    pub rounds: u16,
    pub more_rounds: u16,
}

impl Default for Rules {
    fn default() -> Self {
        Self {
            least_to_start: 4,
            least_to_go_on: 3,
            rounds: 4,
            more_rounds: 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Part {
    Answer,
    Attack,
    Reply,
    Review,
    Write,
    Sign,
    Repair,
}

/// Where the argument waits for the person.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Gate {
    BeforeDraft,
    AfterRepair,
    OutOfMoney,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum End {
    Agreed,
    Decided,
    Disputed,
    Stopped,
    Money,
    TooFew,
    /// A safety check stopped a member. The council has no result.
    Safety,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "at", content = "of")]
pub(crate) enum Phase {
    Wave(Part),
    Person(Gate),
    Done(End),
}

/// What an objection is against: a point, a sentence of the draft, or the whole answer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Target {
    Point(Seat, u16),
    Sentence(u16),
    WholeAnswer,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Text {
    pub target: Target,
    pub rev: Rev,
    pub words: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state", content = "why")]
pub(crate) enum Status {
    Open,
    /// Its raiser or the one who had to answer is gone. The person decides.
    Referred,
    Closed(String),
    /// The person decided, in these words.
    Ruled(String),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Verb {
    Raise,
    Change,
    Defend,
    Close,
    Keep,
    Replace,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Move {
    pub round: u16,
    pub who: Seat,
    pub verb: Verb,
    pub why: String,
    pub proposed: Option<Text>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Issue {
    pub no: No,
    pub by: Seat,
    pub against: Text,
    pub why: String,
    pub status: Status,
    /// The text that stood there when its raiser closed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<Text>,
    pub trail: Vec<Move>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Section {
    Decision,
    Design,
    Build,
    Test,
}

/// One record of an answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Act {
    Point(String),
    /// Whose answer holds, what was examined, why it holds.
    Holds(Seat, String, String),
    Raise(Target, String),
    /// The number, the new words, why they answer it.
    Change(No, String, String),
    Defend(No, String),
    Close(No, String),
    Keep(No, String),
    Sentence(Section, String),
    Sign,
    Object(Target, String),
    /// The sentence, the new words, the reason.
    Replace(Target, String, String),
}

/// A complete answer of a member, read.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Turn {
    /// One line for the card, in the member's own words.
    pub line: String,
    pub full: String,
    pub acts: Vec<Act>,
    /// What the member has to say again more clearly, in words for the member.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaced: Vec<String>,
    /// The words of objections whose target still needs to be named.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unplaced_objections: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Key {
    pub wave: u32,
    pub seat: Seat,
    pub retry: bool,
}

/// One question to one member.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Job {
    pub key: Key,
    pub part: Part,
    pub round: u16,
    /// This member has the task to attack.
    pub attack: bool,
    /// What its last answer still lacks.
    pub fault: Option<Fault>,
    /// What its last answer already gave.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<Turn>,
}

/// What is wrong or missing, in words that the member can use.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Fault(pub String);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Failure {
    /// The app did not allow the call.
    Denied,
    Timeout,
    /// Its account or model is gone.
    Gone,
    Refused,
    /// The provider's filter stopped the answer. NUVO never asks again in other words.
    Filtered,
    /// The provider ended the answer without a reason, so it may have been a filter.
    Unexplained,
    /// Two answers in a row that held nothing usable.
    Invalid,
    Transport,
    /// NUVO was ended while it answered.
    Interrupted,
    TooLarge,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Choice {
    /// One decision for each open number, in the person's words.
    Decide(#[serde(deserialize_with = "decision_numbers")] BTreeMap<No, String>),
    More,
}

// JSON object keys are strings, including in a saved, tagged Decision event.
fn decision_numbers<'de, D: Deserializer<'de>>(data: D) -> Result<BTreeMap<No, String>, D::Error> {
    BTreeMap::<String, String>::deserialize(data)?
        .into_iter()
        .map(|(no, why)| Ok((no.parse().map_err(D::Error::custom)?, why)))
        .collect()
}

#[derive(Clone, Debug)]
pub(crate) enum Input {
    Answer(Key, Result<Turn, Fault>),
    Failed(Key, Failure),
    /// A filter stopped the member in that part or it refused: the provider's words, and what
    /// stands behind them. That ends the council.
    Safety(Key, Part, Failure, Option<String>, String),
    /// The gate it answers.
    Person(u32, Choice),
    Money,
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Effect {
    Ask(Job),
    Show(Event),
    /// Wait for the person at this gate.
    Yield(u32, Gate),
    /// Stop every question that is under way.
    Cancel,
    End(End),
}

/// What everybody may read when a wave begins. Nobody gets the answers of a half wave.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct Frame {
    pub round: u16,
    pub seats: Vec<Seat>,
    /// The latest words of every point and sentence.
    pub texts: Vec<Text>,
    /// The complete answers of the wave before, by seat.
    pub answers: Vec<(Seat, String)>,
    pub issues: Vec<Issue>,
    /// The targets that changed in this round: only they may be newly attacked.
    pub changed: Vec<Target>,
    /// For each seat the numbers it has to deal with in this wave.
    pub assigned: BTreeMap<Seat, Vec<No>>,
    pub draft: Option<Draft>,
    /// Nobody answers an objection after this wave: the document is written next.
    #[serde(default)]
    pub last: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Draft {
    pub rev: Rev,
    pub writer: Seat,
    pub sentences: Vec<(Section, Text)>,
}

/// Which member a safety check stopped, and where.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Safety {
    pub seat: Seat,
    pub part: Part,
    pub round: u16,
    pub why: Failure,
    /// Event, reason, code and number of the request, in brackets.
    #[serde(default)]
    pub details: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct State {
    pub rules: Rules,
    /// For each seat a number that is the same for models of the same maker.
    pub makers: Vec<u16>,
    pub dropped: BTreeMap<Seat, Failure>,
    /// The round the document names for each member who left.
    #[serde(default)]
    pub dropped_in: BTreeMap<Seat, u16>,
    /// What a provider's filter or a model said when it refused. Only the person reads it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filter_words: BTreeMap<Seat, String>,
    /// The safety stop that ended the council.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<Safety>,
    pub writer: Seat,
    pub phase: Phase,
    pub round: u16,
    pub through: u16,
    pub extended: bool,
    pub wave: u32,
    pub next: No,
    pub frame: Frame,
    pub pending: BTreeMap<Seat, Job>,
    pub turns: Vec<(Key, Part, Turn)>,
    /// Point and sentence revisions, including proposals after the repaired draft.
    pub versions: Vec<Text>,
    pub issues: BTreeMap<No, Issue>,
    pub drafts: Vec<Draft>,
    pub signed: BTreeMap<Seat, Rev>,
    pub choices: Vec<(u32, Choice)>,
}

impl State {
    pub(crate) fn latest_texts(&self) -> BTreeMap<Target, &Text> {
        self.versions
            .iter()
            .map(|text| (text.target, text))
            .collect()
    }
}

/// What the card shows. The names of the models are added where it is sent.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "type"
)]
pub(crate) enum Event {
    /// The evidence clipped before the first request, and the limit for each answer.
    Limits {
        question: usize,
        files: Vec<(String, usize)>,
        answer_bytes: usize,
    },
    AnswerClipped {
        seat: Seat,
        part: Part,
        omitted: usize,
    },
    Round {
        round: u16,
        part: Part,
        writer: Seat,
        attacker: Option<Seat>,
    },
    Member {
        seat: Seat,
        /// "asking", "retrying", "done", "dropped", "signed", "objected" or "cancelled".
        state: String,
        part: Part,
        reason: Option<Failure>,
        /// The provider's own words, if its filter stopped the member.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Line {
        round: u16,
        seat: Seat,
        part: Part,
        line: String,
        full: String,
    },
    Objection {
        issue: Issue,
    },
    Question {
        gate: u32,
        stage: Gate,
        open: Vec<No>,
        more: bool,
    },
    Decision {
        gate: u32,
        choice: Choice,
    },
    Document {
        rev: Rev,
        writer: Seat,
        /// "draft", "repaired", "final", "partial" or "stopped".
        status: String,
        text: String,
    },
    End {
        reason: End,
        outstanding: Vec<No>,
        dropped: Vec<Seat>,
        signed: Vec<Seat>,
        /// With its sentence for the person.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        safety: Option<(Safety, String)>,
    },
}

/// The letter of a member, as everybody sees it.
pub(crate) fn letter(seat: Seat) -> String {
    let mut left = u32::from(seat) + 1;
    let mut letters = Vec::new();
    while left > 0 {
        left -= 1;
        letters.push(char::from(b'A' + (left % 26) as u8));
        left /= 26;
    }
    letters.iter().rev().collect()
}
