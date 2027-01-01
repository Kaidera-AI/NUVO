// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The rules of a council: who is asked next, which records count, and when it ends. It knows no
//! model, no clock and no network.

use std::collections::{BTreeMap, BTreeSet};

use super::types::{
    ANSWER_BYTES, Act, Choice, Draft, Effect, End, Event, Failure, Fault, Frame, Gate, Input,
    Issue, Job, Key, Move, No, Part, Phase, Rev, Rules, Safety, Seat, Section, State, Status,
    Target, Text, Turn, Verb, letter,
};

/// `makers`: for each member a number that is the same for models of the same maker.
pub(crate) fn begin(rules: Rules, makers: Vec<u16>) -> Result<(State, Vec<Effect>), Fault> {
    let minimum = Rules::default();
    if rules.least_to_start < minimum.least_to_start
        || rules.least_to_go_on < minimum.least_to_go_on
        || rules.least_to_start < rules.least_to_go_on
        || rules.rounds < 2
        || rules.rounds.checked_add(rules.more_rounds).is_none()
    {
        return Err(fault("invalidRules"));
    }
    if makers.len() < rules.least_to_start || Seat::try_from(makers.len() - 1).is_err() {
        return Err(fault("memberCount"));
    }
    if makers.iter().all(|maker| *maker == makers[0]) {
        return Err(fault("makerCount"));
    }

    let mut state = State {
        through: rules.rounds,
        rules,
        makers,
        dropped: BTreeMap::new(),
        dropped_in: BTreeMap::new(),
        filter_words: BTreeMap::new(),
        safety: None,
        writer: 0,
        phase: Phase::Wave(Part::Answer),
        round: 1,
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
    let mut effects = Vec::new();
    enter(&mut state, Part::Answer, &mut effects);
    Ok((state, effects))
}

/// Nothing changes when it returns a fault.
pub(crate) fn step(state: &mut State, input: Input) -> Result<Vec<Effect>, Fault> {
    let mut effects = Vec::new();
    match input {
        Input::Answer(key, result) => {
            let mut job = job(state, key)?;
            let (turn, unread) = match result {
                Ok(turn) => (turn, None),
                Err(why) => (Turn::default(), Some(why.0)),
            };
            let turn = match job.kept.take() {
                Some(kept) => join(kept, turn, job.part),
                None => turn,
            };
            let plan = check_turn(state, &job, &turn);
            let lacks: Vec<_> = unread.into_iter().chain(plan.missing.clone()).collect();
            if !key.retry && !lacks.is_empty() {
                let mut retry = job;
                retry.key.retry = true;
                retry.fault = Some(Fault(lacks.join(" ")));
                retry.kept = if plan.usable {
                    Some(Turn {
                        acts: plan.acts,
                        unplaced: Vec::new(),
                        ..turn
                    })
                } else {
                    (!turn.unplaced_objections.is_empty()).then(|| Turn {
                        unplaced_objections: turn.unplaced_objections,
                        ..Turn::default()
                    })
                };
                state.pending.insert(key.seat, retry.clone());
                effects.push(member(&retry, "retrying"));
                effects.push(Effect::Ask(retry));
            } else if plan.usable {
                accept(state, &job, turn, plan, &mut effects);
                barrier(state, job.part, &mut effects);
            } else {
                fail(state, &job, Failure::Invalid, &mut effects);
            }
        }
        Input::Failed(key, why) => {
            let job = job(state, key)?;
            save(state, &job, &mut effects);
            fail(state, &job, why, &mut effects);
        }
        Input::Safety(key, part, why, words, details) => {
            if matches!(state.phase, Phase::Done(_)) {
                return Err(fault("ended"));
            }
            let mut round = state.round;
            if let Some(words) = words {
                state.filter_words.insert(key.seat, words);
            }
            if let Ok(job) = job(state, key) {
                save(state, &job, &mut effects);
                out(state, &job, why, &mut effects);
            } else {
                // It came behind the time limit, and the member is out already.
                state.dropped.insert(key.seat, why);
                round = *state.dropped_in.entry(key.seat).or_insert(round);
            }
            // Nobody is asked any more: every member has the same question and the others' words.
            state.safety = Some(Safety {
                seat: key.seat,
                part,
                round,
                why,
                details,
            });
            cancel(state, &mut effects);
            finish(state, End::Safety, &mut effects);
        }
        Input::Person(id, choice) => decide(state, id, choice, &mut effects)?,
        Input::Money => match state.phase {
            Phase::Wave(_) => {
                cancel(state, &mut effects);
                if outstanding(state).is_empty() {
                    finish(state, End::Money, &mut effects);
                } else {
                    gate(state, Gate::OutOfMoney, &mut effects);
                }
            }
            Phase::Person(Gate::BeforeDraft | Gate::AfterRepair) => {
                gate(state, Gate::OutOfMoney, &mut effects);
            }
            Phase::Person(Gate::OutOfMoney) => {}
            Phase::Done(_) => return Err(fault("ended")),
        },
        Input::Stop => {
            if matches!(state.phase, Phase::Done(_)) {
                return Err(fault("ended"));
            }
            cancel(state, &mut effects);
            finish(state, End::Stopped, &mut effects);
        }
    }
    Ok(effects)
}

fn fault(code: &str) -> Fault {
    Fault(code.into())
}

fn job(s: &State, key: Key) -> Result<Job, Fault> {
    s.pending
        .get(&key.seat)
        .filter(|job| job.key == key && matches!(s.phase, Phase::Wave(part) if part == job.part))
        .cloned()
        .ok_or_else(|| fault("staleJob"))
}

fn live(s: &State) -> impl Iterator<Item = Seat> + '_ {
    (0..=Seat::MAX)
        .zip(&s.makers)
        .map(|(seat, _)| seat)
        .filter(|seat| !s.dropped.contains_key(seat))
}

fn respondent(writer: Seat, target: Target) -> Seat {
    match target {
        Target::Point(seat, _) => seat,
        Target::Sentence(_) | Target::WholeAnswer => writer,
    }
}

fn enter(s: &mut State, part: Part, effects: &mut Vec<Effect>) {
    let seats: Vec<_> = live(s).collect();
    let attacker = (part == Part::Attack)
        .then(|| {
            let maker = s.makers[usize::from(s.writer)];
            seats
                .iter()
                .copied()
                .find(|seat| s.makers[usize::from(*seat)] != maker)
        })
        .flatten();
    let texts = s.latest_texts();
    let changed: Vec<_> = if part == Part::Review {
        s.frame
            .texts
            .iter()
            .filter(|old| texts.get(&old.target).is_some_and(|new| new.rev != old.rev))
            .map(|old| old.target)
            .collect()
    } else {
        Vec::new()
    };
    let answers = if s.phase == Phase::Wave(part) && matches!(part, Part::Write | Part::Repair) {
        s.frame.answers.clone()
    } else {
        let previous = match s.phase {
            // Funded gates follow a completed wave and have no member answers of their own.
            Phase::Person(_) => s.turns.last().map_or(s.wave, |(key, _, _)| key.wave),
            _ => s.wave,
        };
        let mut answers: Vec<_> = s
            .turns
            .iter()
            .rev()
            .take_while(|(key, _, _)| key.wave == previous)
            .map(|(key, _, turn)| (key.seat, turn.full.clone()))
            .collect();
        answers.sort_by_key(|(seat, _)| *seat);
        answers
    };
    let mut assigned = BTreeMap::<_, Vec<_>>::new();
    for issue in s.issues.values().filter(|issue| {
        // A successor still repairs every contested sentence if an objector has left.
        issue.against.target != Target::WholeAnswer
            && (issue.status == Status::Open || (part == Part::Repair && is_outstanding(issue)))
    }) {
        let seat = match part {
            Part::Reply => respondent(s.writer, issue.against.target),
            Part::Review => {
                // A sentence can still have a live successor when its respondent drops out.
                if !issue.trail.last().is_some_and(|reply| {
                    reply.round == s.round && matches!(reply.verb, Verb::Change | Verb::Defend)
                }) {
                    continue;
                }
                issue.by
            }
            Part::Repair => s.writer,
            _ => break,
        };
        assigned.entry(seat).or_default().push(issue.no);
    }
    let roster = match part {
        Part::Reply => assigned.keys().copied().collect(),
        // Who has nothing to judge and sees nothing new is not asked, and nobody pays for it.
        Part::Review => seats
            .iter()
            .copied()
            .filter(|seat| {
                assigned.contains_key(seat)
                    || changed.iter().any(|t| respondent(s.writer, *t) != *seat)
            })
            .collect(),
        Part::Write | Part::Repair => vec![s.writer],
        _ => seats.clone(),
    };

    s.frame = Frame {
        round: s.round,
        seats,
        texts: texts.into_values().cloned().collect(),
        answers,
        issues: s.issues.values().cloned().collect(),
        changed,
        assigned,
        draft: s.drafts.last().cloned(),
        last: s.round >= s.through && s.drafts.is_empty(),
    };
    advance(s, Phase::Wave(part));
    effects.push(Effect::Show(Event::Round {
        round: s.round,
        part,
        writer: s.writer,
        attacker,
    }));
    for seat in roster {
        let job = Job {
            key: Key {
                wave: s.wave,
                seat,
                retry: false,
            },
            part,
            round: s.round,
            attack: attacker == Some(seat),
            fault: None,
            kept: None,
        };
        effects.push(member(&job, "asking"));
        s.pending.insert(seat, job);
    }
    effects.extend(s.pending.values().cloned().map(Effect::Ask));
    barrier(s, part, effects);
}

fn advance(s: &mut State, phase: Phase) {
    // Two waves per u16 round, at most one replacement wave per lost seat, and a few gates.
    s.wave += 1;
    s.phase = phase;
}

