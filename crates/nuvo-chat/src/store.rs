// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The chat in NUVO's own words. No provider's message format is kept, so the
//! next model can be any provider's.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{
    Deserialize, Serialize,
    de::{DeserializeOwned, IgnoredAny},
};
use serde_json::{Map, Value};

use crate::{
    client::POLL,
    disk::words,
    pictures::{Part, Picture},
};

mod allowed;
pub(crate) mod output;
pub(crate) use allowed::Allowed;
#[cfg(test)]
pub(crate) use allowed::made;

/// How long a chat waits for the NUVO that still has it open.
const HANDOVER: Duration = Duration::from_secs(10);
/// Far more than the longest council of four members.
const MAX_RECORD: u64 = (if cfg!(test) { 1 } else { 64 }) * 1024 * 1024;
const UNREADABLE_LINE: &str = "One entry of this chat could not be read here.";

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Call {
    pub id: String,
    pub name: String,
    /// The model's own text; it may not be valid JSON.
    pub arguments: String,
}

/// Provider response blocks carried alongside the visible transcript.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Reasoning {
    /// `Provider::place`; never an address, which could hold a key. It keeps the
    /// field's first name, so an older NUVO can still read the chat.
    #[serde(rename = "address")]
    pub place: String,
    pub model: String,
    pub items: Vec<serde_json::Value>,
    /// Fingerprint of the Messages request that produced these blocks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages_prefix: Option<String>,
    /// Claude answered, whatever the model is called at this address.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claude: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Declined {
    /// Where the turn starts in the saved transcript, before summaries are added.
    pub from: usize,
    /// Whose filter it was. Both are empty when no model was chosen yet. For the partner in
    /// Fusion only `model` is there, as the chat knows it.
    pub place: String,
    pub model: String,
    /// NUVO's sentence for the person, if it is not the usual one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// What the provider said about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub words: Option<String>,
    /// The event, the reason, the code and the number of the request, in brackets.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub details: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    User {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<Part>,
    },
    /// Said to the model by NUVO, not by the user.
    Note {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declined: Option<Declined>,
    },
    Assistant {
        text: String,
        #[serde(default)]
        calls: Vec<Call>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<Reasoning>,
    },
    Result {
        id: String,
        text: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picture: Option<Picture>,
    },
    /// Append-only context checkpoint; the original items remain in the transcript.
    Compaction {
        through: usize,
        text: String,
        /// How many bytes of open questions fit beside it, when that had to be found out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        beside: Option<usize>,
        /// The starts of the declined turns left out of this summary.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        declines: Vec<usize>,
    },
}

impl Item {
    pub(crate) fn unreadable() -> Self {
        Self::Note {
            text: UNREADABLE_LINE.into(),
            declined: None,
        }
    }

    pub(crate) fn is_unreadable(&self) -> bool {
        matches!(self, Self::Note { text, declined: None } if text == UNREADABLE_LINE)
    }

    pub fn user(text: String) -> Self {
        Self::User {
            text,
            parts: Vec::new(),
        }
    }

    pub fn pictures(&self) -> impl Iterator<Item = &Picture> {
        let (parts, picture) = match self {
            Self::User { parts, .. } => (parts.as_slice(), None),
            Self::Result { picture, .. } => ([].as_slice(), picture.as_ref()),
            _ => ([].as_slice(), None),
        };
        let sent = parts.iter().filter_map(|part| match part {
            Part::Image { picture } => Some(picture),
            Part::Text { .. } => None,
        });
        sent.chain(picture)
    }

    pub fn picture_count(&self) -> usize {
        self.pictures().count()
    }

    /// Words in the place of each picture for which there are some.
    pub fn replace_pictures(&mut self, mut words: impl FnMut(&Picture) -> Option<&'static str>) {
        match self {
            Self::User { text, parts } => {
                for part in parts.iter_mut() {
                    if let Part::Image { picture } = part
                        && let Some(words) = words(picture)
                    {
                        *part = Part::Text { text: words.into() };
                    }
                }
                // Some models take only plain text.
                if !parts.iter().any(|part| matches!(part, Part::Image { .. })) && !parts.is_empty()
                {
                    *text = Part::plain(parts, "");
                    parts.clear();
                }
            }
            Self::Result { text, picture, .. } => {
                if let Some(words) = picture.as_ref().and_then(words) {
                    *picture = None;
                    text.push('\n');
                    text.push_str(words);
                }
            }
            _ => {}
        }
    }
}

/// A line of the inbox.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Received {
    /// Inboxes from before typed steering content.
    Text(String),
    /// A complete current user message, including any pictures.
    Item(Item),
    /// The messages above it are being moved into the transcript, behind its first `behind` items.
    Behind { behind: usize },
}

