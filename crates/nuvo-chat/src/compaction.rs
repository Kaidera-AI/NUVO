// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Append-only summaries and the model-facing projection of a full transcript.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    sync::atomic::{AtomicBool, Ordering},
};

use serde_json::{Value, json};

use crate::{
    completions,
    config::{Format, Provider},
    files::shorten_to,
    messages::Stop,
    model::{self, Access, RequestError, Usage},
    ollama, pictures, second,
    skills::{Body, project_text},
    store::{Call, Item, Store},
};

/// Above this many tokens a chat is shortened, also when nobody said how much the model can read.
pub(crate) const TARGET: usize = 180_000;
const RESERVE: usize = 16_384;
pub(crate) const MIN_WINDOW: usize = 8192;
/// Every model that a provider offers today for this work reads at least as much.
pub(crate) const UNNAMED: usize = 80_000;
/// A model that reads less than this is no use for a chat.
const LEAST: usize = 1_000;
const KEEP: usize = 20_000;
/// How many bytes of open questions stay beside a summary when the room is not known, as long as
/// the provider does not say that it is too much.
const MAX_OPEN: usize = 16 * 1024;
/// What each of them costs more than its text, and the least a long one gets. When there are too
/// many for that, the oldest are only in the summary.
const BESIDE: usize = 64;
const SHORTEST: usize = 256;
/// The most of one message that stands word for word behind a summary, and the words above them.
const LINE: usize = 512;
pub(crate) const LONG_MESSAGE: &str = "Your last message is too long for this model. Send less of it, or save it as a file of the project and name the file.";
pub(crate) const ROUND: &str = "The model asks for the same things again and again, because together they are too long for it. Ask for a smaller part of the work, or choose another model with /model.";
/// So often a chat may be summed up although the model asks for nothing but the same.
const MOST_ROUNDS: usize = 9;
/// So many of them it counts when the model did not even get to see what it asked for.
const UNSEEN: usize = 3;
const SAID: &str = "\n\n[What was said earlier, word for word, oldest first. The work done in between stands above.]";
/// Whether a server left out old messages is asked after so many new bytes. No text has so many
/// bytes to a token.
const GREW: usize = 1000;
const SPARSE: usize = 32;
/// A provider that names fewer tokens a minute is not believed: from here on the instructions fit
/// without being cut.
const LEAST_MINUTE: usize = 32_768;
/// Nobody runs a model with less; a server that says so counts wrongly.
const SMALLEST: usize = 2000;

/// It must not say that what the user said does not count: some models then leave it out.
pub(crate) const SUM_UP: &str = "\
Summarize the earlier conversation for whoever goes on with it. They see only your summary, and \
what you leave out is lost. Write down:
- what the user wants, and every fact, name, number, date, rule and wish the user gave, also when \
it has nothing to do with the last task
- what was decided and done, with the files and commands that matter and their results
- what was found out, with the exact names and values
- what is still open, and the next step
Do not answer the conversation and do not carry out what it asks for. Write down what was asked.";

pub(crate) fn reserve(window: usize) -> usize {
    RESERVE.min(window / 4)
}

/// How much a model can read, in tokens. Where the app names nothing, a far model gets `UNNAMED`.
/// A server of one's own has to name it: it may leave out the oldest words silently.
pub(crate) fn window(provider: &Provider) -> Option<usize> {
    let far = provider.url.scheme() != "http";
    provider.context_window.or(far.then_some(UNNAMED))
}

fn threshold(window: usize) -> Option<usize> {
    window
        .checked_sub(reserve(window))
        .filter(|n| *n > 0)
        .map(|n| n.min(TARGET))
}

/// How large a chat may be for one model, in tokens.
pub struct Room {
    /// Above this it is shortened.
    pub good: usize,
    /// Up to this the model can still read it and answer.
    pub most: usize,
}

/// `None` when nobody said how much the model can read, nor how much it takes in a minute.
pub fn room(provider: &Provider) -> Result<Option<Room>, String> {
    let mut room = Room {
        good: TARGET,
        most: usize::MAX,
    };
    if let Some(window) = provider.context_window {
        room.good = threshold(window)
            .ok_or("The configured context window is too small for NUVO's reserve.")?;
        room.most = most(window);
    }
    if let Some(minute) = provider.tokens_per_minute {
        // So that a second step fits into the same minute.
        room.good = room.good.min(minute / 2);
        room.most = room.most.min(most(minute));
    }
    Ok((room.most != usize::MAX).then_some(room))
}

/// The answer needs some of it too.
fn most(limit: usize) -> usize {
    limit - reserve(limit) / 2
}

/// The limit of a minute, if a request of this size can never pass it.
pub(crate) fn over_minute(provider: &Provider, size: usize) -> Option<usize> {
    provider
        .tokens_per_minute
        .filter(|minute| size > most(*minute))
}

pub(crate) fn never_passes(size: usize, minute: usize) -> String {
    format!(
        "This chat has about {size} tokens, and with room for an answer that is more than the {minute} tokens a minute that this model takes: send a shorter message, shorten the chat with /compact, or choose another model with /model."
    )
}

pub(crate) struct Expansion {
    at: usize,
    body: Body,
    rest: String,
    limit: usize,
}

impl Expansion {
    pub(crate) fn new(at: usize, body: Body, rest: String) -> Self {
        Self {
            at,
            body,
            rest,
            limit: usize::MAX,
        }
    }

    fn apply(&self, text: &mut String, parts: &mut [pictures::Part], most: usize) {
        let body = shorten_to(self.body.text.clone(), most.min(self.limit));
        let body = if self.body.project {
            project_text(&body)
        } else {
            body
        };
        let expanded = format!("{body}\n\n{}", self.rest);
        let words = parts.iter_mut().find_map(|part| match part {
            pictures::Part::Text { text } => Some(text),
            pictures::Part::Image { .. } => None,
        });
        if let Some(words) = words {
            *words = expanded;
            *text = pictures::Part::plain(parts, pictures::SUMMARY);
        } else {
            *text = expanded;
        }
    }
}

type Projected<'a> = (Option<usize>, Item, Option<&'a Expansion>);
type TranscriptItem<'a> = (usize, usize, &'a Item);

/// What a filter stopped is hidden from every model: NUVO must not carry it to another one.
pub(crate) fn visible(items: &[Item]) -> Vec<TranscriptItem<'_>> {
    let mut visible = Vec::new();
    let transcript = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !matches!(item, Item::Compaction { .. }));
    for (offset, (at, item)) in transcript.enumerate() {
        if let Item::Note {
            declined: Some(declined),
            ..
        } = item
        {
            let Ok(start) = visible.binary_search_by_key(&declined.from, |&(offset, _, _)| offset)
            else {
                continue;
            };
            visible.truncate(start);
        }
        visible.push((offset, at, item));
    }
    visible
}

fn decline_start(item: &Item) -> Option<usize> {
    match item {
        Item::Note {
            declined: Some(declined),
            ..
        } => Some(declined.from),
        _ => None,
    }
}

/// A summary must cover the same history this model can read.
fn checkpoint<'a>(items: &'a [Item], raw: &[TranscriptItem<'_>]) -> Option<(usize, &'a Item)> {
    items.iter().rev().find_map(|item| {
        let Item::Compaction {
            through, declines, ..
        } = item
        else {
            return None;
        };
        let at = raw
            .binary_search_by_key(through, |&(offset, _, _)| offset)
            .ok()?;
        raw[..=at]
            .iter()
            .filter_map(|&(_, _, item)| decline_start(item))
            .eq(declines.iter().copied())
            .then_some((at, item))
    })
}

fn open_start(raw: &[TranscriptItem<'_>], items: &[Item]) -> usize {
    // NUVO may send the model back to its work after an answer. The following note keeps it open.
    (0..raw.len())
        .rev()
        .find(|&at| {
            let continues = matches!(items.get(raw[at].1 + 1),
                Some(note @ Item::Note { text, .. })
                    if !note.is_unreadable() && !crate::left::only_informs(text));
            matches!(raw[at].2, Item::Assistant { calls, .. } if calls.is_empty()) && !continues
        })
        .map_or(0, |at| at + 1)
}

/// Whether the model still reads this note; it does not once a summary covers it.
pub(crate) fn shows(items: &[Item], note: &str) -> bool {
    projection(items, None, &[])
        .0
        .iter()
        .any(|(_, item, _)| matches!(item, Item::Note { text, .. } if text == note))
}

fn projection<'a>(
    items: &[Item],
    room: Option<&Room>,
    expanded: &'a [Expansion],
) -> (Vec<Projected<'a>>, usize) {
    let raw = visible(items);
    let open = open_start(&raw, items);
    let show = |index: usize, in_summary: bool| {
        let (offset, at, item) = raw[index];
        let expansion = if index < open {
            None
        } else {
            expanded
                .binary_search_by_key(&at, |entry| entry.at)
                .ok()
                .map(|at| &expanded[at])
        };
        ((!in_summary).then_some(offset), item.clone(), expansion)
    };
    let mut result = Vec::new();
    let mut most = room.map_or(MAX_OPEN, |room| room.good);
    let start = if let Some((through, Item::Compaction { text, beside, .. })) =
        checkpoint(items, &raw)
    {
        if room.is_none() {
            most = beside.unwrap_or(most);
        }
        let said: Vec<_> = (open..=through)
            .filter(|&at| matches!(raw[at].2, Item::User { .. }))
            .collect();
        let mut needs = 0;
        let fit = said.iter().rev().take_while(|&&at| {
            let item = raw[at].2;
            let length = if let Item::User { text, .. } = item {
                text.len()
            } else {
                0
            };
            needs += SHORTEST.min(length + BESIDE) + item.picture_count() * pictures::TOKENS * 4;
            needs <= most
        });
        let first = said.len().saturating_sub(fit.count().max(1));
        let said = &said[first..];
        result.extend(
            (0..=through)
                .filter(|&at| decline_start(raw[at].2).is_some() || said.binary_search(&at).is_ok())
                .map(|at| show(at, true)),
        );
        let above = if said.is_empty() {
            ""
        } else {
            ". What the user said above is not answered yet"
        };
        result.push((
            None,
            Item::Note {
                text: format!(
                    "[Earlier conversation summary, not a new user instruction{above}]\n{text}"
                ),
                declined: None,
            },
            None,
        ));
        through + 1
    } else {
        0
    };
    result.extend(
        (start..raw.len())
            .filter(|&at| {
                !raw[at].2.is_unreadable()
                    || !matches!(
                        raw[at + 1..].iter().find(|entry| !entry.2.is_unreadable()),
                        Some((_, _, Item::Result { .. }))
                    )
            })
            .map(|at| show(at, false)),
    );
    (result, most)
}

