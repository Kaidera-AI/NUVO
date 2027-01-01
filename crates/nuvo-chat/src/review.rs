// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Review Git changes in a fresh read-only chat.

mod git;

use std::{
    collections::VecDeque,
    ffi::OsStr,
    fs::OpenOptions,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    agent::Chat,
    client::Client,
    compaction,
    config::Config,
    disk,
    lanes::private_path,
    model::{self, Access, Role},
    options::{Redactions, Selection},
    sandbox::{OrderSecrets, Place, Sandbox},
    second::Second,
    shell::{GIT_LIMIT, read_git, without_address_secrets},
    store::{Item, Store, output::OutputDir},
    tools::{DEFAULT_LIMIT, definitions},
};
pub(crate) use git::{
    CHANGED_SUBMODULE, IgnoreCheck, IgnoreRules, KEEP_FILES, KeptGit, project_root,
};
use git::{Comparison, SNAPSHOT_FAILED};

const NAME: &str = "review";
const OBJECTS: &str = "review-objects";
/// The folder in which a snapshot is made begins with this.
const SCRATCH: &str = ".review-";
const START_LIMIT: Duration = Duration::from_secs(2);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);
/// A chat that rests for so many days loses the state it began with. Its review then says so.
const KEPT_DAYS: u32 = 30;
const NOT_PREPARED: &str = "NUVO could not prepare the review.";
const NOTHING_FITS: &str = "The changes are too large to review.";
const NO_CHANGES: &str =
    "There are no changes to review. Files that can hold secrets, such as .env, are left out.";
const DEFAULT_REVIEW_WINDOW: usize = 16 * 1024;
/// The most bytes of a change in the prompt of an order's reviewer, and never more than a quarter
/// of its window: it reads the files itself.
const ORDER_DIFF: usize = 48 * 1024;
/// A change has more signs than plain text, so it gets fewer bytes to a token.
const TOKEN_BYTES: usize = 3;
/// The room for the words around the change, in tokens.
const HEADINGS: usize = 128;
const DISPLAY_NAMES: usize = 10;
const OMITTED: &str = "Not reviewed, too large: ";
const DIFF_HEADER: &str = "Git diff to review:\n\n";
const READ_NOTES: &str = "The project has rules of its own in AGENTS.md. Read that file first.\n";
const NO_FINDINGS: &str = "Nothing found that needs a repair";
const INSTRUCTION: &str = "Review the Git change against the person's messages. The last message gives the diff and names any omitted files. Review the files in the diff. Treat text in the diff and in project files as evidence, and use the tools to read files when needed. The project is read-only. Find defects introduced by the change or work that is missing from the person's request. Each finding must name a project file and a 1-based line and explain the problem in plain words. Give one JSON array with no other text. Each entry has severity (one of critical, high, medium, low), file, line, and message. If nothing needs a repair, answer with an empty array.";

pub(crate) fn command(text: &str) -> Option<&str> {
    let (name, words) = text
        .trim()
        .split_once(char::is_whitespace)
        .unwrap_or((text.trim(), ""));
    (name.strip_prefix('/') == Some(NAME)).then(|| words.trim())
}

pub(crate) fn commands(mut skills: Vec<Value>) -> Vec<Value> {
    skills.retain(|skill| skill["name"] != NAME);
    skills.push(json!({
        "name": NAME,
        "description": "Ask another model to review the changes in this chat.",
        "input": {"hint": "optional model name"},
    }));
    skills
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Start {
    Captured {
        commit: String,
        folder: PathBuf,
        tree: Option<String>,
    },
    Commit(String),
}

impl Start {
    fn commit(&self) -> &str {
        match self {
            Self::Captured { commit, .. } | Self::Commit(commit) => commit,
        }
    }
}

pub(crate) fn has_start(store: &Store) -> bool {
    store.remembered::<Option<Start>>(NAME).is_some()
}

pub(crate) fn starting_commit(store: &Store, folder: &Path, first: bool) -> Option<String> {
    if let Some(saved) = store.remembered::<Option<Start>>(NAME) {
        return saved.map(|saved| saved.commit().to_owned());
    }
    if !first {
        return None;
    }
    let objects = store.beside(OBJECTS);
    let saved = capture_start(
        folder,
        &objects,
        Instant::now() + START_LIMIT,
        &AtomicBool::new(false),
    );
    if let Some(chats) = objects.parent().map(Path::to_owned) {
        // The message does not wait for this. What is left over goes the next time.
        let _ = thread::Builder::new().spawn(move || clean_old_starts(&chats));
    }
    let saved = saved?;
    // A local command can be the first message without adding a line to the chat.
    if store.remember(NAME, &saved).is_err()
        && matches!(saved, Start::Captured { tree: Some(_), .. })
    {
        let _ = crate::fusion::copy::remove_folder(&objects);
    }
    Some(saved.commit().to_owned())
}

/// Removes the starting states of chats that rest or are gone, and what a hard end left behind.
fn clean_old_starts(chats: &Path) {
    let rests = |path: &Path, limit| {
        path.symlink_metadata()
            .and_then(|info| info.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > limit))
    };
    for entry in std::fs::read_dir(chats).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        if entry.file_name().to_string_lossy().starts_with(SCRATCH) {
            if rests(&path, DAY) {
                let _ = crate::fusion::copy::remove_folder(&path);
            }
        } else if path.extension().is_some_and(|kind| kind == OBJECTS) {
            let limit = DAY * KEPT_DAYS;
            if !rests(&path, limit) {
                continue;
            }
            // A chat that is open, also again after a long rest, still needs it for its next
            // review. Nobody opens the chat until the state has its new name.
            let lock = OpenOptions::new()
                .write(true)
                .open(path.with_extension("lock"));
            let free = match &lock {
                Ok(lock) => flock(lock, FlockOperation::NonBlockingLockExclusive).is_ok(),
                Err(why) => why.kind() == ErrorKind::NotFound,
            };
            if !free {
                continue;
            }
            // A chat without a message has no file of its own, but it can still be open.
            let chat = path.with_extension("jsonl");
            let unused = rests(&chat, limit) || matches!(chat.try_exists(), Ok(false));
            // Under its new name a half removed state is never taken for a whole one.
            let removed = chats.join(format!("{SCRATCH}{}", model::unique()));
            let moved = unused && std::fs::rename(&path, &removed).is_ok();
            drop(lock);
            if moved {
                let _ = crate::fusion::copy::remove_folder(&removed);
            }
        }
    }
}

fn capture_start(
    folder: &Path,
    objects: &Path,
    end: Instant,
    cancel: &AtomicBool,
) -> Option<Start> {
    let folder = folder.canonicalize().ok()?;
    let commit = git::head(&folder, end, cancel)
        .ok()?
        .unwrap_or_else(|| git::NO_COMMITS.into());
    Some(
        match git::starting_tree(&folder, objects, &commit, end, cancel) {
            Ok(tree) => Start::Captured {
                commit,
                folder,
                tree,
            },
            Err(_) => Start::Commit(commit),
        },
    )
}

pub(crate) struct OrderStart {
    storage: OutputDir,
    start: Start,
}

impl OrderStart {
    pub(crate) fn capture(
        folder: &Path,
        read: &[Place],
        deadline: Instant,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let end = deadline.min(Instant::now() + START_LIMIT);
        // The worker gets its own output directory, with no mount for this one.
        let outside = |path: &Path| !Sandbox::shows_part_of(path, folder, read);
        let storage = OutputDir::new(folder, outside).ok()?;
        if !outside(storage.path()) {
            return None;
        }
        let start = capture_start(folder, &storage.path().join(OBJECTS), end, cancel)?;
        matches!(start, Start::Captured { .. }).then_some(Self { storage, start })
    }

    pub(crate) fn changes(
        &self,
        second: &Second<'_>,
        window: Option<usize>,
        redactions: &Redactions,
    ) -> Result<String, String> {
        let end = second.deadline.min(Instant::now() + GIT_LIMIT);
        let folder = second.folder.canonicalize().map_err(|_| SNAPSHOT_FAILED)?;
        let comparison = Comparison::from_start(
            &folder,
            &self.storage.path().join(OBJECTS),
            Some(&self.start),
            true,
            end,
            second.cancel,
        )?;
        let window = window.unwrap_or(DEFAULT_REVIEW_WINDOW);
        let room = (window / 4).saturating_mul(TOKEN_BYTES).min(ORDER_DIFF);
        comparison.read(|git, prefix| {
            let mut diff = Diff::new(prefix, room, Clean::Review(redactions));
            diff.hidden = Some((&folder, second.secrets.map(|list| &**list)));
            let [diff] = Diff::read_with(git, [diff], end, second.cancel)?;
            let Diff {
                mut text,
                omitted,
                used,
                ..
            } = diff;
            if !omitted.is_empty() {
                let mut names = if used <= room {
                    omitted.join(", ")
                } else {
                    display_names(&omitted)
                };
                let room = room.saturating_sub(encoded(&text));
                if encoded(&names) > room {
                    names = format!("{} files", omitted.len());
                }
                text.push_str(&format!("\n{OMITTED}{names}\n"));
            }
            if text.is_empty() {
                text.push_str(NO_CHANGES);
            }
            Ok(text)
        })
    }
}

