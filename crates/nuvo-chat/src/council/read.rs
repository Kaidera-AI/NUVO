// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Reads what a member wrote. Models keep to a form only roughly, so every record is read as what
//! it clearly means. What is not clear is never guessed: the engine asks once more for it.

use super::types::{
    self, ANSWER_BYTES, Act, CUT, Fault, Frame, Job, No, Part, Seat, Section, Target, Turn,
};

/// Words that members copy from a form although they stand for the member's own.
const PLACEHOLDERS: &[&str] = &[
    "claim",
    "reason",
    "text",
    "line",
    "point",
    "contribution",
    "short contribution",
    "new text",
    "replacement text",
    "what you checked",
    "why it holds",
];
/// Words between IDs, as in "Member B" or "objections 7 and 9".
const FILLERS: &[&str] = &[
    "member",
    "members",
    "objection",
    "objections",
    "number",
    "numbers",
    "no",
    "point",
    "points",
    "sentence",
    "sentences",
    "and",
    "&",
];
const SEPARATORS: [char; 3] = ['|', ':', ' '];

/// Read the records of a complete answer. Whether they are allowed is for the engine to say.
pub(crate) fn parse(raw: &str, job: &Job, frame: &Frame) -> Result<Turn, Fault> {
    let full: String = raw
        .replace("\r\n", "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|&c| !hidden(c))
        .collect();
    let records = records(&full);
    let mut turn = Turn {
        full: full.clone(),
        ..Turn::default()
    };
    if full.lines().any(|line| line == CUT.trim()) {
        turn.unplaced.push(format!(
            "Your answer was longer than {ANSWER_BYTES} bytes and lost its middle. Say briefly what stood there."
        ));
    }
    let reader = Reader {
        me: job.key.seat,
        part: job.part,
        frame,
    };
    for (name, value) in &records {
        if name == "line" {
            if turn.line.is_empty() {
                turn.line = short_line(&reader.words(value));
            }
            continue;
        }
        for act in reader.acts(name, value, &mut turn) {
            if !turn.acts.contains(&act) {
                turn.acts.push(act);
            }
        }
    }
    let Some((name, value)) = records.first() else {
        return Err(Fault(
            "Your answer had no record in a plain line outside a code block.".into(),
        ));
    };
    if turn.line.is_empty() {
        // The card always shows something in the member's own words.
        let words = reader.words(value);
        let last = words.rsplit(" | ").next().unwrap_or_default();
        turn.line = short_line(if last.is_empty() { name } else { last });
    }
    Ok(turn)
}

/// What an answer says beside the records that the others read as statements, objections or draft.
pub(crate) fn beside(full: &str) -> String {
    let mut known = false;
    let lines: Vec<_> = full
        .lines()
        .filter(|line| {
            if let Some((name, _)) = record(line.trim()) {
                known = !matches!(name.as_str(), "line" | "holds" | "hold");
            } else if line.trim().is_empty() || line.trim().starts_with('>') {
                known = false;
            }
            !known
        })
        .collect();
    lines.join("\n")
}

/// Control characters and characters that turn the direction of a text around.
fn hidden(c: char) -> bool {
    (c.is_control() && c != '\n')
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The name and the text of every record. Code blocks and quotations hold none. A text goes on in
/// the next lines until an empty one.
fn records(full: &str) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut fence = None;
    let mut goes_on = false;
    let mut after_cut = false;
    let mut code_may_begin = true;
    let mut quoted = false;
    for whole in full.lines() {
        let line = whole.trim();
        let mark = line.chars().next().unwrap_or_default();
        let run = line.chars().take_while(|&c| c == mark).count();
        let mut closed_fence = false;
        if let Some((open, least)) = fence {
            if mark == open && run >= least && run == line.len() {
                fence = None;
                closed_fence = true;
            }
        } else if std::mem::take(&mut after_cut) {
            // The rest of a line that lost its beginning.
        } else if line == CUT.trim() {
            if goes_on {
                found.pop();
            }
            goes_on = false;
            after_cut = true;
            quoted = false;
        } else if code_may_begin && whole.starts_with("    ") {
            // Markdown shows it as code, and the next line that stands so far in too.
            continue;
        } else if run >= 3 && (mark == '~' || mark == '`' && !line[run..].contains('`')) {
            fence = Some((mark, run));
            goes_on = false;
            quoted = false;
        } else if mark == '>'
            || std::mem::take(&mut quoted) && !line.is_empty() && !ends_quote(whole, line, mark)
        {
            // Markdown allows the quote marker to be left off continuation lines.
            quoted = true;
            goes_on = false;
        } else if line.is_empty() {
            goes_on = false;
        } else if let Some(record) = record(line) {
            goes_on = true;
            found.push(record);
        } else if goes_on && let Some((_, text)) = found.last_mut() {
            text.push(' ');
            text.push_str(line);
        }
        // A quotation, a heading and the end of a code block close what came before, as an empty
        // line does.
        code_may_begin = line.is_empty() || mark == '>' || closed_fence || heading(whole);
    }
    found
}

/// A line that Markdown shows as a heading.
fn heading(line: &str) -> bool {
    let text = line.trim_start_matches(' ');
    let marks = text.bytes().take_while(|&c| c == b'#').count();
    line.len() - text.len() < 4
        && (1..=6).contains(&marks)
        && text[marks..].chars().next().is_none_or(char::is_whitespace)
}

/// Markdown blocks that can end a quotation whose continuation has no quote marker.
fn ends_quote(whole: &str, line: &str, mark: char) -> bool {
    if whole.starts_with("    ") {
        return false;
    }
    heading(whole)
        || line.split_once(' ').is_some_and(|(first, _)| {
            matches!(first, "-" | "*" | "+")
                || list_number(first).is_some_and(|digits| (1..=9).contains(&digits.len()))
        })
        || matches!(mark, '-' | '*' | '_') && {
            let mut marks = line.chars().filter(|&c| c != ' ');
            marks.clone().count() >= 3 && marks.all(|c| c == mark)
        }
}

fn list_number(mark: &str) -> Option<&str> {
    let number = mark.trim_end_matches(['.', ')']);
    (number.len() + 1 == mark.len() && number.bytes().all(|c| c.is_ascii_digit())).then_some(number)
}

/// A line that begins with a record, behind a list mark, in bold or in backticks.
fn record(line: &str) -> Option<(String, String)> {
    let mut rest = line;
    while let Some((mark, after)) = rest.split_once(' ') {
        if !(matches!(mark, "-" | "*" | "+" | "•")
            || mark.bytes().all(|c| c == b'#')
            || list_number(mark).is_some())
        {
            break;
        }
        rest = after.trim_start();
    }
    let record = rest.trim_start_matches(['*', '_', '`']);
    let markup = &rest[..rest.len() - record.len()];
    let record = record.strip_prefix('!')?;
    let end = record
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(record.len());
    let name = record[..end].to_ascii_lowercase();
    let mut value = record[end..].to_owned();
    if name.is_empty() {
        return None;
    }
    if !markup.is_empty()
        && let Some(at) = value.find(&markup.chars().rev().collect::<String>())
    {
        let after = value[at + markup.len()..].trim_start();
        let set_apart = field(after)
            .is_some_and(|(front, _)| !front.contains(|c: char| c.is_ascii_alphabetic()));
        if matches!(name.as_str(), "sign" | "close")
            && !value[..at].contains('|')
            && !after.is_empty()
            && !set_apart
        {
            // "`!sign` is not possible yet" speaks about the record.
            return None;
        }
        value.replace_range(at..at + markup.len(), " ");
    }
    let value = value.trim_end_matches(['|', ' ']).trim_start();
    Some((name, value.to_owned()))
}

/// The first field and what follows its bar or colon. The colon in point:S3 belongs to the ID.
fn field(value: &str) -> Option<(&str, &str)> {
    let (at, _) = value.char_indices().find(|&(i, c)| {
        c == '|'
            || c == ':'
                && value[i + 1..]
                    .chars()
                    .next()
                    .is_none_or(char::is_whitespace)
    })?;
    Some((value[..at].trim(), value[at + 1..].trim_start()))
}

#[derive(Clone, Copy, PartialEq)]
enum Id {
    Seat(Seat),
    No(No),
    Target(Target),
}

struct Reader<'a> {
    me: Seat,
    part: Part,
    frame: &'a Frame,
}