/// One file per chat, one line per item, readable by its owner only.
#[derive(Clone)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn open(home: &Path, id: &str) -> Result<Self, String> {
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err("That is not a NUVO chat.".into());
        }
        let folder = home.join("chats");
        if !folder.is_dir() {
            let cannot_create =
                |error| format!("NUVO cannot create its chat folder: {}", words(&error));
            let old = folder.ancestors().find(|above| above.is_dir());
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&folder)
                .map_err(cannot_create)?;
            // The folders above it may be new too.
            for new in folder.ancestors().take_while(|above| Some(*above) != old) {
                names_to_disk(new).map_err(cannot_create)?;
            }
        }
        Ok(Self {
            path: folder.join(format!("{id}.jsonl")),
        })
    }

    /// One writer per chat. A closed chat keeps this until its last command has
    /// ended, so a reopened one never reads half of that turn.
    pub fn hold(&self) -> Result<File, String> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.path.with_extension("lock"))
            .map_err(|error| format!("NUVO cannot open this chat: {}", words(&error)))?;
        let end = Instant::now() + HANDOVER;
        while flock(&file, FlockOperation::NonBlockingLockExclusive).is_err() {
            if Instant::now() > end {
                return Err("This chat is still open in another NUVO.".into());
            }
            std::thread::sleep(POLL);
        }
        Ok(file)
    }

    /// Beside the chat: its model and its worker, so a reopened chat goes on with both.
    pub fn remember(&self, what: &str, value: &impl Serialize) -> Result<(), String> {
        let (path, text) = self.record(what, value)?;
        replace(&path, &text)
            .map_err(|error| format!("NUVO cannot save this chat's {what}: {}", words(&error)))
    }

    pub(crate) fn remember_record(&self, what: &str, value: &impl Serialize) -> io::Result<()> {
        let (path, text) = self.record(what, value).map_err(io::Error::other)?;
        replace(&path, &text)
    }

    fn record(&self, what: &str, value: &impl Serialize) -> Result<(PathBuf, Vec<u8>), String> {
        let text = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        // One that is too large to be read again must not take the place of the last one.
        if text.len() as u64 > MAX_RECORD {
            return Err(format!(
                "NUVO cannot save this chat's {what}: it is too large"
            ));
        }
        Ok((self.beside(&format!("{what}.json")), text))
    }

    pub(crate) fn beside(&self, extension: &str) -> PathBuf {
        self.path.with_extension(extension)
    }

    pub fn remembered<T: DeserializeOwned>(&self, what: &str) -> Option<T> {
        let path = self.path.with_extension(format!("{what}.json"));
        serde_json::from_slice(&whole_file(&path)?).ok()
    }

    pub(crate) fn forget(&self, what: &str) -> std::io::Result<()> {
        let path = self.path.with_extension(format!("{what}.json"));
        match fs::remove_file(path.with_extension("new")) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        fs::remove_file(&path)?;
        names_to_disk(&path)
    }

    pub(crate) fn sidecars(home: &Path, what: &str) -> std::io::Result<Vec<String>> {
        let entries = match fs::read_dir(home.join("chats")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let suffix = format!(".{what}.json");
        let mut ids = Vec::new();
        for entry in entries {
            if let Some(id) = entry?
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(&suffix))
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    /// Save an answer with what belongs to it, all in one.
    pub fn append_all(&self, items: &[Item]) -> Result<(), String> {
        add_lines(&self.path, items, false)
    }

    pub fn append(&self, item: &Item) -> Result<(), String> {
        if matches!(item, Item::Compaction { .. }) {
            add_line(&self.checkpoints(), item, false)
        } else {
            add_line(&self.path, item, false)
        }
    }

    /// Kept apart from the transcript, so an older NUVO does not take a
    /// checkpoint for a damaged line.
    fn checkpoints(&self) -> PathBuf {
        self.path.with_extension("compact.jsonl")
    }

    /// Why an answer has no proper end, one line for each. It is read by people only.
    pub fn stopped(&self, model: &str, step: &str, fields: Map<String, Value>) {
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let mut line = Map::new();
        line.insert("at".into(), at.into());
        line.insert("model".into(), model.into());
        line.insert("step".into(), step.into());
        line.extend(fields);
        // The chat goes on without it.
        let _ = add_line(&self.path.with_extension("stops.jsonl"), &line, false);
    }

    fn inbox(&self) -> PathBuf {
        self.path.with_extension("inbox.jsonl")
    }

    /// Save a message that came during an answer, before the host hears it was taken.
    pub fn receive(&self, text: &str) -> Result<(), String> {
        add_line(&self.inbox(), &text, true)
    }

    /// Save full user content in the same inbox as legacy JSON text entries. A message without
    /// a picture keeps the older form, so an older NUVO can still replay it after a rollback.
    pub fn receive_item(&self, item: &Item) -> Result<(), String> {
        match item {
            Item::User { text, parts } if parts.is_empty() => self.receive(text),
            Item::User { .. } => add_line(&self.inbox(), item, true),
            _ => Err("NUVO can put only a user message in the steering inbox.".into()),
        }
    }

    /// One row of the steering inbox: the older text form where there is one.
    fn inbox_row(item: &Item) -> Result<String, String> {
        let row = match item {
            Item::User { text, parts } if parts.is_empty() => Received::Text(text.clone()),
            _ => Received::Item(item.clone()),
        };
        serde_json::to_string(&row).map_err(|error| error.to_string())
    }

    fn save_inbox(&self, left: Vec<String>, items: &[Item]) -> Result<(), String> {
        let behind = items
            .iter()
            .filter(|item| !matches!(item, Item::Compaction { .. }))
            .count();
        let lines = left
            .into_iter()
            .chain([serde_json::to_string(&Received::Behind { behind })
                .map_err(|error| error.to_string())?])
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        replace(&self.inbox(), lines.as_bytes())
            .map_err(|error| format!("NUVO cannot save this chat: {}", words(&error)))
    }

    /// From here on these messages, all that are left, go into the transcript, right behind
    /// these items. Should NUVO end in between, the next one sees how far it came.
    #[cfg(test)]
    pub fn empty_inbox_from<'a>(
        &self,
        left: impl Iterator<Item = &'a String>,
        items: &[Item],
    ) -> Result<(), String> {
        let rows = left.map(|text| Self::inbox_row(&Item::user(text.clone())));
        self.save_inbox(rows.collect::<Result<_, _>>()?, items)
    }

    pub fn empty_items_from<'a>(
        &self,
        left: impl Iterator<Item = &'a Item>,
        items: &[Item],
    ) -> Result<(), String> {
        let rows = left.map(Self::inbox_row);
        self.save_inbox(rows.collect::<Result<_, _>>()?, items)
    }

    /// Every received message is in the transcript now.
    pub fn empty_inbox(&self) -> Result<(), String> {
        if !self.inbox().exists() {
            return Ok(());
        }
        File::open(&self.path)
            .and_then(|file| file.sync_data())
            .and_then(|()| fs::remove_file(self.inbox()))
            .and_then(|()| names_to_disk(&self.path))
            .map_err(|error| format!("NUVO cannot save this chat: {}", words(&error)))
    }

    /// The chat as it was left. A crash may have cut any of its files short; a
    /// tool call that never finished is answered so any provider accepts it.
    pub fn load(&self) -> Result<Vec<Item>, String> {
        // Before the first message a chat has only the model that the person chose.
        if !self.path.exists() && self.remembered::<IgnoredAny>("model").is_none() {
            return Err("NUVO has no saved chat with that ID.".into());
        }
        let mut damaged = false;
        let mut items = whole_lines(
            &self.path,
            Some(&mut || {
                damaged = true;
                Item::unreadable()
            }),
        )?;
        if damaged {
            repair_unreadable(&mut items);
        }
        let there = items.len();
        for item in unanswered(&items) {
            self.append(&item)?;
            items.push(item);
        }
        let mut received: Vec<Item> = Vec::new();
        for line in whole_lines(&self.inbox(), None)? {
            match line {
                Received::Text(text) => received.push(Item::user(text)),
                Received::Item(item @ Item::User { .. }) => received.push(item),
                Received::Item(_) => {
                    return Err(
                        "NUVO found a steering inbox entry that is not a user message.".into(),
                    );
                }
                // NUVO ended while they were moved: some are in the transcript already.
                Received::Behind { behind } => {
                    let there = items.iter().skip(behind).zip(&received);
                    let moved = there
                        .take_while(|(item, expected)| *item == *expected)
                        .count();
                    received.drain(..moved);
                }
            }
        }
        if !received.is_empty() {
            self.empty_items_from(received.iter(), &items)?;
            for item in received {
                self.append(&item)?;
                items.push(item);
            }
        }
        self.empty_inbox()?;

        let saved: Vec<Item> = whole_lines(&self.checkpoints(), None)?;
        let fits =
            |item: &&Item| matches!(item, Item::Compaction { through, .. } if *through < there);
        let kept: Vec<&Item> = saved.iter().filter(fits).collect();
        if kept.len() < saved.len() {
            // It covers items the transcript has lost; what was added just now and later items must
            // not hide behind it.
            let mut text = Vec::new();
            for item in &kept {
                text.extend(serde_json::to_vec(item).map_err(|error| error.to_string())?);
                text.push(b'\n');
            }
            replace(&self.checkpoints(), &text)
                .map_err(|error| format!("NUVO cannot repair this chat: {}", words(&error)))?;
        }
        items.extend(kept.last().map(|item| (*item).clone()));
        Ok(items)
    }
}