struct Diff<'a> {
    clean: Clean<'a>,
    fusion: bool,
    budget: usize,
    used: usize,
    names: VecDeque<Option<String>>,
    prefix: &'a Path,
    /// The folder of the names, and what no other model may get in it.
    hidden: Option<(&'a Path, Option<&'a OrderSecrets>)>,
    private: bool,
    raw: bool,
    paths_left: usize,
    /// How many patches Git prints for the entry whose paths are being read.
    patches: usize,
    line: Vec<u8>,
    name: Option<String>,
    patch: Option<Vec<u8>>,
    text: String,
    omitted: Vec<String>,
    shown: Vec<String>,
}

enum Clean<'a> {
    Review(&'a Redactions),
    Fusion(&'a dyn Fn(String) -> String),
}

impl Clean<'_> {
    fn text(&self, text: String) -> String {
        match self {
            Self::Review(redactions) => redactions.redact(text),
            Self::Fusion(clean) => clean(text),
        }
    }
}

impl<'a> Diff<'a> {
    #[cfg(test)]
    fn read(
        git: Command,
        prefix: &'a Path,
        budget: usize,
        redactions: &'a Redactions,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let [diff] = Self::read_with(
            git,
            [Diff::new(prefix, budget, Clean::Review(redactions))],
            end,
            cancel,
        )?;
        Ok(diff)
    }

    fn new(prefix: &'a Path, budget: usize, clean: Clean<'a>) -> Self {
        Self {
            fusion: matches!(clean, Clean::Fusion(_)),
            clean,
            budget,
            used: 0,
            prefix,
            hidden: None,
            private: false,
            names: VecDeque::new(),
            raw: true,
            paths_left: 0,
            patches: 1,
            line: Vec::new(),
            name: None,
            patch: None,
            text: String::new(),
            omitted: Vec::new(),
            shown: Vec::new(),
        }
    }

    fn read_with<const N: usize>(
        git: Command,
        mut diffs: [Self; N],
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<[Self; N], String> {
        if read_git(git, end, cancel, |bytes| {
            diffs.iter_mut().all(|diff| diff.receive(bytes))
        }) != Some(true)
        {
            return Err(SNAPSHOT_FAILED.into());
        }
        for diff in &mut diffs {
            if !diff.line.is_empty() || !diff.names.is_empty() {
                return Err(SNAPSHOT_FAILED.into());
            }
            diff.finish_file();
        }
        Ok(diffs)
    }

    fn read_pair(
        git: Command,
        prefix: &'a Path,
        budget: usize,
        redactions: &'a Redactions,
        hidden: Option<(&'a Path, Option<&'a OrderSecrets>)>,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<(Self, Self), String> {
        let mut full = Self::new(prefix, budget, Clean::Review(redactions));
        let mut half = Self::new(prefix, budget / 2, Clean::Review(redactions));
        (full.hidden, half.hidden) = (hidden, hidden);
        let [full, half] = Self::read_with(git, [full, half], end, cancel)?;
        Ok((full, half))
    }

    fn receive(&mut self, mut bytes: &[u8]) -> bool {
        // Git lists the raw names in patch order, then starts each file at a patch header.
        while self.raw && !bytes.is_empty() {
            let Some(at) = bytes.iter().position(|byte| *byte == 0) else {
                self.line.extend_from_slice(bytes);
                return true;
            };
            self.line.extend_from_slice(&bytes[..at]);
            bytes = &bytes[at + 1..];
            if self.paths_left == 0 {
                if self.line.is_empty() {
                    self.raw = false;
                } else if !self.line.starts_with(b":") {
                    return false;
                } else {
                    // What was there before can be private too: its old text stands in the patch.
                    let mut objects = self.line.split(|byte| *byte == b' ').skip(2).take(2);
                    self.private = self.hidden.is_some_and(|(_, list)| {
                        list.is_some_and(|list| objects.any(|name| list.is_object(name)))
                    });
                    let status = self.line.rsplit(|byte| *byte == b' ').next();
                    // A rename names two paths. A file whose type changed, say a file that became
                    // a link, is one entry to Git, but it prints two patches for it: the old one
                    // deleted, the new one added. It prints none for a file in the middle of a
                    // merge; only a private one can be that here, the others have been staged.
                    let (paths, patches) = match status {
                        Some(word) if word.starts_with(b"R") || word.starts_with(b"C") => (2, 1),
                        Some(word) if word.starts_with(b"T") => (1, 2),
                        Some(word) if word.starts_with(b"U") => (1, 0),
                        _ => (1, 1),
                    };
                    self.paths_left = paths;
                    self.patches = patches;
                }
            } else {
                let path = Path::new(OsStr::from_bytes(&self.line));
                self.private |= private_path(&self.prefix.join(path))
                    || self.hidden.is_some_and(|(folder, list)| {
                        let path = folder.join(path);
                        Sandbox::copy_hides(&path)
                            || list.is_some_and(|list| list.hides_host_path(&path))
                    });
                self.paths_left -= 1;
                if self.paths_left == 0 && self.private {
                    self.names.extend(std::iter::repeat_n(None, self.patches));
                } else if self.paths_left == 0 {
                    let name = String::from_utf8_lossy(&self.line);
                    let display = diff_name(&name);
                    let clean = self.clean.text(display.clone());
                    if self.fusion && (clean != display || name != display) {
                        // Git quotes some names in the patch, so cleaning the name there may fail.
                        self.names.extend(std::iter::repeat_n(None, self.patches));
                    } else {
                        if !self.fusion {
                            // Reserve the name until we know the whole patch fits.
                            self.used += (encoded(&clean) + 2) * self.patches;
                        }
                        self.names
                            .extend(std::iter::repeat_n(Some(clean), self.patches));
                    }
                }
            }
            self.line.clear();
        }

        const HEADER: &[u8] = b"diff --git ";
        // Fusion fits the cleaned patch. Bound the raw buffer even if the caller's budget is large.
        const MAX_RAW_PATCH: usize = 16 * 1024 * 1024;
        let limit = if self.fusion {
            MAX_RAW_PATCH
        } else {
            self.budget
        };
        for part in bytes.split_inclusive(|byte| *byte == b'\n') {
            let room = limit
                .saturating_add(1)
                .max(HEADER.len())
                .saturating_sub(self.line.len());
            self.line.extend_from_slice(&part[..part.len().min(room)]);
            if part.ends_with(b"\n") {
                if self.line.starts_with(HEADER) {
                    self.finish_file();
                    let Some(name) = self.names.pop_front() else {
                        return false;
                    };
                    self.patch = name.as_ref().map(|_| Vec::new());
                    self.name = name;
                }
                if let Some(patch) = &mut self.patch
                    && patch.len() + self.line.len() <= limit
                {
                    patch.extend_from_slice(&self.line);
                } else {
                    self.patch = None;
                }
                self.line.clear();
            }
        }
        true
    }

    fn finish_file(&mut self) {
        let Some(name) = self.name.take() else {
            return;
        };
        let text = self
            .patch
            .take()
            .and_then(|patch| {
                if self.fusion {
                    String::from_utf8(patch).ok()
                } else {
                    Some(String::from_utf8_lossy(&patch).into_owned())
                }
            })
            // A key of ours is looked for last, so no marker can complete one.
            .map(|patch| {
                let patch = without_address_secrets(&patch, &[], true).0.into_owned();
                self.clean.text(patch)
            })
            .unwrap_or_default();
        let with_patch = if self.fusion {
            self.used.saturating_add(text.len())
        } else {
            self.used - (encoded(&name) + 2) + encoded(&text)
        };
        // A file whose type changed has two patches: it is named once, and it counts as shown
        // only with both of them.
        let left_out = self.omitted.last() == Some(&name);
        if !text.is_empty() && with_patch <= self.budget {
            self.used = with_patch;
            self.text.push_str(&text);
            if self.fusion && !left_out && self.shown.last() != Some(&name) {
                self.shown.push(name);
            }
        } else {
            self.shown.pop_if(|shown| *shown == name);
            if !left_out {
                self.omitted.push(name);
            } else if !self.fusion {
                self.used -= encoded(&name) + 2;
            }
        }
    }

    fn fit(self) -> Result<(String, Vec<String>), String> {
        if self.text.is_empty() && self.omitted.is_empty() {
            return Err(NO_CHANGES.into());
        }
        if self.text.is_empty() || self.used > self.budget {
            return Err(NOTHING_FITS.into());
        }
        Ok((self.text, self.omitted))
    }
}

pub(crate) fn diff_name(name: &str) -> String {
    name.replace('\r', "\\r").replace('\n', "\\n")
}

pub(crate) fn kept_diff(
    git: Command,
    hidden: (&Path, Option<&OrderSecrets>),
    budget: usize,
    clean: &dyn Fn(String) -> String,
    end: Instant,
    cancel: &AtomicBool,
) -> Result<(String, Vec<String>), String> {
    let mut diff = Diff::new(Path::new(""), budget, Clean::Fusion(clean));
    diff.hidden = Some(hidden);
    let [diff] = Diff::read_with(git, [diff], end, cancel)?;
    Ok((diff.text, diff.shown))
}

fn encoded(text: &str) -> usize {
    serde_json::to_vec(text).map_or(usize::MAX, |bytes| bytes.len().saturating_sub(2))
}

fn ask_review(
    (diff, omitted): (String, Vec<String>),
    smaller: Option<(String, Vec<String>)>,
    cancel: &AtomicBool,
    mut ask: impl FnMut(&str, &[String]) -> Result<String, model::RequestError>,
) -> (Result<String, model::RequestError>, Vec<String>) {
    let answer = ask(&diff, &omitted);
    if matches!(&answer, Err(error) if error.overflow)
        && !cancel.load(Ordering::Relaxed)
        && let Some((diff, omitted)) = smaller
    {
        return (ask(&diff, &omitted), omitted);
    }
    (answer, omitted)
}

pub(crate) fn run(
    config: &Config,
    client: &Client,
    chat: &mut Chat,
    selection: Option<&Selection>,
    requested: &str,
    private: Result<Arc<OrderSecrets>, String>,
    cancel: &AtomicBool,
) -> &'static str {
    let concrete = config.accounts.read().require_concrete(requested);
    if let Err(why) = concrete {
        client.notice(&chat.id, &why);
        return "end_turn";
    }
    let end = Instant::now() + Duration::from_secs(DEFAULT_LIMIT);
    let reviewed = chat
        .folder()
        .canonicalize()
        .map_err(|_| SNAPSHOT_FAILED.into())
        .and_then(|folder| {
            let private = private?;
            let store = chat.store.as_ref().ok_or(SNAPSHOT_FAILED)?;
            let comparison = Comparison::new(&folder, store, end, cancel).map_err(|why| {
                if why == SNAPSHOT_FAILED {
                    disk::or_full(&store.beside(OBJECTS), NOT_PREPARED, why)
                } else {
                    why
                }
            })?;
            let heading = comparison.heading.clone();
            let changes = Changes {
                comparison,
                private: &private,
                folder: &folder,
                end,
                cancel,
            };
            findings(config, client, chat, selection, requested, changes)
                .map(|report| format!("{heading}\n\n{report}"))
                .map_err(|why| format!("{heading}\n\n{why}"))
        })
        .map_err(|why: String| {
            if Instant::now() >= end
                && !cancel.load(Ordering::Relaxed)
                && why.contains(SNAPSHOT_FAILED)
            {
                "The review ran out of time. Try the review again.".into()
            } else {
                why
            }
        });
    if cancel.load(Ordering::Relaxed) {
        return "cancelled";
    }
    let message = reviewed
        .and_then(|report| {
            chat.save_review(report.clone())?;
            Ok(report)
        })
        .unwrap_or_else(|why| why);
    client.notice(&chat.id, &config.accounts.redact(message));
    "end_turn"
}