impl Reader<'_> {
    fn acts(&self, name: &str, value: &str, turn: &mut Turn) -> Vec<Act> {
        match name {
            "point" => self.one(value, Act::Point),
            "decision" => self.one(value, |words| Act::Sentence(Section::Decision, words)),
            "design" => self.one(value, |words| Act::Sentence(Section::Design, words)),
            "build" => self.one(value, |words| Act::Sentence(Section::Build, words)),
            "test" => self.one(value, |words| Act::Sentence(Section::Test, words)),
            "sign" => {
                let value = value.trim_start_matches(SEPARATORS);
                let me = [Id::Seat(self.me)];
                if value.is_empty() || self.all_ids(value).is_some_and(|ids| ids == me) {
                    return vec![Act::Sign];
                }
                // It may be a condition. Nobody signs half.
                turn.unplaced.push("Write !sign without anything behind it if you accept the whole text as it stands.".into());
                Vec::new()
            }
            "holds" | "hold" => {
                let (ids, rest) = self.ids(value, |ids| self.others(ids));
                let rest = self.words(rest);
                let (checked, why) = rest
                    .split_once(" | ")
                    .or_else(|| rest.split_once(": "))
                    .unwrap_or((rest.as_str(), ""));
                let (checked, why) = (self.words(checked), self.words(why));
                if checked.is_empty() {
                    return Vec::new();
                }
                ids.into_iter()
                    .map(|seat| Act::Holds(seat, checked.clone(), why.clone()))
                    .collect()
            }
            "raise" | "object" => {
                let mut unknown = false;
                let (targets, rest) = self.ids(value, |ids| {
                    let (targets, missing) = self.targets(ids);
                    unknown |= missing;
                    targets
                });
                let why = self.sentence(rest);
                if (unknown || targets.is_empty() || why.is_empty())
                    && let Some(question) = self.unplaced()
                {
                    turn.unplaced.push(question);
                    turn.unplaced_objections.push(self.words(rest));
                }
                if why.is_empty() {
                    return Vec::new();
                }
                targets
                    .into_iter()
                    .map(|target| match self.part {
                        Part::Sign => Act::Object(target, why.clone()),
                        _ => Act::Raise(target, why.clone()),
                    })
                    .collect()
            }
            "change" | "replace" => {
                let change = |rest: &str| {
                    let rest = self.words(rest);
                    // Without a reason of its own the member's line is the reason.
                    let (words, why) = match rest.rsplit_once(" | ") {
                        None if !rest.contains('|') => (rest.as_str(), turn.line.as_str()),
                        fields => fields?,
                    };
                    let (words, why) = (self.words(words), self.words(why));
                    (!words.is_empty() && !why.is_empty()).then_some((words, why))
                };
                if self.part == Part::Repair {
                    let (targets, rest) = self.ids(value, |ids| self.targets(ids).0);
                    let Some((words, why)) = change(rest) else {
                        return Vec::new();
                    };
                    targets
                        .into_iter()
                        .map(|target| Act::Replace(target, words.clone(), why.clone()))
                        .collect()
                } else {
                    let (numbers, rest) = self.numbers(value);
                    let Some((words, why)) = change(rest) else {
                        return Vec::new();
                    };
                    numbers
                        .into_iter()
                        .map(|no| Act::Change(no, words.clone(), why.clone()))
                        .collect()
                }
            }
            "defend" | "close" | "keep" => {
                let act = match name {
                    "defend" => Act::Defend,
                    "close" => Act::Close,
                    _ => Act::Keep,
                };
                if name == "close" && !self.clear_numbers(value) {
                    return Vec::new();
                }
                let (numbers, rest) = self.numbers(value);
                let why = self.sentence(rest);
                // An objection that is kept without a reason must still not be closed.
                if why.is_empty() && name != "keep" {
                    return Vec::new();
                }
                if name == "close" && conditional(&why) {
                    // A condition is an answer only to an objection this member was asked to judge.
                    return numbers
                        .into_iter()
                        .filter(|no| {
                            self.frame
                                .assigned
                                .get(&self.me)
                                .is_some_and(|all| all.contains(no))
                        })
                        .map(|no| Act::Keep(no, why.clone()))
                        .collect();
                }
                numbers.into_iter().map(|no| act(no, why.clone())).collect()
            }
            _ => Vec::new(),
        }
    }

    fn one(&self, value: &str, act: impl Fn(String) -> Act) -> Vec<Act> {
        let words = self.words(value);
        if words.is_empty() {
            Vec::new()
        } else {
            vec![act(words)]
        }
    }

    /// A reason. Who divides it with another bar means one sentence. In code a bar is a bar.
    fn sentence(&self, value: &str) -> String {
        let words = self.words(value);
        if words.contains('`') {
            words
        } else {
            words.replace(" | ", " — ")
        }
    }

    /// The words of a field without what members put in front of them by habit: a bar, their own
    /// letter or ID, or a word copied from the form.
    fn words(&self, value: &str) -> String {
        let mut words = value.trim();
        loop {
            let before = words.len();
            words = words.trim_start_matches(SEPARATORS);
            for dash in ["- ", "– ", "— "] {
                words = words.strip_prefix(dash).unwrap_or(words);
            }
            if let Some((label, rest)) = field(words)
                && self.is_label(label)
            {
                words = rest;
            }
            if words.len() == before {
                return words.trim_end_matches(['|', ' ']).into();
            }
        }
    }

    fn is_label(&self, label: &str) -> bool {
        let label = label.to_lowercase();
        let own = types::letter(self.me).to_lowercase();
        let id = label.strip_prefix("member ").unwrap_or(&label);
        PLACEHOLDERS.contains(&label.as_str())
            || matches!(self.part, Part::Answer | Part::Write) && number(id).is_some()
            || id
                .strip_prefix(&own)
                .is_some_and(|rest| rest.is_empty() || number(rest).is_some())
    }

    /// What a record is about, and the words after it. IDs count when they fill whole fields.
    /// Where the bar is missing, only the first that says enough counts, so "7 2 tests pass" is
    /// about 7 alone.
    fn ids<'v, T>(
        &self,
        value: &'v str,
        mut pick: impl FnMut(&[Id]) -> Vec<T>,
    ) -> (Vec<T>, &'v str) {
        let mut rest = value.trim_start_matches(SEPARATORS);
        let mut ids = Vec::new();
        while let Some((front, after)) = field(rest) {
            let Some(more) = self.all_ids(front) else {
                break;
            };
            ids.extend(more);
            rest = after;
            let picked = pick(&ids);
            if !picked.is_empty() {
                return (picked, rest);
            }
        }
        let mut member = false;
        while !rest.is_empty() {
            let (word, after) = rest.split_once(' ').unwrap_or((rest, ""));
            let filler = clean(word).to_lowercase();
            // A small "a" in a sentence is no member.
            let article =
                !member && word.len() == 1 && word.bytes().all(|c| c.is_ascii_lowercase());
            if let Some(id) = self.id(word).filter(|_| !article) {
                ids.push(id);
            } else if !FILLERS.contains(&filler.as_str()) {
                break;
            }
            member = filler == "member";
            rest = after.trim_start();
            let picked = pick(&ids);
            if !picked.is_empty() {
                return (picked, rest);
            }
        }
        (Vec::new(), rest)
    }

    /// A close cannot guess which number was meant, as in "1 or 2".
    fn clear_numbers(&self, value: &str) -> bool {
        let value = value.trim_start_matches(SEPARATORS).trim_start();
        if let Some((front, _)) = field(value) {
            if self.all_ids(front).is_some() {
                return true;
            }
            if value
                .strip_prefix(front)
                .is_some_and(|rest| rest.trim_start().starts_with('|'))
            {
                return false;
            }
        }
        let next = self.ids(value, numbers).1;
        !begins(next, &["or", "except"]) && (conditional(next) || !begins(next, &["only", "not"]))
    }

    /// The objections a record is about. Who replies may name the text instead of the number, if
    /// only one objection is against it.
    fn numbers<'v>(&self, value: &'v str) -> (Vec<No>, &'v str) {
        let found = self.ids(value, numbers);
        if self.part != Part::Reply || !found.0.is_empty() {
            return found;
        }
        let Some((front, rest)) = field(value.trim_start_matches(SEPARATORS)) else {
            return found;
        };
        let Some(&[Id::Target(target)]) = self.all_ids(front).as_deref() else {
            return found;
        };
        let assigned = self.frame.assigned.get(&self.me);
        let mut against = self.frame.issues.iter().filter(|issue| {
            issue.against.target == target && assigned.is_some_and(|all| all.contains(&issue.no))
        });
        match (against.next(), against.next()) {
            (Some(issue), None) => (vec![issue.no], rest),
            _ => found,
        }
    }

    /// The IDs in a text that holds nothing else.
    fn all_ids(&self, value: &str) -> Option<Vec<Id>> {
        let mut ids = Vec::new();
        for word in value
            .split([' ', ',', ';', '/', '+'])
            .filter(|w| !w.is_empty())
        {
            match self.id(word) {
                Some(id) => ids.push(id),
                None if FILLERS.contains(&clean(word).to_lowercase().as_str()) => {}
                None => return None,
            }
        }
        (!ids.is_empty()).then_some(ids)
    }

    fn id(&self, word: &str) -> Option<Id> {
        let word = clean(word);
        if let Some(no) = number(word) {
            return Some(Id::No(no));
        }
        if let Some(seat) = seat(word).filter(|seat| self.frame.seats.contains(seat)) {
            return Some(Id::Seat(seat));
        }
        self.target(word).map(Id::Target)
    }

    fn target(&self, word: &str) -> Option<Target> {
        if let Some(id) = word.strip_prefix("point:") {
            return point(id);
        }
        if let Some(id) = word.strip_prefix("sentence:") {
            return sentence(id);
        }
        let point = point(word).filter(|t| match t {
            Target::Point(seat, _) => self.frame.seats.contains(seat),
            _ => false,
        });
        let sentence = sentence(word);
        let changed = |t: Option<Target>| t.is_some_and(|t| self.frame.changed.contains(&t));
        match self.part {
            Part::Sign | Part::Repair => sentence,
            Part::Review if changed(sentence) && changed(point) => None,
            Part::Review if changed(sentence) => sentence,
            Part::Review => point.or(sentence),
            _ => point,
        }
    }

    /// The members other than the writer of the answer. A point ID names its member.
    fn others(&self, ids: &[Id]) -> Vec<Seat> {
        let mut seats = Vec::new();
        for id in ids {
            if let Id::Seat(seat) | Id::Target(Target::Point(seat, _)) = *id
                && seat != self.me
                && !seats.contains(&seat)
            {
                seats.push(seat);
            }
        }
        seats
    }

    /// The points or sentences that exist, and whether a named target was missing.
    fn targets(&self, ids: &[Id]) -> (Vec<Target>, bool) {
        let letters: Vec<_> = ids
            .iter()
            .filter_map(|id| match *id {
                Id::Seat(seat) if seat != self.me => Some(seat),
                _ => None,
            })
            .collect();
        let named = ids.iter().filter_map(|id| match *id {
            Id::Target(target) => Some(target),
            _ => None,
        });
        let mut targets: Vec<_> = match letters[..] {
            [] => named.collect(),
            // "A B2" by Member B: the second point of Member A.
            [other] => named
                .filter_map(|target| match target {
                    Target::Point(seat, n) if seat == other || seat == self.me => {
                        Some(Target::Point(other, n))
                    }
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let named = targets.len();
        targets.retain(|&target| self.exists(target));
        let missing = targets.len() < named;
        if let ([Id::Seat(_)], [other]) = (ids, &letters[..]) {
            let mut own = self
                .points()
                .filter(|(seat, _)| seat == other)
                .map(|(seat, n)| Target::Point(seat, n));
            if let (Some(only), None) = (own.next(), own.next()) {
                targets.push(only);
            }
        }
        (targets, missing)
    }

    fn exists(&self, target: Target) -> bool {
        self.frame.texts.iter().any(|text| text.target == target)
    }

    fn points(&self) -> impl Iterator<Item = (Seat, u16)> + '_ {
        self.frame
            .texts
            .iter()
            .filter_map(|text| match text.target {
                Target::Point(seat, n) => Some((seat, n)),
                _ => None,
            })
    }

    /// An objection must not get lost because nobody can see what it is against.
    fn unplaced(&self) -> Option<String> {
        let (what, id) = match self.part {
            Part::Attack => ("point", "!raise B1"),
            Part::Review if !self.frame.changed.is_empty() => ("changed point", "!raise B1"),
            Part::Sign => ("sentence of the draft", "!object S1"),
            _ => return None,
        };
        Some(format!(
            "One objection of yours names no {what} or gives no reason: write it again as {id} | why, with the real ID."
        ))
    }
}

fn numbers(ids: &[Id]) -> Vec<No> {
    ids.iter()
        .filter_map(|id| match *id {
            Id::No(no) => Some(no),
            _ => None,
        })
        .collect()
}

/// What stands behind these words has to come true first.
const CONDITIONS: &[&str] = &[
    "if",
    "once",
    "when",
    "after",
    "unless",
    "until",
    "provided",
    "as long as",
];
const SETTLED: &[&str] = &[
    "resolved",
    "closed",
    "settled",
    "fine",
    "ok",
    "okay",
    "good",
    "gone",
    "satisfied",
    "agree",
    "agreed",
    "accept",
    "accepted",
];

fn conditional(reason: &str) -> bool {
    // A dash parts two words as a space does.
    let gap = |c: char| c.is_whitespace() || matches!(c, '–' | '—');
    let starts_condition = |text: &str| {
        let text = text.trim_start_matches(gap);
        let text = text
            .split_once(gap)
            .filter(|(word, _)| clean(word).eq_ignore_ascii_case("only"))
            .map_or(text, |(_, after)| after.trim_start_matches(gap));
        begins(text, CONDITIONS)
    };
    let mut rest = reason.trim_start();
    if starts_condition(rest) || begins(rest, &["not yet", "as soon as"]) {
        return true;
    }
    while let Some((word, after)) = rest.split_once(gap) {
        rest = after.trim_start_matches(gap);
        if begins(word, SETTLED) && starts_condition(rest) {
            return true;
        }
    }
    false
}

/// Whether a text begins with one of these, however its words are spaced.
fn begins(text: &str, starts: &[&str]) -> bool {
    starts.iter().any(|start| {
        let mut words = text.split_whitespace();
        start.split(' ').all(|word| {
            words
                .next()
                .is_some_and(|w| clean(w).eq_ignore_ascii_case(word))
        })
    })
}

fn clean(word: &str) -> &str {
    word.trim_matches([
        '#', '(', ')', '[', ']', '*', '_', '`', '"', '.', ',', ';', ':',
    ])
}

fn number(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    value.parse().ok().filter(|n| *n > 0)
}

fn seat(value: &str) -> Option<Seat> {
    if value.is_empty() {
        return None;
    }
    let mut n = 0u32;
    for c in value.bytes() {
        let c = c.to_ascii_uppercase();
        if !c.is_ascii_uppercase() {
            return None;
        }
        n = n.checked_mul(26)?.checked_add(u32::from(c - b'A' + 1))?;
    }
    Seat::try_from(n.checked_sub(1)?).ok()
}

fn point(value: &str) -> Option<Target> {
    let i = value.find(|c: char| c.is_ascii_digit())?;
    Some(Target::Point(
        seat(&value[..i])?,
        u16::try_from(number(&value[i..])?).ok()?,
    ))
}

fn sentence(value: &str) -> Option<Target> {
    Some(Target::Sentence(
        u16::try_from(number(value.strip_prefix(['S', 's'])?)?).ok()?,
    ))
}

fn short_line(value: &str) -> String {
    if value.chars().count() <= 160 {
        return value.into();
    }
    let cut: String = value.chars().take(160).collect();
    match cut.rfind(char::is_whitespace) {
        Some(i) if i > 0 => cut[..i].trim_end().into(),
        _ => cut,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::council::types::{Key, Text};

    const A: Seat = 0;
    const B: Seat = 1;
    const C: Seat = 2;
    const D: Seat = 3;

    /// Four members with as many points as in the first council of real models, and nine sentences.
    fn frame() -> Frame {
        let points = [(A, 5), (B, 7), (C, 11), (D, 10)];
        let points = points
            .into_iter()
            .flat_map(|(seat, last)| (1..=last).map(move |n| Target::Point(seat, n)));
        Frame {
            seats: vec![A, B, C, D],
            texts: points
                .chain((1..=9).map(Target::Sentence))
                .map(|target| Text {
                    target,
                    rev: 1,
                    words: "A claim.".into(),
                })
                .collect(),
            ..Frame::default()
        }
    }

    fn read(me: Seat, part: Part, raw: &str) -> Turn {
        let job = Job {
            key: Key {
                wave: 1,
                seat: me,
                retry: false,
            },
            part,
            round: 2,
            attack: false,
            fault: None,
            kept: None,
        };
        parse(raw, &job, &frame()).unwrap()
    }

    fn acts(me: Seat, part: Part, records: &str) -> Vec<Act> {
        read(me, part, &format!("!line | Checked.\n{records}")).acts
    }

    fn raise(seat: Seat, n: u16, why: &str) -> Act {
        Act::Raise(Target::Point(seat, n), why.into())
    }

    fn holds(seat: Seat, checked: &str, why: &str) -> Act {
        Act::Holds(seat, checked.into(), why.into())
    }

    fn points(turn: &Turn) -> Vec<&str> {
        turn.acts
            .iter()
            .map(|act| match act {
                Act::Point(words) => words.as_str(),
                _ => panic!("{act:?}"),
            })
            .collect()
    }

    #[test]
    fn first_answers_of_real_models_are_read() {
        let a = read(
            A,
            Part::Answer,
            "!line A | Run relevant tests before reporting a verified repair; if checks cannot run safely, report the patch as unverified and say why.\n!point A | Run focused tests by default: they check the reported failure with less delay and noise than a full suite.\n!point A | Main risk: tests execute project code, so use a restricted runner without secrets or network access and require approval to relax it.\n\n**Design.** Read the project's documented test commands.",
        );
        assert_eq!(
            a.line,
            "Run relevant tests before reporting a verified repair; if checks cannot run safely, report the patch as unverified and say why."
        );
        assert_eq!(
            points(&a),
            [
                "Run focused tests by default: they check the reported failure with less delay and noise than a full suite.",
                "Main risk: tests execute project code, so use a restricted runner without secrets or network access and require approval to relax it."
            ]
        );
        let b = read(
            B,
            Part::Answer,
            "!line Member B: yes, a local coding agent should run the project's tests before reporting a repair.\n!point claim | Tests-first reporting turns a plausible edit into an evidenced repair: a local agent that reads the diff catches regressions.\n!point claim | Design: the agent enumerates changed paths.",
        );
        assert!(b.line.starts_with("yes, a local coding agent should run"));
        assert_eq!(
            points(&b),
            [
                "Tests-first reporting turns a plausible edit into an evidenced repair: a local agent that reads the diff catches regressions.",
                "Design: the agent enumerates changed paths."
            ]
        );
        for (me, raw) in [
            (
                C,
                "!line | Run relevant tests before calling a repair verified.\n!point claim | Decision: inspect and run relevant project tests after the final edit.",
            ),
            (
                D,
                "!line | Check relevant tests before reporting a repair.\n!point | Skipping tests is faster but risks reporting a repair that still fails.",
            ),
        ] {
            let turn = read(me, Part::Answer, raw);
            assert!(turn.line.starts_with(['R', 'C']), "{}", turn.line);
            assert!(points(&turn)[0].starts_with(['D', 'S']));
        }
    }

    #[test]
    fn judgments_of_real_models_are_read() {
        let a = "!line Run focused tests by default; broaden coverage for shared changes.\n!raise B3 | A missing mapping should trigger fallback, not a verdict: B4's full-suite run can still supply relevant evidence.\n!raise C8 | A zero exit code can mean no tests ran.\n!holds D | D4 and D5: test execution safety | Test scripts run project code, so isolation limits what they can access or change.";
        assert_eq!(
            read(A, Part::Attack, a).acts,
            [
                raise(
                    B,
                    3,
                    "A missing mapping should trigger fallback, not a verdict: B4's full-suite run can still supply relevant evidence."
                ),
                raise(C, 8, "A zero exit code can mean no tests ran."),
                holds(
                    D,
                    "D4 and D5: test execution safety",
                    "Test scripts run project code, so isolation limits what they can access or change."
                ),
            ]
        );
        // The member puts the letter of the other one first and then the number of the point.
        let b = "!line Member B: I tested each other proposal against concrete failure modes; all four converge.\n!raise A B1 | Member A's B1 says focused tests check the reported failure; but such a test proves nothing about the original bug.\n!holds B A1 | I tried the case A1 emphasizes: a large project; it survives only because A2 escalates.\n!holds B A2 | Counterexample attempt: a change touching a shared utility; A2 says \"when feasible,\" so it survives.\n!raise C B3 | Member C's B3 never defines what \"affected\" means.\n!holds B C2 | I tried the strongest case for skipping tests: a fix that only touches documentation.\n!raise D B2 | Member D's B2 supplies no mapping from changed files to checks.\n!holds B D10 | I tried to break D10 by pointing at my own B5 flake fixture; both converge.";
        let turn = read(B, Part::Attack, b);
        assert!(turn.line.starts_with("I tested each other proposal"));
        assert_eq!(
            turn.acts[0],
            raise(
                A,
                1,
                "Member A's B1 says focused tests check the reported failure; but such a test proves nothing about the original bug."
            )
        );
        assert_eq!(
            turn.acts[1],
            holds(
                A,
                "I tried the case A1 emphasizes",
                "a large project; it survives only because A2 escalates."
            )
        );
        let about: Vec<_> = turn
            .acts
            .iter()
            .map(|act| match act {
                Act::Raise(Target::Point(seat, n), _) => (*seat, *n),
                Act::Holds(seat, ..) => (*seat, 0),
                _ => panic!("{act:?}"),
            })
            .collect();
        assert_eq!(
            about,
            [(A, 1), (A, 0), (A, 0), (C, 3), (C, 0), (D, 2), (D, 0)]
        );
        assert!(turn.unplaced.is_empty());

        let c = "!line C | Combine scoped tests with safe execution.\n!holds A focused/full-suite selection and zero-test handling | They limit delay.\n!raise B1 Project runtime does not bound cost: tests can hang or exhaust resources.\n!holds D command review and distinct pass/fail/skip/timeout outcomes | They address execution hazards.";
        let turn = read(C, Part::Attack, c);
        assert_eq!(turn.line, "Combine scoped tests with safe execution.");
        assert_eq!(
            turn.acts,
            [
                holds(
                    A,
                    "focused/full-suite selection and zero-test handling",
                    "They limit delay."
                ),
                raise(
                    B,
                    1,
                    "Project runtime does not bound cost: tests can hang or exhaust resources."
                ),
                holds(
                    D,
                    "command review and distinct pass/fail/skip/timeout outcomes",
                    "They address execution hazards."
                ),
            ]
        );
        let d = "!line | The proposals broadly agree.\n!holds A | Checked A2 and A5: broader tests reduce shared-code blind spots.\n!raise B1 | Project test runtime is not inherently bounded: a test can hang.";
        assert_eq!(
            read(D, Part::Attack, d).acts,
            [
                holds(
                    A,
                    "Checked A2 and A5",
                    "broader tests reduce shared-code blind spots."
                ),
                raise(
                    B,
                    1,
                    "Project test runtime is not inherently bounded: a test can hang."
                ),
            ]
        );
    }

    #[test]
    fn slips_of_form_are_read_as_meant() {
        for record in [
            "!close 7 | fixed",
            "  !close 7 fixed",
            "- !Close #7: fixed",
            "* !CLOSE | 7 | fixed",
            "1. !close 7| fixed",
            "2) **!close 7** | fixed",
            "**!close 7 | fixed**",
            "`!close` 7 | fixed",
            "`!close 7` | fixed",
            "### !close objection 7 | fixed |",
            "!close No. 7 | reason | fixed",
            "!close | 7. | fixed",
            "!close 7 | fixed\r\n",
            "\u{202e}!close 7 | fi\u{200f}xed",
        ] {
            assert_eq!(
                acts(A, Part::Review, record),
                [Act::Close(7, "fixed".into())],
                "{record}"
            );
        }
        for record in [
            "!holds A | counted | right",
            "!holds Member A | counted | right",
            "!HOLDS mEmBeR a counted | right",
            "!holds A2 | counted | right",
            "!holds B A2 counted | right",
            "!holds B | A | counted: right",
            "!holds A1, A2 and A3 | counted | right",
            "!hold a: what you checked | counted | right",
        ] {
            assert_eq!(
                acts(B, Part::Attack, record),
                [holds(A, "counted", "right")],
                "{record}"
            );
        }
        for (record, words) in [
            ("!point | x|y holds", "x|y holds"),
            ("!point x | y", "x | y"),
            ("!point B1: x", "x"),
            ("!point – x", "x"),
            ("!point 2 | x", "x"),
            ("!point claim | reason | x", "x"),
            ("!point A big one", "A big one"),
            ("!point | goes\n  on here\n\nbut not here", "goes on here"),
            ("!point | ends\n> not here", "ends"),
        ] {
            assert_eq!(
                acts(B, Part::Answer, record),
                [Act::Point(words.into())],
                "{record}"
            );
        }
        // Its line already said why.
        assert_eq!(
            acts(A, Part::Reply, "!change 7 | New words."),
            [Act::Change(7, "New words.".into(), "Checked.".into())]
        );
        assert_eq!(
            acts(A, Part::Reply, "!change 7 | 30 | It is enough."),
            [Act::Change(7, "30".into(), "It is enough.".into())]
        );
        assert_eq!(
            acts(B, Part::Attack, "!raise A1 | It hangs | No limit is named."),
            [raise(A, 1, "It hangs — No limit is named.")]
        );
        assert_eq!(
            acts(A, Part::Reply, "!change 7, 9 | cat x | sort | shorter"),
            [
                Act::Change(7, "cat x | sort".into(), "shorter".into()),
                Act::Change(9, "cat x | sort".into(), "shorter".into())
            ]
        );
        assert_eq!(
            acts(
                A,
                Part::Sign,
                "!raise S3 | wrong\n!object sentence:S4 | too"
            ),
            [
                Act::Object(Target::Sentence(3), "wrong".into()),
                Act::Object(Target::Sentence(4), "too".into())
            ]
        );
        for sign in ["!sign", "**!sign**", "!Sign |", "- `!sign`", "!sign A"] {
            assert_eq!(acts(A, Part::Sign, sign), [Act::Sign], "{sign}");
        }
    }

    #[test]
    fn a_reply_may_name_the_text_if_only_one_objection_is_against_it() {
        let mut frame = frame();
        for (no, n) in [(3, 6), (7, 1), (8, 1)] {
            frame.assigned.entry(B).or_default().push(no);
            frame.issues.push(types::Issue {
                no,
                by: A,
                against: Text {
                    target: Target::Point(B, n),
                    rev: 1,
                    words: "A claim.".into(),
                },
                why: "A doubt.".into(),
                status: types::Status::Open,
                accepted: None,
                trail: Vec::new(),
            });
        }
        let job = |part| Job {
            key: Key {
                wave: 1,
                seat: B,
                retry: false,
            },
            part,
            round: 3,
            attack: false,
            fault: None,
            kept: None,
        };
        let raw = "!line | Both are right in part.\n!change B6 | The guard is the warning at the threshold. | A fixed cutoff refused a small chat.\n!defend B1 | It forbids the timer only.\n!defend B2 | It holds.";
        assert_eq!(
            parse(raw, &job(Part::Reply), &frame).unwrap().acts,
            [Act::Change(
                3,
                "The guard is the warning at the threshold.".into(),
                "A fixed cutoff refused a small chat.".into()
            )]
        );
        let raw = "!line | Settled.\n!close B6 | It is settled.";
        assert!(
            parse(raw, &job(Part::Review), &frame)
                .unwrap()
                .acts
                .is_empty()
        );
    }

    /// Thousands of answers put together from pieces. When one is read wrongly, it is printed.
    #[test]
    fn what_stands_around_a_record_changes_nothing() {
        let mut seed = 0x5eed_cafe_1234_5678_u64;
        let mut random = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed % below as u64).unwrap()
        };
        let parts: [(Part, &[&str]); 5] = [
            (
                Part::Attack,
                &["!raise B1 | wrong", "!holds B | seen | right"],
            ),
            (Part::Reply, &["!change 7 | new | why", "!defend 7 | why"]),
            (Part::Review, &["!close 7 | fixed", "!keep 8 | open"]),
            (Part::Sign, &["!sign", "!object S1 | wrong"]),
            (Part::Repair, &["!change S1 | new | why"]),
        ];
        for (part, records) in parts {
            for _ in 0..1000 {
                let (mut shown, mut quoted) = (Vec::new(), Vec::new());
                for _ in 0..=random(4) {
                    let record = records[random(records.len())];
                    let piece = match random(8) {
                        0 => format!("> {record}"),
                        1 => format!("```\n{record}\n```"),
                        2 => format!("~~~~ text\n```\n{record}\n~~~~"),
                        3 => format!("\n    {record}"),
                        4 => format!("## Heading\n\t{record}"),
                        5 => format!("> Quoted.\n    {record}"),
                        6 => format!("I cannot write {record}"),
                        _ => "Prose, café.".into(),
                    };
                    quoted.push(piece.clone());
                    shown.push(piece);
                    shown.push(match random(6) {
                        0 => format!("- {record}"),
                        1 => format!("## **{record}**"),
                        2 => format!("2) `{record}`"),
                        3 => format!("{record}\ngoes on"),
                        4 => String::new(),
                        _ => record.into(),
                    });
                }
                let quoted = quoted.join("\n");
                assert_eq!(acts(A, part, &quoted), [], "{quoted}");
                let shown = shown.join("\n");
                let read = acts(A, part, &shown);
                for same in [
                    format!("Prose.\n\n{shown}"),
                    format!("{shown}\n\nProse."),
                    shown.replace('\n', "  \r\n"),
                ] {
                    assert_eq!(acts(A, part, &same), read, "{same}");
                }
            }
        }
    }

    #[test]
    fn markdown_blocks_end_a_lazy_quotation() {
        for block in [
            "- !sign",
            "  + !sign",
            "* !sign",
            "1. !sign",
            "2) !sign",
            "## !sign",
            "```\n!sign B\n```\n!sign",
            "---\n!sign",
            " * * *\n!sign",
            "___\n!sign",
        ] {
            assert_eq!(
                acts(A, Part::Sign, &format!("> Comment\n{block}")),
                [Act::Sign],
                "{block}"
            );
        }
        for quoted in ["!sign", "    - !sign", "--- words\n!sign", "> - !sign"] {
            assert!(acts(A, Part::Sign, &format!("> Comment\n{quoted}")).is_empty());
        }
    }

    #[test]
    fn nothing_is_closed_changed_or_signed_that_was_not_named() {
        for record in [
            "> !close 7 | fixed",
            "> Quoted.\n    !close 7 | fixed",
            "```\n!close 7 | fixed\n```",
            "~~~text\n!close 7 | fixed\n```\n!close 7 | fixed\n~~~",
            "```\n!close 7 | fixed",
            "I cannot write !close 7 | fixed",
            "`!close 7` would be wrong",
            "**!close 7** is not possible yet",
            "!close all | fixed",
            "!close 7-9 | fixed",
            "!close 7a | fixed",
            "!close 7.5 | fixed",
            "!close 7% | fixed",
            "!close 0 | fixed",
            "!close B7 | fixed",
            "!close B | fixed",
            "!close | fixed",
            "!close 7",
            "!close 7 |",
            "!close 7 or 8 | only one of them is fixed",
            "!close 7 or 8, only one of them is fixed",
            "!close 7 once S3 changes | fixed",
            "!close 7 if S3 changes",
            "!close 7 only once S3 changes",
            "!close 7 only if this holds: S3 changes",
            "!close 7 provided that S3 changes",
            "!close 7 as long as this holds: S3 changes",
            "!close 7 as soon as S3 changes",
            "!close 7 as long  as S3 changes",
            "!close 7 | as long as S3 changes",
            "!close 7 | only if S3 changes",
            "!close 7: if S3 changes",
            "!close 7 not yet: S3 is missing",
            "## An example\n    !close 7 | fixed\n    !sign",
            "```\nsome code\n```\n    !sign",
            "An example:\n\n    !close 7 | fixed\n    !sign\n\n\t!sign",
            "!closed 7 | fixed",
            "!change 7 x|y",
            "!sign | only if S3 changes",
            "!sign B",
            "!sign not yet",
            "!sign\nif S3 changes",
            "`!sign` is what I cannot write",
            "!sig",
        ] {
            assert_eq!(acts(A, Part::Review, record), [], "{record}");
        }
        assert_eq!(
            acts(A, Part::Review, "!keep 7"),
            [Act::Keep(7, String::new())]
        );
        assert_eq!(
            acts(A, Part::Review, "!keep 7"),
            [Act::Keep(7, String::new())]
        );
        assert_eq!(
            acts(
                A,
                Part::Review,
                "My judgment:\n    !close 7 | fixed\n\n1. The rest:\n   !close 8, 9 | fixed"
            ),
            [7, 8, 9].map(|no| Act::Close(no, "fixed".into()))
        );
        // A colon in the reason is no end of the numbers.
        assert_eq!(
            acts(
                A,
                Part::Review,
                "!close 7 The fallback works: the queue is drained."
            ),
            [Act::Close(
                7,
                "The fallback works: the queue is drained.".into()
            )]
        );
        // Only the first number is surely one, so the other is asked for again.
        assert_eq!(
            acts(A, Part::Review, "!close 7 2 of the tests pass"),
            [Act::Close(7, "2 of the tests pass".into())]
        );
        assert_eq!(
            read(
                A,
                Part::Sign,
                "!line | Fine.\n!sign\n> !object S3 | no\n\nThanks."
            )
            .acts,
            [Act::Sign]
        );
    }

    #[test]
    fn a_close_condition_must_qualify_the_settlement() {
        let mut frame = frame();
        frame.assigned.insert(A, vec![1]);
        let reader = Reader {
            me: A,
            part: Part::Review,
            frame: &frame,
        };
        for (reason, conditional) in [
            ("resolved if S2 changes", true),
            ("resolved—if S2 changes", true),
            ("resolved – only if S2 changes", true),
            ("resolved only — if S2 changes", true),
            ("That would be CLOSED only once S2 changes", true),
            ("settled when S2 changes", true),
            ("fine after S2 changes", true),
            ("ok unless S2 changes", true),
            ("okay only until S2 changes", true),
            ("good provided that S2 changes", true),
            ("gone as long as S2 stays", true),
            ("satisfied only as long as S2 stays", true),
            ("I agree if S2 changes", true),
            ("agreed only provided S2 changes", true),
            ("I accept only when S2 changes", true),
            ("accepted only after S2 changes", true),
            ("Only unless S2 changes", true),
            ("Only until S2 changes", true),
            ("It now runs only if the slot is full.", false),
            ("It now runs provided that the slot is full.", false),
            ("It now runs as long as the slot is full.", false),
            ("It is resolved and runs only if the slot is full.", false),
            ("The unresolved case runs only if the slot is full.", false),
        ] {
            let expected = if conditional { Act::Keep } else { Act::Close };
            for separator in [" | ", " "] {
                let value = format!("1{separator}{reason}");
                assert_eq!(
                    reader.acts("close", &value, &mut Turn::default()),
                    [expected(1, reason.into())],
                    "{value}"
                );
            }
        }
    }

    #[test]
    fn a_close_number_can_follow_a_nonbreaking_space() {
        assert_eq!(
            acts(A, Part::Review, "!close |\u{a0}7 | private reason"),
            [Act::Close(7, "private reason".into())]
        );
    }

    #[test]
    fn an_unknown_sentence_is_asked_for_beside_a_known_one() {
        let mixed = read(B, Part::Sign, "!object S1 and S99 | unsafe");
        let unknown = read(B, Part::Sign, "!object S99 | unsafe");
        assert_eq!(
            mixed.acts,
            [Act::Object(Target::Sentence(1), "unsafe".into())]
        );
        assert_eq!(unknown.unplaced.len(), 1);
        assert_eq!(mixed.unplaced, unknown.unplaced);
    }

    #[test]
    fn an_objection_without_a_clear_point_is_asked_for_again() {
        for record in [
            "!raise C | A zero exit",
            "!raise C99 | wrong",
            "!raise A C1 | whose?",
            "!raise | wrong",
            "!raise C1 |",
            "!raise this is wrong",
        ] {
            let turn = read(B, Part::Attack, &format!("!line | Checked.\n{record}"));
            assert_eq!(turn.acts, [], "{record}");
            assert_eq!(turn.unplaced.len(), 1, "{record}");
        }
        let turn = read(B, Part::Sign, "!sign\n!object 3 | wrong");
        assert_eq!((turn.acts, turn.unplaced.len()), (vec![Act::Sign], 1));
        // Where a member has one point, its letter is enough.
        let mut frame = frame();
        frame
            .texts
            .retain(|text| !matches!(text.target, Target::Point(C, 2..)));
        let job = Job {
            key: Key {
                wave: 1,
                seat: B,
                retry: false,
            },
            part: Part::Attack,
            round: 2,
            attack: false,
            fault: None,
            kept: None,
        };
        let turn = parse("!raise C | wrong", &job, &frame).unwrap();
        assert_eq!(turn.acts, [raise(C, 1, "wrong")]);
        assert_eq!(turn.line, "wrong");
    }

    #[test]
    fn a_changed_sentence_and_a_point_of_member_s_are_not_mixed_up() {
        let mut frame = frame();
        frame.seats.push(18);
        frame.texts.push(Text {
            target: Target::Point(18, 3),
            rev: 1,
            words: "A claim.".into(),
        });
        let job = Job {
            key: Key {
                wave: 1,
                seat: A,
                retry: false,
            },
            part: Part::Review,
            round: 2,
            attack: false,
            fault: None,
            kept: None,
        };
        frame.changed = vec![Target::Sentence(3)];
        let read = |frame: &Frame, record: &str| parse(record, &job, frame).unwrap().acts;
        let sentence = [Act::Raise(Target::Sentence(3), "wrong".into())];
        assert_eq!(read(&frame, "!raise S3 | wrong"), sentence);
        frame.changed.push(Target::Point(18, 3));
        assert_eq!(read(&frame, "!raise S3 | wrong"), []);
        assert_eq!(read(&frame, "!raise sentence:S3 | wrong"), sentence);
        assert_eq!(
            read(&frame, "!raise point:S3 | wrong"),
            [raise(18, 3, "wrong")]
        );
    }

    #[test]
    fn a_cut_answer_keeps_its_whole_records() {
        let raw = format!(
            "!line | Long.\n!close 7 | fixed\n!close 8 | half{CUT}!close 9 | fixed\n!keep 10 | open"
        );
        let turn = read(A, Part::Review, &raw);
        assert_eq!(
            turn.acts,
            [Act::Close(7, "fixed".into()), Act::Keep(10, "open".into())]
        );
        assert_eq!(turn.unplaced.len(), 1);
    }

    #[test]
    fn the_card_always_has_a_short_line() {
        let long = format!("!line {} last\n!point yes", "word ".repeat(40));
        let line = read(A, Part::Answer, &long).line;
        assert!(line.len() <= 160 && line.ends_with("word"));
        assert_eq!(
            read(A, Part::Attack, "!raise B1 | It can hang.").line,
            "It can hang."
        );
        assert_eq!(
            read(A, Part::Attack, "!raise B1 | x\n!line | A: Late.").line,
            "Late."
        );
        let job = Job {
            key: Key {
                wave: 1,
                seat: A,
                retry: false,
            },
            part: Part::Sign,
            round: 2,
            attack: false,
            fault: None,
            kept: None,
        };
        assert!(parse("I accept the document.", &job, &frame()).is_err());
        assert!(parse("```\n!line | Fine.\n!sign\n```", &job, &frame()).is_err());
    }

    /// The same record written twice counts once: a member who repeats a point, or a model that
    /// echoes a line, must not give the council a second copy of it.
    #[test]
    fn the_same_record_twice_is_read_once() {
        let turn = read(
            A,
            Part::Answer,
            "!line | Checked.\n!point | Tests come first.\n!point | Tests come first.\n!point | Tests come second.",
        );
        assert_eq!(
            points(&turn),
            ["Tests come first.", "Tests come second."],
            "a repeated point counts once"
        );
        let turn = read(
            B,
            Part::Attack,
            "!line | Checked.\n!raise A1 | It hangs.\n!raise A1 | It hangs.\n!raise A1 | It is slow.",
        );
        assert_eq!(
            turn.acts,
            [raise(A, 1, "It hangs."), raise(A, 1, "It is slow.")],
            "the same objection twice is one, a different one is two"
        );
    }

    /// Markdown shows "#tag" as text, not as a heading, so nothing under it turns into code.
    #[test]
    fn a_hash_without_a_space_after_it_is_text_and_hides_no_record() {
        assert_eq!(acts(A, Part::Sign, "#tag\n    !sign"), [Act::Sign]);
    }

    #[test]
    fn a_change_with_no_new_words_is_not_applied() {
        // An empty new-text field must not become a change that erases the old text.
        assert_eq!(acts(A, Part::Reply, "!change 7 |"), []);
    }

    #[test]
    fn a_line_of_the_full_length_is_shown_whole() {
        // The card shows at most 160 characters, and a line of exactly that many needs no cut.
        let raw = format!("!line | {}final", "word ".repeat(31));
        let line = read(A, Part::Answer, &raw).line;
        assert_eq!(line.chars().count(), 160);
        assert!(line.ends_with("word final"), "{line}");
    }

    #[test]
    fn a_plus_sign_does_not_make_an_objection_number() {
        assert_eq!(
            acts(A, Part::Review, "!close 7 fixed"),
            [Act::Close(7, "fixed".into())]
        );
        // "+7" is not the number 7: no objection is closed by guesswork.
        assert_eq!(acts(A, Part::Review, "!close +7 fixed"), []);
    }

    #[test]
    fn a_quote_does_not_end_at_a_number_without_a_list_mark() {
        assert!(acts(A, Part::Sign, "> Quoted.\n1 !sign").is_empty());
    }
}
