// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The chat in NUVO's own words. No provider's message format is kept, so the
//! next model can be any provider's.

use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::client::POLL;

/// How long a chat waits for the NUVO that still has it open.
const HANDOVER: Duration = Duration::from_secs(10);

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
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Item {
    User {
        text: String,
    },
    /// Said to the model by NUVO, not by the user.
    Note {
        text: String,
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
    },
    /// Append-only context checkpoint; the original items remain in the transcript.
    Compaction {
        through: usize,
        text: String,
        /// How many bytes of open questions fit beside it, when that had to be found out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        beside: Option<usize>,
    },
}

/// A line of the inbox.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Received {
    Text(String),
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
            let old = folder.ancestors().find(|above| above.is_dir());
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&folder)
                .map_err(|error| format!("NUVO cannot create its chat folder: {error}"))?;
            // The folders above it may be new too.
            for new in folder.ancestors().take_while(|above| Some(*above) != old) {
                names_to_disk(new).map_err(|error| format!("NUVO cannot create its chat folder: {error}"))?;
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
            .map_err(|error| format!("NUVO cannot open this chat: {error}"))?;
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
        let text = serde_json::to_vec(value).map_err(|error| error.to_string())?;
        replace(&self.path.with_extension(format!("{what}.json")), &text)
            .map_err(|error| format!("NUVO cannot save this chat's {what}: {error}"))
    }

    pub fn remembered<T: DeserializeOwned>(&self, what: &str) -> Option<T> {
        let text = fs::read(self.path.with_extension(format!("{what}.json"))).ok()?;
        serde_json::from_slice(&text).ok()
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

    fn inbox(&self) -> PathBuf {
        self.path.with_extension("inbox.jsonl")
    }

    /// Save a message that came during an answer, before the host hears it was taken.
    pub fn receive(&self, text: &str) -> Result<(), String> {
        add_line(&self.inbox(), &text, true)
    }

    /// From here on these messages, all that are left, go into the transcript, right behind
    /// these items. Should NUVO end in between, the next one sees how far it came.
    pub fn empty_inbox_from<'a>(
        &self,
        left: impl Iterator<Item = &'a String>,
        items: &[Item],
    ) -> Result<(), String> {
        let behind = items
            .iter()
            .filter(|item| !matches!(item, Item::Compaction { .. }))
            .count();
        let lines = left.map(serde_json::to_string);
        let lines: Result<Vec<_>, _> =
            lines.chain([serde_json::to_string(&Received::Behind { behind })]).collect();
        let lines = lines.map_err(|error| error.to_string())?.join("\n") + "\n";
        replace(&self.inbox(), lines.as_bytes())
            .map_err(|error| format!("NUVO cannot save this chat: {error}"))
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
            .map_err(|error| format!("NUVO cannot save this chat: {error}"))
    }

    /// The chat as it was left. A crash may have cut any of its files short; a
    /// tool call that never finished is answered so any provider accepts it.
    pub fn load(&self) -> Result<Vec<Item>, String> {
        if !self.path.exists() {
            return Err("NUVO has no saved chat with that ID.".into());
        }
        let mut items: Vec<Item> = whole_lines(&self.path)?;
        for item in unanswered(&items) {
            self.append(&item)?;
            items.push(item);
        }
        let mut received: Vec<String> = Vec::new();
        for line in whole_lines(&self.inbox())? {
            match line {
                Received::Text(text) => received.push(text),
                // NUVO ended while they were moved: some are in the transcript already.
                Received::Behind { behind } => {
                    let there = items.iter().skip(behind).zip(&received);
                    let moved = there
                        .take_while(|(item, text)| matches!(item, Item::User { text: there } if there == *text))
                        .count();
                    received.drain(..moved);
                }
            }
        }
        if !received.is_empty() {
            self.empty_inbox_from(received.iter(), &items)?;
            for text in received {
                let item = Item::User { text };
                self.append(&item)?;
                items.push(item);
            }
        }
        self.empty_inbox()?;

        let saved: Vec<Item> = whole_lines(&self.checkpoints())?;
        let fits = |item: &&Item| matches!(item, Item::Compaction { through, .. } if *through < items.len());
        let kept: Vec<&Item> = saved.iter().filter(fits).collect();
        if kept.len() < saved.len() {
            // It covers items the transcript has lost; later items must not hide behind it.
            let mut text = Vec::new();
            for item in &kept {
                text.extend(serde_json::to_vec(item).map_err(|error| error.to_string())?);
                text.push(b'\n');
            }
            replace(&self.checkpoints(), &text)
                .map_err(|error| format!("NUVO cannot repair this chat: {error}"))?;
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
        .map_err(|error| format!("NUVO cannot save this chat: {error}"))
}

fn add_to(mut file: &File, path: &Path, line: &[u8], safe: bool) -> std::io::Result<()> {
    let before = file.metadata()?.len();
    let mut last = *b"\n";
    if before > 0 {
        file.read_exact_at(&mut last, before - 1)?;
    }
    if last != *b"\n" {
        // The next start would drop it with everything behind it.
        return Err(std::io::Error::other("its last line is cut short. Open the chat again"));
    }
    let mut save = || {
        file.write_all(line)?;
        if safe || before == 0 {
            file.sync_data()?;
        }
        if before == 0 { names_to_disk(path) } else { Ok(()) }
    };
    save().inspect_err(|_| {
        let _ = file.set_len(before);
    })
}

/// A new, renamed or deleted file is one for good only when its folder is on the disk too. Some
/// network drives cannot do that, and a folder may be closed to reading: then this is all there is.
fn names_to_disk(path: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind::{InvalidInput, PermissionDenied, Unsupported};
    let Some(folder) = path.parent() else { return Ok(()) };
    match File::open(folder).and_then(|folder| folder.sync_all()) {
        Err(error) if matches!(error.kind(), InvalidInput | PermissionDenied | Unsupported) => Ok(()),
        done => done,
    }
}

fn replace(path: &Path, text: &[u8]) -> std::io::Result<()> {
    let new = path.with_extension("new");
    OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&new)
        .and_then(|mut file| file.write_all(text).and_then(|()| file.sync_data()))
        .and_then(|()| fs::rename(&new, path))
        .and_then(|()| names_to_disk(path))
}