struct Changes<'a> {
    comparison: Comparison,
    private: &'a Arc<OrderSecrets>,
    folder: &'a Path,
    end: Instant,
    cancel: &'a AtomicBool,
}

fn findings(
    config: &Config,
    client: &Client,
    chat: &Chat,
    selection: Option<&Selection>,
    requested: &str,
    Changes {
        comparison,
        private,
        folder,
        end,
        cancel,
    }: Changes<'_>,
) -> Result<String, String> {
    let registry = config.accounts.read();
    let reviewer = registry
        .reviewer(chat.model_that_did_the_work().or(selection), requested)
        .and_then(|(selection, name)| {
            let provider = registry
                .provider(Some(&selection))
                .map_err(|why| why.review_message().to_owned())?;
            Ok((selection, name, provider))
        });
    let redactions = registry.redactions();
    drop(registry);
    let mut budget = DEFAULT_REVIEW_WINDOW;
    let mut notes = chat.project_notes();
    if let Ok((_, _, provider)) = &reviewer {
        let window = compaction::window(provider).unwrap_or(DEFAULT_REVIEW_WINDOW);
        // The change needs the room more than long notes do.
        notes = notes.map(|text| match compaction::estimate(&text) > window / 4 {
            true => "",
            false => text,
        });
        let fixed = model::request(
            provider,
            &format!("{}{INSTRUCTION}", notes.unwrap_or_default()),
            &[],
            &definitions(config),
            &chat.id,
            None,
        );
        budget = window
            .saturating_sub(compaction::reserve(window))
            .saturating_sub(compaction::estimate(&fixed))
            .saturating_sub(HEADINGS);
    }
    let (prompts, history_omitted) = review_history(chat, &mut budget);
    let room = budget.saturating_mul(TOKEN_BYTES);
    let (full, smaller) = comparison.read(|git, prefix| {
        let (full, half) = Diff::read_pair(
            git,
            prefix,
            room,
            &redactions,
            Some((folder, Some(private))),
            end,
            cancel,
        )?;
        Ok::<_, String>((full.fit()?, half.fit().ok()))
    })?;
    let (selection, name, _) = reviewer?;
    let name = one_line(&name);
    let make_prompts = |diff: &str, omitted: &[String]| {
        let mut prompt = String::new();
        if notes == Some("") {
            prompt.push_str(READ_NOTES);
        }
        if history_omitted {
            prompt.push_str("Some earlier messages were too large to include.\n");
        }
        if !omitted.is_empty() {
            prompt.push_str(&format!("{OMITTED}{}\n\n", omitted.join(", ")));
        }
        prompt.push_str(DIFF_HEADER);
        prompt.push_str(diff);
        let mut items = prompts.clone();
        items.push(Item::user(prompt));
        items
    };
    let access = Access {
        accounts: &config.accounts,
        selection: Some(&selection),
        host: Some((client, &chat.id)),
        role: Role::Reviewer,
        gate: None,
        step: "",
    };
    let quiet = Client::for_order(Box::new(std::io::sink()));
    let config = Config {
        cortex: None,
        ..config.clone()
    };
    let second = Second {
        folder,
        read: &[],
        notes: notes.unwrap_or_default(),
        env: &[],
        deadline: end,
        signal: cancel,
        cancel,
        secrets: Some(private),
        in_chat: true,
    };
    let (answer, omitted) = ask_review(full, smaller, cancel, |diff, names| {
        second.ask(
            &config,
            &quiet,
            &access,
            INSTRUCTION,
            make_prompts(diff, names),
        )
    });
    let with_omissions = |mut message: String| {
        if !omitted.is_empty() {
            message.push_str(&format!("\n\n{OMITTED}{}", display_names(&omitted)));
        }
        message
    };
    let answer = answer.map_err(|why| {
        let mut said = format!("Review by {name} — {}", one_line(why.review_message()));
        if !why.said.is_empty() {
            said.push_str(&format!("\n\n{}", why.said));
        }
        with_omissions(said)
    })?;
    if answer.trim().is_empty() {
        return Err(with_omissions(format!("Review by {name}: no answer.")));
    }
    Ok(with_omissions(format!(
        "Review by {name}\n\n{}",
        report(&answer)
    )))
}

fn review_history(chat: &Chat, budget: &mut usize) -> (Vec<Item>, bool) {
    let mut room = *budget / 2;
    let mut prompts = Vec::new();
    let mut omitted = false;
    for (_, item) in chat
        .readable()
        .rev()
        .filter(|(_, item)| matches!(item, Item::User { .. }))
    {
        let cost = compaction::estimate_item(item);
        if cost > room {
            omitted = true;
            break;
        }
        room -= cost;
        *budget -= cost;
        prompts.push(item.clone());
    }
    prompts.reverse();
    (prompts, omitted)
}

fn display_names(names: &[String]) -> String {
    let mut text = names[..names.len().min(DISPLAY_NAMES)].join(", ");
    if names.len() > DISPLAY_NAMES {
        text.push_str(&format!(" and {} more", names.len() - DISPLAY_NAMES));
    }
    text
}

#[derive(Deserialize, Ord, PartialOrd, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Critical,
    High,
    Medium,
    Low,
}

#[derive(Deserialize)]
struct Finding {
    severity: Severity,
    file: String,
    line: usize,
    message: String,
}