/// `safe` says that also a computer that loses its power must not lose the line. The start of a
/// file always is. A line that cannot be saved as a whole leaves nothing behind.
fn add_line(path: &Path, value: &impl Serialize, safe: bool) -> Result<(), String> {
    add_lines(path, std::slice::from_ref(value), safe)
}

fn add_lines(path: &Path, values: &[impl Serialize], safe: bool) -> Result<(), String> {
    let mut lines = Vec::new();
    for value in values {
        serde_json::to_writer(&mut lines, value).map_err(|error| error.to_string())?;
        lines.push(b'\n');
    }
    OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .mode(0o600)
        .open(path)
        .and_then(|file| add_to(&file, path, &lines, safe))
        .map_err(|error| format!("NUVO cannot save this chat: {}", words(&error)))
}

fn add_to(mut file: &File, path: &Path, line: &[u8], safe: bool) -> std::io::Result<()> {
    let before = file.metadata()?.len();
    let mut last = *b"\n";
    if before > 0 {
        file.read_exact_at(&mut last, before - 1)?;
    }
    if last != *b"\n" {
        // The next start would drop it with everything behind it.
        return Err(std::io::Error::other(
            "its last line is cut short. Open the chat again",
        ));
    }
    let mut save = || {
        file.write_all(line)?;
        if safe || before == 0 {
            file.sync_data()?;
        }
        if before == 0 {
            names_to_disk(path)
        } else {
            Ok(())
        }
    };
    save().inspect_err(|_| {
        let _ = file.set_len(before);
    })
}

/// A new, renamed or deleted file is one for good only when its folder is on the disk too. Some
/// network drives cannot do that, and a folder may be closed to reading: then this is all there is.
fn names_to_disk(path: &Path) -> std::io::Result<()> {
    let Some(folder) = path.parent() else {
        return Ok(());
    };
    sync_folder(File::open(folder))
}

fn sync_folder(folder: std::io::Result<File>) -> std::io::Result<()> {
    use std::io::ErrorKind::{InvalidInput, PermissionDenied, Unsupported};
    match folder.and_then(|folder| folder.sync_all()) {
        Err(error) if matches!(error.kind(), InvalidInput | PermissionDenied | Unsupported) => {
            Ok(())
        }
        done => done,
    }
}

/// A record beside the chat, if it is a file of its own and not too large to be one.
fn whole_file(path: &Path) -> Option<Vec<u8>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(open(path, flags, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_RECORD).then_some(bytes)
}