fn barrier(s: &mut State, part: Part, effects: &mut Vec<Effect>) {
    if !s.pending.is_empty() {
        return;
    }
    for issue in s.issues.values_mut() {
        let lost_author =
            matches!(issue.against.target, Target::Point(seat, _) if s.dropped.contains_key(&seat));
        // Its author answered before leaving: whoever objected judges that first.
        let to_judge = part == Part::Reply
            && issue.trail.last().is_some_and(|reply| {
                reply.round == s.round && matches!(reply.verb, Verb::Change | Verb::Defend)
            });
        if issue.status == Status::Open
            && (lost_author && !to_judge || s.dropped.contains_key(&issue.by))
        {
            issue.status = Status::Referred;
            effects.push(objection(issue));
        }
    }
    match part {
        Part::Answer => {
            s.round = 2;
            enter(s, Part::Attack, effects);
        }
        Part::Attack | Part::Review => argument(s, effects),
        Part::Reply => enter(s, Part::Review, effects),
        Part::Write => {
            if s.drafts.is_empty() {
                enter(s, Part::Write, effects);
            } else {
                document(s, "draft", effects);
                enter(s, Part::Sign, effects);
            }
        }
        Part::Sign => {
            if outstanding(s).is_empty() {
                let rev = s.drafts.last().map(|draft| draft.rev);
                let end = if live(s).any(|seat| s.signed.get(&seat).copied() != rev) {
                    // Nobody objects, but somebody who is there did not sign.
                    End::Disputed
                } else if s
                    .issues
                    .values()
                    .any(|i| matches!(i.status, Status::Ruled(_)))
                {
                    End::Decided
                } else {
                    End::Agreed
                };
                finish(s, end, effects);
            } else if s
                .issues
                .values()
                .any(|issue| is_outstanding(issue) && issue.against.target != Target::WholeAnswer)
            {
                enter(s, Part::Repair, effects);
            } else {
                gate(s, Gate::AfterRepair, effects);
            }
        }
        Part::Repair => {
            // Each completed question produced a turn or a dropout. If the failed
            // repair used the last one, give the person the draft they already have.
            let repaired = s.drafts.len() > 1;
            if !repaired && s.turns.len() + s.dropped.len() < question_limit(s) {
                enter(s, Part::Repair, effects);
            } else {
                document(s, if repaired { "repaired" } else { "partial" }, effects);
                gate(s, Gate::AfterRepair, effects);
            }
        }
    }
}

fn question_limit(s: &State) -> usize {
    let rounds =
        usize::from(s.rules.rounds) + usize::from(s.extended) * usize::from(s.rules.more_rounds);
    // Answer, attack and sign, two waves per reply round, then one write and one repair.
    (2 * rounds - 1) * s.makers.len() + 2
}

fn argument(s: &mut State, effects: &mut Vec<Effect>) {
    if s.round < s.through && has_open(s) {
        reply(s, effects);
    } else if outstanding(s).is_empty() {
        if s.drafts.is_empty() {
            enter(s, Part::Write, effects);
        } else {
            finish(s, End::Disputed, effects);
        }
    } else {
        let stage = if s.drafts.is_empty() {
            Gate::BeforeDraft
        } else {
            Gate::AfterRepair
        };
        gate(s, stage, effects);
    }
}

fn reply(s: &mut State, effects: &mut Vec<Effect>) {
    s.round += 1;
    enter(s, Part::Reply, effects);
}

/// The member is out, and somebody else writes if it was the writer.
fn out(s: &mut State, job: &Job, why: Failure, effects: &mut Vec<Effect>) {
    let seat = job.key.seat;
    s.pending.remove(&seat);
    s.dropped.insert(seat, why);
    s.dropped_in.insert(seat, s.round);
    // Who is out does not stand behind the document any more.
    s.signed.remove(&seat);
    effects.push(Effect::Show(Event::Member {
        seat,
        part: job.part,
        state: "dropped".into(),
        reason: Some(why),
        message: s.filter_words.get(&seat).cloned(),
    }));
    if seat == s.writer {
        // All earlier writers have already dropped out.
        let writer = live(s).next();
        if let Some(writer) = writer {
            s.writer = writer;
        }
    }
}

fn fail(s: &mut State, job: &Job, why: Failure, effects: &mut Vec<Effect>) {
    out(s, job, why, effects);
    if s.makers.len() - s.dropped.len() < s.rules.least_to_go_on {
        cancel(s, effects);
        finish(s, End::TooFew, effects);
    } else {
        barrier(s, job.part, effects);
    }
}

/// What a member had said when the question for the rest failed still counts: an objection must not
/// vanish with its member. Half a proposal, document or repair does not count; there somebody else
/// takes over.
fn save(s: &mut State, job: &Job, effects: &mut Vec<Effect>) {
    if !matches!(
        job.part,
        Part::Attack | Part::Reply | Part::Review | Part::Sign
    ) {
        return;
    }
    let Some(turn) = job.kept.clone() else {
        return;
    };
    let plan = check_turn(s, job, &turn);
    if !plan.acts.is_empty() {
        accept(s, job, turn, plan, effects);
        // The caller says how it ended for this member.
        effects.pop();
    }
}

fn has_open(s: &State) -> bool {
    s.issues
        .values()
        .any(|issue| issue.status == Status::Open && issue.against.target != Target::WholeAnswer)
}

fn is_outstanding(issue: &Issue) -> bool {
    matches!(issue.status, Status::Open | Status::Referred)
}

fn outstanding(s: &State) -> Vec<No> {
    s.issues
        .values()
        .filter(|issue| is_outstanding(issue))
        .map(|issue| issue.no)
        .collect()
}

fn can_extend(s: &State, gate: Gate) -> bool {
    gate != Gate::OutOfMoney && !s.extended && s.rules.more_rounds > 0 && has_open(s)
}

/// After the repair the writer changes a sentence only in an answer to an objection. Once a member
/// accepts the new sentence for its objection, it stands in the document as a new revision.
fn take_agreed(s: &mut State) -> bool {
    let Some(mut draft) = s.drafts.last().cloned() else {
        return false;
    };
    let mut taken = false;
    for new in s.issues.values().filter_map(|i| i.accepted.as_ref()) {
        for (_, text) in &mut draft.sentences {
            if new.target == text.target && new.rev > text.rev {
                *text = new.clone();
                taken = true;
            }
        }
    }
    if taken {
        draft.rev += 1;
        draft.writer = s.writer;
        s.drafts.push(draft);
    }
    taken
}

fn gate(s: &mut State, stage: Gate, effects: &mut Vec<Effect>) {
    if take_agreed(s) {
        document(s, "repaired", effects);
    }
    advance(s, Phase::Person(stage));
    effects.push(Effect::Show(Event::Question {
        gate: s.wave,
        stage,
        open: outstanding(s),
        more: can_extend(s, stage),
    }));
    effects.push(Effect::Yield(s.wave, stage));
}

fn decide(s: &mut State, id: u32, choice: Choice, effects: &mut Vec<Effect>) -> Result<(), Fault> {
    let Phase::Person(stage) = s.phase else {
        return Err(fault("staleGate"));
    };
    if s.wave != id {
        return Err(fault("staleGate"));
    }
    match &choice {
        Choice::More if !can_extend(s, stage) => return Err(fault("noMoreRounds")),
        Choice::Decide(rulings)
            if rulings.is_empty()
                || rulings.values().any(|why| !nonblank(why))
                || rulings.keys().copied().ne(outstanding(s)) =>
        {
            return Err(fault("incompleteDecision"));
        }
        _ => {}
    }

    effects.push(Effect::Show(Event::Decision {
        gate: id,
        choice: choice.clone(),
    }));
    s.choices.push((id, choice.clone()));
    match choice {
        Choice::More => {
            s.extended = true;
            s.through = s.round + s.rules.more_rounds;
            reply(s, effects);
        }
        Choice::Decide(rulings) => {
            for (no, why) in rulings {
                if let Some(issue) = s.issues.get_mut(&no) {
                    issue.status = Status::Ruled(why);
                    effects.push(objection(issue));
                }
            }
            match stage {
                Gate::BeforeDraft => enter(s, Part::Write, effects),
                Gate::AfterRepair => finish(s, End::Decided, effects),
                Gate::OutOfMoney => finish(s, End::Money, effects),
            }
        }
    }
    Ok(())
}

fn member(job: &Job, state: &str) -> Effect {
    Effect::Show(Event::Member {
        seat: job.key.seat,
        part: job.part,
        state: state.into(),
        reason: None,
        message: None,
    })
}

fn objection(issue: &Issue) -> Effect {
    Effect::Show(Event::Objection {
        issue: issue.clone(),
    })
}

fn cancel(s: &mut State, effects: &mut Vec<Effect>) {
    effects.push(Effect::Cancel);
    for job in std::mem::take(&mut s.pending).into_values() {
        save(s, &job, effects);
        effects.push(member(&job, "cancelled"));
    }
}

fn names(s: &State) -> Vec<String> {
    (0..=Seat::MAX)
        .take(s.makers.len())
        .map(|seat| format!("Member {}", letter(seat)))
        .collect()
}

fn document(s: &State, status: &str, effects: &mut Vec<Effect>) {
    let (rev, writer) = s.drafts.last().map_or((0, s.writer), |d| (d.rev, d.writer));
    effects.push(Effect::Show(Event::Document {
        rev,
        writer,
        status: status.into(),
        text: super::text::document(s, &names(s)),
    }));
}

fn finish(s: &mut State, reason: End, effects: &mut Vec<Effect>) {
    take_agreed(s);
    s.phase = Phase::Done(reason);
    let status = match reason {
        End::Money | End::Stopped | End::TooFew => "partial",
        End::Safety => "stopped",
        _ => "final",
    };
    document(s, status, effects);
    let rev = s.drafts.last().map(|draft| draft.rev);
    effects.push(Effect::Show(Event::End {
        reason,
        outstanding: outstanding(s),
        dropped: s.dropped.keys().copied().collect(),
        // A council that a safety check stopped has no result that somebody stands behind.
        signed: s
            .signed
            .iter()
            .filter(|&(_, rev_signed)| s.safety.is_none() && Some(*rev_signed) == rev)
            .map(|(&seat, _)| seat)
            .collect(),
        safety: s.safety.clone().map(|safety| {
            let sentence = super::text::stopped(s, &safety, &names(s));
            (safety, format!("{sentence} {}", super::text::NO_RESULT))
        }),
    }));
    effects.push(Effect::End(reason));
}

fn nonblank(words: &str) -> bool {
    !words.trim().is_empty()
}

/// What of an answer counts. The rest of it changes nothing, and what it lacks is asked for once.
struct Plan {
    next: No,
    texts: BTreeMap<Target, Text>,
    issues: Vec<Issue>,
    draft: Option<Draft>,
    signed: Option<Rev>,
    acts: Vec<Act>,
    missing: Vec<String>,
    usable: bool,
}