/// The file's whole lines. A line cut short by a crash is dropped with everything
/// after it; a copy of the damaged file stays beside it.
fn whole_lines<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>, String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("NUVO cannot read this chat: {error}")),
    };
    let (mut found, mut kept) = (Vec::new(), 0);
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        match serde_json::from_slice(line) {
            Ok(value) if line.ends_with(b"\n") => found.push(value),
            _ => break,
        }
        kept += line.len();
    }
    if kept < bytes.len() {
        fs::copy(path, path.with_extension("damaged"))
            .and_then(|_| OpenOptions::new().write(true).open(path))
            .and_then(|file| file.set_len(kept as u64))
            .map_err(|error| format!("NUVO cannot repair this chat: {error}"))?;
    }
    Ok(found)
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
    calls
        .iter()
        .filter(|call| {
            !items[at..]
                .iter()
                .any(|item| matches!(item, Item::Result { id, .. } if *id == call.id))
        })
        .map(|call| Item::Result {
            id: call.id.clone(),
            text: "Stopped before it finished. It may have had some effect.".into(),
            ok: false,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Item {
        Item::User { text: text.into() }
    }

    fn summary(through: usize) -> Item {
        Item::Compaction {
            through,
            text: format!("up to {through}"),
            beside: None,
        }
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
        let all: Vec<Item> = ["start"].into_iter().chain(said.iter().map(String::as_str)).map(user).collect();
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
                store.empty_inbox_from(said[first..].iter(), &all[..=first]).unwrap();
                for item in &all[first + 1..=second] {
                    store.append(item).unwrap();
                }
                assert_eq!(store.load().unwrap(), all, "{first} {second}");
                assert_eq!(store.load().unwrap(), all, "{first} {second}, once more");
            }
        }
        // It could not be saved, so the chat went on: what is missing comes, and nothing twice.
        store.empty_inbox_from(["a".to_owned(), "b".to_owned()].iter(), &all).unwrap();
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
    fn a_line_that_was_cut_short_takes_no_later_one_with_it() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        store.append(&user("start")).unwrap();
        store.receive("first").unwrap();
        let line = fs::read(store.inbox()).unwrap();
        // The line is written, but not for good: nothing of it stays.
        let new = home.path().join("new");
        let file = OpenOptions::new().create_new(true).read(true).append(true).open(&new).unwrap();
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
        assert_eq!(store.load().unwrap(), ["start", "first", "second"].map(user));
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
}