fn replace(path: &Path, text: &[u8]) -> std::io::Result<()> {
    let new = path.with_extension("new");
    // What lies there is left from a stop in the middle, or somebody else put it there.
    match fs::remove_file(&new) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(text)
        .and_then(|()| file.sync_data())
        .and_then(|()| fs::rename(&new, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&new);
        })?;
    names_to_disk(path)
}

/// Keep unreadable lines only when they have a place in the transcript and a readable line
/// follows them. The rest is cut off and kept beside the chat.
fn whole_lines<T: DeserializeOwned>(
    path: &Path,
    mut unreadable: Option<&mut dyn FnMut() -> T>,
) -> Result<Vec<T>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("NUVO cannot read this chat: {}", words(&error))),
    };
    let (mut found, mut kept, mut end, mut missed) = (Vec::new(), 0, 0, 0);
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        end += line.len();
        if line.ends_with(b"\n")
            && let Ok(value) = serde_json::from_slice(line)
        {
            if let Some(note) = unreadable.as_mut() {
                found.extend((0..missed).map(|_| note()));
            }
            found.push(value);
            kept = end;
            missed = 0;
        } else if unreadable.is_some() {
            missed += 1;
        } else {
            break;
        }
    }
    if kept < bytes.len() {
        // What is cut off goes to the end of a file beside the chat; nothing there is overwritten.
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path.with_extension("damaged"))
            .and_then(|mut copy| {
                copy.write_all(&[b"\n", &bytes[kept..]].concat())?;
                copy.sync_data()
            })
            .and_then(|()| names_to_disk(path))
            .and_then(|()| OpenOptions::new().write(true).open(path))
            .and_then(|file| file.set_len(kept as u64))
            .map_err(|error| format!("NUVO cannot repair this chat: {}", words(&error)))?;
    }
    Ok(found)
}

fn repair_unreadable(items: &mut [Item]) {
    let mut waiting = Vec::new();
    let mut gaps = Vec::new();
    let fill = |waiting: &mut Vec<&str>, gaps: &mut Vec<&mut Item>| {
        let count = waiting.len().min(gaps.len());
        // One damaged line has room for only one lost result.
        for (id, gap) in waiting.drain(..count).zip(gaps.drain(..)) {
            *gap = Item::Result {
                id: id.into(),
                text: "The result could not be read. The tool may have run.".into(),
                ok: false,
                picture: None,
            };
        }
    };
    for item in items {
        match item {
            Item::Result { id, .. } => {
                if let Some(at) = waiting.iter().position(|call| *call == id) {
                    waiting.remove(at);
                } else {
                    *item = Item::unreadable();
                }
            }
            item if item.is_unreadable() => {
                if gaps.len() < waiting.len() {
                    gaps.push(item);
                }
            }
            item => {
                // The readable results in this run have had their calls.
                fill(&mut waiting, &mut gaps);
                if let Item::Assistant { calls, .. } = item {
                    waiting.clear();
                    waiting.extend(calls.iter().map(|call| call.id.as_str()));
                }
            }
        }
    }
    fill(&mut waiting, &mut gaps);
}