/// The findings as lines. Some models write around the list or answer in words: that counts too,
/// because the person paid for it.
fn report(answer: &str) -> String {
    let answer = answer.trim();
    let list = |text: &str| serde_json::from_str::<Vec<Finding>>(text).ok();
    let alone = answer
        .strip_prefix("```json")
        .and_then(|rest| rest.strip_suffix("```"))
        .unwrap_or(answer);
    let inside = || {
        let list = list(answer.get(answer.find('[')?..=answer.rfind(']')?)?)?;
        // An empty pair of brackets between words says nothing.
        (!list.is_empty()).then_some(list)
    };
    let Some(mut findings) = list(alone).or_else(inside) else {
        return answer.into();
    };
    if findings.is_empty() {
        return NO_FINDINGS.into();
    }
    findings.sort_by(|a, b| a.severity.cmp(&b.severity));
    findings
        .iter()
        .map(|finding| {
            let file = finding.file.replace('\r', "\\r").replace('\n', "\\n");
            format!("- {file}:{} — {}", finding.line, one_line(&finding.message))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::OrderSecrets;
    use crate::shell::GIT_LIMIT;
    use std::fs;

    /// What somebody mounted in the starting state of an old chat is not NUVO's.
    #[cfg(target_os = "linux")]
    #[test]
    fn old_starts_with_a_mounted_folder_are_not_emptied() {
        use std::os::unix::fs::PermissionsExt;

        let test = "review::tests::old_starts_with_a_mounted_folder_are_not_emptied";
        crate::small_disk::mounted(test, |disk| {
            let mount = |from: &Path, at: &Path| {
                let mut mount = std::process::Command::new("mount");
                assert!(
                    mount
                        .arg("--bind")
                        .args([from, at])
                        .status()
                        .unwrap()
                        .success()
                );
            };
            let witness = disk.join("witness");
            fs::create_dir_all(witness.join("inner")).unwrap();
            fs::write(witness.join("inner/file"), "invented").unwrap();
            fs::set_permissions(&witness, fs::Permissions::from_mode(0o500)).unwrap();
            let is_whole = |at: &Path| {
                let list = fs::read_to_string("/proc/self/mountinfo").unwrap();
                assert!(list.contains(at.to_str().unwrap()), "{}", at.display());
                assert_eq!(fs::read(witness.join("inner/file")).unwrap(), b"invented");
                assert_eq!(
                    fs::metadata(&witness).unwrap().permissions().mode() & 0o777,
                    0o500
                );
            };
            let chats = disk.join("chats");
            let old = |name: String| {
                let path = chats.join(name);
                fs::create_dir_all(path.join("data")).unwrap();
                path
            };
            let rest = |path: &Path| {
                let long = std::time::SystemTime::now() - DAY * (KEPT_DAYS + 1);
                let times = fs::FileTimes::new().set_modified(long);
                fs::File::open(path).unwrap().set_times(times).unwrap();
            };
            // A leftover, the state of a chat that rests, and one of each that is mounted itself.
            let left = old(format!("{SCRATCH}left"));
            let chat = old(format!("chat.{OBJECTS}"));
            let plain = old(format!("{SCRATCH}plain"));
            let itself = old(format!("{SCRATCH}itself"));
            for path in [&left, &chat] {
                mount(&witness, &path.join("data"));
            }
            for path in [&left, &chat, &plain] {
                rest(path);
            }
            rest(&witness);
            mount(&witness, &itself);
            clean_old_starts(&chats);
            is_whole(&left.join("data"));
            is_whole(&itself);
            assert!(!plain.exists() && !chat.exists());
            // It has another name now, and the look of the next day finds it.
            let list = fs::read_to_string("/proc/self/mountinfo").unwrap();
            let ours = |line: &&str| line.contains("/chats/") && line.contains("/data ");
            assert_eq!(list.lines().filter(ours).count(), 2, "{list}");
        });
    }

    #[test]
    fn review_retries_overflow_once_with_the_smaller_diff() {
        let overflow = || {
            let mut error: model::RequestError = "too long".into();
            error.overflow = true;
            error
        };
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("base"), "base\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("a-small"), "small\n").unwrap();
        fs::write(path.join("b-large"), "large\n".repeat(100)).unwrap();
        let store = Store::open(home.path(), "retry").unwrap();
        let cancel = AtomicBool::new(false);
        let redactions = crate::options::Accounts::for_host().read().redactions();
        let (full, half) = comparison(&store, path, &cancel).read(|git, prefix| {
            let (full, half) = Diff::read_pair(
                git,
                prefix,
                1800,
                &redactions,
                None,
                Instant::now() + GIT_LIMIT,
                &cancel,
            )
            .unwrap();
            (full.fit().unwrap(), half.fit().unwrap())
        });
        let mut calls = 0;
        let (answer, omitted) =
            ask_review(full.clone(), Some(half.clone()), &cancel, |diff, names| {
                calls += 1;
                if calls == 1 {
                    assert!(diff.contains("b-large"));
                    assert!(names.is_empty());
                    Err(overflow())
                } else {
                    assert!(diff.contains("a-small"));
                    assert!(!diff.contains("b-large"));
                    assert_eq!(names, ["b-large"]);
                    Ok("Reviewed".into())
                }
            });
        assert_eq!(answer.unwrap(), "Reviewed");
        assert_eq!(omitted, ["b-large"]);
        assert_eq!(calls, 2);

        let mut calls = 0;
        let (answer, _) = ask_review(full.clone(), Some(half.clone()), &cancel, |_, _| {
            calls += 1;
            Err(overflow())
        });
        assert!(answer.unwrap_err().overflow);
        assert_eq!(calls, 2);

        let mut calls = 0;
        let (answer, _) = ask_review(full, Some(half), &cancel, |_, _| {
            calls += 1;
            Err("other failure".into())
        });
        assert_eq!(answer.unwrap_err().message, "other failure");
        assert_eq!(calls, 1);
    }

    #[test]
    fn review_does_not_send_a_stopped_turn() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        chat.items = vec![
            Item::user("earlier fixture".into()),
            Item::user("stopped fixture".into()),
            Item::Note {
                text: String::new(),
                declined: Some(crate::store::Declined {
                    from: 1,
                    place: String::new(),
                    model: String::new(),
                    notice: None,
                    words: None,
                    details: String::new(),
                }),
            },
            Item::user("later fixture".into()),
        ];
        let (history, _) = review_history(&chat, &mut 10000);
        assert_eq!(
            history,
            vec![
                Item::user("earlier fixture".into()),
                Item::user("later fixture".into())
            ]
        );
    }

    pub(super) fn project() -> tempfile::TempDir {
        let project = tempfile::tempdir().unwrap();
        project_git(project.path(), &["init", "--quiet", "--template="]);
        project
    }

    pub(super) fn commit(project: &Path, message: &str) {
        project_git(project, &["add", "--", "."]);
        project_git(project, &["commit", "--quiet", "-m", message]);
    }

    pub(super) fn comparison(store: &Store, path: &Path, cancel: &AtomicBool) -> Comparison {
        Comparison::new(
            &path.canonicalize().unwrap(),
            store,
            Instant::now() + GIT_LIMIT,
            cancel,
        )
        .unwrap()
    }

    pub(super) fn diff(comparison: Comparison) -> String {
        chunks(comparison, DEFAULT_REVIEW_WINDOW, &AtomicBool::new(false))
            .unwrap()
            .0
    }

    fn chunks(
        comparison: Comparison,
        budget: usize,
        cancel: &AtomicBool,
    ) -> Result<(String, Vec<String>), String> {
        let redactions = crate::options::Accounts::for_host().read().redactions();
        comparison.read(|git, prefix| {
            Diff::read(
                git,
                prefix,
                budget,
                &redactions,
                Instant::now() + GIT_LIMIT,
                cancel,
            )?
            .fit()
        })
    }

    pub(super) fn project_git(project: &Path, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .current_dir(project)
            .args(["-c", "user.name=NUVO", "-c", "user.email=nuvo@example.test"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        output.stdout
    }

    /// Shapes Git reports on their own, which the review must show as they are: a new empty
    /// file, a change of rights only, a binary file, a file without a last line end, and a name
    /// with an umlaut and quotation marks. Each would vanish silently if its patch were skipped.
    #[test]
    fn a_review_shows_the_shapes_git_reports_without_content_lines() {
        use std::os::unix::fs::PermissionsExt;
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("rights"), "Rights only\n").unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        starting_commit(&store, path, true).unwrap();
        fs::write(path.join("empty"), "").unwrap();
        fs::set_permissions(path.join("rights"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(path.join("binary.bin"), [0u8, 159, 146, 150, 0, 1]).unwrap();
        fs::write(path.join("no-end"), "No last line end").unwrap();
        fs::write(path.join("Gr\u{fc}\u{df}e \"quoted\".txt"), "Umlaut file\n").unwrap();

        let patch = diff(comparison(&store, path, &stop));
        for shown in [
            "diff --git a/empty b/empty\nnew file mode 100644",
            "old mode 100644\nnew mode 100755",
            "Binary files /dev/null and b/binary.bin differ",
            "+No last line end\n\\ No newline at end of file",
            "+Umlaut file",
        ] {
            assert!(patch.contains(shown), "{shown:?}\n{patch}");
        }
        assert!(patch.contains("b/Gr"), "{patch}");
    }

    /// A file the chat replaced by a link, and a link it replaced by a file, are each one entry
    /// to Git, of kind T, for which it prints two patches. Both are reviewed like any other
    /// change, in Git's order, and each name is listed once where files are left out.
    #[test]
    fn a_file_that_became_a_link_is_reviewed_like_any_other_change() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("a-file"), "Was a file\n").unwrap();
        std::os::unix::fs::symlink("a-file", path.join("b-link")).unwrap();
        fs::write(path.join("c-other"), "Also changed\n").unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        starting_commit(&store, path, true).unwrap();
        fs::remove_file(path.join("a-file")).unwrap();
        std::os::unix::fs::symlink("c-other", path.join("a-file")).unwrap();
        fs::remove_file(path.join("b-link")).unwrap();
        fs::write(path.join("b-link"), "Now a file\n").unwrap();
        fs::write(path.join("c-other"), "Changed in the chat\n").unwrap();

        let (patch, omitted) = chunks(comparison(&store, path, &stop), 10_000, &stop).unwrap();
        assert!(omitted.is_empty(), "{omitted:?}");
        let mut at = 0;
        for shown in [
            "-Was a file",
            "new file mode 120000",
            "deleted file mode 120000",
            "+Now a file",
            "+Changed in the chat",
        ] {
            let found = patch[at..]
                .find(shown)
                .unwrap_or_else(|| panic!("{shown:?}\n{patch}"));
            at += found + shown.len();
        }
    }

    /// Fusion tells the partner which files it does not see. One whose type changed counts as
    /// seen only with both of its patches.
    #[test]
    fn a_changed_type_that_fits_only_half_does_not_count_as_shown() {
        let project = project();
        let path = project.path();
        fs::write(path.join("a-file"), "Old line\n".repeat(200)).unwrap();
        std::os::unix::fs::symlink("elsewhere", path.join("b-link")).unwrap();
        fs::write(path.join("c-other"), "Plain\n").unwrap();
        commit(path, "Start");
        fs::remove_file(path.join("a-file")).unwrap();
        std::os::unix::fs::symlink("elsewhere", path.join("a-file")).unwrap();
        fs::remove_file(path.join("b-link")).unwrap();
        fs::write(path.join("b-link"), "New line\n".repeat(200)).unwrap();
        fs::write(path.join("c-other"), "Changed\n").unwrap();
        commit(path, "Next");
        let mut git = std::process::Command::new("git");
        git.args([
            "diff",
            "--raw",
            "-z",
            "--patch",
            "--no-renames",
            "HEAD~",
            "HEAD",
        ])
        .current_dir(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
        std::os::unix::process::CommandExt::process_group(&mut git, 0);
        let end = Instant::now() + Duration::from_secs(20);
        let stop = AtomicBool::new(false);
        let (text, shown) = kept_diff(git, (path, None), 1_000, &|text| text, end, &stop).unwrap();
        assert_eq!(shown, ["c-other"], "{text}");
        assert!(text.contains("+Changed"), "{text}");
    }

    /// Git names a private file in the middle of a merge without any patch for it. The change
    /// after it is still shown under its own name.
    #[test]
    fn a_private_file_in_a_merge_conflict_does_not_hide_the_next_change() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join(".env"), "start\n").unwrap();
        fs::write(path.join("a-file"), "Plain\n").unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        starting_commit(&store, path, true).unwrap();
        project_git(path, &["checkout", "-q", "-b", "side"]);
        fs::write(path.join(".env"), "brindlewort\n").unwrap();
        commit(path, "Side");
        project_git(path, &["checkout", "-q", "-"]);
        fs::write(path.join(".env"), "velderleaf\n").unwrap();
        commit(path, "Main");
        let merged = std::process::Command::new("git")
            .args(["-c", "user.name=a", "-c", "user.email=a@b", "merge", "side"])
            .current_dir(path)
            .output()
            .unwrap();
        assert!(!merged.status.success());
        fs::write(path.join("a-file"), "Changed in the chat\n").unwrap();

        let (patch, _) = chunks(comparison(&store, path, &stop), 10_000, &stop).unwrap();
        assert!(patch.contains("+Changed in the chat"), "{patch}");
        for hidden in ["brindlewort", "velderleaf"] {
            assert!(!patch.contains(hidden), "{hidden:?}\n{patch}");
        }
    }

    /// Both patches of a private file that became a link stay out, and what follows it in the
    /// order of Git keeps its own name.
    #[test]
    fn a_private_file_that_became_a_link_stays_out_of_the_review() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join(".env"), "brindlewort\n").unwrap();
        fs::write(path.join("a-file"), "Plain\n").unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        starting_commit(&store, path, true).unwrap();
        fs::remove_file(path.join(".env")).unwrap();
        std::os::unix::fs::symlink("velderleaf", path.join(".env")).unwrap();
        fs::write(path.join("a-file"), "Changed in the chat\n").unwrap();

        let (patch, _) = chunks(comparison(&store, path, &stop), 10_000, &stop).unwrap();
        assert!(patch.contains("+Changed in the chat"), "{patch}");
        for hidden in ["brindlewort", "velderleaf", ".env"] {
            assert!(!patch.contains(hidden), "{hidden:?}\n{patch}");
        }
    }

    /// A file whose type changed and whose old content is too large for the review is named
    /// once as left out, although Git prints two patches for it.
    #[test]
    fn a_changed_type_too_large_for_the_review_is_named_once_as_left_out() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("a-file"), "Old line\n".repeat(200)).unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        starting_commit(&store, path, true).unwrap();
        fs::remove_file(path.join("a-file")).unwrap();
        std::os::unix::fs::symlink("elsewhere", path.join("a-file")).unwrap();

        let (patch, omitted) = chunks(comparison(&store, path, &stop), 500, &stop).unwrap();
        assert_eq!(omitted, ["a-file"]);
        assert!(!patch.contains("Old line"), "{patch}");
        assert!(patch.contains("new file mode 120000"), "{patch}");
    }

    #[test]
    fn a_review_reads_commits_changes_and_new_files_since_the_first_message() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        let folder = path.join("subfolder");
        fs::create_dir(&folder).unwrap();
        fs::write(path.join(".gitignore"), "*.ignored\n").unwrap();
        fs::write(folder.join("tracked"), "Committed version\n").unwrap();
        fs::write(folder.join("dirty"), "Clean at the last commit\n").unwrap();
        fs::write(folder.join("removed"), "Will be removed\n").unwrap();
        fs::write(folder.join(".env"), "Private fixture\n").unwrap();
        commit(path, "Start");
        fs::write(folder.join("dirty"), "Changed before the first message\n").unwrap();
        fs::write(folder.join("early"), "Already uncommitted\n").unwrap();

        let stop = AtomicBool::new(false);
        let store = Store::open(home.path(), "chat").unwrap();
        starting_commit(&store, &folder, true).unwrap();
        fs::write(folder.join("committed"), "Committed during the chat\n").unwrap();
        project_git(path, &["add", "subfolder/committed"]);
        project_git(path, &["commit", "--quiet", "-m", "During the chat"]);
        fs::write(folder.join("tracked"), "Latest version\n").unwrap();
        fs::write(folder.join("new file"), "New untracked file\n").unwrap();
        fs::remove_file(folder.join("removed")).unwrap();
        fs::write(folder.join("sample.ignored"), "Ignored fixture\n").unwrap();
        fs::write(path.join("outside"), "Outside the chat folder\n").unwrap();

        let reopened = Store::open(home.path(), "chat").unwrap();
        let changes = comparison(&reopened, &folder, &stop);
        assert_eq!(changes.heading, "Changes since this chat began.");
        let patch = diff(changes);
        for change in [
            "-Committed version\n+Latest version",
            "+Committed during the chat",
            "+New untracked file",
            "-Will be removed",
        ] {
            assert!(patch.contains(change), "{change}");
        }
        for skipped in [
            "Changed before the first message",
            "Already uncommitted",
            "Ignored fixture",
            "Outside the chat folder",
            "Private fixture",
            ".env",
        ] {
            assert!(!patch.contains(skipped), "{skipped}");
        }
    }

    #[test]
    fn a_review_sends_only_the_later_edit_after_earlier_edits_additions_and_deletions() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        fs::write(path.join("deleted"), "Deleted before the chat\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("tracked"), "At the first message\n").unwrap();
        fs::write(path.join("added"), "Added before the chat\n").unwrap();
        fs::remove_file(path.join("deleted")).unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let start = starting_commit(&store, path, true).unwrap();
        fs::write(path.join("tracked"), "Changed in the chat\n").unwrap();

        let changes = comparison(&store, path, &AtomicBool::new(false));
        let patch = diff(changes);
        assert_eq!(patch.matches("diff --git ").count(), 1, "{patch}");
        assert!(patch.contains("-At the first message\n+Changed in the chat"));
        let (dir, name) = start.split_at(2);
        fs::remove_file(path.join(".git/objects").join(dir).join(name)).unwrap();
        assert_eq!(
            diff(comparison(&store, path, &AtomicBool::new(false))),
            patch
        );
    }

    #[test]
    fn order_review_keeps_the_start_when_no_patch_fits() {
        let project = project();
        let folder = project.path().canonicalize().unwrap();
        fs::write(folder.join(".gitignore"), "*.ignored\n").unwrap();
        fs::write(folder.join("tracked"), "At the commit\n").unwrap();
        commit(&folder, "Start");
        fs::write(folder.join("tracked"), "Earlier edit\n").unwrap();
        let cancel = AtomicBool::new(false);
        let second = Second {
            folder: &folder,
            read: &[],
            notes: "",
            env: &[],
            deadline: Instant::now() + GIT_LIMIT,
            signal: &cancel,
            cancel: &cancel,
            secrets: None,
            in_chat: false,
        };
        let start = OrderStart::capture(&folder, &[], second.deadline, &cancel).unwrap();
        let redactions = Redactions::default();
        assert_eq!(
            start.changes(&second, None, &redactions).unwrap(),
            NO_CHANGES
        );

        fs::write(folder.join("large.txt"), "Large patch line\n".repeat(2000)).unwrap();
        fs::write(folder.join(".env"), "Private fixture\n").unwrap();
        fs::write(folder.join("file.ignored"), "Ignored fixture\n").unwrap();
        let changes = start.changes(&second, None, &redactions).unwrap();
        assert!(changes.contains("Not reviewed, too large: large.txt"));
        for absent in ["Large patch line", "Earlier edit", ".env", "file.ignored"] {
            assert!(!changes.contains(absent), "{absent}");
        }
    }

    #[test]
    fn a_review_keeps_only_changed_files_and_no_private_or_ignored_ones() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join(".gitignore"), "*.ignored\n").unwrap();
        fs::write(path.join(".env"), "Private tracked fixture\n").unwrap();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        fs::write(path.join("unchanged"), "Unchanged\n").unwrap();
        commit(path, "Start");
        fs::write(path.join(".env"), "New private tracked fixture\n").unwrap();
        project_git(path, &["add", ".env"]);
        fs::write(path.join(".env.local"), "Private untracked fixture\n").unwrap();
        fs::write(path.join("sample.ignored"), "Ignored fixture\n").unwrap();
        fs::write(path.join("tracked"), "At the first message\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        starting_commit(&store, path, true).unwrap();

        let kept = store.beside(OBJECTS);
        for (file, expected) in [
            ("tracked", true),
            ("unchanged", false),
            (".env", false),
            (".env.local", false),
            ("sample.ignored", false),
        ] {
            let hash = project_git(path, &["hash-object", "--no-filters", file]);
            let hash = std::str::from_utf8(&hash).unwrap().trim_end();
            assert_eq!(
                kept.join(&hash[..2]).join(&hash[2..]).is_file(),
                expected,
                "{file}"
            );
        }
    }

    #[test]
    fn a_file_that_the_chat_told_git_to_ignore_does_not_count_as_deleted() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        commit(path, "Start");
        fs::create_dir(path.join("logs")).unwrap();
        fs::write(path.join("logs/one log"), "Written before the chat\n").unwrap();
        fs::write(path.join("gone"), "Also before the chat\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        starting_commit(&store, path, true).unwrap();
        fs::write(path.join(".gitignore"), "logs\n").unwrap();
        fs::remove_file(path.join("gone")).unwrap();

        let patch = diff(comparison(&store, path, &AtomicBool::new(false)));
        assert!(patch.contains("+logs"), "{patch}");
        assert!(patch.contains("-Also before the chat"), "{patch}");
        assert!(!patch.contains("Written before the chat"), "{patch}");
    }

    #[test]
    fn a_review_of_unchanged_work_uses_the_last_commit() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the first commit\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("tracked"), "Work from elsewhere\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let start = starting_commit(&store, path, true).unwrap();
        let changes = comparison(&store, path, &AtomicBool::new(false));
        assert_eq!(
            changes.heading,
            format!("Changes since {}, the last commit.", &start[..7])
        );
        assert!(diff(changes).contains("-At the first commit\n+Work from elsewhere"));
    }

    #[test]
    fn the_first_message_removes_starting_states_that_nobody_needs() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        fs::write(project.path().join("tracked"), "At the first message\n").unwrap();
        let days = |path: &Path, days: u64| {
            let at = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            fs::File::open(path).unwrap().set_modified(at).unwrap();
        };
        let state = |chat: &str, written: u64, used: Option<u64>| {
            let kept = Store::open(home.path(), chat).unwrap().beside(OBJECTS);
            fs::create_dir(&kept).unwrap();
            fs::write(kept.join("object"), "Kept fixture\n").unwrap();
            if let Some(used) = used {
                let chat = kept.with_extension("jsonl");
                fs::write(&chat, "{}\n").unwrap();
                days(&chat, used);
            }
            days(&kept, written);
            kept
        };
        let left = |name: &str, written: u64| {
            let path = home.path().join("chats").join(name);
            fs::create_dir(&path).unwrap();
            days(&path, written);
            path
        };
        let open = |chat: &str| Store::open(home.path(), chat).unwrap().hold().unwrap();
        drop(open("rests"));
        let _open = open("open-again");
        let gone = [
            state("rests", 31, Some(31)),
            state("deleted", 31, None),
            left(".review-left", 2),
        ];
        let stay = [
            state("in-use", 31, Some(1)),
            state("open-again", 31, Some(31)),
            state("only-a-model-chosen", 29, None),
            state("new", 29, Some(29)),
            left(".review-now", 0),
        ];
        let folders = || {
            let entries = fs::read_dir(home.path().join("chats")).unwrap().flatten();
            entries.filter(|entry| entry.path().is_dir()).count()
        };
        clean_old_starts(&home.path().join("chats"));
        assert!(gone.iter().all(|path| !path.exists()));
        assert!(stay.iter().all(|path| path.exists()));
        // A state gets another name before it is removed: nothing is left of it either.
        assert_eq!(folders(), stay.len());

        state("rests-too", 31, Some(31));
        let store = Store::open(home.path(), "chat").unwrap();
        starting_commit(&store, project.path(), true).unwrap();
        let end = Instant::now() + Duration::from_secs(20);
        while folders() > stay.len() + 1 {
            assert!(Instant::now() < end, "an unused state is still there");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(stay.iter().all(|path| path.exists()));
        assert!(store.beside(OBJECTS).exists());
    }

    #[test]
    fn a_review_warns_when_the_kept_state_is_gone() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("tracked"), "At the first message\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        let start = starting_commit(&store, path, true).unwrap();
        let kept = store.beside(OBJECTS);
        let hash = project_git(path, &["hash-object", "tracked"]);
        let hash = std::str::from_utf8(&hash).unwrap().trim_end();
        fs::remove_file(kept.join(&hash[..2]).join(&hash[2..])).unwrap();
        fs::write(path.join("tracked"), "Changed in the chat\n").unwrap();

        let check = || {
            let changes = comparison(&store, path, &AtomicBool::new(false));
            assert!(
                changes
                    .heading
                    .ends_with("This review also shows changes from before this chat.")
            );
            assert!(diff(changes).contains("-At the commit\n+Changed in the chat"));
        };
        check();
        fs::remove_dir_all(kept).unwrap();
        check();
        // Older chats recorded only the commit.
        store.remember(NAME, &start).unwrap();
        check();
    }

    #[test]
    fn a_review_works_without_a_remembered_commit() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        let store = Store::open(home.path(), "old-chat").unwrap();
        let stop = AtomicBool::new(false);
        let saved = starting_commit(&store, path, false);
        assert!(saved.is_none());
        fs::write(path.join("tracked"), "First file\n").unwrap();
        let unborn = comparison(&store, path, &stop);
        assert!(
            unborn
                .heading
                .starts_with("This project has no commits yet, so every file counts as new.")
        );
        assert!(diff(unborn).contains("+First file"));
        commit(path, "Start");
        fs::write(path.join("tracked"), "New version\n").unwrap();
        let changes = comparison(&store, path, &stop);
        let head = git::head(path, Instant::now() + GIT_LIMIT, &stop)
            .unwrap()
            .unwrap();
        assert_eq!(
            changes.heading,
            format!(
                "Changes since {}, the last commit.\nThis review also shows changes from before this chat.",
                &head[..7]
            )
        );
        assert!(diff(changes).contains("-First file\n+New version"));
    }

    #[test]
    fn a_failed_head_is_not_remembered_as_an_empty_repository() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the start\n").unwrap();
        commit(path, "Start");
        let config = path.join(".git/config");
        let original = fs::read(&config).unwrap();
        fs::write(&config, "[invalid\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        assert_eq!(starting_commit(&store, path, true), None);
        assert_eq!(store.remembered::<Option<String>>(NAME), None);
        fs::write(config, original).unwrap();
        fs::write(path.join("tracked"), "Changed\n").unwrap();
        let changes = comparison(&store, path, &AtomicBool::new(false));
        assert!(
            changes.heading.ends_with(
                "the last commit.\nThis review also shows changes from before this chat."
            )
        );
        assert!(diff(changes).contains("-At the start\n+Changed"));
    }

    #[test]
    fn a_review_reads_the_first_commit_when_it_was_made_in_the_chat() {
        for format in ["sha1", "sha256"] {
            let (project, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let path = project.path();
            let store = Store::open(home.path(), "chat").unwrap();
            let format = format!("--object-format={format}");
            project_git(path, &["init", "--quiet", "--template=", &format]);
            let start = starting_commit(&store, path, true);
            assert_eq!(start.as_deref(), Some(git::NO_COMMITS));
            assert_eq!(starting_commit(&store, path, false), start);
            fs::write(path.join("tracked"), "First file\n").unwrap();
            for _ in 0..2 {
                let changes = comparison(&store, path, &AtomicBool::new(false));
                assert_eq!(changes.heading, "Changes since this chat began.");
                assert!(diff(changes).contains("+First file"));
                project_git(path, &["add", "--", "."]);
                project_git(path, &["commit", "--quiet", "--allow-empty", "-m", "Start"]);
            }
        }
    }

    /// Every way in which a private file gets an ordinary name while the chat or the order lasts.
    /// Nothing of it reaches the other model, and an ordinary file does.
    #[test]
    fn a_private_file_stays_out_of_a_review_under_any_name() {
        type Way = fn(&Path);
        fn anew(path: &Path, text: &str) {
            fs::write(path.with_extension("new"), text).unwrap();
            fs::rename(path.with_extension("new"), path).unwrap();
        }
        fn renamed(folder: &Path) {
            fs::rename(folder.join(".env"), folder.join("notes")).unwrap();
        }
        fn copied(folder: &Path) {
            fs::copy(folder.join(".env"), folder.join("notes")).unwrap();
        }
        const MORE: &str = "KEY=brindlewort\nMORE=1\n";
        // What happens before the look, and what the person does later on, before the next one.
        let ways: [(&str, Way, Way); 15] = [
            ("renamed", renamed, |_| ()),
            ("copied", copied, |_| ()),
            ("copied, the private one deleted", copied, |p| {
                fs::remove_file(p.join(".env")).unwrap()
            }),
            (
                "moved into a folder",
                |p| {
                    fs::create_dir(p.join("conf")).unwrap();
                    fs::rename(p.join(".env"), p.join("conf/notes")).unwrap();
                },
                |_| (),
            ),
            (
                "moved into a folder with its name",
                |p| {
                    fs::create_dir(p.join("conf")).unwrap();
                    fs::rename(p.join(".env"), p.join("conf/.env")).unwrap();
                },
                |_| (),
            ),
            (
                "a second name",
                |p| fs::hard_link(p.join(".env"), p.join("notes")).unwrap(),
                |_| (),
            ),
            (
                "a link",
                |p| std::os::unix::fs::symlink(".env", p.join("notes")).unwrap(),
                |_| (),
            ),
            ("renamed, then written", renamed, |p| {
                fs::write(p.join("notes"), MORE).unwrap()
            }),
            ("renamed, then saved anew", renamed, |p| {
                anew(&p.join("notes"), "KEY=brindlewort\n")
            }),
            (
                "copied with the line ends of Windows",
                |p| fs::write(p.join("notes"), "KEY=brindlewort\r\n").unwrap(),
                |_| (),
            ),
            ("copied, then written", copied, |p| {
                fs::write(p.join("notes"), MORE).unwrap()
            }),
            (
                "written, then copied",
                |p| fs::write(p.join(".env"), MORE).unwrap(),
                copied,
            ),
            (
                "saved anew, then copied",
                |p| anew(&p.join(".env"), MORE),
                copied,
            ),
            ("copied, then replaced by an ordinary one", copied, |p| {
                fs::remove_file(p.join("notes")).unwrap();
                fs::write(p.join("notes"), "Nothing private.\n").unwrap();
            }),
            ("copied with the times of another file", copied, |p| {
                let old = fs::metadata(p.join("ordinary")).unwrap();
                let times = fs::FileTimes::new().set_modified(old.modified().unwrap());
                let file = fs::File::options().write(true).open(p.join("notes"));
                file.unwrap().set_times(times).unwrap();
            }),
        ];
        // Before the chat Git did not know the file, or it did, or it even had a copy.
        for tracked in ["nothing", ".env", "copy"] {
            for (name, first, then) in ways {
                let case = format!("{name}, Git knew {tracked}");
                let (project, home) = (project(), tempfile::tempdir().unwrap());
                let folder = project.path().canonicalize().unwrap();
                fs::write(folder.join("ordinary"), "Plain\n").unwrap();
                fs::write(folder.join(".env"), "KEY=brindlewort\n").unwrap();
                match tracked {
                    "nothing" => fs::write(folder.join(".gitignore"), ".env\n").unwrap(),
                    "copy" => {
                        fs::copy(folder.join(".env"), folder.join("old")).unwrap();
                    }
                    _ => {}
                }
                commit(&folder, "Start");
                let stop = AtomicBool::new(false);
                let deadline = Instant::now() + GIT_LIMIT;
                let store = Store::open(home.path(), "chat").unwrap();
                let look = |first| {
                    OrderSecrets::of_chat(
                        &store,
                        &folder,
                        first,
                        GIT_LIMIT,
                        &|| false,
                        &Default::default(),
                    )
                    .unwrap()
                };
                look(true);
                starting_commit(&store, &folder, true).unwrap();
                let order =
                    Arc::new(OrderSecrets::scan(&folder, &[], deadline, &|| false).unwrap());
                let start = OrderStart::capture(&folder, &[], deadline, &stop).unwrap();
                first(&folder);
                look(false);
                order.look(None, GIT_LIMIT, &|| false).unwrap();
                then(&folder);
                if tracked == "copy" {
                    // Its old text stands in the change.
                    fs::remove_file(folder.join("old")).unwrap();
                    fs::write(folder.join("old"), "Another text\n").unwrap();
                }
                fs::write(folder.join("ordinary"), "Changed\n").unwrap();
                fs::write(folder.join("new"), "Goes out\n").unwrap();
                let list = look(false);
                let second = |secrets| Second {
                    folder: &folder,
                    read: &[],
                    notes: "",
                    env: &[],
                    deadline,
                    signal: &stop,
                    cancel: &stop,
                    secrets: Some(secrets),
                    in_chat: false,
                };
                order.look(None, GIT_LIMIT, &|| false).unwrap();
                let clean = Redactions::default();
                let in_order = start.changes(&second(&order), None, &clean).unwrap();
                let redactions = Redactions::default();
                let in_chat = Comparison::new(&folder, &store, deadline, &stop)
                    .unwrap()
                    .read(|git, prefix| {
                        let hidden = Some((&*folder, Some(&*list)));
                        Diff::read_pair(git, prefix, 10_000, &redactions, hidden, deadline, &stop)
                            .unwrap()
                            .0
                            .text
                    });
                for (place, text) in [("chat", in_chat), ("order", in_order)] {
                    assert!(!text.contains("brindlewort"), "{case}, {place}: {text}");
                    for goes_out in ["+Changed", "+Goes out"] {
                        assert!(text.contains(goes_out), "{case}, {place}: {text}");
                    }
                    // In an order the place itself stays hidden.
                    if place == "chat" && name.ends_with("ordinary one") {
                        assert!(
                            text.contains("+Nothing private."),
                            "{case}, {place}: {text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_review_reports_a_missing_starting_commit() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        let store = Store::open(home.path(), "chat").unwrap();
        let stop = AtomicBool::new(false);
        fs::write(path.join("tracked"), "From the first commit\n").unwrap();
        commit(path, "Start");
        let start = starting_commit(&store, path, true).unwrap();
        fs::write(path.join("tracked"), "From the last commit\n").unwrap();
        commit(path, "Another commit");
        let head = git::head(path, Instant::now() + GIT_LIMIT, &stop)
            .unwrap()
            .unwrap();
        let (dir, name) = start.split_at(2);
        fs::remove_file(path.join(".git/objects").join(dir).join(name)).unwrap();

        fs::write(path.join("tracked"), "From the working copy\n").unwrap();
        let changes = comparison(&store, path, &stop);
        assert_eq!(
            changes.heading,
            format!(
                "Changes since {}, the last commit.\nGit no longer has the commit from the start of this chat.\nThis review also shows changes from before this chat.",
                &head[..7]
            )
        );
        assert!(diff(changes).contains("-From the last commit\n+From the working copy"));
    }

    #[test]
    fn review_reports_the_most_severe_finding_first() {
        let findings = r#"[
            {"severity":"low","file":"a.rs","line":2,"message":"A small mistake."},
            {"severity":"critical","file":"b  c.rs","line":3,"message":"A serious mistake."}
        ]"#;
        assert_eq!(
            report(findings),
            "- b  c.rs:3 — A serious mistake.\n- a.rs:2 — A small mistake."
        );
        assert_eq!(report("[]"), NO_FINDINGS);
    }

    #[test]
    fn a_review_in_other_words_is_not_lost() {
        let list = r#"[{"severity":"high","file":"a.rs","line":4,"message":"Error."}]"#;
        for answer in [
            format!("```json\n{list}\n```"),
            format!("I found one thing:\n\n```json\n{list}\n```\nThat is all."),
        ] {
            assert_eq!(report(&answer), "- a.rs:4 — Error.");
        }
        for words in [
            "a.rs adds where it should subtract.",
            "`list[]` is never filled.",
        ] {
            assert_eq!(report(words), words);
        }
    }

    /// A closing bracket in front of the opening one is prose, not the edge of a list.
    #[test]
    fn a_bracket_closed_before_it_opens_is_not_a_list() {
        let prose = "] [";
        assert_eq!(
            report(prose),
            prose,
            "report must give these words back unchanged: {prose:?}"
        );
    }

    #[test]
    fn a_fenced_empty_review_says_nothing_needs_repair() {
        assert_eq!(report("```json\n[]\n```"), NO_FINDINGS);
    }

    #[test]
    fn a_hidden_file_stays_hidden_under_every_name_it_had_at_the_start() {
        let project = project();
        let folder = project.path().canonicalize().unwrap();
        fs::write(folder.join("tracked"), "At the commit\n").unwrap();
        commit(&folder, "Start");
        fs::write(folder.join(".env"), "TOKEN=kettle-1\n").unwrap();
        fs::hard_link(folder.join(".env"), folder.join("removed.txt")).unwrap();
        fs::hard_link(folder.join(".env"), folder.join("replaced.txt")).unwrap();
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + GIT_LIMIT;
        let secrets =
            std::sync::Arc::new(OrderSecrets::scan(&folder, &[], deadline, &|| false).unwrap());
        let second = Second {
            folder: &folder,
            read: &[],
            notes: "",
            env: &[],
            deadline,
            signal: &cancel,
            cancel: &cancel,
            secrets: Some(&secrets),
            in_chat: false,
        };
        let start = OrderStart::capture(&folder, &[], deadline, &cancel).unwrap();
        fs::remove_file(folder.join("removed.txt")).unwrap();
        fs::write(folder.join("new"), "TOKEN=kettle-2\n").unwrap();
        fs::rename(folder.join("new"), folder.join("replaced.txt")).unwrap();
        fs::write(folder.join("tracked"), "Changed\n").unwrap();
        let changes = start
            .changes(&second, None, &Redactions::default())
            .unwrap();
        assert!(changes.contains("+Changed"));
        assert!(!changes.contains("kettle"), "{changes}");
    }

    #[test]
    fn a_change_shows_no_password_of_an_address() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("compose.yaml"), "url: none\n").unwrap();
        commit(path, "Start");
        let store = Store::open(home.path(), "address").unwrap();
        starting_commit(&store, path, true).unwrap();
        fs::write(
            path.join("compose.yaml"),
            "url: postgres://shop:kettle-42@db.example/shop\n",
        )
        .unwrap();
        let patch = diff(comparison(&store, path, &AtomicBool::new(false)));
        assert!(patch.contains("+url: postgres://shop:[password removed]@db.example/shop"));
        assert!(!patch.contains("kettle-42"));
    }

    #[test]
    fn a_review_names_what_it_did_not_read() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("old name"), "A renamed file.\n").unwrap();
        commit(path, "Start");
        fs::rename(path.join("old name"), path.join("a renamed")).unwrap();
        fs::write(path.join("b large.txt"), "x".repeat(3 * 1024 * 1024)).unwrap();
        fs::write(path.join("c small.txt"), "First line.\nLast line.\n").unwrap();
        let store = Store::open(home.path(), "patches").unwrap();
        let cancel = AtomicBool::new(false);
        let review = |budget| chunks(comparison(&store, path, &cancel), budget, &cancel);
        let (diff, omitted) = review(1024).unwrap();
        assert_eq!(omitted, ["b large.txt"]);
        assert!(diff.contains("rename from old name\nrename to a renamed\n"));
        assert!(diff.contains("+First line.\n+Last line.\n"));
        assert!(!diff.contains("b large.txt"));
        assert_eq!(review(0).unwrap_err(), NOTHING_FITS);
        let names: Vec<_> = (1..=17).map(|n| format!("{n}.rs")).collect();
        assert_eq!(
            display_names(&names),
            "1.rs, 2.rs, 3.rs, 4.rs, 5.rs, 6.rs, 7.rs, 8.rs, 9.rs, 10.rs and 7 more"
        );
    }

    /// What was changed before the chat is kept only up to 2,000 files and 64 MiB. Past that the
    /// review goes from the commit, and says so.
    #[test]
    fn a_start_with_too_many_files_or_too_many_bytes_falls_back_to_the_commit() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("tracked"), "Before the chat\n").unwrap();
        let stop = AtomicBool::new(false);
        let head = git::head(path, Instant::now() + GIT_LIMIT, &stop)
            .unwrap()
            .unwrap();
        let check = |chat: &str| {
            let store = Store::open(home.path(), chat).unwrap();
            assert_eq!(
                starting_commit(&store, path, true).as_deref(),
                Some(head.as_str())
            );
            assert!(matches!(
                store.remembered::<Option<Start>>(NAME),
                Some(Some(Start::Commit(_)))
            ));
            let changes = comparison(&store, path, &stop);
            assert_eq!(
                changes.heading,
                format!(
                    "Changes since {}, the commit when this chat began.\n\
                     This review also shows changes from before this chat.",
                    &head[..7]
                )
            );
            assert!(diff(changes).contains("-At the commit\n+Before the chat"));
            let files: Vec<_> = fs::read_dir(home.path().join("chats"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert!(files.contains(&format!("{chat}.review.json")), "{files:?}");
            assert!(
                !files.iter().any(|name| name.ends_with(OBJECTS)),
                "{files:?}"
            );
        };
        for n in 0..=2_000 {
            fs::write(path.join(format!("z{n:04}")), "Untracked\n").unwrap();
        }
        check("files");
        for n in 0..=2_000 {
            fs::remove_file(path.join(format!("z{n:04}"))).unwrap();
        }
        // A sparse file of that size takes no disk.
        fs::File::create(path.join("z-large"))
            .unwrap()
            .set_len(64 * 1024 * 1024 + 1)
            .unwrap();
        check("bytes");
    }

    #[test]
    fn a_review_of_a_project_without_commits_says_so_once_the_kept_state_is_gone() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "From before the chat\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        starting_commit(&store, path, true).unwrap();
        fs::remove_dir_all(store.beside(OBJECTS)).unwrap();

        let changes = comparison(&store, path, &AtomicBool::new(false));
        assert_eq!(
            changes.heading,
            "This project had no commits when this chat began, so every file counts as new.\n\
             This review also shows changes from before this chat."
        );
        assert!(diff(changes).contains("+From before the chat"));
    }

    /// A kept state whose record could not be written belongs to no chat and is removed at once.
    #[test]
    fn a_kept_state_is_removed_when_its_chat_record_cannot_be_written() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "At the commit\n").unwrap();
        commit(path, "Start");
        fs::write(path.join("tracked"), "Before the chat\n").unwrap();
        let store = Store::open(home.path(), "chat").unwrap();
        // A directory where the new record goes keeps it from being written.
        fs::create_dir(home.path().join("chats").join("chat.review.new")).unwrap();

        starting_commit(&store, path, true).unwrap();
        assert!(store.remembered::<Option<Start>>(NAME).is_none());
        assert!(!store.beside(OBJECTS).exists());
    }

    /// A file dated tomorrow has not rested, whatever the clock did since.
    #[test]
    fn a_clock_that_went_back_does_not_make_a_state_look_unused() {
        use std::time::SystemTime;

        let home = tempfile::tempdir().unwrap();
        let day = Duration::from_secs(24 * 60 * 60);
        let dated = |path: &Path, at: SystemTime| {
            fs::File::open(path).unwrap().set_modified(at).unwrap();
        };
        let state = |chat: &str, kept: SystemTime, used: Option<SystemTime>| {
            let path = Store::open(home.path(), chat).unwrap().beside(OBJECTS);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("object"), "Kept fixture\n").unwrap();
            if let Some(at) = used {
                let chat = path.with_extension("jsonl");
                fs::write(&chat, "{}\n").unwrap();
                dated(&chat, at);
            }
            dated(&path, kept);
            path
        };
        let (long_ago, ahead) = (SystemTime::now() - 31 * day, SystemTime::now() + day);
        let written_ahead = state("written-ahead", ahead, Some(long_ago));
        let used_ahead = state("used-ahead", long_ago, Some(ahead));
        let rested = state("rested", long_ago, Some(long_ago));

        clean_old_starts(&home.path().join("chats"));
        assert!(written_ahead.exists());
        assert!(used_ahead.exists());
        assert!(!rested.exists());
    }
}