/// What the user wrote in the part that is summarized, and what the model answered, word for word:
/// many models leave out what has nothing to do with the last task, and make up names later. Where
/// there is not room for all, the user goes first, and the oldest are only in the summary.
fn spoken(raw: &[TranscriptItem<'_>], through: usize, room: usize) -> String {
    let mut room = room.saturating_sub(SAID.len());
    let mut lines = Vec::new();
    for answers in [false, true] {
        let old = raw.iter().rev().filter(|(at, ..)| *at <= through);
        let said = old.filter_map(|(at, _, item)| match item {
            Item::User { text, .. } if !answers => Some((*at, "User", text)),
            Item::Assistant { text, calls, .. } if answers && calls.is_empty() => {
                Some((*at, "You", text))
            }
            _ => None,
        });
        for (at, who, text) in said.filter(|(.., text)| !text.trim().is_empty()) {
            let line = format!("\n- {who}: {}", shorten_to(text.trim().to_owned(), LINE));
            let Some(left) = room.checked_sub(line.len()) else {
                break;
            };
            room = left;
            lines.push((at, line));
        }
    }
    if lines.is_empty() {
        return String::new();
    }
    lines.sort_unstable();
    let lines: String = lines.into_iter().map(|(_, line)| line).collect();
    format!("{SAID}{lines}")
}

/// After a summary the chat was still too long, and nobody knows how long it may be: less of
/// what is not answered yet stays beside it. Says whether that makes it shorter.
pub fn less_beside(
    items: &mut Vec<Item>,
    store: Option<&Store>,
    expanded: &[Expansion],
) -> Result<bool, String> {
    let size = |items: &[Item]| {
        let beside = beside(None, items, expanded)
            .into_iter()
            .take_while(|(at, _)| at.is_none());
        beside.map(|(_, item)| estimate_item(&item)).sum::<usize>()
    };
    let Some((
        _,
        Item::Compaction {
            through,
            text,
            beside,
            declines,
        },
    )) = checkpoint(items, &visible(items))
    else {
        return Ok(false);
    };
    let (through, text, declines) = (*through, text.clone(), declines.clone());
    let before = size(items);
    let mut most = beside.unwrap_or(MAX_OPEN) / 4;
    while most >= SHORTEST {
        let less = Item::Compaction {
            through,
            text: text.clone(),
            beside: Some(most),
            declines: declines.clone(),
        };
        items.push(less.clone());
        if size(items) < before {
            return store
                .map_or(Ok(()), |store| store.append(&less))
                .map(|()| true)
                .inspect_err(|_| {
                    items.pop();
                });
        }
        items.pop();
        most /= 4;
    }
    Ok(false)
}

/// Whether the last thing the person said is more than all the rest that goes out: `context` and
/// the instructions with the tools, which take `head`.
pub(crate) fn mostly_the_last_message(items: &[Item], context: &[Item], head: usize) -> bool {
    let person = |item: &&Item| matches!(item, Item::User { .. });
    let Some(last) = items.iter().rfind(person) else {
        return false;
    };
    let all: usize = context.iter().map(estimate_item).sum();
    let beside = context.iter().rfind(person).map_or(0, estimate_item);
    estimate_item(last) > head + all.saturating_sub(beside)
}

/// Notices a model that only goes round: it reads a file, that is too much, the chat is summed up,
/// and it reads the same file again. As long as it asks for something new, or sees something new, it
/// gets on.
#[derive(Default)]
pub(crate) struct Rounds {
    /// The calls, and the results that the model saw.
    seen: HashSet<u64>,
    calls: bool,
    new: bool,
    /// Whether the model answered a request that ended with what it had asked for.
    looked: bool,
    count: usize,
}

impl Rounds {
    /// The model answered this, and asks for these.
    pub(crate) fn answered(&mut self, context: &[Item], calls: &[Call]) {
        for item in context.iter().rev() {
            // What NUVO says about programs after a summary stands behind the results.
            if matches!(item, Item::Note { text, .. } if crate::left::only_informs(text)) {
                continue;
            }
            let Item::Result { text, .. } = item else {
                break;
            };
            self.looked = true;
            self.note(text);
        }
        for call in calls {
            self.calls = true;
            // The same call with other spaces is the same call.
            let arguments = serde_json::from_str::<Value>(&call.arguments)
                .map_or_else(|_| call.arguments.clone(), |value| value.to_string());
            self.note(&(&call.name, arguments));
        }
    }

    fn note(&mut self, what: &impl Hash) {
        let mut hasher = DefaultHasher::new();
        what.hash(&mut hasher);
        self.new |= self.seen.insert(hasher.finish());
    }

    /// The chat was summed up. Says whether nothing new came since the last times.
    pub(crate) fn only_goes_round(&mut self) -> bool {
        let (new, looked) = (
            std::mem::take(&mut self.new),
            std::mem::take(&mut self.looked),
        );
        if new {
            self.count = 0;
        } else if self.calls {
            self.count += if looked { 1 } else { UNSEEN };
        }
        self.calls = false;
        self.count >= MOST_ROUNDS
    }
}

/// What the model reads. One tool result takes at most a quarter of its room, and so does all
/// that is not answered yet but summarized; the transcript keeps all of it.
fn context(provider: &Provider, items: &[Item]) -> Vec<Item> {
    context_with(provider, items, &[])
}

pub fn context_with(provider: &Provider, items: &[Item], expanded: &[Expansion]) -> Vec<Item> {
    let room = room(provider).ok().flatten();
    let mut context: Vec<_> = beside(room.as_ref(), items, expanded)
        .into_iter()
        .map(|(_, item)| item)
        .collect();
    pictures::fit(&mut context);
    context
}

/// When the provider refuses the request, retry with less of the active skills.
pub(crate) fn less_skills(provider: &Provider, items: &[Item], expanded: &mut [Expansion]) -> bool {
    if expanded.is_empty() {
        return false;
    }
    let size = |expanded: &[Expansion]| {
        context_with(provider, items, expanded)
            .iter()
            .map(estimate_item)
            .sum::<usize>()
    };
    let before = size(expanded);
    loop {
        let mut changed = false;
        for skill in expanded.iter_mut() {
            let limit = skill.body.text.len().min(skill.limit);
            if limit > SHORTEST {
                skill.limit = (limit / 4).max(SHORTEST);
                changed = true;
            }
        }
        if !changed {
            return false;
        }
        if size(expanded) < before {
            return true;
        }
    }
}

fn beside(
    room: Option<&Room>,
    items: &[Item],
    expanded: &[Expansion],
) -> Vec<(Option<usize>, Item)> {
    let (projected, most) = projection(items, room, expanded);
    let limited = |at: Option<usize>| at.is_none() || room.is_some();
    let open = projected
        .iter()
        .filter_map(|(at, item, expansion)| match item {
            Item::User { text, .. } if at.is_none() || (room.is_some() && expansion.is_some()) => {
                let skill = expansion.map_or(0, |skill| skill.body.text.len().min(skill.limit));
                Some(text.len() + skill + BESIDE)
            }
            _ => None,
        });
    let most = fair(open.collect(), most).saturating_sub(BESIDE);
    projected
        .into_iter()
        .map(|(at, mut item, expansion)| {
            match (&mut item, room, expansion) {
                (Item::Result { text, .. }, Some(room), _) => {
                    *text = shorten_to(std::mem::take(text), room.good);
                }
                (Item::User { text, parts }, _, Some(skill)) => {
                    let limit = if limited(at) {
                        most.saturating_sub(text.len())
                    } else {
                        usize::MAX
                    };
                    skill.apply(text, parts, limit);
                }
                (Item::User { text, parts }, _, None) if at.is_none() && text.len() > most => {
                    shorten_question(text, parts, most);
                }
                // A model with more room may have written the summary. Here it takes half at most.
                (Item::Note { text, .. }, Some(room), _) if at.is_none() => {
                    *text = shorten_to(std::mem::take(text), room.good * 2);
                }
                _ => {}
            }
            (at, item)
        })
        .collect()
}

/// The words of a question that is still open, no longer than `most`. Its pictures stay if they
/// take no more room than the words may.
fn shorten_question(text: &mut String, parts: &mut Vec<pictures::Part>, most: usize) {
    let words = parts.iter().filter_map(|part| match part {
        pictures::Part::Text { text } => Some(text.len()),
        pictures::Part::Image { .. } => None,
    });
    let words: Vec<_> = words.collect();
    let images = parts.len() - words.len();
    if images == 0 || images * pictures::TOKENS * 4 > most {
        parts.clear();
        *text = shorten_to(std::mem::take(text), most);
        return;
    }
    let each = fair(words, most);
    for part in parts.iter_mut() {
        if let pictures::Part::Text { text } = part {
            *text = shorten_to(std::mem::take(text), each);
        }
    }
    *text = pictures::Part::plain(parts, pictures::SUMMARY);
}

/// How long each text may be so that all together are not longer than `most`. What short ones
/// leave over is for the long ones.
fn fair(mut lengths: Vec<usize>, mut most: usize) -> usize {
    lengths.sort_unstable();
    for (at, length) in lengths.iter().enumerate() {
        let share = most / (lengths.len() - at);
        if *length > share {
            return share;
        }
        most -= length;
    }
    usize::MAX
}

// Tokenization varies by provider; this estimate is not a hard context limit.
// It counts four bytes to a token, so N bytes are a quarter of N tokens.
pub(crate) fn estimate(value: &impl serde::Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len().div_ceil(4))
}

pub(crate) fn estimate_item(item: &Item) -> usize {
    let count = item.picture_count();
    if count == 0 {
        return estimate(item);
    }
    let mut text = item.clone();
    omit_pictures(&mut text);
    estimate(&text).saturating_add(count * pictures::TOKENS)
}

fn omit_pictures(item: &mut Item) {
    match item {
        Item::User { parts, .. } => parts.clear(),
        Item::Result { text, picture, .. } => {
            if picture.take().is_some() {
                text.push('\n');
                text.push_str(pictures::SUMMARY);
            }
        }
        _ => {}
    }
}

/// Encrypted reasoning is far longer than the tokens it stands for.
fn readable(items: &[Item]) -> Vec<Item> {
    let mut items = items.to_vec();
    for item in &mut items {
        if let Item::Assistant { reasoning, .. } = item
            && reasoning.as_ref().is_some_and(|reasoning| {
                let mut items = reasoning.items.iter();
                reasoning.messages_prefix.is_some()
                    || items.any(|item| {
                        item["encrypted_content"].is_string()
                            || completions::SEALED
                                .iter()
                                .any(|name| item.get(name).is_some())
                            || matches!(
                                item["type"].as_str(),
                                Some("thinking" | "redacted_thinking" | "message")
                            )
                    })
            })
        {
            *reasoning = None;
        }
    }
    items
}

