// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What no other model may get, under whatever name. A private file is known again by its number
//! on the disk and by its content, so a new name or a copy does not make it an ordinary one.

use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    digest, hmac,
    rand::{SecureRandom, SystemRandom},
};
use rustix::{
    fs::{AtFlags, FileType, OFlags, Stat, statat},
    io::Errno,
};
use serde::{Deserialize, Serialize};

use super::{
    Identity, Known, OrderSecrets, SCAN_ENTRIES, SCAN_TIME, closed, identity, missing,
    path_metadata, scan_error, stat_identity,
};
use crate::{
    client::lock,
    files,
    sandbox::{Sandbox, directory_entries, hides_folder, system},
    store::Store,
};

/// How the chat's store calls it.
const NAME: &str = "private";
/// Finding private files can make others private, for example behind a link.
const WALKS: usize = 4;
/// A shorter file has a content that many have, such as `{}`, `true` or `test`.
const LEAST: u64 = 9;
const UNKNOWN_START: &str = "NUVO does not know which private files this project had when this chat began, so it shows the project to no other model here. Start a new chat for that.";

/// Nothing in it can be read: fingerprints made with a key of this chat or order, and numbers.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Memory {
    key: String,
    marks: Vec<Mark>,
    /// No look has ended yet.
    new: bool,
    /// A private link led to something whose content NUVO cannot remember as a whole. From then on
    /// any file can be a copy of it.
    unknown: bool,
    /// The last look ended, but it could not be saved.
    #[serde(skip)]
    unsaved: bool,
}

/// One private file, folder or link, as it was at some look.
#[derive(Clone, Deserialize, Serialize)]
struct Mark {
    number: Identity,
    born: Option<Duration>,
    /// As it was when its content was read. None: read it again.
    state: Option<files::State>,
    contents: Vec<Print>,
    /// A private link led to it, out of the project.
    outside: Option<Outside>,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
enum Outside {
    PrivateName,
    PlainName,
}

/// The fingerprints of the names that Git gives to a content, in both of its formats.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct Print {
    length: u64,
    /// So long is a copy at most when some or all of its lines end as in Windows.
    most: u64,
    sha1: String,
    sha256: String,
}

impl Memory {
    pub(super) fn new() -> Result<Self, String> {
        let mut key = [0; 32];
        SystemRandom::new()
            .fill(&mut key)
            .map_err(|_| "NUVO got no random numbers from this computer.")?;
        Ok(Self {
            key: STANDARD.encode(key),
            marks: Vec::new(),
            new: true,
            unknown: false,
            unsaved: false,
        })
    }

    fn key(&self) -> hmac::Key {
        hmac::Key::new(
            hmac::HMAC_SHA256,
            &STANDARD.decode(&self.key).unwrap_or_default(),
        )
    }

    fn contents(&self) -> impl Iterator<Item = &Print> {
        self.marks.iter().flat_map(|mark| &mark.contents)
    }
}

/// What NUVO saw in a chat and could not save, for example on a full disk. It counts until NUVO ends
/// or a look is saved: then the beginning of the chat is known without a guess.
#[derive(Default)]
pub(crate) struct Unsaved(Mutex<Option<Memory>>);

fn born(info: &Metadata) -> Option<Duration> {
    let born = info.created().ok()?;
    born.duration_since(SystemTime::UNIX_EPOCH).ok()
}

/// Where the time of birth is not known, it counts as the same.
fn same_birth(before: Option<Duration>, now: Option<Duration>) -> bool {
    before.zip(now).is_none_or(|(before, now)| before == now)
}

/// The files out of the project to which private links lead.
#[derive(Default)]
pub(super) struct Elsewhere {
    places: Vec<(Identity, Option<Duration>)>,
    plain: bool,
}