/// Both answers of a member to one question. What the first one gave stays, except that a
/// section of the document that was written again counts as written last.
fn join(mut first: Turn, mut second: Turn, part: Part) -> Turn {
    if !first.unplaced_objections.is_empty() {
        let act = if part == Part::Sign {
            Act::Object
        } else {
            Act::Raise
        };
        second.acts.extend(
            second
                .unplaced_objections
                .drain(..)
                .filter(|why| nonblank(why))
                .map(|why| act(Target::WholeAnswer, why)),
        );
    }
    if first.full.is_empty() {
        // The first answer left an objection to clarify and had no usable records.
        return second;
    }
    let left = ANSWER_BYTES.saturating_sub(second.full.len() + 2);
    first.full.truncate(first.full.floor_char_boundary(left));
    first.full = format!("{}\n\n{}", first.full, second.full);
    first.unplaced = second.unplaced;
    first.acts.retain(|old| {
        !second
            .acts
            .iter()
            .any(|new| matches!((old, new), (Act::Sentence(a, _), Act::Sentence(b, _)) if a == b))
    });
    let repeated = |new: &Act| {
        first.acts.iter().any(|old| match (old, new) {
            (Act::Holds(a, ..), Act::Holds(b, ..)) => a == b,
            (Act::Raise(a, _), Act::Raise(b, _)) | (Act::Object(a, _), Act::Object(b, _)) => a == b,
            _ => false,
        })
    };
    let added: Vec<_> = second
        .acts
        .into_iter()
        .filter(|new| !repeated(new))
        .collect();
    first.acts.extend(added);
    first
}