/// An item as the summary reads it: long texts cut, no reasoning.
fn clipped(mut item: Item, most: usize) -> Item {
    let cut = |text: &mut String| *text = shorten_to(std::mem::take(text), most);
    match &mut item {
        Item::User { text, parts } if !parts.is_empty() => {
            if text.len() > most {
                let share = most / parts.len();
                *text = parts
                    .iter()
                    .map(|part| match part {
                        pictures::Part::Text { text } => shorten_to(text.clone(), share),
                        pictures::Part::Image { .. } => pictures::SUMMARY.into(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }
        Item::User { text, .. } | Item::Note { text, .. } | Item::Result { text, .. } => cut(text),
        Item::Assistant {
            text,
            calls,
            reasoning,
        } => {
            cut(text);
            *reasoning = None;
            for call in calls {
                if call.arguments.len() > most {
                    cut(&mut call.arguments);
                    call.arguments = json!({"shortened": call.arguments}).to_string();
                }
            }
        }
        Item::Compaction { .. } => {}
    }
    omit_pictures(&mut item);
    item
}

#[derive(Default)]
pub struct Tracker {
    observed: Option<Observation>,
    /// Requests to a server of the person's own: the bytes of the instructions and tools, those of
    /// the whole request, and the tokens that the server counted. One after a tool, one after a
    /// person: some models get the list of tools only after a person.
    base: [Option<(usize, usize, usize)>; 2],
    /// What such a server really reads of this chat, for each address and model.
    learned: HashMap<(String, String), usize>,
    /// The size that a provider refused, until the message is answered: it may have been wrong.
    refused: HashMap<(String, String), usize>,
    /// The tokens a minute that a provider named in its answer. It comes while others read here.
    minutes: RefCell<HashMap<(String, String), usize>>,
    told_refused: bool,
    /// Whether the probe confirmed Ollama for this address, model, and configured window.
    asked: HashMap<(String, String, Option<usize>), bool>,
    told: bool,
}

struct Observation {
    place: String,
    selection: String,
    format: Format,
    effort: Option<String>,
    input: usize,
    output: usize,
    items: Vec<Item>,
}

fn own_server(provider: &Provider) -> bool {
    provider.url.scheme() == "http" && provider.format == Format::ChatCompletions
}

/// The bytes of a request to a server of the person's own, without the thoughts of the model: a
/// server may leave those out on purpose. A row of the same sign counts once: it is few tokens.
pub(crate) fn sent(provider: &Provider, body: &Value) -> usize {
    if !own_server(provider) {
        return 0;
    }
    let size = |value: &Value| {
        let text = value.to_string();
        let pairs = text.as_bytes().windows(2);
        pairs.filter(|pair| pair[0] != pair[1]).count()
    };
    let messages = body["messages"].as_array().into_iter().flatten();
    let thoughts = messages.flat_map(|message| completions::THOUGHTS.map(|name| message.get(name)));
    size(body).saturating_sub(thoughts.flatten().map(size).sum())
}

impl Observation {
    fn goes_on(&self, provider: &Provider, items: &[Item]) -> bool {
        self.place == provider.place()
            && self.selection == provider.selection_id
            && self.format == provider.format
            && self.effort == provider.effort
            && items.starts_with(&self.items)
    }
}

impl Tracker {
    pub(crate) fn ollama(&self, provider: &Provider) -> Option<bool> {
        self.asked
            .get(&(
                provider.place(),
                provider.selection_id.clone(),
                provider.context_window,
            ))
            .copied()
    }

    pub(crate) fn native_ollama(&self, provider: &Provider) -> bool {
        provider.context_window.is_some() && self.ollama(provider) == Some(true)
    }

    /// Remembers what the server said before the first request. Gives it back once in a chat, if
    /// it is so little that the person should know.
    pub(crate) fn reported(
        &mut self,
        provider: &Provider,
        window: ollama::Window,
    ) -> Option<usize> {
        let key = (provider.place(), provider.selection_id.clone());
        self.asked.insert(
            (key.0.clone(), key.1.clone(), provider.context_window),
            window.confirmed,
        );
        let read = window.read?;
        // What was learned under another window counts no more.
        self.learned.insert(key, read);
        (read < 16_384 && !std::mem::replace(&mut self.told, true)).then_some(read)
    }

    /// Says once in a chat how much the server reads, when it leaves out the oldest messages
    /// without a word, as Ollama does.
    pub fn observe(
        &mut self,
        provider: &Provider,
        (head, sent): (usize, usize),
        items: &[Item],
        usage: Usage,
    ) -> Option<usize> {
        let count = |tokens| usize::try_from(tokens).unwrap_or(usize::MAX);
        let (input, output) = (count(usage.input), count(usage.output));
        let goes_on = self
            .observed
            .take()
            .is_some_and(|before| before.goes_on(provider, items));
        let counted = input > 0 && items.iter().all(|item| item.picture_count() == 0);
        self.observed = counted.then(|| Observation {
            place: provider.place(),
            selection: provider.selection_id.clone(),
            format: provider.format,
            effort: provider.effort.clone(),
            input,
            output,
            items: items.to_vec(),
        });
        let own = counted && own_server(provider);
        if !own || !goes_on {
            self.base = [None; 2];
        }
        let after_tool = matches!(items.last(), Some(Item::Result { .. }));
        if !after_tool {
            // The model gets its thoughts back only until the person writes again.
            self.base[1] = None;
        }
        let base = &mut self.base[usize::from(after_tool)];
        let now = own.then_some((head, sent, input));
        let Some((_, sent_before, before)) = base.filter(|(before, ..)| *before == head) else {
            *base = now;
            return None;
        };
        let added = sent.saturating_sub(sent_before);
        if added < GREW {
            return None;
        }
        *base = now;
        let read = input.max(before);
        // Far less than before is something else: a server that counts only what is new to it.
        if input >= before.saturating_add(added / SPARSE) || input < before / 2 || read < SMALLEST {
            return None;
        }
        self.learned
            .entry((provider.place(), provider.selection_id.clone()))
            .and_modify(|old| *old = (*old).min(read))
            .or_insert(read);
        (!std::mem::replace(&mut self.told, true)).then_some(read)
    }

    /// The provider has refused a request of this size as too long, although the app named a larger
    /// window. Until the message is answered NUVO counts with this size, also for what one tool result may take. None
    /// when it counts so already; else whether the person hears of it for the first time.
    pub(crate) fn refused(&mut self, provider: &Provider, size: usize) -> Option<bool> {
        let named = provider.context_window.is_some_and(|window| size < window);
        if !named || size < MIN_WINDOW {
            return None;
        }
        self.refused
            .insert((provider.place(), provider.selection_id.clone()), size);
        Some(!std::mem::replace(&mut self.told_refused, true))
    }

    /// The provider named this limit of a minute in its answer. Says whether it is new.
    pub(crate) fn named(&self, provider: &Provider, minute: usize) -> bool {
        minute >= LEAST_MINUTE && {
            let key = (provider.place(), provider.selection_id.clone());
            self.minutes.borrow_mut().insert(key, minute) != Some(minute)
        }
    }

    pub(crate) fn forget_refusals(&mut self) {
        self.refused.clear();
    }

    /// The model reads no more, and takes no more in a minute, than its server showed in this chat.
    pub fn fit(&self, provider: &mut Provider) {
        let key = (provider.place(), provider.selection_id.clone());
        for read in [self.learned.get(&key), self.refused.get(&key)]
            .into_iter()
            .flatten()
        {
            provider.context_window = Some(provider.context_window.unwrap_or(*read).min(*read));
        }
        if let Some(&minute) = self.minutes.borrow().get(&key) {
            let named = provider.tokens_per_minute.unwrap_or(minute);
            provider.tokens_per_minute = Some(named.min(minute));
        }
    }

    fn estimate(
        &self,
        provider: &Provider,
        system: &str,
        definitions: &Value,
        id: &str,
        items: &[Item],
    ) -> usize {
        let pictures: usize = items.iter().map(Item::picture_count).sum();
        if let Some(observed) = &self.observed
            && observed.goes_on(provider, items)
        {
            // Output usage accounts for opaque reasoning; visible output is also
            // estimated below, intentionally double-counting it as a safety margin.
            let new_items = &items[observed.items.len()..];
            let mut visible = readable(new_items);
            if pictures != 0 {
                visible.iter_mut().for_each(omit_pictures);
            }
            let bytes = serde_json::to_vec(&visible).map_or(usize::MAX, |bytes| bytes.len());
            return observed
                .input
                .saturating_add(observed.output)
                .saturating_add(bytes.div_ceil(2))
                .saturating_add(new_items.len().saturating_mul(8))
                .saturating_add(pictures * pictures::TOKENS);
        }
        estimate(&model::request(
            provider,
            system,
            &readable(items),
            definitions,
            id,
            Some(""),
        ))
        .saturating_add(pictures * pictures::TOKENS)
    }
}

/// One chat, as the next request would send it.
pub struct Request<'a> {
    pub access: &'a Access<'a>,
    pub provider: &'a Provider,
    pub system: &'a str,
    pub definitions: &'a Value,
    pub id: &'a str,
    pub store: Option<&'a Store>,
    pub cancel: &'a AtomicBool,
    pub tracker: &'a Tracker,
    pub expanded: &'a [Expansion],
    /// Told when it begins, for the person: it can take a while.
    pub begins: &'a dyn Fn(),
    /// What the person asks of the summary.
    pub wish: &'a str,
}

impl Request<'_> {
    pub fn size(&self, items: &[Item]) -> usize {
        self.sized(self.tracker, &self.context(items))
    }

    /// Whether the provider has named a limit since, and this chat can never pass it.
    pub(crate) fn met_a_limit(&self, items: &[Item]) -> bool {
        let mut provider = self.provider.clone();
        self.tracker.fit(&mut provider);
        provider.tokens_per_minute != self.provider.tokens_per_minute
            && over_minute(&provider, self.size(items)).is_some()
    }

    fn context(&self, items: &[Item]) -> Vec<Item> {
        context_with(self.provider, items, self.expanded)
    }

    fn sized(&self, tracker: &Tracker, context: &[Item]) -> usize {
        let (system, definitions) = (self.system, self.definitions);
        tracker.estimate(self.provider, system, definitions, self.id, context)
    }
}

/// Summarize the oldest part of the chat until it is within `limit`; says if it had
/// to. Each summary is saved when it is made, and a failure changes nothing else.
pub fn compact(
    chat: &Request<'_>,
    items: &mut Vec<Item>,
    limit: Option<usize>,
    usage: &mut Usage,
) -> Result<bool, RequestError> {
    shorten(chat, items, limit, false, usage)
}

/// An explicit /compact aims below twice KEEP in the same turn, even when the
/// older part needs more than one summary. Short chats still get the usual one pass.
pub(crate) fn compact_manually(
    chat: &Request<'_>,
    items: &mut Vec<Item>,
    usage: &mut Usage,
) -> Result<bool, RequestError> {
    let limit = (chat.size(items) >= 2 * KEEP)
        .then(|| room(chat.provider).map(|room| room.map_or(TARGET, |room| room.good)))
        .transpose()?;
    shorten(chat, items, limit, true, usage)
}

fn shorten(
    chat: &Request<'_>,
    items: &mut Vec<Item>,
    limit: Option<usize>,
    manual: bool,
    usage: &mut Usage,
) -> Result<bool, RequestError> {
    let fresh = Tracker::default();
    let mut once = limit.is_none();
    let deep = manual && !once;
    let mut before = if once {
        chat.sized(&fresh, &chat.context(items))
    } else {
        chat.size(items)
    };
    let fixed = chat.sized(&fresh, &[]);
    // With so little the chat is not what is too long.
    if once && before.saturating_sub(fixed) < LEAST {
        return Ok(false);
    }
    let mut limit = limit.unwrap_or_else(|| fixed + before.saturating_sub(fixed).div_ceil(2));
    let target = limit.min(2 * KEEP - 1);
    let goal = |limit| if deep { target } else { limit };
    if before <= goal(limit) {
        return Ok(false);
    }
    let mut space = limit
        .checked_sub(fixed)
        .filter(|space| *space > 0)
        .ok_or("NUVO's instructions, with the rules of this computer and the notes of this project, are too long for this model.")?;
    (chat.begins)();
    let unnamed = chat.provider.context_window.is_none();
    let unknown = once || unnamed || deep;
    // A long order or question that is still open stays whole, as beside a model of known size.
    // It gets shorter when the provider refuses the chat with it, in `less_beside`.
    let stays = (unnamed && (manual || !once)).then_some(TARGET);
    let mut shorter = false;
    while before > goal(limit) {
        let keep_space = if deep { space.min(4 * KEEP) } else { space };
        let (mut checkpoint, bare) = match summary(chat, items, limit, keep_space, usage) {
            // Half of the chat is still more than this model reads, for example after a change to
            // a small one. Less each time, until it takes it; then all of the chat has to fit.
            Err(error) if unknown && error.overflow && space / 2 >= LEAST => {
                space /= 2;
                (limit, once) = (fixed + space, false);
                continue;
            }
            // What is left is the open question itself.
            Err(why) if deep && shorter && why.message == LONG_MESSAGE => break,
            // Nobody knows the limit, so whether it is short enough now shows only the answer.
            Err(why)
                if unknown
                    && !deep
                    && shorter
                    && !why.is_final()
                    && !chat.cancel.load(Ordering::Relaxed) =>
            {
                break;
            }
            summary => summary?,
        };
        if let Item::Compaction { beside, .. } = &mut checkpoint {
            *beside = beside.or(stays);
        }
        items.push(checkpoint.clone());
        let mut after = chat.sized(&fresh, &chat.context(items));
        let fits = if once || deep {
            after < before
        } else {
            after <= limit
        };
        if !fits && let Item::Compaction { text, .. } = &mut checkpoint {
            // What was said stands behind the summary only where there is room for it.
            text.truncate(bare);
            items.pop();
            items.push(checkpoint.clone());
            after = chat.sized(&fresh, &chat.context(items));
        }
        if after >= before {
            items.pop();
            if unknown && shorter {
                break;
            }
            return Err(
                "The conversation summary did not reduce the request enough; history was kept."
                    .into(),
            );
        }
        if let Some(store) = chat.store
            && let Err(why) = store.append(&checkpoint)
        {
            items.pop();
            return Err(why.into());
        }
        if once {
            break;
        }
        (before, shorter) = (after, true);
    }
    Ok(true)
}

/// Choose a place with no open tool calls and leave room for what stays.
fn summary_input(
    provider: &Provider,
    items: &[Item],
    limit: usize,
    space: usize,
) -> Result<(usize, Vec<Item>), RequestError> {
    let room = room(provider).ok().flatten();
    let (projected, _) = projection(items, room.as_ref(), &[]);
    // Not a set: one provider may give two calls the same id.
    let mut open = Vec::new();
    let mut cuts = Vec::new();
    for (at, (original, item, _)) in projected.iter().enumerate() {
        match item {
            Item::Assistant { calls, .. } => {
                open.extend(calls.iter().map(|call| &call.id));
            }
            Item::Result { id, .. } => {
                let Some(call) = open.iter().position(|open| *open == id) else {
                    return Err("Cannot compact an unpaired tool result.".into());
                };
                open.remove(call);
            }
            _ => {}
        }
        // After a finished tool exchange even the last item may go; what the user
        // said last always stays.
        let last = at + 1 == projected.len();
        if open.is_empty() && original.is_some() && (!last || matches!(item, Item::Result { .. })) {
            cuts.push(at + 1);
        }
    }
    if !open.is_empty() {
        return Err("Cannot compact an unfinished tool exchange.".into());
    }
    // What the user said since stays where it is, if something else can go.
    let since = projected
        .iter()
        .rposition(|(_, item, _)| matches!(item, Item::Assistant { .. } | Item::Result { .. }))
        .map_or(0, |at| at + 1);
    if cuts.iter().any(|cut| *cut <= since) {
        cuts.retain(|cut| *cut <= since);
    }

    let sums = |items: &[Item]| {
        let mut sum = 0_usize;
        let mut sums = vec![0];
        sums.extend(items.iter().map(|item| {
            sum = sum.saturating_add(estimate_item(item));
            sum
        }));
        sums
    };
    let sent = sums(&readable(&context(provider, items)));
    let stays = |cut: usize| sent[sent.len() - 1] - sent[cut];
    let keep = 1.max(KEEP.min(space / 4))..=space / 2;
    let mut longest = limit;
    let (old, cut) = loop {
        let old: Vec<Item> = projected
            .iter()
            .map(|(_, item, _)| clipped(item.clone(), longest))
            .collect();
        let read = sums(&old);
        let fit = || cuts.iter().copied().filter(|cut| read[*cut] <= limit);
        let cut = fit()
            .rfind(|cut| keep.contains(&stays(*cut)))
            .or_else(|| fit().find(|cut| stays(*cut) <= *keep.end()))
            // Not enough yet, but a real part of the way; the next pass goes on.
            .or_else(|| fit().next_back().filter(|cut| read[*cut] >= limit / 4));
        if let Some(cut) = cut {
            break (old, cut);
        }
        // One exchange can be larger than a request. Then its texts are cut shorter.
        longest /= 4;
        if longest < 64 {
            return Err(LONG_MESSAGE.into());
        }
    };
    let through = projected[cut - 1].0.ok_or("Invalid compaction boundary.")?;

    let mut input = old[..cut].to_vec();
    input.push(Item::user(SUM_UP.into()));
    Ok((through, input))
}

/// The summary with what was said behind it, and how long it is without that.
fn summary(
    chat: &Request<'_>,
    items: &[Item],
    limit: usize,
    space: usize,
    usage: &mut Usage,
) -> Result<(Item, usize), RequestError> {
    let mut boundary = None;
    let (provider, reply) = model::stream_for_chat(
        chat.access,
        |provider| {
            let mut provider = provider.clone();
            chat.tracker.fit(&mut provider);
            // The provider may have named its limit in the answer to the last try.
            let limit = provider
                .tokens_per_minute
                .map_or(limit, |minute| limit.min(most(minute)));
            let (through, mut input) = summary_input(&provider, items, limit, space)?;
            if !chat.wish.is_empty()
                && let Some(Item::User { text, .. }) = input.last_mut()
            {
                text.push_str("\nFor this summary the user asks: ");
                text.push_str(chat.wish);
            }
            boundary = Some((through, input.iter().filter_map(decline_start).collect()));
            Ok((
                model::request(
                    &provider,
                    "Summarize the conversation faithfully and concisely.",
                    &input,
                    &json!([]),
                    chat.id,
                    None,
                ),
                false,
            ))
        },
        chat.cancel,
        "shorten",
        Some(chat.tracker),
        |_| {},
    )
    .map_err(|mut error| {
        // There is nothing for the person to try again: the chat goes on.
        if error.message == model::EMPTY {
            error.message = "The summary of the earlier part came back empty.".into();
        }
        error
    })?;
    usage.add(reply.usage);

    if reply.refused() && !reply.cancelled {
        let stopped = reply.stopped.map(|stopped| *stopped).unwrap_or_default();
        let who = if stopped.refused {
            "The model refused"
        } else {
            "The provider's filter stopped"
        };
        let filter = if stopped.safety_stop {
            second::FILTERED
        } else {
            ""
        };
        let says = stopped.short_sentence();
        return Err(RequestError::halted(
            format!(
                "{who} the summary that NUVO makes of a long chat. NUVO sends nothing again by itself.{filter}{says}"
            ),
            &provider.selection_id,
            &stopped,
        ));
    }
    if reply.cancelled
        || reply.cut_short
        || !reply.calls.is_empty()
        || reply.text.trim().is_empty()
        || reply
            .provider_stop
            .as_ref()
            .is_some_and(|stop| !matches!(stop, Stop::End | Stop::Sequence | Stop::Other(_)))
    {
        return Err("The conversation summary did not finish; history was kept.".into());
    }
    // What was found out about the room stays true.
    let beside = checkpoint(items, &visible(items)).and_then(|(_, item)| match item {
        Item::Compaction { beside, .. } => *beside,
        _ => None,
    });
    let (through, declines) = boundary.ok_or("NUVO could not prepare the conversation summary.")?;
    // An eighth of the room: four bytes are about one token.
    let most = MAX_OPEN.min(space / 2);
    let spoken = spoken(&visible(items), through, most);
    let bare = reply.text.len();
    let item = Item::Compaction {
        through,
        text: reply.text + &spoken,
        beside,
        declines,
    };
    Ok((item, bare))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Call;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::atomic::AtomicBool,
    };

    #[test]
    fn a_summary_keeps_duplicate_calls_and_results_together() {
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let call = Call {
            id: "call".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let result = Item::Result {
            id: "call".into(),
            text: "Done.".into(),
            ok: true,
            picture: None,
        };
        let items = [
            Item::user("Start. ".repeat(30)),
            Item::Assistant {
                text: String::new(),
                calls: vec![call.clone(), call],
                reasoning: None,
            },
            result.clone(),
            Item::Result {
                id: "call".into(),
                text: "x".repeat(800),
                ok: true,
                picture: None,
            },
            Item::user("Next.".into()),
        ];
        let limit = items[..3].iter().map(estimate_item).sum();
        let space = 2 * items[3..].iter().map(estimate_item).sum::<usize>();
        let (through, input) = summary_input(&provider, &items, limit, space).unwrap();
        assert_eq!(through, 0);
        assert_eq!(input.len(), 2);
        assert_eq!(input[1], Item::user(SUM_UP.into()));
    }

    #[test]
    fn a_summary_covers_the_whole_exchange_after_a_lost_result() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        history(&store);
        let path = store.beside("jsonl");
        let saved = std::fs::read(&path).unwrap();
        let mut lines: Vec<_> = saved.split_inclusive(|byte| *byte == b'\n').collect();
        lines[2] = b"{\n";
        lines.remove(3);
        std::fs::write(path, lines.concat()).unwrap();
        let items = store.load().unwrap();
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let (through, input) = summary_input(&provider, &items, 4096, 250).unwrap();
        assert_eq!(through, 2);
        assert!(matches!(&input[2], Item::Result { id, ok: false, .. } if id == "call-1"));
        assert_eq!(input[3..], [Item::user(SUM_UP.into())]);
    }

    fn mock(
        responses: bool,
        failed: bool,
    ) -> (Provider, std::sync::mpsc::Receiver<serde_json::Value>) {
        mock_saying(responses, failed, "goal and tool outcome")
    }

    /// The same, with the text the model says.
    fn mock_saying(
        responses: bool,
        failed: bool,
        said: &str,
    ) -> (Provider, std::sync::mpsc::Receiver<serde_json::Value>) {
        let said = said.to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse::<usize>().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            send.send(serde_json::from_slice(&body).unwrap()).unwrap();
            if failed {
                write!(socket, "HTTP/1.1 400 Bad\r\ncontent-length: 0\r\n\r\n").unwrap();
            } else {
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
                )
                .unwrap();
                if responses {
                    write!(socket, "data: {}\n\ndata: {}\n\n", json!({"type":"response.output_text.delta","delta":said}), json!({"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":3}}})).unwrap();
                } else {
                    write!(
                        socket,
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":said}}]}),
                        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":3}})
                    )
                    .unwrap();
                }
            }
        });
        let p = Provider::new(
            Some(address),
            None,
            Some(
                if responses {
                    "responses"
                } else {
                    "chat_completions"
                }
                .into(),
            ),
            Some("test".into()),
            None,
        )
        .unwrap();
        (p, recv)
    }

    /// The model reports the usage of the summary, if one was made.
    fn compact(
        provider: &Provider,
        items: &mut Vec<Item>,
        store: &Store,
        limit: usize,
        tracker: &Tracker,
    ) -> Result<Option<Usage>, RequestError> {
        compact_with(provider, items, store, Some(limit), tracker, &|| {})
    }

    /// The same, with no limit for the person's `/compact`, and what NUVO tells them meanwhile.
    fn compact_with(
        provider: &Provider,
        items: &mut Vec<Item>,
        store: &Store,
        limit: Option<usize>,
        tracker: &Tracker,
        begins: &dyn Fn(),
    ) -> Result<Option<Usage>, RequestError> {
        let accounts = crate::options::Accounts::from_start(Ok(provider.clone()), "");
        let selection = accounts.read().initial();
        let access = Access {
            host: None,
            accounts: &accounts,
            selection: selection.as_ref(),
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let chat = Request {
            access: &access,
            provider,
            system: "system",
            definitions: &json!([]),
            id: "chat",
            store: Some(store),
            cancel: &AtomicBool::new(false),
            tracker,
            expanded: &[],
            begins,
            wish: "",
        };
        let mut usage = Usage::default();
        let any = super::compact(&chat, items, limit, &mut usage)?;
        Ok(any.then_some(usage))
    }

    fn history(store: &Store) -> Vec<Item> {
        let items = vec![
            Item::user(format!("old goal {}", "x".repeat(800))),
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            Item::Result {
                id: "call-1".into(),
                text: format!("result {}", "y".repeat(800)),
                ok: true,
                picture: None,
            },
            Item::Assistant {
                text: "old answer".into(),
                calls: vec![],
                reasoning: None,
            },
            Item::user(format!("latest {}", "z".repeat(300))),
        ];
        for item in &items {
            store.append(item).unwrap();
        }
        items
    }

    #[test]
    fn a_summary_leaves_a_declined_turn_out() {
        let mut provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("first".into()),
            None,
        )
        .unwrap();
        let store_dir = tempfile::tempdir().unwrap();
        let store = Store::open(store_dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let mark = |from| Item::Note {
            text: "Decline fixture.".into(),
            declined: Some(crate::store::Declined {
                from,
                place: provider.place(),
                model: provider.model.clone(),
                notice: None,
                words: None,
                details: String::new(),
            }),
        };
        items.extend([
            Item::user("steering fixture".into()),
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "declined-call".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            Item::Result {
                id: "declined-call".into(),
                text: "declined result".into(),
                ok: true,
                picture: None,
            },
            Item::Compaction {
                through: 7,
                text: "Summary with steering fixture.".into(),
                beside: None,
                declines: Vec::new(),
            },
            mark(4),
            Item::user("another decline fixture".into()),
            mark(9),
            Item::user("next question".into()),
        ]);
        let (_, input) = summary_input(&provider, &items, 1200, 1100).unwrap();
        let clean = |projected: &[Item]| {
            let history = serde_json::to_string(projected).unwrap();
            for hidden in [
                "latest",
                "steering fixture",
                "another decline fixture",
                "declined-call",
                "declined result",
            ] {
                assert!(!history.contains(hidden), "{history}");
            }
        };
        clean(&input);
        items.push(Item::Compaction {
            through: 10,
            text: "Summary without the declined turns.".into(),
            beside: None,
            declines: vec![4, 9],
        });
        for item in &items[5..] {
            store.append(item).unwrap();
        }
        let saved = store.load().unwrap();
        for history in [&items, &saved] {
            let read = context(&provider, history);
            clean(&read);
            assert!(
                matches!(&read[..], [one, two, Item::Note { text, .. }, next]
                if decline_start(one) == Some(4) && decline_start(two) == Some(9)
                    && text.contains("Summary without the declined turns")
                    && *next == Item::user("next question".into())),
                "{read:?}"
            );
        }
        // Another model gets the same: what a filter stopped is carried to nobody.
        let first = context(&provider, &saved);
        provider.model = "second".into();
        assert_eq!(context(&provider, &saved), first);
    }

    #[test]
    fn a_summary_missing_a_decline_is_not_used() {
        let mut items = [
            Item::user("fixture".into()),
            Item::Note {
                text: "Declined.".into(),
                declined: Some(crate::store::Declined {
                    from: 0,
                    place: String::new(),
                    model: String::new(),
                    notice: None,
                    words: None,
                    details: String::new(),
                }),
            },
            Item::Compaction {
                through: 1,
                text: "Summary.".into(),
                beside: None,
                declines: Vec::new(),
            },
        ];
        let raw = visible(&items);
        assert_eq!(raw[0].0, 1);
        assert!(checkpoint(&items, &raw).is_none());

        let Item::Compaction { declines, .. } = &mut items[2] else {
            unreachable!();
        };
        declines.push(0);
        let raw = visible(&items);
        assert!(matches!(checkpoint(&items, &raw), Some((0, _))));
    }

    #[test]
    fn a_long_question_that_is_still_open_keeps_its_picture() {
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            Some("responses".into()),
            Some("test".into()),
            None,
        )
        .unwrap();
        let image = pictures::Part::Image {
            picture: pictures::Picture::parse(&json!({
                "type":"image", "mimeType":"image/gif", "data":"R0lGODlhYQ=="
            }))
            .unwrap(),
        };
        let words = pictures::Part::Text {
            text: "note ".repeat(12_000),
        };
        let parts = vec![words, image];
        let items = [
            Item::User {
                text: pictures::Part::plain(&parts, pictures::SUMMARY),
                parts,
            },
            Item::Assistant {
                text: String::new(),
                reasoning: None,
                calls: vec![Call {
                    id: "call".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
            },
            Item::Result {
                id: "call".into(),
                text: "Read.".into(),
                ok: true,
                picture: None,
            },
            Item::Compaction {
                through: 2,
                text: "Summary.".into(),
                beside: None,
                declines: Vec::new(),
            },
        ];
        // Where the picture alone would take the room of the words, only words stay.
        for (window, pictures) in [(None, 1), (Some(32_000), 1), (Some(MIN_WINDOW), 0)] {
            provider.context_window = window;
            let read = context(&provider, &items);
            let Item::User { text, .. } = &read[0] else {
                panic!("the question is gone: {read:?}");
            };
            assert!(text.len() < 40_000 && text.starts_with("note note"));
            assert_eq!(read[0].picture_count(), pictures, "{window:?}");
        }
    }

    #[test]
    fn compaction_counts_pictures_and_keeps_them_with_verbatim_messages() {
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            Some("responses".into()),
            Some("test".into()),
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let picture = |data: &str| {
            pictures::Picture::parse(&json!({
                "type":"image", "mimeType":"image/gif", "data":format!("R0lGODlh{data}"),
            }))
            .unwrap()
        };
        let user = |text: &str, data: &str| Item::User {
            text: format!("{text}\n[picture]"),
            parts: vec![
                pictures::Part::Text { text: text.into() },
                pictures::Part::Image {
                    picture: picture(data),
                },
            ],
        };
        items[0] = user("Earlier", "YQ==");
        let Item::Result {
            picture: attachment,
            ..
        } = &mut items[2]
        else {
            panic!("expected a tool result")
        };
        *attachment = Some(picture("Yg=="));
        let recent = user("Unanswered", "Yw==");
        items[4] = recent.clone();
        items.extend([
            Item::Assistant {
                text: String::new(),
                reasoning: None,
                calls: vec![Call {
                    id: "call-2".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
            },
            Item::Result {
                id: "call-2".into(),
                text: "Seen.".into(),
                ok: true,
                picture: None,
            },
        ]);

        let tracker = Tracker::default();
        let size = |items| tracker.estimate(&provider, "", &json!([]), "chat", items);
        let placeholder = model::request(&provider, "", &items, &json!([]), "chat", Some(""));
        assert_eq!(size(&items), estimate(&placeholder) + 3 * 1600);
        let mut large = items.clone();
        large[0] = user("Earlier", &"YWFh".repeat(70_000));
        assert_eq!(size(&items), size(&large));

        let limit = 2500;
        let (through, input) = summary_input(&provider, &items, limit, limit - size(&[])).unwrap();
        let summary = model::request(&provider, "", &input, &json!([]), "chat", None).to_string();
        assert!(!summary.contains("data:image"));
        assert_eq!(summary.matches("[picture]").count(), 3);
        items.push(Item::Compaction {
            through,
            text: "What happened earlier.".into(),
            beside: None,
            declines: Vec::new(),
        });
        let read = context(&provider, &items);
        assert_eq!(read[0], recent);
        assert_eq!(read.iter().map(Item::picture_count).sum::<usize>(), 1);
        let newest = user("Newest", "ZA==");
        items.push(newest.clone());
        assert_eq!(context(&provider, &items).last(), Some(&newest));
    }

    #[test]
    fn mock_compaction_preserves_paired_calls_and_full_reopened_history() {
        for responses in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path(), "chat").unwrap();
            let mut items = history(&store);
            let original = items.clone();
            let (provider, seen) = mock(responses, false);
            assert_eq!(
                compact(&provider, &mut items, &store, 10_000, &Tracker::default()).unwrap(),
                None
            );
            let before = model::request(
                &provider,
                "system",
                &context(&provider, &items),
                &json!([]),
                "chat",
                None,
            );
            let usage = compact(&provider, &mut items, &store, 250, &Tracker::default())
                .unwrap()
                .unwrap();
            assert_eq!(usage.input, 10);
            let sent = seen.recv().unwrap().to_string();
            assert!(sent.contains("call-1") && sent.contains("result "));
            assert!(!sent.contains("latest "));
            let after = model::request(
                &provider,
                "system",
                &context(&provider, &items),
                &json!([]),
                "chat",
                None,
            );
            assert!(estimate(&after) <= 250 && estimate(&after) < estimate(&before));
            assert!(
                after.to_string().contains("goal and tool outcome")
                    && after.to_string().contains("latest ")
            );
            let reopened = Store::open(dir.path(), "chat").unwrap().load().unwrap();
            assert_eq!(&reopened[..original.len()], original);
            assert_eq!(context(&provider, &reopened), context(&provider, &items));
        }
    }

    #[test]
    fn what_was_said_goes_when_the_chat_does_not_fit_with_it() {
        let shortened = |limit: usize| {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path(), "chat").unwrap();
            let mut items = history(&store);
            let (provider, _seen) = mock(false, false);
            compact(&provider, &mut items, &store, limit, &Tracker::default()).unwrap();
            assert_eq!(
                Store::open(dir.path(), "chat").unwrap().load().unwrap(),
                items
            );
            match items.pop() {
                Some(Item::Compaction { text, .. }) => text,
                _ => String::new(),
            }
        };
        assert_eq!(
            shortened(260),
            format!("goal and tool outcome{SAID}\n- You: old answer")
        );
        assert_eq!(shortened(250), "goal and tool outcome");
    }

    #[test]
    fn what_the_user_said_since_the_last_answer_is_not_summarized() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        for text in ["first wish", "second wish"] {
            let item = Item::user(format!("{text} {}", "w".repeat(200)));
            store.append(&item).unwrap();
            items.push(item);
        }
        let (provider, seen) = mock(false, false);
        compact(&provider, &mut items, &store, 450, &Tracker::default()).unwrap();
        assert!(!seen.recv().unwrap().to_string().contains("www"));
        let read: Vec<Item> = context(&provider, &items);
        let said = |item: &&Item| matches!(item, Item::User { .. });
        assert_eq!(read.iter().filter(said).count(), 3, "{read:?}");
    }

    #[test]
    fn what_was_said_stands_word_for_word_behind_a_summary() {
        let answer = |text: &str| Item::Assistant {
            text: text.into(),
            calls: vec![],
            reasoning: None,
        };
        let items = [
            Item::user("The word is marmot.".into()),
            answer("Noted."),
            Item::user(format!(
                "Read this. {} And keep the tests.",
                "x".repeat(9000)
            )),
            answer("The chair was Orla."),
            Item::user("Not summarized yet".into()),
        ];
        let raw: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(at, item)| (at, at, item))
            .collect();
        let list = spoken(&raw, 3, 2000);
        assert!(
            list.contains("\n- User: The word is marmot.\n- You: Noted.\n- User: Read this. x"),
            "{list}"
        );
        assert!(
            list.ends_with("x And keep the tests.\n- You: The chair was Orla.") && list.len() < 800,
            "{list}"
        );
        // The newest of the user stay when there is not room for all.
        let less = spoken(&raw, 3, 650);
        assert!(
            less.contains("keep the tests") && !less.contains("marmot") && !less.contains("Orla"),
            "{less}"
        );
        assert_eq!(spoken(&raw, 3, 8), "");
        assert_eq!(spoken(&raw[4..], 3, 2000), "");
    }

    #[test]
    fn a_question_stays_word_for_word_until_it_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let add = |items: &mut Vec<Item>, item: Item| {
            store.append(&item).unwrap();
            items.push(item);
        };
        let reply = |text: &str, id: Option<&str>| Item::Assistant {
            text: text.into(),
            calls: id
                .map(|id| Call {
                    id: id.into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                })
                .into_iter()
                .collect(),
            reasoning: None,
        };
        let (provider, seen) = mock(false, false);
        // A tool exchange is no answer to "latest", and a word in between is none either.
        add(&mut items, reply("I look.", Some("call-2")));
        add(
            &mut items,
            Item::Result {
                id: "call-2".into(),
                text: "r".repeat(4000),
                ok: true,
                picture: None,
            },
        );
        compact(&provider, &mut items, &store, 1000, &Tracker::default()).unwrap();
        assert!(seen.recv().unwrap().to_string().contains("rrrr"));
        let read = context(&provider, &store.load().unwrap());
        assert!(
            matches!(&read[..], [Item::User { text, .. }, Item::Note { text: summary, .. }]
                if text.starts_with("latest ") && summary.contains("not answered yet")),
            "{read:?}"
        );
        // Answered, but NUVO sent the model back to its work: the question still counts.
        add(&mut items, reply("Done.", None));
        add(
            &mut items,
            Item::Note {
                text: "check it".into(),
                declined: None,
            },
        );
        add(&mut items, reply("", Some("call-3")));
        add(
            &mut items,
            Item::Result {
                id: "call-3".into(),
                text: "s".repeat(4000),
                ok: true,
                picture: None,
            },
        );
        let (provider, _seen) = mock(false, false);
        compact(&provider, &mut items, &store, 1000, &Tracker::default()).unwrap();
        assert_eq!(context(&provider, &items).len(), 2);
        // Answered.
        add(&mut items, reply(&"t".repeat(4000), None));
        add(&mut items, Item::user("next".into()));
        let (provider, _seen) = mock(false, false);
        compact(&provider, &mut items, &store, 1000, &Tracker::default()).unwrap();
        let read = context(&provider, &items);
        assert!(
            matches!(&read[..], [Item::Note { .. }, Item::User { text, .. }] if text == "next"),
            "{read:?}"
        );
    }

    #[test]
    fn short_questions_leave_their_room_to_a_long_one() {
        assert_eq!(fair(vec![], 10), usize::MAX);
        assert_eq!(fair(vec![7, 1, 1], 10), usize::MAX);
        assert_eq!(fair(vec![9, 1, 1], 10), 8);
        assert_eq!(fair(vec![9, 1, 9], 10), 4);
    }

    #[test]
    fn long_questions_without_an_answer_do_not_block_a_chat() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let said = |text: &str| Item::user(format!("{text} {}", "w".repeat(16_000)));
        let (mut provider, seen) = mock(false, false);
        provider.context_window = Some(MIN_WINDOW);
        let good = room(&provider).unwrap().unwrap().good;
        let mut items = vec![said("first"), said("second")];
        compact(&provider, &mut items, &store, good, &Tracker::default()).unwrap();
        assert!(seen.recv().unwrap().to_string().contains("first www"));
        let read = context(&provider, &items);
        assert!(
            matches!(&read[..], [Item::User { text: first, .. }, Item::Note { .. }, last]
                if first.len() < good + 100 && first.contains("left out") && *last == said("second")),
            "{read:?}"
        );
    }

    #[test]
    fn many_questions_without_an_answer_keep_to_their_room() {
        let mut provider = mock(false, false).0;
        let mut items: Vec<Item> = (0..500)
            .map(|at| Item::user(format!("wish {at} {}", "w".repeat(150))))
            .collect();
        items.push(Item::Compaction {
            through: 498,
            text: "Earlier.".into(),
            beside: None,
            declines: Vec::new(),
        });
        let beside = |provider: &Provider, items: &[Item]| {
            let read = context(provider, items);
            assert!(
                matches!(&read[read.len() - 3..], [Item::User { text, .. }, Item::Note { .. }, last]
                if text.starts_with("wish 498") && *last == items[499]),
                "{read:?}"
            );
            serde_json::to_vec(&read[..read.len() - 2]).unwrap().len()
        };
        provider.context_window = Some(MIN_WINDOW);
        assert!(beside(&provider, &items) <= room(&provider).unwrap().unwrap().good);
        // Without a known size it gets less each time the chat is still too long.
        provider.context_window = None;
        for most in [MAX_OPEN, 4096, 1024, 256] {
            assert!(beside(&provider, &items) <= most, "{most}");
            assert_eq!(less_beside(&mut items, None, &[]).unwrap(), most > 256);
        }
        // Many short ones all stay, and a step that changes nothing is passed over.
        let short = |at| Item::user(format!("wish {at}"));
        let mut items: Vec<Item> = (0..40).map(short).collect();
        items.push(Item::Compaction {
            through: 38,
            text: "Earlier.".into(),
            beside: None,
            declines: Vec::new(),
        });
        provider.context_window = Some(MIN_WINDOW);
        assert_eq!(context(&provider, &items).len(), 41);
        provider.context_window = None;
        let long = Item::user("w".repeat(3000));
        let mut items = vec![
            long,
            Item::Compaction {
                through: 0,
                text: "Earlier.".into(),
                beside: None,
                declines: Vec::new(),
            },
            short(0),
        ];
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        for item in &items {
            store.append(item).unwrap();
        }
        assert!(less_beside(&mut items, Some(&store), &[]).unwrap());
        assert!(
            matches!(&context(&provider, &items)[0], Item::User { text, .. } if text.len() < 1024)
        );
        assert_eq!(
            context(&provider, &store.load().unwrap()),
            context(&provider, &items)
        );
    }

    #[test]
    fn repeated_compaction_includes_the_previous_summary_and_kept_items() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let (first, seen) = mock(false, false);
        compact(&first, &mut items, &store, 250, &Tracker::default()).unwrap();
        seen.recv().unwrap();
        items = store.load().unwrap();
        for item in [
            Item::Assistant {
                text: format!("kept reply {}", "q".repeat(900)),
                calls: vec![],
                reasoning: None,
            },
            Item::user(format!("new question {}", "w".repeat(300))),
        ] {
            store.append(&item).unwrap();
            items.push(item);
        }
        let (second, seen) = mock(false, false);
        compact(&second, &mut items, &store, 250, &Tracker::default()).unwrap();
        let summary_request = seen.recv().unwrap().to_string();
        assert!(summary_request.contains("goal and tool outcome"));
        assert!(summary_request.contains("latest ") && summary_request.contains("kept reply"));
        assert!(context(&second, &store.load().unwrap()).iter().any(
            |item| matches!(item, Item::User { text, .. } if text.starts_with("new question"))
        ));
    }

    #[test]
    fn warm_mock_turns_do_not_recompact_on_opaque_reasoning() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let (provider, seen) = mock(true, false);
        let mut tracker = Tracker::default();
        let mut items = Vec::new();
        let mut input = 150;
        let mut checkpoints = 0;
        for step in 0..30 {
            let user = Item::user(format!("step {step} {}", "x".repeat(160)));
            store.append(&user).unwrap();
            items.push(user);
            if compact(&provider, &mut items, &store, 600, &tracker)
                .unwrap()
                .is_some()
            {
                checkpoints += 1;
                tracker = Tracker::default();
                input = 150;
            }
            let requested = context(&provider, &items);
            tracker.observe(
                &provider,
                (0, 0),
                &requested,
                Usage {
                    input,
                    output: 12,
                    cached_read: input.saturating_sub(10),
                    cached_write: 0,
                },
            );
            let answer = Item::Assistant {
                text: "answer".into(),
                calls: vec![],
                reasoning: Some(crate::store::Reasoning {
                    messages_prefix: None,
                    claude: false,
                    place: provider.place(),
                    model: provider.model.clone(),
                    items: vec![
                        json!({"type":"reasoning", "encrypted_content":"x".repeat(20_000)}),
                    ],
                }),
            };
            store.append(&answer).unwrap();
            items.push(answer);
            input += 22;
        }
        assert_eq!(checkpoints, 1);
        seen.recv().unwrap();
        assert_eq!(
            store
                .load()
                .unwrap()
                .iter()
                .filter(|i| matches!(i, Item::User { .. }))
                .count(),
            30
        );
    }

    #[test]
    fn configured_window_is_not_reused_for_another_model() {
        let (mut provider, _seen) = mock(false, false);
        provider.context_window = Some(200_000);
        assert_eq!(room(&provider).unwrap().unwrap().good, 180_000);
        for (model, format) in [("other", "chat_completions"), ("test", "responses")] {
            let list = json!([{"id": format!("env/{model}"), "format": format}]).to_string();
            let accounts = crate::options::Accounts::from_start(Ok(provider.clone()), &list);
            let registry = accounts.read();
            let selection = registry
                .select(None, "model", &format!("env/{model}"))
                .unwrap();
            let next = registry.provider(Some(&selection)).unwrap();
            assert!(room(&next).unwrap().is_none());
        }
    }

    #[test]
    fn failed_summary_and_unfinished_exchange_preserve_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let original = items.clone();
        let (provider, seen) = mock(false, true);
        assert!(compact(&provider, &mut items, &store, 250, &Tracker::default()).is_err());
        seen.recv().unwrap();
        assert_eq!(items, original);
        assert_eq!(store.load().unwrap(), original);
        items.truncate(2);
        let (provider, _seen) = mock(false, false);
        assert!(compact(&provider, &mut items, &store, 10, &Tracker::default()).is_err());
    }

    #[test]
    fn reported_input_anchors_growth_and_encrypted_reasoning_is_opaque() {
        let (provider, _seen) = mock(true, false);
        let before = vec![Item::user("start".into())];
        let mut tracker = Tracker::default();
        tracker.observe(
            &provider,
            (0, 0),
            &before,
            Usage {
                input: 100,
                output: 10,
                cached_read: 0,
                cached_write: 0,
            },
        );
        let mut after = before.clone();
        after.push(Item::Assistant {
            text: "answer".into(),
            calls: vec![],
            reasoning: Some(crate::store::Reasoning {
                messages_prefix: None,
                claude: false,
                place: provider.place(),
                model: provider.model.clone(),
                items: vec![json!({"type":"reasoning", "encrypted_content":"x".repeat(80_000)})],
            }),
        });
        after.push(Item::user("next".into()));
        let measured = tracker.estimate(&provider, "system", &json!([]), "chat", &after);
        assert!((110..200).contains(&measured), "{measured}");
        assert!(Tracker::default().estimate(&provider, "system", &json!([]), "chat", &after) < 200);
        let mut different = provider.clone();
        different.model = "another".into();
        different.selection_id = "env/another".into();
        assert_eq!(
            tracker.estimate(&different, "system", &json!([]), "chat", &after),
            Tracker::default().estimate(&different, "system", &json!([]), "chat", &after)
        );
    }

    /// What NUVO says about the server while the chat grows by these items, each with the tokens
    /// that the server counts for the request behind it.
    fn said(address: &str, steps: Vec<(Item, u64)>) -> Vec<usize> {
        let provider = &own_model(address);
        let (mut tracker, mut items) = (Tracker::default(), Vec::new());
        let said = steps.into_iter().filter_map(|(item, count)| {
            items.push(item);
            tracker.observe(provider, sizes(100, &items), &items, counted(count))
        });
        said.collect()
    }

    fn own_model(address: &str) -> Provider {
        let model = Some("model".into());
        Provider::new(Some(address.into()), None, None, model, None).unwrap()
    }

    fn sizes(head: usize, items: &[Item]) -> (usize, usize) {
        (head, head + serde_json::to_vec(items).unwrap().len())
    }

    fn counted(input: u64) -> Usage {
        Usage {
            input,
            output: 10,
            cached_read: 0,
            cached_write: 0,
        }
    }

    fn from_person(bytes: usize) -> Item {
        Item::user("x".repeat(bytes))
    }

    fn from_tool(bytes: usize) -> Item {
        Item::Result {
            id: "call".into(),
            text: "y".repeat(bytes),
            ok: true,
            picture: None,
        }
    }

    const OWN: &str = "http://localhost/v1";

    #[test]
    fn a_server_that_leaves_out_the_start_of_a_chat_is_seen_once() {
        // Ollama 0.40 at 4,096 tokens: a little more, not less.
        let cut = || {
            let counts = [1834, 3654, 3660, 3660];
            counts.map(|count| (from_person(5500), count)).into()
        };
        assert_eq!(said(OWN, cut()), [3660]);
        assert!(said("https://localhost/v1", cut()).is_empty());
        // The same in one long turn, and many short messages.
        let turn = vec![(from_tool(5500), 3654), (from_tool(5500), 3660)];
        assert_eq!(said(OWN, turn), [3660]);
        let short = (0..20).map(|n| (from_person(100), 3654 + n % 7)).collect();
        assert_eq!(said(OWN, short).len(), 1);
    }

    #[test]
    fn what_the_server_reads_is_the_size_from_then_on_for_this_model() {
        let mut provider = own_model(OWN);
        let mut tracker = Tracker::default();
        let items = [from_person(5500), from_person(5500)];
        for (count, items) in [(3654, &items[..1]), (3660, &items[..])] {
            tracker.observe(&provider, sizes(100, items), items, counted(count));
        }
        for (known, size) in [(None, 3660), (Some(32_768), 3660), (Some(2048), 2048)] {
            provider.context_window = known;
            tracker.fit(&mut provider);
            assert_eq!(provider.context_window, Some(size));
        }
        provider.context_window = None;
        provider.selection_id = "env/other".into();
        tracker.fit(&mut provider);
        assert_eq!(provider.context_window, None);
    }

    #[test]
    fn a_server_that_reads_the_whole_chat_is_not_accused() {
        for steps in [
            vec![(from_person(1200), 3000), (from_person(1200), 3400)],
            // Too little is new to tell.
            vec![(from_person(1200), 3000), (from_person(50), 3000)],
            // No count, a count of what is new only, always the same small number.
            vec![(from_person(1200), 3000), (from_person(1200), 0)],
            vec![(from_person(1200), 5000), (from_person(1200), 300)],
            vec![(from_person(1200), 10), (from_person(1200), 10)],
            // Llama in Ollama gets the list of tools only when a person spoke last.
            vec![
                (from_person(1200), 3471),
                (from_tool(1200), 2904),
                (from_tool(1200), 3204),
                (from_person(1200), 4371),
            ],
            // The thoughts of the turn before are left out from now on.
            vec![
                (from_tool(1200), 6000),
                (from_person(1200), 3500),
                (from_tool(1200), 3800),
            ],
        ] {
            let counts: Vec<_> = steps.iter().map(|(_, count)| *count).collect();
            assert!(said(OWN, steps).is_empty(), "{counts:?}");
        }
        // Shorter instructions, another model, a picture, a chat that NUVO shortened.
        let provider = &own_model(OWN);
        let before = vec![from_person(1200)];
        let after = vec![from_person(1200), from_person(1200)];
        let mut other = own_model(OWN);
        other.selection_id = "env/other".into();
        let mut picture = after.clone();
        picture[1] = Item::User {
            text: "x".repeat(1200),
            parts: vec![pictures::Part::Image {
                picture: pictures::Picture::parse(&json!({
                    "type":"image", "mimeType":"image/gif", "data":"R0lGODlhYQ=="
                }))
                .unwrap(),
            }],
        };
        let shortened = vec![from_person(200), from_person(2400)];
        for (provider, head, after) in [
            (provider, 1000, &after),
            (&other, 9000, &after),
            (provider, 9000, &picture),
            (provider, 9000, &shortened),
        ] {
            let mut tracker = Tracker::default();
            let first = own_model(OWN);
            tracker.observe(&first, sizes(9000, &before), &before, counted(3000));
            let told = tracker.observe(provider, sizes(head, after), after, counted(3000));
            assert_eq!(told, None);
        }
        // Thoughts are no reason, so they are not counted.
        let body = |thought: &str| json!({"messages":[{"role":"assistant","reasoning":thought}]});
        assert_eq!(
            sent(provider, &body("a")),
            sent(provider, &body("a long one"))
        );
        let spaces = |count: usize| json!({"messages":[{"content":" ".repeat(count)}]});
        assert_eq!(sent(provider, &spaces(4096)), sent(provider, &spaces(1)));
    }

    #[test]
    fn a_model_with_no_context_room_is_rejected() {
        let mut provider = own_model(OWN);
        provider.context_window = Some(0);
        assert!(room(&provider).is_err());
    }

    mod store {
        mod allowed {}
    }

    mod agent {
        #[test]
        fn a_message_without_a_store_is_not_accepted() {
            let dir = tempfile::tempdir().unwrap();
            let config = crate::config::Config {
                accounts: crate::options::Accounts::for_host(),
                home: dir.path().join("state"),
                emx_file: None,
                cortex: None,
            };
            let (mut chat, _) =
                crate::agent::Chat::open(&config, dir.path().canonicalize().unwrap(), None)
                    .unwrap();
            chat.store = None;
            let steering = chat.steering();
            chat.take(crate::store::Item::user("start".into()), &steering)
                .unwrap();

            assert!(
                !steering.inject("fixture".into()).unwrap(),
                "a message without a store must not be accepted"
            );
            assert!(
                chat.unread(&steering).unwrap().is_empty(),
                "a message without a store must not be queued"
            );
        }

        #[test]
        fn a_message_that_cannot_be_saved_is_not_queued() {
            let dir = tempfile::tempdir().unwrap();
            let config = crate::config::Config {
                accounts: crate::options::Accounts::for_host(),
                home: dir.path().join("state"),
                emx_file: None,
                cortex: None,
            };
            let (mut chat, _) =
                crate::agent::Chat::open(&config, dir.path().canonicalize().unwrap(), None)
                    .unwrap();
            let steering = chat.steering();
            chat.take(crate::store::Item::user("start".into()), &steering)
                .unwrap();
            let inbox = config
                .home
                .join("chats")
                .join(format!("{}.inbox.jsonl", chat.id));
            std::fs::create_dir(inbox).unwrap();

            assert!(
                steering.inject("fixture".into()).is_err(),
                "saving must fail"
            );
            let unread = chat.unread(&steering).unwrap().len();
            assert!(
                unread == 0,
                "after saving failed, expected 0 queued messages; got {unread}"
            );
        }
    }

    mod files {}

    mod council {
        mod run {
            use std::{sync::atomic::AtomicBool, time::Instant};

            use crate::council::{
                engine,
                member::{Ask, AskError, Conversation},
                run::{self, Host, Record},
                types::{Event, Rules, Seat},
            };

            #[test]
            fn member_answers_are_cleaned_before_they_are_saved() {
                struct Members;
                impl Ask for Members {
                    fn ask(
                        &self,
                        _: Seat,
                        _: &Conversation,
                        _: Instant,
                        _: &AtomicBool,
                    ) -> Result<String, AskError> {
                        Ok("!line | unclean-marker\n!point | unclean-marker".into())
                    }
                    fn clean(&self, words: String) -> String {
                        words.replace("unclean-marker", "cleaned-marker")
                    }
                }
                #[derive(Default)]
                struct Card(std::sync::Mutex<Vec<Record>>);
                impl Host for Card {
                    fn save(&self, record: &Record) -> std::io::Result<()> {
                        self.0.lock().unwrap().push(record.clone());
                        Ok(())
                    }
                    fn show(&self, _: u64, _: &Event) {}
                }

                let (state, effects) = engine::begin(Rules::default(), vec![0, 1, 0, 1]).unwrap();
                let mut record = Record::new(
                    "Question".into(),
                    vec![],
                    (0..4)
                        .map(|n| (format!("account/model-{n}"), format!("Member {n}")))
                        .collect(),
                    state,
                    effects,
                );
                let card = Card::default();
                run::drive(&mut record, &Members, &card, &AtomicBool::new(false)).unwrap();
                let saved = serde_json::to_string(&*card.0.lock().unwrap()).unwrap();
                assert!(
                    saved.contains("cleaned-marker"),
                    "the cleaned answer must be saved"
                );
                assert!(
                    !saved.contains("unclean-marker"),
                    "the raw answer must not be saved"
                );
            }
        }
    }

    #[test]
    fn threshold_is_bounded_by_window() {
        assert_eq!(threshold(200_000), Some(180_000));
        assert_eq!(threshold(32_000), Some(24_000));
        assert_eq!(threshold(16_384), Some(12_288));
    }

    /// A summary that came back empty replaces nothing: the chat stays as it was.
    #[test]
    fn an_empty_summary_leaves_the_chat_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let original = items.clone();
        let (provider, _seen) = mock_saying(false, false, "");
        let why = compact(&provider, &mut items, &store, 250, &Tracker::default()).unwrap_err();
        assert!(why.message.contains("empty"), "{}", why.message);
        assert_eq!(items, original);
        assert_eq!(store.load().unwrap(), original);
    }

    /// Nobody said how much this model reads. A long order that has no answer yet stays whole
    /// beside the summary, as it does beside a model of known size.
    #[test]
    fn a_long_open_order_stays_whole_beside_the_summary_of_an_unnamed_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = vec![
            Item::user(format!("order {}", "o".repeat(40_000))),
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            Item::Result {
                id: "call-1".into(),
                text: format!("result {}", "r".repeat(24_000)),
                ok: true,
                picture: None,
            },
        ];
        let (provider, _seen) = mock(false, false);
        assert!(
            compact(&provider, &mut items, &store, 11_000, &Tracker::default())
                .unwrap()
                .is_some()
        );
        assert!(
            matches!(
                items.last(),
                Some(Item::Compaction {
                    beside: Some(TARGET),
                    ..
                })
            ),
            "{:?}",
            items.last()
        );
        let read = context(&provider, &items);
        assert!(
            matches!(&read[0], Item::User { text, .. }
                if text.starts_with("order ") && !text.contains("left out")),
            "{:?}",
            read[0]
        );
    }

    /// The person's `/compact`: a chat with little in it is left alone and nobody is told; a long
    /// one is summarized once, and the person is told once that it begins.
    #[test]
    fn a_requested_summary_leaves_a_short_chat_alone_and_tells_the_person_once() {
        use std::cell::Cell;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let told = Cell::new(0);
        let begins = || told.set(told.get() + 1);
        let mut short = vec![Item::user("a short chat".into())];
        let (provider, seen) = mock(false, false);
        assert_eq!(
            compact_with(
                &provider,
                &mut short,
                &store,
                None,
                &Tracker::default(),
                &begins
            )
            .unwrap(),
            None
        );
        assert_eq!(told.get(), 0);
        assert!(seen.try_recv().is_err());
        assert_eq!(short.len(), 1);

        let mut items = history(&store);
        items.push(Item::user(format!("more {}", "m".repeat(5_000))));
        let (provider, _seen) = mock(false, false);
        assert!(
            compact_with(
                &provider,
                &mut items,
                &store,
                None,
                &Tracker::default(),
                &begins
            )
            .unwrap()
            .is_some()
        );
        assert_eq!(told.get(), 1);
        assert!(matches!(items.last(), Some(Item::Compaction { .. })));
    }

    /// The model looks again and again at the log of a server that it started. After each summary
    /// NUVO names the server behind what the model reads, and the log still counts as seen.
    #[test]
    fn a_note_about_running_programs_does_not_hide_that_the_model_gets_on() {
        let mut rounds = Rounds::default();
        let call = Call {
            id: "call".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        for line in 0..2 * MOST_ROUNDS {
            let context = [
                Item::Result {
                    id: "call".into(),
                    text: format!("line {line}"),
                    ok: true,
                    picture: None,
                },
                Item::Note {
                    text: format!("{} server.", crate::left::STILL_RAN),
                    declined: None,
                },
            ];
            rounds.answered(&context, std::slice::from_ref(&call));
            assert!(!rounds.only_goes_round(), "{line}");
        }
    }

    #[test]
    fn the_smaller_limit_of_a_minute_counts_and_a_tiny_one_is_not_believed() {
        let tracker = Tracker::default();
        let limit = |named| {
            let mut provider = own_model(OWN);
            provider.tokens_per_minute = named;
            tracker.fit(&mut provider);
            provider.tokens_per_minute
        };
        tracker.named(&own_model(OWN), LEAST_MINUTE - 1);
        assert_eq!(limit(None), None);
        tracker.named(&own_model(OWN), 100_000);
        assert_eq!(limit(None), Some(100_000));
        assert_eq!(limit(Some(200_000)), Some(100_000));
        assert_eq!(limit(Some(50_000)), Some(50_000));
        let mut other = own_model(OWN);
        other.selection_id = "other".into();
        tracker.fit(&mut other);
        assert_eq!(other.tokens_per_minute, None);
    }

    /// A note about programs in the background follows an answer: what was asked before it is
    /// answered all the same, and the model must not do it again.
    #[test]
    fn an_answered_question_stays_answered_when_a_note_only_informs() {
        let answer = Item::Assistant {
            text: "Done A.".into(),
            calls: Vec::new(),
            reasoning: None,
        };
        let note = |text: String| Item::Note {
            text,
            declined: None,
        };
        let read = |between: Option<Item>| {
            let mut items = vec![Item::user("Do A.".into()), answer.clone()];
            items.extend(between);
            items.push(Item::user("Do B.".into()));
            items.push(Item::Compaction {
                through: 1,
                text: "A was done.".into(),
                beside: None,
                declines: Vec::new(),
            });
            format!(
                "{:?}",
                projection(&items, None, &[])
                    .0
                    .iter()
                    .map(|(_, item, _)| item)
                    .collect::<Vec<_>>()
            )
        };
        let ended = "[From NUVO, not the user] What ran in the background has ended:\n- sleep 9";
        let still = format!("{} sleep 9.", crate::left::STILL_RAN);
        for between in [None, Some(ended.to_owned()), Some(still)] {
            let read = read(between.map(note));
            assert!(
                !read.contains("Do A.") && !read.contains("is not answered yet"),
                "{read}"
            );
        }
        // One that sends the model back to its work keeps the question open, as before.
        let read = read(Some(note(
            "[From NUVO, not the user] Run the check.".into(),
        )));
        assert!(read.contains("Do A.") && read.contains("is not answered yet"));
    }

    /// The last question that uses all the room beside a summary is still sent word for word.
    #[test]
    fn a_question_that_exactly_fills_the_room_beside_the_summary_stays_verbatim() {
        let mut provider = own_model(OWN);
        provider.context_window = Some(682);
        let good = room(&provider).unwrap().unwrap().good;
        assert_eq!(good, 512);
        let half = good / 2 - BESIDE;
        let worded = |text: &str| format!("{}{}", text, "w".repeat(half - text.len()));
        let first = worded("first");
        let second = worded("second");
        let items = vec![
            Item::user(first.clone()),
            Item::user(second.clone()),
            Item::Compaction {
                through: 1,
                text: "Earlier.".into(),
                beside: None,
                declines: Vec::new(),
            },
        ];
        let read = context(&provider, &items);
        assert!(
            matches!(&read[..], [Item::User { text: a, .. }, Item::User { text: b, .. }, Item::Note { .. }]
                if *a == first && *b == second),
            "{read:?}"
        );
    }

    /// Instructions that alone take the whole room are named as what does not fit; the chat is not
    /// summarized, and nothing changes.
    #[test]
    fn instructions_that_fill_the_room_leave_the_chat_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = history(&store);
        let original = items.clone();
        let (provider, seen) = mock(false, false);
        let tracker = Tracker::default();
        let room = tracker.estimate(&provider, "system", &json!([]), "chat", &[]);
        let why = compact(&provider, &mut items, &store, room, &tracker).unwrap_err();
        assert!(
            why.message.contains("too long for this model"),
            "{}",
            why.message
        );
        assert_eq!(items, original);
        assert_eq!(store.load().unwrap(), original);
        assert!(seen.try_recv().is_err());
    }

    /// The person's `/compact` with a model whose room is unknown: a long order that is still
    /// open is short beside the summary, or the next request is as long as before.
    #[test]
    fn a_requested_summary_shortens_a_long_open_order_for_an_unnamed_model() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "chat").unwrap();
        let mut items = vec![
            Item::user(format!("order {}", "o".repeat(40_000))),
            Item::Assistant {
                text: String::new(),
                calls: vec![Call {
                    id: "call-1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }],
                reasoning: None,
            },
            Item::Result {
                id: "call-1".into(),
                text: format!("result {}", "r".repeat(24_000)),
                ok: true,
                picture: None,
            },
        ];
        let (provider, _seen) = mock(false, false);
        assert!(
            compact_with(
                &provider,
                &mut items,
                &store,
                None,
                &Tracker::default(),
                &|| {}
            )
            .unwrap()
            .is_some()
        );
        let read = context(&provider, &items);
        let order = read
            .iter()
            .find_map(|item| match item {
                Item::User { text, .. } if text.starts_with("order ") => Some(text.as_str()),
                _ => None,
            })
            .expect("the open order is still beside the summary");
        assert!(
            order.len() < 20_000 && order.contains("bytes left out"),
            "the next request carries {} bytes of the open order whole",
            order.len()
        );
    }

    /// A skill whose text is cut away anyway leaves the request the same size when its limit
    /// shrinks. There is no point sending the refused request again, so no retry is asked for.
    #[test]
    fn a_skill_that_cannot_shrink_the_request_does_not_ask_to_retry() {
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            Some("responses".into()),
            Some("test".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(MIN_WINDOW);
        // The open question is longer than the room for it, so the skill behind it is always
        // wholly left out, whatever its limit.
        let items = vec![Item::user("x".repeat(6100))];
        let size = |expanded: &[Expansion]| {
            context_with(&provider, &items, expanded)
                .iter()
                .map(estimate_item)
                .sum::<usize>()
        };
        let mut expanded = [Expansion::new(
            0,
            Body {
                text: "s".repeat(1000),
                project: false,
            },
            String::new(),
        )];
        let before = size(&expanded);
        assert!(!less_skills(&provider, &items, &mut expanded));
        assert_eq!(size(&expanded), before);
    }

    /// Nobody said how much this model reads, and a skill is read beside the summary. The
    /// question that is still open is not cut in the middle for it: a skill has its own room.
    #[test]
    fn an_open_question_stays_whole_when_a_skill_is_read_beside_it() {
        let question = format!("keep the tests {}", "q".repeat(6_000));
        let items = vec![
            Item::user(question.clone()),
            Item::Compaction {
                through: 0,
                text: "Earlier.".into(),
                beside: Some(8192),
                declines: Vec::new(),
            },
            Item::user("Read the skill.".into()),
        ];
        let skill = Body {
            text: format!("Skill folder: /tmp\n{}", "s".repeat(2_900)),
            project: false,
        };
        let expanded = [Expansion::new(2, skill, String::new())];
        let provider = mock(false, false).0;
        let read = context_with(&provider, &items, &expanded);
        assert!(
            matches!(&read[2], Item::User { text, .. } if text.starts_with("Skill folder: /tmp")),
            "{read:?}"
        );
        assert!(
            matches!(&read[0], Item::User { text, .. } if *text == question),
            "{:?}",
            read[0]
        );
    }
}