impl Elsewhere {
    fn new(memory: &Memory) -> Self {
        let marks = memory.marks.iter().filter(|mark| mark.outside.is_some());
        Self {
            places: marks.clone().map(|mark| (mark.number, mark.born)).collect(),
            plain: marks
                .clone()
                .any(|mark| mark.outside == Some(Outside::PlainName)),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.places.is_empty()
    }

    fn holds(&self, info: &Metadata) -> bool {
        let place = identity(info);
        self.places
            .iter()
            .any(|&(known, before)| known == place && same_birth(before, born(info)))
    }

    pub(super) fn covers(&self, info: Option<&Metadata>) -> bool {
        info.is_some_and(|info| self.holds(info))
    }
}

/// Whether nobody can read this file or folder here, or it has just gone.
fn passes(error: &io::Error) -> bool {
    closed(error) || missing(error)
}

/// What lies in each folder of the project.
type Listing = HashMap<PathBuf, Vec<(OsString, Stat)>>;
/// The kernel answers for many folders at once; more threads than this do not make it faster.
const READERS: usize = 16;

/// Every folder and entry, without following a link. Git's own data is left out: it does not go
/// out as files, and nobody finds a content in it.
fn listing(folder: &Path, stop: &dyn Fn() -> bool) -> io::Result<Listing> {
    let readers = std::thread::available_parallelism().map_or(1, |n| n.get().min(READERS));
    let mut all = Listing::new();
    let mut level = vec![folder.to_owned()];
    let mut left = SCAN_ENTRIES;
    // One depth of the tree after the other, so the time limit is asked in between.
    while !level.is_empty() {
        if stop() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let next = AtomicUsize::new(0);
        // Only this thread may ask `stop`; the others hear the answer from it.
        let ended = AtomicBool::new(false);
        let read = |stop: &dyn Fn() -> bool| -> io::Result<Vec<_>> {
            let mut done = Vec::new();
            while let Some(place) = level.get(next.fetch_add(1, Ordering::Relaxed)) {
                if let Some(entries) = entries_of(place, stop)? {
                    done.push((place.clone(), entries));
                }
            }
            Ok(done)
        };
        let found = std::thread::scope(|scope| {
            let others: Vec<_> = (1..readers.min(level.len()))
                .map(|_| scope.spawn(|| read(&|| ended.load(Ordering::Relaxed))))
                .collect();
            let asked = || {
                let over = stop();
                ended.fetch_or(over, Ordering::Relaxed);
                over
            };
            let found = read(&asked);
            while others.iter().any(|other| !other.is_finished()) {
                asked();
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut found = found?;
            for other in others {
                let more = other
                    .join()
                    .map_err(|_| io::Error::other("a reader of the project ended early"))?;
                found.extend(more?);
            }
            io::Result::Ok(found)
        })?;
        let mut below = Vec::new();
        for (place, entries) in found {
            left = left
                .checked_sub(entries.len())
                .ok_or_else(|| io::Error::other("the project has too many entries"))?;
            below.extend(
                entries
                    .iter()
                    .filter(|(_, info)| FileType::from_raw_mode(info.st_mode).is_dir())
                    .map(|(name, _)| place.join(name)),
            );
            all.insert(place, entries);
        }
        level = below;
    }
    Ok(all)
}

/// `None`: the folder is gone or may not be entered.
fn entries_of(place: &Path, stop: &dyn Fn() -> bool) -> io::Result<Option<Vec<(OsString, Stat)>>> {
    let (fd, entries) = match directory_entries(place) {
        Ok(opened) => opened,
        Err(error) if passes(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut found = Vec::new();
    for entry in entries {
        if stop() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if matches!(name.as_bytes(), b"." | b"..") || name.eq_ignore_ascii_case(".git") {
            continue;
        }
        match statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(info) => found.push((name.to_owned(), info)),
            Err(error) if passes(&error.into()) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(found))
}

/// One content on its way into both digests.
struct Digests([digest::Context; 2], u64);

impl Digests {
    fn new(length: u64) -> Self {
        let kinds = [&digest::SHA1_FOR_LEGACY_USE_ONLY, &digest::SHA256];
        let head = format!("blob {length}\0");
        let digests = kinds.map(|kind| {
            let mut digest = digest::Context::new(kind);
            digest.update(head.as_bytes());
            digest
        });
        Self(digests, length)
    }

    fn update(&mut self, bytes: &[u8]) {
        self.0.iter_mut().for_each(|digest| digest.update(bytes));
    }

    fn end(self, key: &hmac::Key) -> Print {
        let [sha1, sha256] = self.0.map(|digest| print(key, digest.finish().as_ref()));
        Print {
            length: self.1,
            most: self.1,
            sha1,
            sha256,
        }
    }
}

fn print(key: &hmac::Key, bytes: &[u8]) -> String {
    STANDARD.encode(hmac::sign(key, bytes))
}

fn open(path: &Path) -> io::Result<File> {
    files::open_real(path, OFlags::RDONLY | OFlags::NONBLOCK)
}

fn pieces(
    path: &Path,
    stop: &dyn Fn() -> bool,
    mut take: impl FnMut(&[u8]),
) -> io::Result<files::State> {
    let mut file = open(path)?;
    let before = file.metadata()?;
    let mut piece = vec![0; 128 * 1024];
    loop {
        if stop() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match file.read(&mut piece)? {
            0 => break,
            read => take(&piece[..read]),
        }
    }
    let state = files::state(&file.metadata()?);
    if !before.is_file() || state != files::state(&before) {
        return Err(io::Error::other("a file changed during the check"));
    }
    Ok(state)
}

/// The content as it is, then with the line ends of Unix, as Git keeps it, and with those of
/// Windows. Nothing for a file that is blank or very short: that says nothing about where it
/// comes from.
fn prints(
    path: &Path,
    length: u64,
    key: &hmac::Key,
    stop: &dyn Fn() -> bool,
) -> io::Result<(files::State, Vec<Print>)> {
    let (mut whole, mut blank, mut last) = (Digests::new(length), true, 0);
    let (mut lines, mut pairs) = (0, 0);
    let state = pieces(path, stop, |piece| {
        whole.update(piece);
        blank &= piece.iter().all(u8::is_ascii_whitespace);
        for &byte in piece {
            lines += u64::from(byte == b'\n');
            pairs += u64::from(last == b'\r' && byte == b'\n');
            last = byte;
        }
    })?;
    if state.2 != length {
        return Err(io::Error::other("a file changed during the check"));
    }
    if blank || length < LEAST {
        return Ok((state, Vec::new()));
    }
    let mut found = vec![whole.end(key)];
    if lines > 0 {
        let unix = length - pairs;
        let (mut unix, mut windows) = (Digests::new(unix), Digests::new(unix + lines));
        let mut held = false;
        let again = pieces(path, stop, |piece| {
            let mut plain = Vec::with_capacity(piece.len() + 1);
            let mut wide = Vec::with_capacity(piece.len() + 1);
            for &byte in piece {
                if held && byte != b'\n' {
                    plain.push(b'\r');
                    wide.push(b'\r');
                }
                held = byte == b'\r';
                if byte == b'\n' {
                    wide.push(b'\r');
                }
                if !held {
                    plain.push(byte);
                    wide.push(byte);
                }
            }
            unix.update(&plain);
            windows.update(&wide);
        })?;
        if again != state {
            return Err(io::Error::other("a file changed during the check"));
        }
        if held {
            unix.update(b"\r");
            windows.update(b"\r");
        }
        let (mut unix, windows) = (unix.end(key), windows.end(key));
        unix.most = windows.length;
        found.retain(|whole| whole.sha256 != unix.sha256 && whole.sha256 != windows.sha256);
        found.extend([unix, windows]);
    }
    Ok((state, found))
}

/// Such a file says by its name that its values are no secrets.
fn example(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let name = name.to_ascii_lowercase();
    ["example", "sample", "template"]
        .iter()
        .any(|word| name.contains(word))
}

/// How long a copy can be: from the first to the second number, in order and apart.
#[derive(Default)]
struct Lengths(Vec<(u64, u64)>);

impl Lengths {
    fn new<'a>(prints: impl Iterator<Item = &'a Print>) -> Self {
        let mut all: Vec<_> = prints.map(|print| (print.length, print.most)).collect();
        all.sort_unstable();
        let mut apart = Vec::<(u64, u64)>::new();
        for (from, to) in all {
            match apart.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => apart.push((from, to)),
            }
        }
        Self(apart)
    }

    fn hold(&self, from: u64, to: u64) -> bool {
        let next = self.0.partition_point(|span| span.0 <= from);
        next > 0 && to <= self.0[next - 1].1
    }
}

/// One look at the whole project.
struct Look<'a> {
    list: &'a OrderSecrets,
    known: &'a mut Known,
    memory: &'a mut Memory,
    key: hmac::Key,
    stop: &'a dyn Fn() -> bool,
    /// Where each number stands in the memory.
    numbers: HashMap<Identity, Vec<usize>>,
    lengths: Lengths,
    /// Ordinary files that are as long as a copy of a private one can be.
    alike: Vec<(PathBuf, u64)>,
    again: bool,
}

impl Look<'_> {
    fn run(mut self) -> io::Result<()> {
        // Read once: the later walks ask the same folders about what the first one learned.
        let listing = listing(&self.list.folder, self.stop)?;
        for walk in 0.. {
            self.again = false;
            self.alike.clear();
            self.lengths = Lengths::new(self.memory.contents());
            self.known.elsewhere = Elsewhere::new(self.memory);
            self.walk(&listing)?;
            for link in self.known.links.clone() {
                self.link(&link)?;
            }
            if !self.again {
                break;
            }
            if walk == WALKS {
                return Err(io::Error::other("its files keep changing"));
            }
        }
        let alike = std::mem::take(&mut self.alike);
        if std::mem::take(&mut self.memory.new) {
            // Whoever starts with a copy of the example has no secret in it yet.
            for (path, length) in alike.iter().filter(|(path, _)| example(path)) {
                let prints = self.contents(path, *length)?;
                for mark in &mut self.memory.marks {
                    mark.contents.retain(|known| !prints.contains(known));
                }
            }
        }
        for (path, length) in alike {
            let prints = self.contents(&path, length)?;
            let known = |print: &Print| {
                let mut contents = self.memory.contents();
                contents.any(|known| known.sha256 == print.sha256)
            };
            if prints.iter().any(known)
                && let Some(info) = path_metadata(&path)?.filter(Metadata::is_file)
            {
                self.private(&path, &info)?;
            }
        }
        self.known.elsewhere = Elsewhere::new(self.memory);
        Ok(())
    }