pub fn unanswered(items: &[Item]) -> Vec<Item> {
    let Some(at) = items
        .iter()
        .rposition(|item| matches!(item, Item::Assistant { .. }))
    else {
        return Vec::new();
    };
    let Item::Assistant { calls, .. } = &items[at] else {
        return Vec::new();
    };
    let mut results: Vec<_> = items[at..]
        .iter()
        .filter_map(|item| match item {
            Item::Result { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    calls
        .iter()
        .filter(|call| {
            // In an old chat two calls may have the same id.
            let result = results.iter().position(|id| **id == call.id);
            result.map(|at| results.remove(at)).is_none()
        })
        .enumerate()
        .map(|(at, call)| match not_started(call) {
            // They run one after the other, so only the first one can have begun.
            Item::Result { id, ok, .. } if at == 0 => Item::Result {
                id,
                text: "Stopped before it finished. It may have had some effect.".into(),
                ok,
                picture: None,
            },
            result => result,
        })
        .collect()
}

pub fn not_started(call: &Call) -> Item {
    Item::Result {
        id: call.id.clone(),
        text: "Not started, because the answer ended before.".into(),
        ok: false,
        picture: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Item {
        Item::user(text.into())
    }

    fn summary(through: usize) -> Item {
        Item::Compaction {
            through,
            text: format!("up to {through}"),
            beside: None,
            declines: Vec::new(),
        }
    }

    #[test]
    fn a_record_beside_the_chat_is_a_file_of_its_own() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("one")).unwrap();
        let record = store.path.with_extension("council.json");
        let new = store.path.with_extension("council.new");
        let other = home.path().join("other");
        fs::write(&other, "\"mine\"").unwrap();
        let read = || store.remembered::<String>("council");

        // Neither a link nor an open file that lies in the way gets or shows the record.
        symlink(&other, &new).unwrap();
        store.remember("council", &"first").unwrap();
        assert_eq!(read().as_deref(), Some("first"));
        fs::write(&new, "").unwrap();
        fs::set_permissions(&new, fs::Permissions::from_mode(0o644)).unwrap();
        store.remember("council", &"second").unwrap();
        assert_eq!(read().as_deref(), Some("second"));
        let mode = record.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&other).unwrap(), "\"mine\"");

        fs::remove_file(&record).unwrap();
        symlink(&other, &record).unwrap();
        assert_eq!(read(), None);
        fs::remove_file(&record).unwrap();
        let pipe = std::process::Command::new("mkfifo").arg(&record).status();
        assert!(pipe.unwrap().success());
        assert_eq!(read(), None);
        fs::remove_file(&record).unwrap();
        let most = usize::try_from(MAX_RECORD).unwrap();
        fs::write(&record, format!("\"{}\"", "x".repeat(most - 2))).unwrap();
        assert_eq!(read().unwrap().len(), most - 2);
        fs::write(&record, format!("\"{}\"", "x".repeat(most - 1))).unwrap();
        assert_eq!(read(), None);
        // And such a one is never saved over a good one.
        store.remember("council", &"good").unwrap();
        assert!(store.remember("council", &"x".repeat(most)).is_err());
        assert_eq!(read().unwrap(), "good");
    }

    #[test]
    fn a_torn_checkpoint_leaves_the_last_whole_one() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        for text in ["one", "two", "three"] {
            store.append(&user(text)).unwrap();
        }
        store.append(&summary(0)).unwrap();
        let torn = |text: &str| {
            let mut file = OpenOptions::new()
                .append(true)
                .open(store.checkpoints())
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        };
        torn("{\"kind\":\"compaction\",\"thro");
        assert_eq!(store.load().unwrap().last(), Some(&summary(0)));
        // The next one starts on its own line.
        store.append(&summary(1)).unwrap();
        assert_eq!(store.load().unwrap().last(), Some(&summary(1)));
        // Only a torn one: the whole transcript stands.
        fs::write(store.checkpoints(), "{").unwrap();
        let whole = vec![user("one"), user("two"), user("three")];
        assert_eq!(store.load().unwrap(), whole);
    }

    #[test]
    fn a_checkpoint_does_not_cover_a_result_that_was_lost() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let call = Call {
            id: "one".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        store.append(&user("one")).unwrap();
        store
            .append(&Item::Assistant {
                text: String::new(),
                calls: vec![call],
                reasoning: None,
            })
            .unwrap();
        // The power went before the result was on the disk; the summary that covers it was.
        store.append(&summary(2)).unwrap();
        let items = store.load().unwrap();
        assert!(matches!(items[..], [_, _, Item::Result { ok: false, .. }]));
        assert_eq!(store.load().unwrap(), items);
    }

    #[test]
    fn a_checkpoint_one_item_past_the_end_is_removed() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("one")).unwrap();
        store.append(&summary(1)).unwrap();
        assert_eq!(store.load().unwrap(), vec![user("one")]);
        store.append(&user("two")).unwrap();
        assert_eq!(store.load().unwrap(), vec![user("one"), user("two")]);
    }

    #[test]
    fn an_old_chat_pairs_each_duplicate_call_with_its_own_result() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let call = Call {
            id: "one".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        store
            .append_all(&[
                Item::Assistant {
                    text: String::new(),
                    calls: vec![call.clone(), call],
                    reasoning: None,
                },
                Item::Result {
                    id: "one".into(),
                    text: "Finished".into(),
                    ok: true,
                    picture: None,
                },
            ])
            .unwrap();
        let items = store.load().unwrap();
        assert!(matches!(
            items.as_slice(),
            [Item::Assistant { .. }, Item::Result { ok: true, .. }, Item::Result { id, ok: false, .. }]
                if id == "one"
        ));
        assert_eq!(store.load().unwrap(), items);
    }

    #[test]
    fn a_checkpoint_does_not_shift_inbox_recovery() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let history = [user("first"), summary(0)];
        for item in &history {
            store.append(item).unwrap();
        }
        let received = ["steering".to_owned()];
        store.receive(&received[0]).unwrap();
        store.empty_inbox_from(received.iter(), &history).unwrap();
        store.append(&user(&received[0])).unwrap();
        assert_eq!(
            store.load().unwrap(),
            [user("first"), user("steering"), summary(0)]
        );
    }

    #[test]
    fn a_checkpoint_past_a_shortened_transcript_never_comes_back() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("one")).unwrap();
        store.append(&summary(2)).unwrap();
        assert_eq!(store.load().unwrap(), vec![user("one")]);
        for text in ["two", "three", "four"] {
            store.append(&user(text)).unwrap();
        }
        assert_eq!(store.load().unwrap().len(), 4);
    }

    #[test]
    fn a_received_message_survives_a_crash_once() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let said = ["also this", "and that", "and that", "last"].map(str::to_owned);
        let all: Vec<Item> = ["start"]
            .into_iter()
            .chain(said.iter().map(String::as_str))
            .map(user)
            .collect();
        // NUVO ends while they are moved, at every place, and once more while the next one moves
        // the rest.
        for first in 0..=said.len() {
            for second in first..=said.len() {
                let _ = fs::remove_file(&store.path);
                store.append(&user("start")).unwrap();
                for text in &said {
                    store.receive(text).unwrap();
                }
                store.empty_inbox_from(said.iter(), &all[..1]).unwrap();
                for item in &all[1..=first] {
                    store.append(item).unwrap();
                }
                store
                    .empty_inbox_from(said[first..].iter(), &all[..=first])
                    .unwrap();
                for item in &all[first + 1..=second] {
                    store.append(item).unwrap();
                }
                assert_eq!(store.load().unwrap(), all, "{first} {second}");
                assert_eq!(store.load().unwrap(), all, "{first} {second}, once more");
            }
        }
        // It could not be saved, so the chat went on: what is missing comes, and nothing twice.
        store
            .empty_inbox_from(["a".to_owned(), "b".to_owned()].iter(), &all)
            .unwrap();
        store.append(&user("a")).unwrap();
        store.append(&user("later")).unwrap();
        let now = store.load().unwrap();
        assert_eq!(now[all.len()..], ["a", "later", "b"].map(user));
        fs::remove_file(&store.path).unwrap();
        for item in &all[..3] {
            store.append(item).unwrap();
        }
        // The same words once more are a message of their own.
        store.receive("and that").unwrap();
        store.receive("and that").unwrap();
        assert_eq!(store.load().unwrap().len(), 5);
        assert_eq!(store.load().unwrap().len(), 5);
    }

    #[test]
    fn plain_text_keeps_the_older_inbox_form_and_a_picture_does_not() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.receive_item(&user("one")).unwrap();
        let plain = fs::read_to_string(store.inbox()).unwrap();
        assert_eq!(plain.trim_end(), serde_json::to_string("one").unwrap());
        let pictured = Item::User {
            text: "two".into(),
            parts: vec![Part::Image {
                picture: Picture::parse(&serde_json::json!({
                    "type": "image", "mimeType": "image/gif", "data": "R0lGODlhYQ=="
                }))
                .unwrap(),
            }],
        };
        store.receive_item(&pictured).unwrap();
        let both = fs::read_to_string(store.inbox()).unwrap();
        let mut rows = both.lines();
        assert_eq!(rows.next().unwrap(), serde_json::to_string("one").unwrap());
        let typed: Received = serde_json::from_str(rows.next().unwrap()).unwrap();
        assert!(matches!(typed, Received::Item(Item::User { .. })));
        store
            .empty_items_from([&user("one")].into_iter(), &[user("one")])
            .unwrap();
        let moved = fs::read_to_string(store.inbox()).unwrap();
        assert_eq!(
            moved.lines().next().unwrap(),
            serde_json::to_string("one").unwrap()
        );
    }

    #[test]
    fn typed_pictures_and_legacy_text_survive_recovery_once() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let pictured = Item::User {
            text: "Before\n[picture]\nAfter".into(),
            parts: vec![
                Part::Text {
                    text: "Before".into(),
                },
                Part::Image {
                    picture: Picture::parse(&serde_json::json!({
                        "type": "image", "mimeType": "image/gif", "data": "R0lGODlhYQ=="
                    }))
                    .unwrap(),
                },
                Part::Text {
                    text: "After".into(),
                },
            ],
        };
        let received = vec![user("same"), pictured, user("same")];
        let all: Vec<Item> = [user("start")]
            .into_iter()
            .chain(received.iter().cloned())
            .collect();
        let receive = || {
            for item in &received {
                match item {
                    Item::User { text, parts } if parts.is_empty() => store.receive(text).unwrap(),
                    _ => store.receive_item(item).unwrap(),
                }
            }
        };
        for first in 0..=received.len() {
            for second in first..=received.len() {
                let _ = fs::remove_file(&store.path);
                store.append(&all[0]).unwrap();
                receive();
                store.empty_items_from(received.iter(), &all[..1]).unwrap();
                for item in &all[1..=first] {
                    store.append(item).unwrap();
                }
                store
                    .empty_items_from(received[first..].iter(), &all[..=first])
                    .unwrap();
                for item in &all[first + 1..=second] {
                    store.append(item).unwrap();
                }
                assert_eq!(store.load().unwrap(), all, "{first} {second}");
                assert_eq!(store.load().unwrap(), all, "{first} {second}, once more");
            }
        }
    }

    #[test]
    fn unreadable_lines_keep_their_places_and_bytes() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        for gaps in [
            &b"{\n"[..],
            &b"{\n\xff\n"[..],
            &b"{\"kind\":\"later\",\"x\":1}\r\n"[..],
        ] {
            let mut bytes = serde_json::to_vec(&user("before")).unwrap();
            bytes.push(b'\n');
            bytes.extend(gaps);
            fs::write(&store.path, bytes).unwrap();
            store.append(&user("after")).unwrap();
            let count = gaps.split_inclusive(|byte| *byte == b'\n').count();
            store.append(&summary(count + 1)).unwrap();
            let before = fs::read(&store.path).unwrap();
            let items = store.load().unwrap();
            assert_eq!(items.len(), count + 3);
            assert_eq!(items[0], user("before"));
            for item in &items[1..=count] {
                assert_eq!(*item, Item::unreadable());
            }
            assert_eq!(items[count + 1], user("after"));
            assert_eq!(items.last(), Some(&summary(count + 1)));
            assert_eq!(fs::read(&store.path).unwrap(), before);
            store
                .empty_inbox_from(["new".into()].iter(), &items)
                .unwrap();
            store.append(&user("new")).unwrap();
            let mut after = before;
            after.extend(serde_json::to_vec(&user("new")).unwrap());
            after.push(b'\n');
            let mut expected = items;
            expected.insert(count + 2, user("new"));
            assert_eq!(store.load().unwrap(), expected);
            assert_eq!(fs::read(&store.path).unwrap(), after);
            assert!(!store.path.with_extension("damaged").exists());
        }
    }

    #[test]
    fn every_end_that_was_cut_off_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("before")).unwrap();
        let good = fs::read(&store.path).unwrap();
        let mut kept = Vec::new();
        for tail in [&b"{\n{\"kind\":"[..], &b"[\""[..]] {
            fs::write(&store.path, [good.as_slice(), tail].concat()).unwrap();
            assert_eq!(store.load().unwrap(), [user("before")]);
            assert_eq!(fs::read(&store.path).unwrap(), good);
            kept.extend([b"\n", tail].concat());
        }
        assert_eq!(
            fs::read(store.path.with_extension("damaged")).unwrap(),
            kept
        );
    }

    fn answer(ids: &[&str]) -> Item {
        Item::Assistant {
            text: String::new(),
            calls: ids
                .iter()
                .map(|id| Call {
                    id: (*id).into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                })
                .collect(),
            reasoning: None,
        }
    }

    fn result(id: &str) -> Item {
        Item::Result {
            id: id.into(),
            text: "Done.".into(),
            ok: true,
            picture: None,
        }
    }

    fn write_chat(store: &Store, lines: &[Result<Item, &[u8]>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in lines {
            match line {
                Ok(item) => serde_json::to_writer(&mut bytes, item).unwrap(),
                Err(line) => bytes.extend_from_slice(line),
            }
            bytes.push(b'\n');
        }
        fs::write(&store.path, &bytes).unwrap();
        bytes
    }

    fn messages(items: &[Item]) -> Vec<Value> {
        let provider = crate::config::Provider::new(
            Some("https://example.com".into()),
            None,
            Some("chat_completions".into()),
            Some("model".into()),
            None,
        )
        .unwrap();
        let context = crate::compaction::context_with(&provider, items, &[]);
        let body = crate::model::request(&provider, "", &context, &Value::Null, "chat", None);
        body["messages"].as_array().unwrap().clone()
    }

    #[test]
    fn two_unreadable_results_take_the_missing_calls_in_order() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let bytes = write_chat(
            &store,
            &[
                Ok(answer(&["a", "b", "c"])),
                Err(b"{"),
                Err(b"{"),
                Ok(result("b")),
            ],
        );
        let items = store.load().unwrap();
        assert!(matches!(
            &items[..],
            [Item::Assistant { .. }, Item::Result { id: a, ok: false, .. },
                Item::Result { id: c, ok: false, .. }, Item::Result { id: b, ok: true, .. }]
                if a == "a" && c == "c" && b == "b"
        ));
        assert_eq!(fs::read(&store.path).unwrap(), bytes);
    }

    #[test]
    fn an_unknown_line_between_a_call_and_its_result_stays_out_of_the_request() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let bytes = write_chat(
            &store,
            &[
                Ok(answer(&["a"])),
                Err(br#"{"kind":"later"}"#),
                Ok(result("a")),
                Ok(user("after")),
            ],
        );
        let items = store.load().unwrap();
        assert_eq!(
            items,
            [
                answer(&["a"]),
                Item::unreadable(),
                result("a"),
                user("after")
            ]
        );
        let messages = messages(&items);
        assert_eq!(
            messages
                .iter()
                .map(|line| line["role"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["system", "assistant", "tool", "user"]
        );
        assert_eq!(
            messages[2]["tool_call_id"],
            messages[1]["tool_calls"][0]["id"]
        );
        assert_eq!(messages[3]["content"], "after");
        assert_eq!(fs::read(&store.path).unwrap(), bytes);
    }

    #[test]
    fn an_unreadable_call_or_result_leaves_a_request_the_model_can_read() {
        for lost in [1, 2] {
            for checkpoint in [None, Some(0), Some(3)] {
                let home = tempfile::tempdir().unwrap();
                let store = Store::open(home.path(), "chat").unwrap();
                let mut lines = [
                    Ok(user("before")),
                    Ok(answer(&["a", "b"])),
                    Ok(result("a")),
                    Ok(result("b")),
                    Ok(user("after")),
                ];
                lines[lost] = Err(b"{".as_slice());
                let bytes = write_chat(&store, &lines);
                if let Some(through) = checkpoint {
                    store.append(&summary(through)).unwrap();
                }
                let items = store.load().unwrap();
                assert_eq!(items.len(), 5 + usize::from(checkpoint.is_some()));
                if lost == 1 {
                    assert!(items[1..=3].iter().all(Item::is_unreadable));
                } else {
                    assert!(matches!(&items[2], Item::Result { id, ok: false, .. } if id == "a"));
                }
                assert!(unanswered(&items).is_empty());
                assert_eq!(fs::read(&store.path).unwrap(), bytes);
                let messages = messages(&items);
                let turns: Vec<_> = messages
                    .iter()
                    .filter_map(|line| line["role"].as_str())
                    .collect();
                if lost == 2 && checkpoint != Some(3) {
                    assert_eq!(
                        turns,
                        ["system", "user", "assistant", "tool", "tool", "user"]
                    );
                    assert_eq!(
                        messages[3]["tool_call_id"],
                        messages[2]["tool_calls"][0]["id"]
                    );
                    assert_eq!(
                        messages[4]["tool_call_id"],
                        messages[2]["tool_calls"][1]["id"]
                    );
                    assert_eq!(
                        messages[3]["content"],
                        "The result could not be read. The tool may have run."
                    );
                    assert_eq!(messages[4]["content"], "Done.");
                } else {
                    assert_eq!(turns, ["system", "user"]);
                }
            }
        }
    }

    #[test]
    fn a_line_that_was_cut_short_takes_no_later_one_with_it() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("start")).unwrap();
        store.receive("first").unwrap();
        let line = fs::read(store.inbox()).unwrap();
        // The line is written, but not for good: nothing of it stays.
        let new = home.path().join("new");
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .open(&new)
            .unwrap();
        assert!(add_to(&file, Path::new("/nowhere/new"), b"\"text\"\n", true).is_err());
        assert_eq!(fs::read(&new).unwrap(), b"");
        // A part of a line could not even be taken back: nothing more is accepted behind it.
        for path in [store.inbox(), store.path.clone()] {
            let mut file = OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(b"\"half").unwrap();
        }
        assert!(store.receive("second").unwrap_err().contains("cut short"));
        assert!(store.append(&user("more")).is_err());
        assert!(fs::read(store.inbox()).unwrap().starts_with(&line));
        // The next start repairs both.
        assert_eq!(store.load().unwrap(), ["start", "first"].map(user));
        store.receive("second").unwrap();
        assert_eq!(
            store.load().unwrap(),
            ["start", "first", "second"].map(user)
        );
    }

    /// The plug was pulled while the chat was written, at every place there is.
    #[test]
    fn a_chat_cut_at_any_byte_opens_with_its_whole_lines_and_goes_on() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let answer = |text: &str, ids: &[&str]| Item::Assistant {
            text: text.into(),
            calls: ids
                .iter()
                .map(|id| Call {
                    id: (*id).into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                })
                .collect(),
            reasoning: None,
        };
        let result = |id: &str| Item::Result {
            id: id.into(),
            text: "line\n".into(),
            ok: true,
            picture: None,
        };
        let items = [
            user("Grüße"),
            answer("", &["a", "b"]),
            result("a"),
            result("b"),
            answer("Fertig.", &[]),
            user("weiter"),
        ];
        store.append_all(&items).unwrap();
        let whole = fs::read(&store.path).unwrap();
        for cut in 0..=whole.len() {
            fs::write(&store.path, &whole[..cut]).unwrap();
            let lines = whole[..cut].iter().filter(|byte| **byte == b'\n').count();
            let mut expected = items[..lines].to_vec();
            // A call that was cut off from its result gets one, or no provider takes the chat.
            let missing = ["a", "b"].iter().skip(lines.saturating_sub(2));
            for (at, id) in missing.enumerate() {
                if lines >= 2 {
                    expected.push(Item::Result {
                        id: (*id).into(),
                        text: if at == 0 {
                            "Stopped before it finished. It may have had some effect.".into()
                        } else {
                            "Not started, because the answer ended before.".into()
                        },
                        ok: false,
                        picture: None,
                    });
                }
            }
            assert_eq!(store.load().unwrap(), expected, "{cut}");
            store.append(&user("noch etwas")).unwrap();
            expected.push(user("noch etwas"));
            assert_eq!(store.load().unwrap(), expected, "{cut}, once more");
        }
    }

    #[test]
    fn a_chat_has_one_writer() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let held = store.hold().unwrap();
        let next = std::thread::spawn({
            let store = store.clone();
            move || store.hold().map(|_| Instant::now())
        });
        std::thread::sleep(Duration::from_millis(150));
        let let_go = Instant::now();
        drop(held);
        assert!(next.join().unwrap().unwrap() >= let_go);
    }

    /// A chat is a file of a name NUVO gives, in a folder only its owner may read. Two names that
    /// look alike are two chats.
    #[test]
    fn a_chat_has_a_name_of_its_own_in_a_private_folder() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        for name in [
            "",
            "../elsewhere",
            "chat.jsonl",
            "chat/sub",
            "chat two",
            "chat_two",
        ] {
            assert!(Store::open(home.path(), name).is_err(), "{name:?}");
        }
        for (name, text) in [("chat", "one"), ("chat-2", "two")] {
            let store = Store::open(home.path(), name).unwrap();
            store.append(&user(text)).unwrap();
        }
        let mode = home
            .path()
            .join("chats")
            .metadata()
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(
            Store::open(home.path(), "chat").unwrap().load().unwrap(),
            [user("one")]
        );
        assert_eq!(
            Store::open(home.path(), "chat-2").unwrap().load().unwrap(),
            [user("two")]
        );
    }

    /// The disk is full while a message that came in meanwhile is saved: the message is refused,
    /// nothing of it stays in the inbox, and the next one is taken.
    #[test]
    fn a_full_disk_refuses_a_received_message_and_leaves_the_inbox_whole() {
        const NAME: &str =
            "store::tests::a_full_disk_refuses_a_received_message_and_leaves_the_inbox_whole";
        const FILE: &str = "NUVO_TEST_SMALL_DISK";
        if let Some(home) = std::env::var_os(FILE) {
            let store = Store::open(Path::new(&home), "chat").unwrap();
            let before = fs::read(store.inbox()).unwrap();
            let why = store.receive(&"x".repeat(2048)).unwrap_err();
            assert!(why.starts_with("NUVO cannot save this chat"), "{why}");
            assert_eq!(fs::read(store.inbox()).unwrap(), before);
            let saved = store.beside("record.json");
            fs::write(&saved, "whole").unwrap();
            replace(&saved, &[0; 2048]).unwrap_err();
            assert_eq!(fs::read_to_string(&saved).unwrap(), "whole");
            assert!(!saved.with_extension("new").exists());
            store.receive("after").unwrap();
            assert_eq!(store.load().unwrap(), ["start", "first", "after"].map(user));
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("start")).unwrap();
        store.receive("first").unwrap();
        // The same test once more, where no file may grow past a few hundred bytes.
        let done = std::process::Command::new("bash")
            .args([
                "-c",
                "ulimit -f 1; trap '' XFSZ; exec \"$0\" --exact \"$1\"",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env(FILE, home.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout);
        assert!(done.status.success() && said.contains("1 passed"), "{said}");
        assert_eq!(store.load().unwrap(), ["start", "first", "after"].map(user));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_disk_explains_why_the_chat_cannot_be_saved_or_repaired() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        std::os::unix::fs::symlink("/dev/full", store.inbox()).unwrap();
        assert_eq!(
            store.receive("Try again").unwrap_err(),
            "NUVO cannot save this chat: the disk is full. Make room, then go on."
        );
        fs::write(&store.path, "broken").unwrap();
        std::os::unix::fs::symlink("/dev/full", store.beside("damaged")).unwrap();
        assert_eq!(
            store.load().unwrap_err(),
            "NUVO cannot repair this chat: the disk is full. Make room, then go on."
        );
    }
}