fn check_turn(s: &State, job: &Job, turn: &Turn) -> Plan {
    let mut plan = Plan {
        next: s.next,
        texts: BTreeMap::new(),
        issues: Vec::new(),
        draft: None,
        signed: None,
        acts: Vec::new(),
        missing: turn.unplaced.clone(),
        usable: false,
    };
    let seat = job.key.seat;
    let mut assigned: BTreeMap<_, _> = s
        .frame
        .assigned
        .get(&seat)
        .into_iter()
        .flatten()
        .filter_map(|no| s.issues.get(no).map(|issue| (*no, issue)))
        .collect();
    let peers: Vec<_> = s
        .frame
        .seats
        .iter()
        .copied()
        .filter(|&other| other != seat)
        .collect();
    let nothing_asked = job.part == Part::Review && assigned.is_empty();
    let mut unnamed: BTreeSet<_> = peers.iter().copied().collect();
    let mut sentences = Vec::new();

    for act in &turn.acts {
        if plan.acts.contains(act) {
            continue;
        }
        let counts = match (job.part, act) {
            (Part::Attack | Part::Review, Act::Raise(Target::WholeAnswer, why))
            | (Part::Sign, Act::Object(Target::WholeAnswer, why))
                if job.key.retry =>
            {
                raise(s, &mut plan, job, Target::WholeAnswer, why)
            }
            (Part::Answer, Act::Point(words)) if nonblank(words) => index(plan.texts.len())
                .map(|n| {
                    let target = Target::Point(seat, n);
                    plan.texts.insert(target, first_text(target, words));
                })
                .is_some(),
            (Part::Attack, Act::Holds(other, checked, _)) if nonblank(checked) => {
                unnamed.remove(other);
                peers.contains(other)
            }
            (Part::Attack, Act::Raise(target @ Target::Point(other, _), why))
                if peers.contains(other) =>
            {
                let raised = raise(s, &mut plan, job, *target, why);
                if raised {
                    unnamed.remove(other);
                }
                raised
            }
            (Part::Reply, Act::Change(no, words, why)) if nonblank(why) => assigned
                .get(no)
                .and_then(|issue| edit(s, &mut plan, issue.against.target, words))
                .and_then(|text| assigned.remove(no).map(|issue| (issue, text)))
                .map(|(issue, text)| {
                    record(&mut plan, job, issue, Verb::Change, why, Some(text));
                })
                .is_some(),
            (Part::Reply, Act::Defend(no, why)) if nonblank(why) => assigned
                .remove(no)
                .map(|issue| record(&mut plan, job, issue, Verb::Defend, why, None))
                .is_some(),
            // Who both closes and keeps an objection keeps it.
            (Part::Review, Act::Close(no, why))
                if nonblank(why)
                    && !turn
                        .acts
                        .iter()
                        .any(|a| matches!(a, Act::Keep(n, _) if n == no)) =>
            {
                assigned
                    .remove(no)
                    .map(|issue| {
                        let text = frozen_text(s, issue.against.target).cloned();
                        record(&mut plan, job, issue, Verb::Close, why, text);
                    })
                    .is_some()
            }
            (Part::Review, Act::Keep(no, why)) if nonblank(why) => assigned
                .remove(no)
                .map(|issue| record(&mut plan, job, issue, Verb::Keep, why, None))
                .is_some(),
            (Part::Review, Act::Raise(target, why)) => {
                s.frame.changed.contains(target)
                    // The first live seat was the writer when this wave entered.
                    && s.frame
                        .seats
                        .first()
                        .is_some_and(|&writer| respondent(writer, *target) != seat)
                    && raise(s, &mut plan, job, *target, why)
            }
            (Part::Write, Act::Sentence(section, words)) if nonblank(words) => {
                sentences.push((*section, words));
                true
            }
            // Nobody signs beside an objection, not even beside one that could not be read.
            (Part::Sign, Act::Sign)
                if turn.unplaced.is_empty()
                    && !turn.acts.iter().any(|a| matches!(a, Act::Object(..)))
                    && !s
                        .frame
                        .issues
                        .iter()
                        .any(|i| i.by == seat && is_outstanding(i)) =>
            {
                plan.signed = s.frame.draft.as_ref().map(|draft| draft.rev);
                plan.signed.is_some()
            }
            (Part::Sign, Act::Object(target @ Target::Sentence(_), why)) => {
                raise(s, &mut plan, job, *target, why)
            }
            (Part::Repair, Act::Replace(target, words, why)) if nonblank(why) => {
                let contested: Vec<_> = assigned
                    .values()
                    .copied()
                    .filter(|issue| issue.against.target == *target)
                    .collect();
                if contested.is_empty() {
                    false
                } else if let Some(text) = edit(s, &mut plan, *target, words) {
                    for issue in contested {
                        assigned.remove(&issue.no);
                        let text = Some(text.clone());
                        record(&mut plan, job, issue, Verb::Replace, why, text);
                    }
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if counts {
            plan.acts.push(act.clone());
        }
    }

    match job.part {
        Part::Answer if plan.acts.is_empty() => plan
            .missing
            .push("Add your proposal: at least one !point | claim with its reason.".into()),
        Part::Attack => plan.missing.extend(unnamed.into_iter().map(|peer| {
            let peer = letter(peer);
            format!("Member {peer} has no record from you: add !raise {peer}1 | why, with the ID of the point, or !holds {peer} | what you checked | why it holds.")
        })),
        Part::Reply | Part::Review if !assigned.is_empty() => {
            let numbers: Vec<_> = assigned.keys().map(No::to_string).collect();
            let (what, first) = (numbers.join(", "), &numbers[0]);
            plan.missing.push(if job.part == Part::Reply {
                format!("Still without an answer from you: objection {what}. For each number add !change {first} | the whole new text | why, or !defend {first} | why. Objections to the same text get the same new text.")
            } else {
                format!("Still without a judgment from you: your objection {what}. For each number add !close {first} | what answered it, or !keep {first} | what still goes wrong.")
            });
        }
        Part::Write => {
            // The records may come in any order. The document has one.
            sentences.sort_by_key(|(section, _)| *section);
            let mut draft = Draft {
                rev: 1,
                writer: seat,
                sentences: Vec::new(),
            };
            for (section, words) in sentences {
                if let Some(n) = index(draft.sentences.len()) {
                    let text = first_text(Target::Sentence(n), words);
                    plan.texts.insert(text.target, text.clone());
                    draft.sentences.push((section, text));
                }
            }
            for (section, name) in [
                (Section::Decision, "decision"),
                (Section::Design, "design"),
                (Section::Build, "build"),
                (Section::Test, "test"),
            ] {
                if !draft.sentences.iter().any(|(there, _)| *there == section) {
                    plan.missing.push(format!(
                        "The document has no !{name}: add at least one !{name} | sentence."
                    ));
                }
            }
            plan.draft = (!draft.sentences.is_empty()).then_some(draft);
        }
        Part::Sign if plan.acts.is_empty() && plan.missing.is_empty() => plan.missing.push(
            "Your signature or your objection: add !sign alone on its line if you accept the whole text as it stands, or !object S1 | why, with the ID of the sentence.".into(),
        ),
        Part::Repair => {
            let left: BTreeSet<_> = assigned
                .values()
                .filter_map(|issue| match issue.against.target {
                    Target::Sentence(n) => Some(n),
                    Target::Point(..) | Target::WholeAnswer => None,
                })
                .collect();
            plan.missing.extend(left.into_iter().map(|n| {
                format!("Sentence S{n} is not changed yet: add !replace S{n} | the new sentence | why.")
            }));
            plan.draft = s.frame.draft.clone().filter(|_| !plan.acts.is_empty());
            if let Some(draft) = &mut plan.draft {
                draft.rev += 1;
                draft.writer = seat;
                for (_, sentence) in &mut draft.sentences {
                    if let Some(text) = plan.texts.get(&sentence.target) {
                        *sentence = text.clone();
                    }
                }
            }
        }
        _ => {}
    }
    // Who answers a request for a signature without one stays in the council, unsigned.
    plan.usable =
        !plan.acts.is_empty() || nothing_asked || job.part == Part::Sign && nonblank(&turn.line);
    plan
}

fn index(len: usize) -> Option<u16> {
    u16::try_from(len + 1).ok()
}

fn first_text(target: Target, words: &str) -> Text {
    Text {
        target,
        rev: 1,
        words: words.into(),
    }
}

fn frozen_text(s: &State, target: Target) -> Option<&Text> {
    s.frame.texts.iter().find(|text| text.target == target)
}

/// The new words of a point or a sentence. In one answer a text changes only once.
fn edit(s: &State, plan: &mut Plan, target: Target, words: &str) -> Option<Text> {
    if let Some(text) = plan.texts.get(&target) {
        return (text.words == words).then(|| text.clone());
    }
    let old = frozen_text(s, target)?;
    if !nonblank(words)
        || s.versions.iter().any(|text| {
            text.target == target && text.words.split_whitespace().eq(words.split_whitespace())
        })
    {
        return None;
    }
    let text = Text {
        target,
        rev: old.rev.checked_add(1)?,
        words: words.into(),
    };
    plan.texts.insert(target, text.clone());
    Some(text)
}

fn raise(s: &State, plan: &mut Plan, job: &Job, target: Target, why: &str) -> bool {
    let seat = job.key.seat;
    let against = if target == Target::WholeAnswer {
        Text {
            target,
            rev: s.frame.draft.as_ref().map_or(0, |draft| draft.rev),
            words: String::new(),
        }
    } else if let Some(against) = frozen_text(s, target) {
        against.clone()
    } else {
        return false;
    };
    let Some(next) = plan.next.checked_add(1) else {
        return false;
    };
    if !nonblank(why)
        || s.frame.issues.iter().any(|issue| {
            issue.by == seat
                && issue.against.target == target
                && issue.against.rev == against.rev
                && (target != Target::WholeAnswer || issue.why == why)
        })
    {
        return false;
    }
    plan.issues.push(Issue {
        no: plan.next,
        by: seat,
        against,
        why: why.into(),
        status: Status::Open,
        accepted: None,
        trail: vec![movement(job, Verb::Raise, why, None)],
    });
    plan.next = next;
    true
}

fn movement(job: &Job, verb: Verb, why: &str, proposed: Option<Text>) -> Move {
    Move {
        round: job.round,
        who: job.key.seat,
        verb,
        why: why.into(),
        proposed,
    }
}

fn record(
    plan: &mut Plan,
    job: &Job,
    issue: &Issue,
    verb: Verb,
    why: &str,
    mut text: Option<Text>,
) {
    let mut issue = issue.clone();
    if verb == Verb::Close {
        issue.status = Status::Closed(why.into());
        issue.accepted = text.take();
    }
    issue.trail.push(movement(job, verb, why, text));
    plan.issues.push(issue);
}

fn accept(s: &mut State, job: &Job, mut turn: Turn, plan: Plan, effects: &mut Vec<Effect>) {
    let seat = job.key.seat;
    s.pending.remove(&seat);
    s.next = plan.next;
    s.versions.extend(plan.texts.into_values());
    turn.acts = plan.acts;
    turn.unplaced.clear();
    turn.unplaced_objections.clear();
    effects.push(Effect::Show(Event::Line {
        round: job.round,
        seat,
        part: job.part,
        line: turn.line.clone(),
        full: turn.full.clone(),
    }));
    s.turns.push((job.key, job.part, turn));
    for issue in plan.issues {
        effects.push(objection(&issue));
        s.issues.insert(issue.no, issue);
    }
    if let Some(draft) = plan.draft {
        s.drafts.push(draft);
    }
    let status = if let Some(rev) = plan.signed {
        s.signed.insert(seat, rev);
        "signed"
    } else if job.part == Part::Sign {
        "objected"
    } else {
        "done"
    };
    effects.push(member(job, status));
}

#[cfg(test)]
mod tests {
    use super::*;

    const A1: Target = Target::Point(0, 1);
    const B1: Target = Target::Point(1, 1);
    const S1: Target = Target::Sentence(1);

    fn start(makers: &[u16]) -> State {
        let (s, effects) = begin(Rules::default(), makers.to_vec()).unwrap();
        shows_before_asks(&effects);
        assert_eq!(s.phase, Phase::Wave(Part::Answer));
        s
    }

    fn turn(acts: Vec<Act>) -> Turn {
        Turn {
            line: "I checked the example.".into(),
            full: "I checked the example and its assumptions.".into(),
            acts,
            ..Turn::default()
        }
    }

    fn answer(s: &mut State, seat: Seat, acts: Vec<Act>) -> Vec<Effect> {
        step(s, Input::Answer(s.pending[&seat].key, Ok(turn(acts)))).unwrap()
    }

    fn lose(s: &mut State, seat: Seat) -> Vec<Effect> {
        step(s, Input::Failed(s.pending[&seat].key, Failure::Timeout)).unwrap()
    }

    fn refuse(s: &mut State, input: Input) {
        let before = s.clone();
        assert!(step(s, input).is_err());
        assert_eq!(*s, before);
    }

    fn shows_before_asks(effects: &[Effect]) {
        let mut asking = false;
        for effect in effects {
            match effect {
                Effect::Ask(_) => asking = true,
                Effect::Show(_) => assert!(!asking),
                _ => {}
            }
        }
    }

    fn assignments(s: &State, seat: Seat) -> impl Iterator<Item = No> + '_ {
        s.frame.assigned.get(&seat).into_iter().flatten().copied()
    }

    fn holds(seat: Seat) -> Act {
        Act::Holds(seat, "the sample".into(), "the counts agree".into())
    }

    fn raise_act(target: Target) -> Act {
        Act::Raise(target, "the example omits a case".into())
    }

    fn close(no: No) -> Act {
        Act::Close(no, "the reply covers the missing case".into())
    }

    fn keep(no: No) -> Act {
        Act::Keep(no, "the case is still missing".into())
    }

    fn rulings(s: &State) -> Choice {
        Choice::Decide(
            outstanding(s)
                .into_iter()
                .map(|no| (no, "Use the fallback.".into()))
                .collect(),
        )
    }

    fn rule(s: &mut State) -> Vec<Effect> {
        let input = Input::Person(s.wave, rulings(s));
        step(s, input).unwrap()
    }

    fn refuse_choice(s: &mut State, choice: Choice) {
        let input = Input::Person(s.wave, choice);
        refuse(s, input);
    }

    fn ordinary(s: &State, job: &Job) -> Vec<Act> {
        let seat = job.key.seat;
        match job.part {
            Part::Answer => vec![Act::Point("Cover the common case.".into())],
            Part::Attack => s
                .frame
                .seats
                .iter()
                .copied()
                .filter(|&peer| peer != seat)
                .map(holds)
                .collect(),
            Part::Reply => assignments(s, seat)
                .map(|no| Act::Defend(no, "The case fits.".into()))
                .collect(),
            Part::Review => assignments(s, seat)
                .map(|no| Act::Keep(no, "The case still fails.".into()))
                .collect(),
            Part::Write => [
                (Section::Decision, "Choose a fallback."),
                (Section::Design, "Use a spare slot."),
                (Section::Build, "Add a table."),
                (Section::Test, "Check what happens when full."),
            ]
            .into_iter()
            .map(|(section, words)| Act::Sentence(section, words.into()))
            .collect(),
            Part::Sign => vec![Act::Sign],
            Part::Repair => assignments(s, seat)
                .map(|no| s.issues[&no].against.target)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|target| {
                    Act::Replace(
                        target,
                        "Use a bounded fallback.".into(),
                        "Cover both cases.".into(),
                    )
                })
                .collect(),
        }
    }

    fn play_wave(s: &mut State) {
        assert!(matches!(s.phase, Phase::Wave(_)));
        let wave = s.wave;
        while s.wave == wave {
            let Some(job) = s.pending.values().next() else {
                break;
            };
            let seat = job.key.seat;
            answer(s, seat, ordinary(s, job));
        }
    }

    fn challenged(raisers: &[Seat]) -> State {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        assert_eq!(s.phase, Phase::Wave(Part::Attack));
        assert_eq!(
            s.pending.values().find(|job| job.attack).unwrap().key.seat,
            2
        );
        for &seat in raisers {
            let mut acts = ordinary(&s, &s.pending[&seat]);
            acts[0] = raise_act(A1);
            answer(&mut s, seat, acts);
        }
        play_wave(&mut s);
        assert_eq!(s.phase, Phase::Wave(Part::Reply));
        s
    }

    fn at_repair(s: &mut State, objector: Seat) {
        assert_eq!(s.phase, Phase::Wave(Part::Sign));
        answer(
            s,
            objector,
            vec![Act::Object(S1, "Specify the fallback.".into())],
        );
        play_wave(s);
        assert_eq!(s.phase, Phase::Wave(Part::Repair));
    }

    fn rendered(effects: &[Effect]) -> &str {
        effects
            .iter()
            .find_map(|effect| match effect {
                Effect::Show(Event::Document { text, .. }) => Some(text.as_str()),
                _ => None,
            })
            .unwrap()
    }

    fn raw_answer(s: &mut State, seat: Seat, words: &str) -> Vec<Effect> {
        let job = &s.pending[&seat];
        let turn = super::super::read::parse(words, job, &s.frame);
        step(s, Input::Answer(job.key, turn)).unwrap()
    }

    #[test]
    fn a_conditional_close_keeps_the_objection_and_the_reason() {
        for why in [
            "once S3 changes",
            "This is resolved only if S2 changes",
            "if the case is covered",
        ] {
            let mut s = challenged(&[1]);
            play_wave(&mut s);
            assert_eq!(s.phase, Phase::Wave(Part::Review));
            raw_answer(&mut s, 1, &format!("!close 1 | {why}"));
            let issue = &s.issues[&1];
            assert_eq!(issue.status, Status::Open, "{why}");
            let reply = issue.trail.last().unwrap();
            assert_eq!((reply.verb, reply.why.as_str()), (Verb::Keep, why));
            assert!(!s.pending.get(&1).is_some_and(|job| job.key.retry));
        }
        let mut s = challenged(&[1]);
        play_wave(&mut s);
        let why = "The fallback now runs if the slot is full.";
        raw_answer(&mut s, 1, &format!("!close 1 | {why}"));
        assert_eq!(s.issues[&1].status, Status::Closed(why.into()));
    }

    #[test]
    fn a_signature_in_a_lazy_quote_is_asked_for_again() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        raw_answer(&mut s, 2, "> Member B wrote:\n!sign");
        assert!(s.pending.get(&2).is_some_and(|job| job.key.retry));
        assert!(!s.signed.contains_key(&2));
        raw_answer(&mut s, 2, "> Member B wrote:\n\n!sign");
        assert!(s.signed.contains_key(&2));
    }

    #[test]
    fn an_objection_unplaced_twice_stays_open_against_the_whole_answer() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        for seat in [0, 1, 3] {
            answer(&mut s, seat, vec![Act::Sign]);
        }
        raw_answer(&mut s, 2, "!object S99 | The example omits a case.");
        assert!(s.pending[&2].key.retry);
        assert!(s.issues.is_empty());
        let effects = raw_answer(&mut s, 2, "!object S99 | The fallback omits a case.");
        assert!(effects.iter().any(|effect| matches!(
            effect, Effect::Show(Event::Question { open, .. }) if open == &[1]
        )));
        assert_eq!(s.issues[&1].status, Status::Open);
        assert_eq!(s.issues[&1].why, "The fallback omits a case.");
        let effects = step(&mut s, Input::Stop).unwrap();
        assert!(effects.iter().any(|effect| matches!(
            effect, Effect::Show(Event::End { outstanding, .. }) if outstanding == &[1]
        )));
        assert!(
            rendered(&effects).contains(
                "Objection 1 is still open (the whole answer). The fallback omits a case."
            )
        );
    }

    #[test]
    fn a_retry_can_name_a_point_or_keep_the_objection_against_the_whole_answer() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        for seat in [0, 1, 3] {
            let acts = ordinary(&s, &s.pending[&seat]);
            answer(&mut s, seat, acts);
        }
        raw_answer(&mut s, 2, "!raise A99 | The fallback omits a case.");
        assert!(s.pending[&2].key.retry);
        assert!(s.pending[&2].kept.as_ref().unwrap().acts.is_empty());
        let mut clarified = reload(&s);
        raw_answer(&mut clarified, 2, "!raise A1 | The fallback omits a case.");
        assert_eq!(clarified.issues.len(), 1);
        assert_eq!(clarified.issues[&1].against.target, A1);

        raw_answer(&mut s, 2, "!raise A99 | The fallback omits a case.");
        assert_eq!(s.issues.len(), 1);
        assert_eq!(s.issues[&1].against.target, Target::WholeAnswer);
        assert_eq!(s.phase, Phase::Person(Gate::BeforeDraft));
        assert!(s.dropped.is_empty());
    }

    #[test]
    fn a_decision_after_repair_goes_before_the_draft() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        at_repair(&mut s, 1);
        play_wave(&mut s);
        let choice = Choice::Decide([(1, "Keep the slot empty.".into())].into());
        let gate = s.wave;
        let effects = step(&mut s, Input::Person(gate, choice.clone())).unwrap();
        let document = rendered(&effects);
        assert!(
            document
                .starts_with("# Decision\n\nYour decision on objection 1: Keep the slot empty.")
        );
        let precedes = document
            .find("Follow your decision wherever it differs from the draft.")
            .unwrap();
        assert!(precedes < document.find("Use a bounded fallback.").unwrap());

        let mut earlier = challenged(&[1]);
        while matches!(earlier.phase, Phase::Wave(Part::Reply | Part::Review)) {
            play_wave(&mut earlier);
        }
        assert_eq!(earlier.phase, Phase::Person(Gate::BeforeDraft));
        let gate = earlier.wave;
        step(&mut earlier, Input::Person(gate, choice)).unwrap();
        play_wave(&mut earlier);
        assert!(
            super::super::text::document(&earlier, &names(&earlier))
                .starts_with("# Decision\n\nChoose a fallback.")
        );
    }

    #[test]
    fn agreement_names_the_signers_and_who_dropped_out() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        lose(&mut s, 2);
        let mut s = reload(&s);
        play_wave(&mut s);
        play_wave(&mut s);
        answer(&mut s, 0, vec![Act::Sign]);
        answer(&mut s, 1, vec![Act::Sign]);
        let effects = answer(&mut s, 3, vec![Act::Sign]);
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Show(Event::End { reason: End::Agreed, signed, dropped, .. })
                if signed == &[0, 1, 3] && dropped == &[2]
        )));
        let doc = rendered(&effects);
        assert!(doc.contains("Signed by Member A, Member B and Member D."));
        assert!(doc.contains("Member C dropped out in round 2 — no answer in time."));
    }

    #[test]
    fn signatures_belong_to_the_draft_that_was_signed() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        at_repair(&mut s, 3);
        play_wave(&mut s);
        let effects = rule(&mut s);
        let doc = rendered(&effects);
        assert!(doc.contains("Revision 2."));
        assert!(doc.contains("No one signed this revision."));
        assert!(doc.contains("Member A, Member B and Member C signed the earlier revision 1."));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Show(Event::End { reason: End::Decided, signed, .. }) if signed.is_empty()
        )));
    }

    #[test]
    fn no_objections_yet_until_the_checks_finish() {
        let mut before = start(&[0, 0, 1, 1]);
        let effects = step(&mut before, Input::Stop).unwrap();
        assert!(rendered(&effects).contains("No objection had been raised yet."));

        let mut during = start(&[0, 0, 1, 1]);
        play_wave(&mut during);
        let acts = ordinary(&during, &during.pending[&0]);
        answer(&mut during, 0, acts);
        let mut after = during.clone();
        let effects = step(&mut during, Input::Stop).unwrap();
        assert!(rendered(&effects).contains("No objection had been raised yet."));
        play_wave(&mut after);
        let effects = step(&mut after, Input::Stop).unwrap();
        assert!(rendered(&effects).contains("Nobody objected."));
    }

    #[test]
    fn the_document_shows_other_members_checks_alongside_an_objection() {
        let s = challenged(&[1]);
        let doc = super::super::text::document(&s, &[]);
        let a = doc.split_once("### Member A’s answer").unwrap().1;
        let a = a.split_once("### Member B’s answer").unwrap().0;
        let (_, after) = a.split_once("Member B objected to A1").unwrap();
        assert!(
            after.contains("Member C said the original answer held. the sample — the counts agree")
        );
    }

    #[test]
    fn stopping_during_replies_shows_the_latest_accepted_point() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        for (seat, target) in [(1, A1), (2, B1)] {
            let mut acts = ordinary(&s, &s.pending[&seat]);
            let Target::Point(peer, _) = target else {
                unreachable!();
            };
            *acts.iter_mut().find(|act| **act == holds(peer)).unwrap() = raise_act(target);
            answer(&mut s, seat, acts);
        }
        play_wave(&mut s);
        let no = assignments(&s, 0).next().unwrap();
        answer(
            &mut s,
            0,
            vec![Act::Change(
                no,
                "Use the new wording".into(),
                "It covers the case".into(),
            )],
        );
        assert_eq!(s.pending.keys().copied().collect::<Vec<_>>(), [1]);
        let effects = step(&mut s, Input::Stop).unwrap();
        let doc = rendered(&effects);
        assert!(doc.contains("A1: Use the new wording"));
        assert!(!doc.contains("A1: Cover the common case"));
        assert!(doc.contains("> Cover the common case"));
    }

    #[test]
    fn only_the_raiser_closes() {
        let mut s = challenged(&[1, 2]);
        play_wave(&mut s);
        let ledger = s.issues.clone();
        answer(&mut s, 2, vec![close(2), close(1)]);
        assert_eq!(s.turns.last().unwrap().2.acts, [close(2)]);
        assert_eq!(s.issues[&1].status, Status::Open);
        assert!(matches!(s.issues[&2].status, Status::Closed(_)));
        answer(&mut s, 1, vec![Act::Close(1, " \t".into())]);
        assert_eq!(s.issues[&1], ledger[&1]);
        answer(&mut s, 1, vec![close(1)]);
        assert_eq!(s.issues[&1].trail.last().unwrap().who, 1);
        assert!(matches!(s.issues[&1].status, Status::Closed(_)));
        assert_eq!(s.phase, Phase::Wave(Part::Write));
    }

    #[test]
    fn the_same_objection_twice_in_one_answer_is_one_objection() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        assert_eq!(s.phase, Phase::Wave(Part::Attack));
        let seat = s
            .pending
            .values()
            .find(|job| job.attack)
            .map(|job| job.key.seat)
            .unwrap();
        let mut acts: Vec<_> = s
            .frame
            .seats
            .iter()
            .copied()
            .filter(|&peer| peer != seat)
            .map(holds)
            .collect();
        acts.push(raise_act(A1));
        acts.push(raise_act(A1));
        answer(&mut s, seat, acts);
        assert_eq!(
            s.issues.len(),
            1,
            "one answer that raises the same point twice must give one objection, not two; two means the duplicate check of check_turn no longer holds"
        );
        assert_eq!(
            s.next, 2,
            "the second identical !raise must not use up an objection number"
        );
        assert_eq!(
            s.issues[&1].trail.len(),
            1,
            "the objection must show one raise in its trail, not the same raise twice"
        );
    }

    #[test]
    fn two_answers_without_anything_usable_and_the_member_is_out() {
        let mut s = start(&[0, 0, 1, 1]);
        let key = s.pending[&0].key;
        let frame = s.frame.clone();
        let fault = fault("wrongForm");
        let effects = step(&mut s, Input::Answer(key, Err(fault.clone()))).unwrap();
        let retry = &s.pending[&0];
        assert_eq!(retry.key, Key { retry: true, ..key });
        let asked = &retry.fault.as_ref().unwrap().0;
        assert!(asked.starts_with("wrongForm") && asked.contains("!point"));
        assert_eq!(effects.last(), Some(&Effect::Ask(retry.clone())));
        assert_eq!(s.frame, frame);
        refuse(
            &mut s,
            Input::Answer(key, Ok(turn(vec![Act::Point("A claim.".into())]))),
        );
        let retry = s.pending[&0].key;
        let effects = step(&mut s, Input::Answer(retry, Err(fault))).unwrap();
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Ask(_)))
        );
        assert_eq!(s.dropped.get(&0), Some(&Failure::Invalid));
        assert!(s.turns.is_empty() && s.versions.is_empty());
        play_wave(&mut s);
        assert_eq!(s.frame.seats, [1, 2, 3]);
        assert_eq!(s.writer, 1);
    }

    #[test]
    fn new_objections_only_against_changed_words() {
        let mut s = challenged(&[1, 2]);
        let change =
            |no, words: &str| Act::Change(no, words.into(), "Cover the missed case.".into());
        let before = s.clone();
        answer(
            &mut s,
            0,
            vec![
                change(1, "One replacement."),
                change(2, "Different replacement."),
            ],
        );
        assert_eq!(s.versions, before.versions);
        assert_eq!(s.issues, before.issues);
        answer(
            &mut s,
            0,
            vec![change(1, "One replacement."), change(2, "One replacement.")],
        );
        assert_eq!(s.frame.changed, [A1]);
        assert_eq!(
            s.versions.iter().filter(|text| text.target == A1).count(),
            2
        );

        answer(&mut s, 2, vec![close(2), raise_act(B1), raise_act(A1)]);
        assert_eq!(s.next, 4);
        assert_eq!(s.issues[&3].against.rev, 2);
        assert_eq!(s.issues[&3].against.words, "One replacement.");
        answer(&mut s, 1, vec![close(1)]);
        play_wave(&mut s);
        assert_eq!(s.issues[&1].against, before.issues[&1].against);
        assert_eq!(s.frame.assigned[&0], [3]);

        for words in ["One  replacement.", " Cover the common case. "] {
            let mut copy = s.clone();
            answer(&mut copy, 0, vec![change(3, words)]);
            assert_eq!(copy.versions, s.versions);
            assert_eq!(copy.issues, s.issues);
            assert!(copy.pending[&0].key.retry);
        }
        play_wave(&mut s);
        // Nothing changed: only the raiser is asked, and a new objection counts for nothing.
        assert!(s.frame.changed.is_empty());
        assert!(s.pending.keys().eq([&2]));
        answer(
            &mut s,
            2,
            vec![Act::Keep(3, "It still fails.".into()), raise_act(A1)],
        );
        assert_eq!(s.next, 4);
    }

    /// The same answer twice, so that what it lacks stays missing.
    fn twice(s: &mut State, seat: Seat, acts: Vec<Act>) -> Vec<Effect> {
        answer(s, seat, acts.clone());
        assert!(s.pending[&seat].key.retry, "asked for what is missing");
        answer(s, seat, acts)
    }

    #[test]
    fn only_what_is_missing_is_asked_for_and_both_answers_count() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        answer(&mut s, 0, vec![raise_act(B1), holds(2)]);
        let retry = &s.pending[&0];
        let asked = &retry.fault.as_ref().unwrap().0;
        assert!(asked.contains("Member D has no record from you: add !raise D1"));
        assert!(!asked.contains("Member B") && !asked.contains("Member C"));
        assert_eq!(retry.kept.as_ref().unwrap().acts, [raise_act(B1), holds(2)]);
        // It says the first thing again in other words. That is no second objection.
        let again = Act::Raise(B1, "the example leaves out a case".into());
        answer(&mut s, 0, vec![again, holds(2), holds(3)]);
        let (_, _, turn) = s.turns.last().unwrap();
        assert_eq!(turn.acts, [raise_act(B1), holds(2), holds(3)]);
        assert_eq!(turn.full.matches("I checked the example").count(), 2);
        assert_eq!(s.next, 2);

        // Nothing at all in the second answer: the first one still counts.
        answer(&mut s, 1, vec![holds(0)]);
        let key = s.pending[&1].key;
        step(&mut s, Input::Answer(key, Err(fault("nothing")))).unwrap();
        assert_eq!(s.turns.last().unwrap().2.acts, [holds(0)]);
        assert!(s.dropped.is_empty());
        let doc = super::super::text::document(&s, &[]);
        assert!(doc.contains("Member B said nothing about this answer."));
    }

    #[test]
    fn an_objection_outlives_the_failed_question_for_the_rest() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        answer(&mut s, 0, vec![raise_act(B1), holds(2)]);
        assert!(s.pending[&0].key.retry && s.issues.is_empty());

        let mut lost = s.clone();
        let effects = lose(&mut lost, 0);
        let states: Vec<_> = effects
            .iter()
            .filter_map(|effect| match effect {
                Effect::Show(Event::Member { state, .. }) => Some(state.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(states, ["dropped"]);
        play_wave(&mut lost);
        assert_eq!(lost.issues[&1].by, 0);
        assert_eq!(lost.issues[&1].status, Status::Referred);
        while matches!(lost.phase, Phase::Wave(_)) {
            play_wave(&mut lost);
        }
        assert_eq!(lost.phase, Phase::Person(Gate::BeforeDraft));

        let mut broke = s.clone();
        step(&mut broke, Input::Money).unwrap();
        assert_eq!(outstanding(&broke), [1]);
        assert_eq!(broke.phase, Phase::Person(Gate::OutOfMoney));

        step(&mut s, Input::Stop).unwrap();
        assert_eq!(outstanding(&s), [1]);
    }

    #[test]
    fn an_answer_of_a_member_that_left_is_judged_before_the_person_is_asked() {
        let mut s = challenged(&[1, 2]);
        let change = Act::Change(1, "Use the new wording".into(), "It covers it".into());
        answer(&mut s, 0, vec![change]);
        assert!(s.pending[&0].key.retry, "number 2 is asked for");
        lose(&mut s, 0);
        assert_eq!(s.phase, Phase::Wave(Part::Review));
        assert_eq!(s.issues[&1].status, Status::Open);
        assert_eq!(s.issues[&2].status, Status::Referred, "nobody answered it");
        assert!(s.frame.assigned[&1].contains(&1));

        let mut kept = s.clone();
        answer(&mut s, 1, vec![close(1)]);
        assert!(matches!(s.issues[&1].status, Status::Closed(_)));
        answer(&mut kept, 1, vec![Act::Keep(1, "It does not.".into())]);
        play_wave(&mut kept);
        assert_eq!(kept.issues[&1].status, Status::Referred);
    }

    #[test]
    fn a_missing_answer_or_judgment_leaves_the_objection_open() {
        let mut s = challenged(&[1, 2]);
        twice(&mut s, 0, vec![Act::Defend(2, "It fits.".into())]);
        assert_eq!(s.phase, Phase::Wave(Part::Review));
        // Nobody replied to number 1, so nobody judges it.
        assert_eq!(s.frame.assigned, [(2, vec![2])].into());
        answer(&mut s, 2, vec![]);
        let key = s.pending[&2].key;
        assert!(key.retry);
        answer(&mut s, 2, vec![close(1)]);
        assert!(s.dropped.contains_key(&2), "twice nothing usable");
        play_wave(&mut s);
        assert_eq!(s.issues[&1].status, Status::Open);
        assert_eq!(s.issues[&2].status, Status::Referred);

        // Who both closes and keeps keeps.
        let mut s = challenged(&[1, 2]);
        play_wave(&mut s);
        let keep = Act::Keep(2, "It still fails.".into());
        answer(&mut s, 2, vec![close(2), keep.clone()]);
        assert_eq!(s.turns.last().unwrap().2.acts, [keep]);
        // One judgment of two is missing and stays missing.
        let mut s = challenged(&[1]);
        let mut both = s.issues[&1].clone();
        both.no = 2;
        s.issues.insert(2, both);
        s.next = 3;
        s.frame.assigned.get_mut(&0).unwrap().push(2);
        play_wave(&mut s);
        assert_eq!(s.frame.assigned[&1], [1, 2]);
        twice(&mut s, 1, vec![close(1)]);
        assert!(matches!(s.issues[&1].status, Status::Closed(_)));
        assert_eq!(s.issues[&2].status, Status::Open);
        assert_eq!(s.phase, Phase::Wave(Part::Reply));
    }

    #[test]
    fn nothing_is_agreed_while_somebody_there_did_not_sign() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        for seat in 0..3 {
            answer(&mut s, seat, vec![Act::Sign]);
        }
        let effects = twice(&mut s, 3, vec![]);
        assert!(s.dropped.is_empty());
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Show(Event::End { reason: End::Disputed, outstanding, signed, .. })
                if outstanding.is_empty() && signed == &[0, 1, 2]
        )));
        let doc = rendered(&effects);
        assert!(doc.contains("Signed by Member A, Member B and Member C."));
        assert!(doc.contains("Member D did not sign."));
    }

    #[test]
    fn nobody_signs_beside_an_objection() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        let object = Act::Object(S1, "Specify the fallback.".into());
        answer(&mut s, 1, vec![Act::Sign, object.clone()]);
        assert_eq!(s.turns.last().unwrap().2.acts, [object]);
        // One objection could not be read. The member is asked before its signature counts.
        let mut unread = turn(vec![Act::Sign]);
        unread.unplaced.push("Which sentence?".into());
        let key = s.pending[&2].key;
        step(&mut s, Input::Answer(key, Ok(unread.clone()))).unwrap();
        assert!(s.pending[&2].key.retry);
        let mut signs = s.clone();
        answer(&mut signs, 2, vec![Act::Sign]);
        assert!(signs.signed.contains_key(&2));
        let key = s.pending[&2].key;
        step(&mut s, Input::Answer(key, Ok(unread))).unwrap();
        assert!(!s.signed.contains_key(&2) && s.dropped.is_empty());
    }

    #[test]
    fn a_document_with_a_gap_is_kept_and_an_empty_one_gets_another_writer() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        play_wave(&mut s);
        let sentence = |section, words: &str| Act::Sentence(section, words.into());
        let mut full = s.clone();
        answer(
            &mut full,
            0,
            vec![
                sentence(Section::Test, "Check it."),
                sentence(Section::Decision, "Do it."),
                sentence(Section::Design, "Old."),
            ],
        );
        let asked = &full.pending[&0].fault.as_ref().unwrap().0;
        assert!(asked.contains("no !build") && !asked.contains("!design"));
        answer(
            &mut full,
            0,
            vec![
                sentence(Section::Build, "Make it."),
                sentence(Section::Design, "New."),
            ],
        );
        let words: Vec<_> = full.drafts[0]
            .sentences
            .iter()
            .map(|(_, text)| (text.target, text.words.as_str()))
            .collect();
        assert_eq!(
            words,
            [
                (Target::Sentence(1), "Do it."),
                (Target::Sentence(2), "New."),
                (Target::Sentence(3), "Make it."),
                (Target::Sentence(4), "Check it."),
            ]
        );

        let mut gap = s.clone();
        let effects = twice(&mut gap, 0, vec![sentence(Section::Decision, "Do it.")]);
        assert_eq!(gap.phase, Phase::Wave(Part::Sign));
        assert!(rendered(&effects).contains("The writer left this part out."));

        twice(&mut s, 0, vec![]);
        assert_eq!(s.dropped[&0], Failure::Invalid);
        assert_eq!(s.pending[&1].part, Part::Write);
    }

    #[test]
    fn a_repair_with_a_gap_leaves_the_other_sentence_as_it_was() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        let s2 = Target::Sentence(2);
        let object = |target| Act::Object(target, "Specify it.".into());
        answer(&mut s, 1, vec![object(S1), object(s2)]);
        play_wave(&mut s);
        let replace = |target| Act::Replace(target, "Better.".into(), "It says how.".into());
        // Nobody contested the third sentence.
        twice(&mut s, 0, vec![replace(s2), replace(Target::Sentence(3))]);
        assert_eq!(s.phase, Phase::Person(Gate::AfterRepair));
        let changed: Vec<_> = s.drafts[1]
            .sentences
            .iter()
            .map(|(_, text)| text.rev)
            .collect();
        assert_eq!(changed, [1, 2, 1, 1]);
        assert_eq!(outstanding(&s), [1, 2]);
        assert!(s.dropped.is_empty());
    }

    #[test]
    fn no_number_is_ever_lost() {
        let mut s = challenged(&[2, 1]);
        assert_eq!((s.issues[&1].by, s.issues[&2].by), (2, 1));
        let originals = s.issues.clone();
        // Nobody is left to answer, so there is nothing to review either.
        lose(&mut s, 0);
        assert_eq!(s.phase, Phase::Person(Gate::BeforeDraft));
        assert!(s.issues.values().all(|i| i.status == Status::Referred));
        refuse_choice(&mut s, Choice::More);
        refuse_choice(&mut s, Choice::Decide(BTreeMap::new()));
        refuse_choice(&mut s, Choice::Decide([(1, "Use this.".into())].into()));
        refuse_choice(
            &mut s,
            Choice::Decide([(1, "Use this.".into()), (2, " ".into())].into()),
        );
        rule(&mut s);
        for (no, original) in originals {
            let issue = &s.issues[&no];
            assert_eq!(issue.against, original.against);
            assert_eq!(issue.why, original.why);
            assert_eq!(issue.trail, original.trail);
            assert!(matches!(issue.status, Status::Ruled(_)));
        }
        assert_eq!(s.next, 3);
        assert_eq!(s.phase, Phase::Wave(Part::Write));
    }

    #[test]
    fn a_failed_writer_is_followed_by_the_next() {
        let mut s = start(&[0, 0, 1, 1, 0]);
        play_wave(&mut s);
        play_wave(&mut s);
        assert_eq!(s.pending[&0].part, Part::Write);
        let old = s.pending[&0].key;
        let effects = lose(&mut s, 0);
        assert!(s.pending[&1].key.wave > old.wave);
        shows_before_asks(&effects);
        refuse(&mut s, Input::Answer(old, Ok(turn(Vec::new()))));
        play_wave(&mut s);
        assert_eq!(s.drafts[0].writer, 1);
        at_repair(&mut s, 1);

        lose(&mut s, 1);
        assert_eq!(s.pending[&2].part, Part::Repair);
        assert_eq!(s.issues[&1].status, Status::Referred);
        play_wave(&mut s);
        assert_eq!(s.drafts[1].writer, 2);
        assert_eq!(s.phase, Phase::Person(Gate::AfterRepair));
        assert_eq!(s.issues[&1].status, Status::Referred);
        assert!(s.signed.values().all(|rev| *rev == 1));
        let effects = rule(&mut s);
        assert!(effects.iter().any(|effect|
            matches!(effect, Effect::Show(Event::End { reason: End::Decided, signed, .. }) if signed.is_empty())
        ));
    }

    #[test]
    fn three_go_on_and_two_do_not() {
        let mut s = start(&[0, 1, 0, 0]);
        lose(&mut s, 1);
        play_wave(&mut s);
        assert_eq!(s.pending.len(), 3);
        assert!(s.pending.values().all(|job| !job.attack));
        let key = s.pending[&3].key;
        let effects = lose(&mut s, 2);
        assert_eq!(s.phase, Phase::Done(End::TooFew));
        assert!(s.pending.is_empty());
        assert!(effects.contains(&Effect::Cancel));
        refuse(&mut s, Input::Failed(key, Failure::Denied));
        refuse(&mut s, Input::Stop);
    }

    #[test]
    fn a_saved_state_goes_on_the_same() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        let mut acts = ordinary(&s, &s.pending[&1]);
        acts[0] = raise_act(A1);
        answer(&mut s, 1, acts);
        answer(&mut s, 2, Vec::new());
        let frozen = s.frame.clone();
        assert!(frozen.issues.is_empty());
        let mut loaded = reload(&s);
        for _ in 0..40 {
            if matches!(s.phase, Phase::Done(_)) {
                break;
            }
            let input = match s.phase {
                Phase::Person(_) => Input::Person(s.wave, rulings(&s)),
                Phase::Wave(Part::Sign) if s.pending.contains_key(&3) => {
                    let job = &s.pending[&3];
                    Input::Answer(
                        job.key,
                        Ok(turn(vec![Act::Object(S1, "Cover the fallback.".into())])),
                    )
                }
                Phase::Wave(_) => {
                    let job = s.pending.values().next().unwrap();
                    Input::Answer(job.key, Ok(turn(ordinary(&s, job))))
                }
                Phase::Done(_) => unreachable!(),
            };
            assert_eq!(step(&mut s, input.clone()), step(&mut loaded, input));
            assert_eq!(s, loaded);
            loaded = reload(&loaded);
        }
        assert_eq!(s.phase, Phase::Done(End::Decided));
        assert_eq!(s.drafts.len(), 2);
    }

    fn reload(s: &State) -> State {
        let bytes = serde_json::to_vec(s).unwrap();
        let restored: State = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(bytes, serde_json::to_vec(&restored).unwrap());
        restored
    }

    #[test]
    fn two_more_rounds_only_once() {
        let mut s = challenged(&[1]);
        while matches!(s.phase, Phase::Wave(_)) {
            play_wave(&mut s);
        }
        assert_eq!((s.round, s.phase), (4, Phase::Person(Gate::BeforeDraft)));
        let original_gate = s.wave;
        step(&mut s, Input::Person(original_gate, Choice::More)).unwrap();
        assert_eq!((s.round, s.through), (5, 6));
        while matches!(s.phase, Phase::Wave(_)) {
            play_wave(&mut s);
        }
        assert_eq!((s.round, s.phase), (6, Phase::Person(Gate::BeforeDraft)));
        assert_eq!(s.frame.assigned[&1], [1]);
        let stale = Input::Person(original_gate, rulings(&s));
        refuse(&mut s, stale);
        refuse_choice(&mut s, Choice::More);
        rule(&mut s);
        play_wave(&mut s);
        at_repair(&mut s, 2);
        play_wave(&mut s);
        refuse_choice(&mut s, Choice::More);
        assert_eq!(s.phase, Phase::Person(Gate::AfterRepair));
    }

    #[test]
    fn an_agreed_change_during_more_stands_in_the_document() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        play_wave(&mut s);
        play_wave(&mut s);
        at_repair(&mut s, 1);
        play_wave(&mut s);
        let drafts = s.drafts.clone();
        let signed = s.signed.clone();
        let gate = s.wave;
        step(&mut s, Input::Person(gate, Choice::More)).unwrap();

        let mut failed_reply = s.clone();
        lose(&mut failed_reply, 0);
        assert_eq!(failed_reply.issues[&1].status, Status::Open);
        assert_eq!(failed_reply.pending[&1].part, Part::Reply);
        assert_eq!(failed_reply.frame.assigned[&1], [1]);

        answer(
            &mut s,
            0,
            vec![Act::Change(
                1,
                "Consider a second fallback.".into(),
                "Cover the new case.".into(),
            )],
        );
        assert_eq!(s.frame.changed, [S1]);

        // Whoever objected does not accept the new sentence: it stays a proposal.
        let mut kept = s.clone();
        answer(&mut kept, 1, vec![keep(1)]);
        while matches!(kept.phase, Phase::Wave(_)) {
            let part = kept.pending.values().next().unwrap().part;
            if part == Part::Reply {
                answer(&mut kept, 0, vec![Act::Defend(1, "It is enough.".into())]);
            } else if kept.pending.contains_key(&1) {
                answer(&mut kept, 1, vec![keep(1)]);
            } else {
                play_wave(&mut kept);
            }
        }
        assert_eq!(kept.phase, Phase::Person(Gate::AfterRepair));
        assert_eq!(kept.drafts, drafts);

        let mut effects = answer(&mut s, 1, vec![close(1)]);
        while let Some(seat) = s.pending.keys().next().copied() {
            let acts = ordinary(&s, &s.pending[&seat]);
            effects = answer(&mut s, seat, acts);
        }
        assert_eq!(s.drafts[..2], drafts);
        assert_eq!(s.drafts[2].rev, 3);
        assert_eq!(
            s.drafts[2].sentences[0].1.words,
            "Consider a second fallback."
        );
        assert_eq!(s.drafts[2].sentences[1..], drafts[1].sentences[1..]);
        let summary = rendered(&effects)
            .split("## How the members")
            .next()
            .unwrap();
        assert!(summary.contains("Consider a second fallback."), "{summary}");
        assert_eq!(s.signed, signed);
        assert_eq!(s.issues[&1].against.rev, 1);
        assert_eq!(
            s.issues[&1]
                .trail
                .iter()
                .filter(|m| m.proposed.is_some())
                .count(),
            2
        );
        assert_eq!(s.phase, Phase::Done(End::Disputed));
    }

    #[test]
    fn the_document_takes_the_sentence_that_was_accepted() {
        let mut s = start(&[0, 0, 1, 1]);
        for _ in 0..3 {
            play_wave(&mut s);
        }
        assert_eq!(s.phase, Phase::Wave(Part::Sign));
        for seat in [1, 2] {
            let why = format!("Member {seat} misses a fallback.");
            answer(&mut s, seat, vec![Act::Object(S1, why)]);
        }
        play_wave(&mut s);
        play_wave(&mut s);
        let gate = s.wave;
        step(&mut s, Input::Person(gate, Choice::More)).unwrap();
        let change = |no, words: &str| Act::Change(no, words.into(), "It is clearer.".into());
        let defend = |no| Act::Defend(no, "The new sentence says so.".into());
        answer(&mut s, 0, vec![change(1, "The third."), defend(2)]);
        answer(&mut s, 1, vec![keep(1)]);
        answer(&mut s, 2, vec![keep(2)]);
        while s.phase != Phase::Wave(Part::Reply) {
            play_wave(&mut s);
        }
        // The answer to the other objection is what settles this one.
        answer(&mut s, 0, vec![change(2, "The fourth."), defend(1)]);
        answer(&mut s, 1, vec![close(1)]);
        answer(&mut s, 2, vec![keep(2)]);
        while matches!(s.phase, Phase::Wave(_)) {
            play_wave(&mut s);
        }
        let sentence = &s.drafts.last().unwrap().sentences[0].1;
        assert_eq!((sentence.words.as_str(), sentence.rev), ("The fourth.", 4));
        assert_eq!(outstanding(&s), [2]);
    }

    #[test]
    fn who_drops_out_does_not_count_as_a_signer() {
        let mut s = start(&[0, 0, 1, 1]);
        play_wave(&mut s);
        play_wave(&mut s);
        play_wave(&mut s);
        at_repair(&mut s, 3);
        assert_eq!(s.signed.keys().copied().collect::<Vec<_>>(), [0, 1, 2]);
        lose(&mut s, 0);
        let effects = lose(&mut s, 1);
        assert_eq!(s.phase, Phase::Done(End::TooFew));
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::Show(Event::End { signed, dropped, .. })
                if *signed == [2] && *dropped == [0, 1]
        )));
        let end = rendered(&effects).split("## Who signed").nth(1).unwrap();
        assert!(end.contains("Signed by Member C."), "{end}");
        assert!(end.contains("Member D did not sign."), "{end}");
        assert!(end.contains("Member A dropped out"), "{end}");
    }

    #[test]
    fn money_replaces_a_funded_gate() {
        let mut s = challenged(&[1]);
        while matches!(s.phase, Phase::Wave(_)) {
            play_wave(&mut s);
        }
        let funded_gate = s.wave;
        step(&mut s, Input::Money).unwrap();
        assert_eq!(s.phase, Phase::Person(Gate::OutOfMoney));
        let stale = Input::Person(funded_gate, rulings(&s));
        refuse(&mut s, stale);
        refuse_choice(&mut s, Choice::More);
        let snapshot = s.clone();
        assert!(step(&mut s, Input::Money).unwrap().is_empty());
        assert_eq!(s, snapshot);
        let effects = rule(&mut s);
        assert_eq!(s.phase, Phase::Done(End::Money));
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::Ask(_)))
        );
    }

    struct Random(u64);

    impl Random {
        fn pick(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % limit as u64) as usize
        }

        fn acts(&mut self, s: &State, job: &Job) -> Vec<Act> {
            let mut acts = self.all_acts(s, job);
            if self.pick(3) == 0 {
                // An answer with gaps, sometimes with nothing left.
                acts.retain(|_| self.pick(3) != 0);
            }
            acts
        }

        fn all_acts(&mut self, s: &State, job: &Job) -> Vec<Act> {
            let seat = job.key.seat;
            match job.part {
                Part::Attack => s
                    .frame
                    .seats
                    .iter()
                    .copied()
                    .filter(|&peer| peer != seat)
                    .map(|peer| {
                        if self.pick(3) == 0 {
                            raise_act(Target::Point(peer, 1))
                        } else {
                            holds(peer)
                        }
                    })
                    .collect(),
                Part::Reply => assignments(s, seat)
                    .map(|no| {
                        if self.pick(2) == 0 {
                            Act::Change(
                                no,
                                format!("Address the issue in round {}.", s.round),
                                "Cover the case.".into(),
                            )
                        } else {
                            Act::Defend(no, "The fallback covers the case.".into())
                        }
                    })
                    .collect(),
                Part::Review => {
                    let mut acts: Vec<_> = assignments(s, seat)
                        .map(|no| {
                            if self.pick(2) == 0 {
                                close(no)
                            } else {
                                Act::Keep(no, "The case still fails.".into())
                            }
                        })
                        .collect();
                    acts.extend(
                        s.frame
                            .changed
                            .iter()
                            .copied()
                            .filter(|&target| {
                                respondent(s.frame.seats[0], target) != seat && self.pick(3) == 0
                            })
                            .map(raise_act),
                    );
                    acts
                }
                Part::Sign if self.pick(4) == 0 => {
                    vec![Act::Object(S1, "Include the fallback.".into())]
                }
                _ => ordinary(s, job),
            }
        }

        fn input(&mut self, s: &State) -> Input {
            if self.pick(90) == 0 {
                return Input::Stop;
            }
            match s.phase {
                Phase::Person(stage) => {
                    if stage != Gate::OutOfMoney && self.pick(8) == 0 {
                        Input::Money
                    } else if can_extend(s, stage) && self.pick(2) == 0 {
                        Input::Person(s.wave, Choice::More)
                    } else {
                        Input::Person(s.wave, rulings(s))
                    }
                }
                Phase::Wave(_) => {
                    let job = s.pending.values().nth(self.pick(s.pending.len())).unwrap();
                    match self.pick(48) {
                        0 => Input::Money,
                        1 => Input::Failed(job.key, Failure::Denied),
                        2 => Input::Failed(job.key, Failure::Timeout),
                        3 => Input::Answer(job.key, Err(fault("wrongForm"))),
                        4 => Input::Answer(job.key, Ok(turn(vec![Act::Close(0, "No.".into())]))),
                        _ => Input::Answer(job.key, Ok(turn(self.acts(s, job)))),
                    }
                }
                Phase::Done(_) => unreachable!(),
            }
        }
    }

    fn check_prefix(before: &State, after: &State, input: &Input, effects: &[Effect]) {
        shows_before_asks(effects);
        assert!(after.next >= before.next);
        assert_eq!(after.next - 1, after.issues.len() as No);
        let numbers: Vec<_> = after.issues.keys().copied().collect();
        assert_eq!(numbers, (1..after.next).collect::<Vec<_>>());
        for (&no, issue) in &after.issues {
            assert_eq!(no, issue.no);
            assert!(after.versions.contains(&issue.against));
            assert!(nonblank(&issue.why));
            let first = issue.trail.first().unwrap();
            assert_eq!(
                (first.who, first.verb, &first.why),
                (issue.by, Verb::Raise, &issue.why)
            );
            if let Status::Closed(why) = &issue.status {
                let last = issue.trail.last().unwrap();
                assert_eq!(
                    (last.who, last.verb, &last.why),
                    (issue.by, Verb::Close, why)
                );
                assert!(nonblank(why));
                assert!(
                    issue.trail[..issue.trail.len() - 1]
                        .iter()
                        .any(|entry| entry.round == last.round
                            && matches!(entry.verb, Verb::Change | Verb::Defend))
                );
            }
            if let Some(old) = before.issues.get(&no) {
                assert_eq!(
                    (&issue.against, issue.by, &issue.why),
                    (&old.against, old.by, &old.why)
                );
                assert!(issue.trail.starts_with(&old.trail));
                assert!(
                    issue.status == old.status
                        || matches!(
                            (&old.status, &issue.status),
                            (
                                Status::Open,
                                Status::Closed(_) | Status::Referred | Status::Ruled(_)
                            ) | (Status::Referred, Status::Ruled(_))
                        )
                );
            } else {
                // It can also come from a first answer whose second question failed.
                assert!(
                    before.pending[&issue.by].kept.is_some()
                        || matches!(input, Input::Answer(key, _) if key.seat == issue.by)
                );
                if before.phase == Phase::Wave(Part::Review) {
                    assert!(before.frame.changed.contains(&issue.against.target));
                    assert_ne!(
                        respondent(before.frame.seats[0], issue.against.target),
                        issue.by
                    );
                } else {
                    assert!(matches!(
                        before.phase,
                        Phase::Wave(Part::Attack | Part::Sign)
                    ));
                }
            }
        }

        // Between them was a review in which nobody had anything to do.
        let skipped = after.wave > before.wave + 1;
        if after.wave == before.wave || !skipped && !matches!(after.phase, Phase::Wave(_)) {
            assert_eq!(after.frame, before.frame);
        } else if let Phase::Wave(part) = before.phase
            && !skipped
        {
            assert_eq!(before.pending.len(), 1);
            if after.phase == before.phase && matches!(part, Part::Write | Part::Repair) {
                assert_eq!(after.frame.answers, before.frame.answers);
            } else {
                let mut answers: Vec<_> = after
                    .turns
                    .iter()
                    .filter(|(key, _, _)| key.wave == before.wave)
                    .map(|(key, _, turn)| (key.seat, turn.full.clone()))
                    .collect();
                answers.sort_by_key(|(seat, _)| *seat);
                assert_eq!(after.frame.answers, answers);
            }
        }
        assert!(after.turns.starts_with(&before.turns));
        assert!(after.versions.starts_with(&before.versions));
        assert!(after.drafts.starts_with(&before.drafts));
        assert!(after.drafts.len() <= 3);
        // What a member accepted for its objection stands in the document the person reads.
        if !matches!(after.phase, Phase::Wave(_))
            && let Some(draft) = after.drafts.last()
        {
            for issue in after.issues.values() {
                assert_eq!(
                    issue.accepted.is_some(),
                    matches!(issue.status, Status::Closed(_))
                );
                if let Some(agreed) = &issue.accepted
                    && let Some((_, text)) = draft
                        .sentences
                        .iter()
                        .find(|(_, text)| text.target == agreed.target)
                {
                    assert!(text.rev >= agreed.rev);
                }
            }
        }
        for (&seat, &rev) in &after.signed {
            assert_eq!(rev, 1);
            assert!(!after.dropped.contains_key(&seat));
            assert!(after.turns.iter().any(|(key, part, turn)| key.seat == seat
                && *part == Part::Sign
                && turn.acts == [Act::Sign]));
        }
        assert!(
            before
                .signed
                .iter()
                .all(|(seat, rev)| after.dropped.contains_key(seat)
                    || after.signed.get(seat) == Some(rev))
        );
        assert!(
            after
                .choices
                .iter()
                .filter(|(_, choice)| *choice == Choice::More)
                .count()
                <= 1
        );
        if after.phase == Phase::Done(End::Agreed) {
            let rev = after.drafts.last().unwrap().rev;
            assert!(live(after).all(|seat| after.signed.get(&seat) == Some(&rev)));
            assert!(outstanding(after).is_empty());
        }
        if let Input::Answer(key, _) = input
            && after.dropped.contains_key(&key.seat)
        {
            // Only two answers in a row without anything usable.
            let job = &before.pending[&key.seat];
            assert!(job.key.retry && job.kept.is_none());
        }
        assert!(after.through <= after.rules.rounds + after.rules.more_rounds);
        assert!(after.round <= after.through);
        if after.makers.len() - after.dropped.len() < after.rules.least_to_go_on {
            assert_eq!(after.phase, Phase::Done(End::TooFew));
        }
        if !matches!(after.phase, Phase::Wave(_)) {
            assert!(after.pending.is_empty());
            assert!(
                !effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Ask(_)))
            );
        }
        if effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::Ask(Job {
                    key: Key { retry: true, .. },
                    ..
                })
            )
        }) {
            assert_eq!(after.wave, before.wave);
            assert_eq!(after.issues, before.issues);
            assert_eq!(after.turns, before.turns);
            assert_eq!(after.versions, before.versions);
            assert_eq!(after.drafts, before.drafts);
            assert_eq!(after.signed, before.signed);
        }
    }

    #[test]
    fn it_always_ends() {
        let mut endings = [false; 6];
        for seed in 1..=4096 {
            let mut random = Random(seed);
            let count = 4 + random.pick(3);
            let mut s = start(&[0, 1, 0, 2, 1, 2][..count]);
            // Answer, Attack, two waves per later round, Write/Sign/Repair, writer
            // replacements paid for by dropouts, and up to four gate IDs including Money.
            let limit = 2
                + 2 * usize::from(s.rules.rounds + s.rules.more_rounds - 2)
                + 3
                + (count - s.rules.least_to_go_on)
                + 4;
            for _ in 0..limit * (2 * count + 1) {
                assert!(s.wave as usize <= limit, "seed {seed}");
                if let Phase::Done(end) = s.phase {
                    endings[end as usize] = true;
                    refuse(&mut s, Input::Money);
                    break;
                }
                let foreign = Key {
                    wave: s.wave,
                    seat: Seat::MAX,
                    retry: false,
                };
                refuse(&mut s, Input::Failed(foreign, Failure::Transport));
                let wrong_gate = s.wave + 1;
                refuse(&mut s, Input::Person(wrong_gate, Choice::More));
                let input = random.input(&s);
                let before = s.clone();
                let effects = step(&mut s, input.clone()).unwrap();
                check_prefix(&before, &s, &input, &effects);
                if let Input::Answer(key, _) | Input::Failed(key, _) = input {
                    refuse(&mut s, Input::Failed(key, Failure::Transport));
                }
            }
            assert!(matches!(s.phase, Phase::Done(_)), "seed {seed}");
        }
        assert_eq!(endings, [true; 6]);
    }
}