    fn contents(&self, path: &Path, length: u64) -> io::Result<Vec<Print>> {
        match prints(path, length, &self.key, self.stop) {
            Ok((_, prints)) => Ok(prints),
            Err(error) if passes(&error) => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn walk(&mut self, listing: &Listing) -> io::Result<()> {
        let folder = self.list.folder.clone();
        let mut open = vec![(folder, false)];
        while let Some((place, covered)) = open.pop() {
            let Some(entries) = listing.get(&place) else {
                continue;
            };
            for (name, info) in entries {
                if (self.stop)() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let path = place.join(name);
                let number = stat_identity(info);
                match FileType::from_raw_mode(info.st_mode) {
                    FileType::Directory => {
                        let private = covered
                            || self.list.by_name
                                && Sandbox::copy_hides(&path)
                                && hides_folder(&path)
                            || self.known_as(number, &path)?;
                        if private
                            && !covered
                            && !self.known.own.contains_key(&path)
                            && let Some(info) = path_metadata(&path)?.filter(Metadata::is_dir)
                        {
                            let names = self.known.files.get(&number);
                            if !names.is_some_and(|names| names.paths.contains(&path)) {
                                self.known.hide(path.clone(), number, true);
                            }
                            self.mark(&info);
                        }
                        open.push((path, private));
                    }
                    FileType::RegularFile => {
                        let private = covered
                            || self.known.hidden.contains(&path)
                            || self.list.by_name && Sandbox::copy_hides(&path)
                            || self.known_as(number, &path)?;
                        if self.known.own.contains_key(&path) {
                        } else if private {
                            if let Some(info) = path_metadata(&path)?.filter(Metadata::is_file) {
                                self.private(&path, &info)?;
                            }
                        } else if self.lengths.hold(info.st_size as u64, info.st_size as u64) {
                            self.alike.push((path, info.st_size as u64));
                        }
                    }
                    FileType::Symlink if self.list.by_name => {
                        let private = covered
                            || Sandbox::copy_hides(&path)
                            || self.known_as(number, &path)?
                            || self.leads_elsewhere(&path);
                        if private
                            && let Some(info) = path_metadata(&path)?.filter(Metadata::is_symlink)
                        {
                            self.mark(&info);
                            self.again |= !self.known.links.contains(&path);
                            self.list.cover(self.known, path, &info);
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// The same file as before, although its name says nothing now. A file that was made later on
    /// the same place of the disk has another time of birth.
    fn known_as(&mut self, number: Identity, path: &Path) -> io::Result<bool> {
        let listed = self.known.files.contains_key(&number);
        let Some(marks) = self.numbers.get(&number) else {
            return Ok(listed);
        };
        let now = path_metadata(path)?.as_ref().and_then(born);
        let same = marks
            .iter()
            .any(|&at| same_birth(self.memory.marks[at].born, now));
        if !same && let Some(names) = self.known.files.remove(&number) {
            // Only the places of the old file stay private. No file has this number.
            let gone = (u64::MAX, self.known.files.len() as u64);
            let places = self.known.files.entry(gone).or_default();
            places.links = names.links.or(places.links);
            places.paths.extend(names.paths);
        }
        Ok(same)
    }

    fn mark(&mut self, info: &Metadata) -> usize {
        let (number, born) = (identity(info), born(info));
        let marks = self.numbers.entry(number).or_default();
        let there = marks
            .iter()
            .find(|&&at| self.memory.marks[at].born == born)
            .copied();
        there.unwrap_or_else(|| {
            marks.push(self.memory.marks.len());
            self.memory.marks.push(Mark {
                number,
                born,
                state: None,
                contents: Vec::new(),
                outside: None,
            });
            self.memory.marks.len() - 1
        })
    }

    fn private(&mut self, path: &Path, info: &Metadata) -> io::Result<()> {
        let id = identity(info);
        let allowed = self.list.allows(path);
        let names = self.known.files.entry(id).or_default();
        names.links = Some(info.nlink());
        names.paths.insert(path.to_owned());
        if allowed {
            // The person gave its content to this order.
            return Ok(());
        }
        self.known.add(path.to_owned());
        self.remember(path, info)
    }

    /// The content of a private file stays private for as long as the memory lasts.
    fn remember(&mut self, path: &Path, info: &Metadata) -> io::Result<()> {
        let at = self.mark(info);
        if self.memory.marks[at].state == Some(files::state(info)) {
            return Ok(());
        }
        let (state, prints) = match prints(path, info.len(), &self.key, self.stop) {
            Ok(found) => found,
            // What nobody can read here cannot go out either.
            Err(error) if passes(&error) => return Ok(()),
            Err(error) => return Err(error),
        };
        self.memory.marks[at].state = Some(state);
        for print in prints {
            self.again |= !self.lengths.hold(print.length, print.most);
            let contents = &mut self.memory.marks[at].contents;
            if !contents.contains(&print) {
                contents.push(print);
            }
        }
        Ok(())
    }

    /// Whether this link leads to a place that a private link led to.
    fn leads_elsewhere(&self, link: &Path) -> bool {
        let places = &self.known.elsewhere;
        !places.is_empty() && link.metadata().is_ok_and(|info| places.holds(&info))
    }

    /// A private link can lead out of the project. The file there and every copy is as private.
    fn link(&mut self, link: &Path) -> io::Result<()> {
        let info = match system::real(link).and_then(|target| {
            let info = target.symlink_metadata()?;
            Ok((target, info))
        }) {
            Ok((target, _)) if self.list.allows(&target) => return Ok(()),
            Ok((target, info)) => Some((target, info)),
            Err(error)
                if missing(&error) || error.raw_os_error() == Some(Errno::LOOP.raw_os_error()) =>
            {
                return Ok(());
            }
            Err(error) if closed(&error) => None,
            Err(error) => return Err(error),
        };
        let mut remembered = false;
        if let Some((target, info)) = info {
            let inside = target.starts_with(&self.list.folder);
            if info.is_file() {
                self.remember(&target, &info)?;
                let at = self.mark(&info);
                let mark = &mut self.memory.marks[at];
                remembered = mark.state.is_some();
                if self.list.by_name && !inside {
                    if !Sandbox::copy_hides(&target) {
                        mark.outside = Some(Outside::PlainName);
                    }
                    mark.outside.get_or_insert(Outside::PrivateName);
                }
            }
            // The walk sees what is in the project. Nothing is in `/dev/null`.
            remembered |= inside || info.file_type().is_char_device();
        }
        if !remembered {
            self.memory.unknown = true;
            self.known.unknown = Some(link.to_owned());
        }
        Ok(())
    }
}

impl OrderSecrets {
    /// The list for the other models where the first one works without a closed box.
    fn for_others(folder: &Path, memory: Memory) -> Result<Self, String> {
        let folder = system::real(folder).map_err(|error| failed(&error.to_string()))?;
        Ok(Self {
            folder,
            private_dirs: Default::default(),
            known: Default::default(),
            allowed: Vec::new(),
            command_names: Vec::new(),
            // It lasts as long as the message or the order, and each look has a limit of its own.
            deadline: Instant::now() + Duration::from_secs(24 * 60 * 60),
            memory: memory.into(),
            by_name: true,
            failed: AtomicBool::new(false),
        })
    }

    /// The private files of this project and their copies, and where private links lead. Also
    /// gives back why the list may not be whole.
    pub(crate) fn private_paths(folder: &Path, most: Duration) -> (Vec<PathBuf>, Option<String>) {
        let looked = Memory::new()
            .and_then(|memory| Self::for_others(folder, memory))
            .map(|list| {
                let looked = list.look_now(None, most, &|| false);
                let known = lock(&list.known);
                let paths = known.hidden.iter().chain(&known.links).cloned().collect();
                (paths, looked.err().map(|error| failed(&scan_error(error))))
            });
        looked.unwrap_or_else(|why| (Vec::new(), Some(why)))
    }

    /// Without a chat that remembers: what is private now, and every copy of it.
    pub(crate) fn of_now(folder: &Path, stop: &dyn Fn() -> bool) -> Result<Arc<Self>, String> {
        let list = Self::for_others(folder, Memory::new()?)?;
        list.look(None, SCAN_TIME, stop)?;
        Ok(Arc::new(list))
    }

    /// For the other models of a chat. `first`: nothing was said yet, so nothing can have got
    /// another name since the chat began.
    pub(crate) fn of_chat(
        store: &Store,
        folder: &Path,
        first: bool,
        most: Duration,
        stop: &dyn Fn() -> bool,
        unsaved: &Unsaved,
    ) -> Result<Arc<Self>, String> {
        let mut unsaved = lock(&unsaved.0);
        let mut memory = match unsaved.clone().or_else(|| store.remembered(NAME)) {
            Some(memory) => memory,
            None if first => Memory::new()?,
            None => return Err(UNKNOWN_START.into()),
        };
        memory.unsaved = false;
        let list = Self::for_others(folder, memory)?;
        let looked = list.look(Some(store), most, stop);
        let memory = lock(&list.memory).clone();
        if memory.unsaved {
            *unsaved = Some(memory);
        } else if looked.is_ok() {
            *unsaved = None;
        } else if let Some(before) = &mut *unsaved {
            // As in a look that breaks off.
            before.unknown |= memory.unknown;
        }
        looked?;
        Ok(Arc::new(list))
    }

    /// Look at the whole project before another model gets anything of it. When that fails, the
    /// list hides everything until a look succeeds.
    pub(crate) fn look(
        &self,
        store: Option<&Store>,
        most: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), String> {
        if let Err(error) = self.look_now(store, most, stop) {
            // A look that breaks off is not saved, but what it could not remember stays unknown.
            if lock(&self.memory).unknown
                && let Some(store) = store
                && let Some(mut before) = store.remembered::<Memory>(NAME)
            {
                before.unknown = true;
                store
                    .remember(NAME, &before)
                    .map_err(|why| failed(&why.to_string()))?;
            }
            return Err(failed(&scan_error(error)));
        }
        self.knows_all().inspect_err(|_| {
            // The first model of an order works with the same list, and goes on.
            self.failed.store(self.by_name, Ordering::Relaxed);
        })
    }

    /// Whether every copy of a private file would be known. If not, no other model gets anything
    /// of the project.
    pub(crate) fn knows_all(&self) -> Result<(), String> {
        if !lock(&self.memory).unknown {
            return Ok(());
        }
        let link = lock(&self.known)
            .unknown
            .as_ref()
            .map_or_else(|| "a private link".into(), |link| self.name_in_line(link));
        Err(format!(
            "NUVO shows this project to no other model because {link} leads to a folder outside the project or to something that NUVO cannot read, so NUVO would not know a copy of what is there. Take the link out of the project and start again with a new chat or order."
        ))
    }

    pub(super) fn look_now(
        &self,
        store: Option<&Store>,
        most: Duration,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let end = Instant::now() + most.min(SCAN_TIME);
        let stop = || stop() || Instant::now() >= end;
        self.failed.store(true, Ordering::Relaxed);
        let mut known = lock(&self.known);
        let mut memory = lock(&self.memory);
        let mut numbers = HashMap::<_, Vec<_>>::new();
        for (at, mark) in memory.marks.iter().enumerate() {
            numbers.entry(mark.number).or_default().push(at);
        }
        Look {
            list: self,
            known: &mut known,
            key: memory.key(),
            memory: &mut memory,
            stop: &stop,
            numbers,
            lengths: Lengths::default(),
            alike: Vec::new(),
            again: false,
        }
        .run()?;
        if let Some(store) = store {
            let saved = store.remember(NAME, &*memory);
            memory.unsaved = saved.is_err();
            saved.map_err(io::Error::other)?;
        }
        self.failed.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// Whether Git's object with this name holds the content of a private file.
    pub(crate) fn is_object(&self, name: &[u8]) -> bool {
        if self.has_failed() {
            return true;
        }
        let digit = |byte: &u8| char::from(*byte).to_digit(16).map(|digit| digit as u8);
        let digits: Option<Vec<_>> = name.iter().map(digit).collect();
        let Some(digits) = digits.filter(|digits| digits.len() % 2 == 0) else {
            return true;
        };
        let bytes: Vec<_> = digits.chunks(2).map(|two| two[0] << 4 | two[1]).collect();
        let memory = lock(&self.memory);
        if memory.marks.is_empty() {
            return false;
        }
        let print = print(&memory.key(), &bytes);
        memory
            .contents()
            .any(|known| known.sha1 == print || known.sha256 == print)
    }

    /// Whether a private file stands here under a name that does not say so.
    pub(crate) fn has_plain_names(&self) -> bool {
        if self.has_failed() {
            return true;
        }
        let known = lock(&self.known);
        let files = known.files.values().flat_map(|names| &names.paths);
        known.elsewhere.plain
            || files
                .chain(&known.links)
                .any(|path| !Sandbox::copy_hides(path))
    }
}

fn failed(why: &str) -> String {
    if crate::disk::told(why) {
        return format!("NUVO shows this project to no other model now. {why}");
    }
    format!(
        "NUVO could not look for private files in this project because {why}, so it shows the project to no other model now."
    )
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    use super::*;

    fn project() -> (tempfile::TempDir, PathBuf, Store) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap().join("project");
        fs::create_dir(&folder).unwrap();
        let store = Store::open(&temp.path().join("home"), "chat").unwrap();
        (temp, folder, store)
    }

    fn list(store: &Store, folder: &Path, first: bool) -> Arc<OrderSecrets> {
        OrderSecrets::of_chat(
            store,
            folder,
            first,
            SCAN_TIME,
            &|| false,
            &Default::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_file_that_says_nothing_private_is_no_copy() {
        let (_temp, folder, store) = project();
        let file = |name: &str, text: &str| fs::write(folder.join(name), text).unwrap();
        file(".env", "");
        file("empty", "");
        file(".env.blank", "\n");
        file("blank", "\n");
        file("credentials.json", "{}\n");
        file("settings.json", "{}\n");
        file("credentials.txt", "12345678");
        file("short", "12345678");
        file(".env.local", "NAME=value\n");
        file(".env.example", "NAME=value\n");
        file("same", "NAME=value\n");
        file(".env.real", "KEY=brindlewort\n");
        let now = list(&store, &folder, true);
        for name in [
            "empty",
            "blank",
            "settings.json",
            "short",
            ".env.example",
            "same",
        ] {
            assert!(!now.hides_host_path(&folder.join(name)), "{name}");
        }
        // It is the same file all the same when it gets another name, and one byte more counts.
        fs::rename(folder.join("credentials.txt"), folder.join("moved")).unwrap();
        file(".env.more", "123456789");
        file("more", "123456789");
        let now = list(&store, &folder, false);
        for name in ["moved", "more"] {
            assert!(now.hides_host_path(&folder.join(name)), "{name}");
        }
        assert!(!now.hides_host_path(&folder.join("short")));
        // From now on the content of a private file is private, whatever the copy is called.
        fs::copy(folder.join(".env.real"), folder.join("real.example")).unwrap();
        let now = list(&store, &folder, false);
        assert!(now.hides_host_path(&folder.join("real.example")));
        assert!(!now.hides_host_path(&folder.join(".env.example")));
    }

    #[test]
    fn a_new_file_in_the_place_of_a_copy_is_an_ordinary_one() {
        let (_temp, folder, store) = project();
        let (private, notes) = (folder.join(".env"), folder.join("notes"));
        fs::write(&private, "KEY=brindlewort\n").unwrap();
        list(&store, &folder, true);
        fs::rename(&private, &notes).unwrap();
        assert!(list(&store, &folder, false).hides_host_path(&notes));
        fs::remove_file(&notes).unwrap();
        fs::write(&notes, "").unwrap();
        assert!(!list(&store, &folder, false).hides_host_path(&notes));
        fs::write(&notes, "Ordinary text.\n").unwrap();
        assert!(!list(&store, &folder, false).hides_host_path(&notes));
        // What was private once is known when it comes back.
        fs::write(&notes, "KEY=brindlewort\n").unwrap();
        assert!(list(&store, &folder, false).hides_host_path(&notes));
    }

    /// Whatever is written into a private file with another name, it is the same file.
    #[test]
    fn a_private_file_stays_private_when_it_is_written_in_place() {
        for (way, rewrite) in [("renamed", true), ("renamed", false), ("linked", true)] {
            let (_temp, folder, store) = project();
            let (private, notes) = (folder.join(".env"), folder.join("notes"));
            fs::write(&private, "KEY=brindlewort\n").unwrap();
            list(&store, &folder, true);
            if way == "renamed" {
                fs::rename(&private, &notes).unwrap();
            } else {
                fs::hard_link(&private, &notes).unwrap();
                fs::remove_file(&private).unwrap();
            }
            for text in ["Another text.\n", "And another one.\n"] {
                let before = fs::read_to_string(&notes).unwrap();
                let text = if rewrite {
                    text.to_owned()
                } else {
                    before + text
                };
                fs::write(&notes, text).unwrap();
                assert!(
                    list(&store, &folder, false).hides_host_path(&notes),
                    "{way}, all of it written: {rewrite}"
                );
            }
        }
    }

    /// The disk gives the number of a deleted file to a new one. The time of birth tells them
    /// apart, and where nobody knows it, the new file stays hidden too.
    #[test]
    fn a_new_file_with_the_number_of_a_private_one_is_told_by_its_birth() {
        let (_temp, folder, store) = project();
        let (private, notes) = (folder.join(".env"), folder.join("notes"));
        fs::write(&private, "KEY=brindlewort\n").unwrap();
        list(&store, &folder, true);
        fs::remove_file(&private).unwrap();
        fs::write(&notes, "Made anew.\n").unwrap();
        let info = fs::metadata(&notes).unwrap();
        assert!(born(&info).is_some(), "this disk tells no time of birth");
        let mut memory: Memory = store.remembered(NAME).unwrap();
        memory.marks[0].number = identity(&info);
        store.remember(NAME, &memory).unwrap();
        assert!(!list(&store, &folder, false).hides_host_path(&notes));
        memory.marks[0].born = None;
        store.remember(NAME, &memory).unwrap();
        assert!(list(&store, &folder, false).hides_host_path(&notes));
    }

    #[test]
    fn the_content_behind_a_private_link_and_in_a_private_folder_is_known() {
        let (temp, folder, store) = project();
        let outside = temp.path().join("outside");
        fs::write(&outside, "KEY=brindlewort\n").unwrap();
        symlink(&outside, folder.join(".env")).unwrap();
        fs::create_dir(folder.join("inside")).unwrap();
        fs::write(folder.join("inside/words"), "KEY=velderleaf\n").unwrap();
        symlink("inside", folder.join(".secrets")).unwrap();
        fs::create_dir(folder.join(".ssh")).unwrap();
        fs::write(folder.join(".ssh/config"), "Host quillfern\n").unwrap();
        list(&store, &folder, true);
        fs::copy(&outside, folder.join("one")).unwrap();
        fs::copy(folder.join("inside/words"), folder.join("two")).unwrap();
        fs::copy(folder.join(".ssh/config"), folder.join("three")).unwrap();
        fs::rename(folder.join(".ssh"), folder.join("keys")).unwrap();
        fs::write(folder.join("keys/new"), "Host marmot\n").unwrap();
        let now = list(&store, &folder, false);
        for name in [
            "one",
            "two",
            "three",
            "inside/words",
            "keys/config",
            "keys/new",
        ] {
            assert!(now.hides_host_path(&folder.join(name)), "{name}");
        }
    }

    /// NUVO cannot remember all of what is behind such a link. So nothing goes to another model, as
    /// anything can be a copy, and the first model of an order goes on.
    #[test]
    fn a_private_link_to_what_cannot_be_remembered_shows_the_project_to_nobody_else() {
        for way in [
            "a folder",
            "a folder around the project",
            "a closed file",
            "a closed folder",
        ] {
            let (temp, folder, store) = project();
            let (keys, file) = (temp.path().join("keys"), temp.path().join("file"));
            fs::create_dir(&keys).unwrap();
            fs::write(keys.join("one"), "KEY=brindlewort\n").unwrap();
            fs::write(&file, "KEY=brindlewort\n").unwrap();
            fs::write(folder.join("ordinary"), "Plain\n").unwrap();
            list(&store, &folder, true);
            let mode = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
            };
            let link = folder.join(".ssh");
            match way {
                "a folder" => symlink(&keys, &link).unwrap(),
                "a folder around the project" => symlink("..", &link).unwrap(),
                "a closed file" => {
                    mode(&file, 0o000);
                    symlink(&file, &link).unwrap();
                }
                _ => {
                    symlink(keys.join("one"), &link).unwrap();
                    mode(&keys, 0o000);
                }
            }
            let chat = || {
                OrderSecrets::of_chat(
                    &store,
                    &folder,
                    false,
                    SCAN_TIME,
                    &|| false,
                    &Default::default(),
                )
            };
            let refused = |found: Result<Arc<OrderSecrets>, String>| {
                let why = found.err().unwrap_or_else(|| panic!("{way}"));
                assert!(
                    why.contains("to no other model because .ssh leads to"),
                    "{way}: {why}"
                );
            };
            refused(chat());
            refused(OrderSecrets::of_now(&folder, &|| false));
            let end = Instant::now() + SCAN_TIME;
            let order = OrderSecrets::scan(&folder, &[], end, &|| false).unwrap();
            assert!(order.knows_all().is_err(), "{way}");
            assert!(order.look(None, SCAN_TIME, &|| false).is_err(), "{way}");
            assert!(!order.hides_host_path(&folder.join("ordinary")), "{way}");
            // A copy can be there already, so it does not help this chat to take the link away.
            mode(&keys, 0o700);
            fs::copy(keys.join("one"), folder.join("notes")).unwrap();
            fs::remove_file(&link).unwrap();
            let why = chat().err().unwrap();
            assert!(
                why.contains("because a private link leads to"),
                "{way}: {why}"
            );
        }
    }

    /// No file is too large to be remembered, but the time ends, and then nobody else gets anything.
    #[test]
    fn a_private_file_that_takes_too_long_shows_the_project_to_nobody_else() {
        let (temp, folder, store) = project();
        let large = fs::File::create(temp.path().join("large")).unwrap();
        large.set_len(1 << 40).unwrap();
        symlink(temp.path().join("large"), folder.join(".env")).unwrap();
        let most = Duration::from_millis(200);
        let found =
            OrderSecrets::of_chat(&store, &folder, true, most, &|| false, &Default::default());
        let why = found.err().unwrap();
        assert!(why.contains("the check ran out of time"), "{why}");
    }

    /// The look finds a link to a folder and then breaks off. Both links are gone at the next one,
    /// but a copy can be there.
    #[test]
    fn a_look_that_breaks_off_still_remembers_what_it_could_not_know() {
        let (temp, folder, store) = project();
        list(&store, &folder, true);
        let large = fs::File::create(temp.path().join("large")).unwrap();
        large.set_len(1 << 40).unwrap();
        symlink(temp.path(), folder.join(".env")).unwrap();
        symlink(temp.path().join("large"), folder.join(".ssh")).unwrap();
        let chat = |most| {
            OrderSecrets::of_chat(&store, &folder, false, most, &|| false, &Default::default())
        };
        let why = chat(Duration::from_millis(200)).err().unwrap();
        assert!(why.contains("the check ran out of time"), "{why}");
        fs::remove_file(folder.join(".env")).unwrap();
        fs::remove_file(folder.join(".ssh")).unwrap();
        let why = chat(SCAN_TIME).err().unwrap();
        assert!(why.contains("because a private link leads to"), "{why}");
    }

    /// A first look that breaks off does not make an unknown beginning a known one.
    #[test]
    fn a_first_look_that_breaks_off_leaves_the_beginning_unknown() {
        let (temp, folder, store) = project();
        let large = fs::File::create(temp.path().join("large")).unwrap();
        large.set_len(1 << 40).unwrap();
        symlink(temp.path(), folder.join(".env")).unwrap();
        symlink(temp.path().join("large"), folder.join(".ssh")).unwrap();
        let most = Duration::from_millis(200);
        assert!(
            OrderSecrets::of_chat(&store, &folder, true, most, &|| false, &Default::default())
                .is_err()
        );
        fs::remove_file(folder.join(".env")).unwrap();
        fs::remove_file(folder.join(".ssh")).unwrap();
        let later = OrderSecrets::of_chat(
            &store,
            &folder,
            false,
            SCAN_TIME,
            &|| false,
            &Default::default(),
        );
        assert_eq!(later.err().as_deref(), Some(UNKNOWN_START));
    }

    /// The disk was full when the first look was saved. NUVO still knows what it saw, and only as
    /// long as it runs: after that nobody knows how the project was.
    #[test]
    fn a_first_look_that_could_not_be_saved_counts_until_nuvo_ends() {
        let (_temp, folder, store) = project();
        fs::write(folder.join(".env"), "KEY=brindlewort\n").unwrap();
        let blocked = store.beside("private.new");
        fs::create_dir(&blocked).unwrap();
        let unsaved = Unsaved::default();
        let look = |first, unsaved: &Unsaved, stop| {
            OrderSecrets::of_chat(&store, &folder, first, SCAN_TIME, &|| stop, unsaved)
        };
        assert!(look(true, &unsaved, false).is_err());
        // The model works meanwhile, and the disk is still full.
        fs::rename(folder.join(".env"), folder.join("notes")).unwrap();
        assert!(look(false, &unsaved, false).is_err());
        fs::remove_dir(blocked).unwrap();
        // A look that breaks off takes nothing of it away, and nothing is guessed without it.
        assert!(look(false, &unsaved, true).is_err());
        let new = look(false, &Unsaved::default(), false);
        assert_eq!(new.err().as_deref(), Some(UNKNOWN_START));
        fs::copy(folder.join("notes"), folder.join("copy")).unwrap();
        let now = look(false, &unsaved, false).unwrap();
        for name in ["notes", "copy"] {
            assert!(now.hides_host_path(&folder.join(name)), "{name}");
        }
        // From here on the saved one counts, also for another NUVO.
        assert!(lock(&unsaved.0).is_none());
        let again = look(false, &Unsaved::default(), false).unwrap();
        assert!(again.hides_host_path(&folder.join("copy")));
    }

    /// Links that lead to nothing or to another place of the project change nothing.
    #[test]
    fn an_ordinary_project_with_private_links_is_shown() {
        let (_temp, folder, store) = project();
        fs::create_dir(folder.join("inside")).unwrap();
        fs::write(folder.join("inside/words"), "KEY=brindlewort\n").unwrap();
        symlink("inside", folder.join(".secrets")).unwrap();
        symlink("nowhere", folder.join(".env")).unwrap();
        symlink("/dev/null", folder.join(".env.local")).unwrap();
        symlink(".env.circle", folder.join(".env.circle")).unwrap();
        symlink("/usr", folder.join("ordinary")).unwrap();
        for first in [true, false] {
            let now = list(&store, &folder, first);
            assert!(now.knows_all().is_ok());
            assert!(now.hides_host_path(&folder.join("inside/words")));
            assert!(!now.hides_host_path(&folder.join("ordinary")));
        }
    }

    /// A private link that leads out of the project: the link under another name, another link to
    /// the same place, and the place itself are as private.
    #[test]
    fn a_private_link_out_of_the_project_is_known_under_another_name() {
        for way in ["renamed", "copied", "saved anew behind it"] {
            let (temp, folder, store) = project();
            let outside = temp.path().join("outside");
            fs::write(&outside, "KEY=brindlewort\n").unwrap();
            fs::write(temp.path().join("other"), "Plain text.\n").unwrap();
            symlink(&outside, folder.join(".env")).unwrap();
            symlink(temp.path().join("other"), folder.join("ordinary")).unwrap();
            list(&store, &folder, true);
            let (old, new) = (folder.join(".env"), folder.join("notes"));
            if way == "copied" {
                symlink(&outside, &new).unwrap();
                fs::remove_file(old).unwrap();
            } else {
                fs::rename(old, new).unwrap();
            }
            if way == "saved anew behind it" {
                let anew = temp.path().join("anew");
                fs::write(&anew, "KEY=quillfern and more\n").unwrap();
                fs::rename(&anew, &outside).unwrap();
            }
            let now = list(&store, &folder, false);
            for hidden in [folder.join("notes"), outside] {
                assert!(now.hides_host_path(&hidden), "{way}: {}", hidden.display());
            }
            assert!(now.has_plain_names(), "{way}");
            assert!(!now.hides_host_path(&folder.join("ordinary")), "{way}");
            assert!(!now.hides_host_path(&temp.path().join("other")), "{way}");
        }
    }

    /// Many projects have a link to the private file of another copy of the project. Nothing has
    /// an ordinary name there, so nobody has to be asked before each command.
    #[test]
    fn a_link_to_a_file_with_a_private_name_is_no_plain_name() {
        let (temp, folder, store) = project();
        fs::write(temp.path().join(".env"), "KEY=brindlewort\n").unwrap();
        symlink("../.env", folder.join(".env")).unwrap();
        let now = list(&store, &folder, true);
        assert!(!now.has_plain_names());
        assert!(now.hides_host_path(&temp.path().join(".env")));
    }

    #[test]
    fn a_copy_with_any_line_ends_is_a_copy() {
        const TEXT: &str = "KEY=brindlewort\nNAME=velderleaf\n";
        let windows = TEXT.replace('\n', "\r\n");
        let mixed = TEXT.replacen('\n', "\r\n", 1);
        for (private, copy) in [
            (TEXT, windows.as_str()),
            (&windows, TEXT),
            (&mixed, TEXT),
            (&mixed, &windows),
            (TEXT, &mixed),
            (&windows, &mixed),
        ] {
            let (_temp, folder, store) = project();
            fs::write(folder.join(".env"), private).unwrap();
            list(&store, &folder, true);
            fs::write(folder.join("notes"), copy).unwrap();
            fs::write(folder.join("other"), copy.replace("velder", "sorrel")).unwrap();
            let now = list(&store, &folder, false);
            assert!(
                now.hides_host_path(&folder.join("notes")),
                "{private:?} {copy:?}"
            );
            assert!(!now.hides_host_path(&folder.join("other")));
            // From now on Git's object of the copy is known too, whatever stands there later.
            let mut digest = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
            digest.update(format!("blob {}\0{copy}", copy.len()).as_bytes());
            let digest = digest.finish();
            let name = digest.as_ref().iter().map(|byte| format!("{byte:02x}"));
            let name = name.collect::<String>();
            fs::write(folder.join("notes"), "Ordinary text.\n").unwrap();
            assert!(list(&store, &folder, false).is_object(name.as_bytes()));
        }
        // Whoever starts with a copy of the example has no secret in it, whatever its line ends.
        let (_temp, folder, store) = project();
        fs::write(folder.join(".env"), TEXT).unwrap();
        fs::write(folder.join(".env.example"), &windows).unwrap();
        fs::write(folder.join("same"), TEXT).unwrap();
        fs::write(folder.join("same.windows"), &windows).unwrap();
        let now = list(&store, &folder, true);
        for name in [".env.example", "same", "same.windows"] {
            assert!(!now.hides_host_path(&folder.join(name)), "{name}");
        }
    }

    #[test]
    fn the_lengths_of_copies_are_joined() {
        let print = |length, most| Print {
            length,
            most,
            sha1: String::new(),
            sha256: String::new(),
        };
        let prints = [print(20, 24), print(10, 12), print(12, 15), print(11, 11)];
        let lengths = Lengths::new(prints.iter());
        assert_eq!(lengths.0, [(10, 15), (20, 24)]);
        for (from, to, held) in [
            (9, 9, false),
            (10, 15, true),
            (16, 16, false),
            (14, 20, false),
            (24, 24, true),
            (25, 25, false),
        ] {
            assert_eq!(lengths.hold(from, to), held, "{from} {to}");
        }
    }

    #[test]
    fn git_keeps_a_copy_with_other_line_ends() {
        let (_temp, folder, store) = project();
        // The end of a line lies on the border between two pieces.
        let long = "x".repeat(128 * 1024 - 1);
        fs::write(folder.join(".env"), format!("{long}\r\nKEY=a\rb\r\n\r")).unwrap();
        list(&store, &folder, true);
        fs::write(folder.join("notes"), format!("{long}\nKEY=a\rb\n\r")).unwrap();
        let now = list(&store, &folder, false);
        assert!(now.hides_host_path(&folder.join("notes")));
        for format in ["sha1", "sha256"] {
            let repo = folder.join(format);
            let git = |words: &[&str]| {
                let mut git = std::process::Command::new("git");
                let done = git.args(words).current_dir(&folder).output().unwrap();
                assert!(done.status.success());
                done.stdout
            };
            git(&[
                "init",
                "-q",
                "--object-format",
                format,
                repo.to_str().unwrap(),
            ]);
            for (name, private) in [(".env", true), ("notes", true), ("other", false)] {
                fs::write(folder.join("other"), "Plain\n").unwrap();
                let from = folder.join(name);
                let place = format!("--git-dir={}/.git", repo.display());
                let object = git(&[
                    &place,
                    "hash-object",
                    "--no-filters",
                    from.to_str().unwrap(),
                ]);
                assert_eq!(
                    now.is_object(object.trim_ascii_end()),
                    private,
                    "{format} {name}"
                );
            }
        }
    }

    #[test]
    fn a_look_that_does_not_end_hides_everything_until_one_does() {
        let (_temp, folder, store) = project();
        fs::write(folder.join("ordinary"), "Plain\n").unwrap();
        let now = list(&store, &folder, true);
        assert!(!now.hides_host_path(&folder.join("ordinary")));
        let why = now.look(None, SCAN_TIME, &|| true).unwrap_err();
        assert!(why.contains("ran out of time"), "{why}");
        assert!(now.hides_host_path(&folder.join("ordinary")));
        assert!(now.is_object(b"00") && now.has_plain_names());
        now.look(None, SCAN_TIME, &|| false).unwrap();
        assert!(!now.hides_host_path(&folder.join("ordinary")));
        // What cannot be remembered is no look either.
        fs::remove_dir_all(store.beside("jsonl").parent().unwrap()).unwrap();
        assert!(now.look(Some(&store), SCAN_TIME, &|| false).is_err());
        assert!(now.hides_host_path(&folder.join("ordinary")));
        let late = OrderSecrets::of_chat(
            &store,
            &folder,
            false,
            SCAN_TIME,
            &|| false,
            &Default::default(),
        );
        assert!(late.is_err_and(|why| why.ends_with("Start a new chat for that.")));
    }

    #[test]
    fn what_nobody_can_read_here_does_not_stop_the_look() {
        let (_temp, folder, store) = project();
        fs::write(folder.join(".env"), "KEY=brindlewort\n").unwrap();
        fs::create_dir(folder.join("data")).unwrap();
        let mode = |name: &str, mode| {
            fs::set_permissions(folder.join(name), fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(".env", 0o000);
        mode("data", 0o000);
        list(&store, &folder, true);
        mode(".env", 0o600);
        mode("data", 0o700);
        fs::rename(folder.join(".env"), folder.join("data/notes")).unwrap();
        assert!(list(&store, &folder, false).hides_host_path(&folder.join("data/notes")));
    }

    #[test]
    fn a_person_may_allow_a_copy_in_an_order() {
        let (_temp, folder, _store) = project();
        let end = Instant::now() + SCAN_TIME;
        for name in ["server.pem", "server.crt", "ordinary"] {
            fs::write(folder.join(name), "KEY=brindlewort\n").unwrap();
        }
        fs::write(folder.join("ordinary"), "Plain\n").unwrap();
        let scan = |allowed: &[PathBuf]| OrderSecrets::scan(&folder, allowed, end, &|| false);
        assert_eq!(scan(&[]).unwrap().hidden(), ["server.crt", "server.pem"]);
        let allowed = scan(&["server.crt".into()]).unwrap();
        assert_eq!(allowed.hidden(), ["server.pem"]);
        assert!(scan(&["ordinary".into()]).is_err());
    }

    #[test]
    fn the_time_limit_is_asked_inside_one_large_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        for number in 0..50 {
            fs::write(folder.join(number.to_string()), "").unwrap();
        }
        let asked = std::cell::Cell::new(0);
        let stop = || {
            asked.set(asked.get() + 1);
            asked.get() > 3
        };
        let error = listing(&folder, &stop).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
