// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! NUVO's own copies of the project's files for one message, so that another model can start from
//! the same state and the better result can stay.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Write},
    ops::Deref,
    os::{
        fd::OwnedFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rustix::fs::{
    self as unix, Access, AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, RenameFlags, Stat,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    client::log,
    files,
    lanes::private_path,
    model::unique,
    review::{
        CHANGED_SUBMODULE, IgnoreCheck, IgnoreRules, KEEP_FILES, KeptGit, diff_name, kept_diff,
    },
    sandbox::OrderSecrets,
};

const CAPTURE_FAILED: &str = "NUVO could not keep a complete copy of the project.";
const UNSAFE_STORAGE: &str = "Use private NUVO storage outside the project.";
const EXCHANGE_FAILED: &str = "NUVO could not finish exchanging the files.";
const OUTSIDE_CHANGE: &str = "Files changed outside NUVO's calls, so NUVO stopped the exchange.";
const MISSING_FOLDER: &str =
    "A restored folder is missing. Check the listed paths before trying again.";
const PROTECTED: &str = "Some files cannot be put back safely, so NUVO left the project as it was.";
const FILE_LIMIT: &str = "NUVO can keep copies of at most 100,000 project files.";
const NOFOLLOW: OFlags = OFlags::NOFOLLOW
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK);
const DIRECTORY: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(NOFOLLOW);
const MESSAGE: &str = "message";
const GIT: &str = "git";
const JOURNAL: &str = "exchange.json";
const HOME_PREFIX: &str = ".fusion-";
const ACTIVE: &str = "active";
const BUSY: &str = "Another NUVO session is keeping files for this project.";
const DIRECTORY_CACHE_GRACE: Duration = Duration::from_secs(2);

/// The files of the project at one moment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Mark(pub String);

/// What is different between two moments, for the other model to read.
#[derive(Clone, Debug, Default)]
pub(crate) struct Change {
    /// The same for the same files, also where the diff shows only a part of them.
    pub id: String,
    pub files: Vec<PathBuf>,
    /// A diff, without secrets.
    pub text: String,
    /// The files whose diff did not fit.
    pub left_out: Vec<PathBuf>,
}

/// Why files were not put back, in a sentence for the person.
#[derive(Clone, Debug)]
pub(crate) struct Refused {
    pub why: String,
    pub files: Vec<PathBuf>,
}

impl Refused {
    fn new(why: impl Into<String>, files: Vec<PathBuf>) -> Self {
        Self {
            why: why.into(),
            files,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Blob {
    hash: Arc<str>,
    mode: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Slot {
    File(Blob),
    Directory,
    Protected(Stamp),
    Nested(Option<Vec<u8>>, Option<Stamp>, Option<String>),
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
struct Stamp([i128; 9]);

type Identity = [i128; 2];

impl Stamp {
    fn identity(&self) -> Identity {
        [self.0[0], self.0[1]]
    }

    fn is_dir(&self) -> bool {
        self.0[2]
            .try_into()
            .is_ok_and(|mode| FileType::from_raw_mode(mode) == FileType::Directory)
    }

    fn permissions(&self) -> u32 {
        (self.0[2] & 0o7777) as u32
    }

    fn size(&self) -> io::Result<u64> {
        self.0[4]
            .try_into()
            .map_err(|_| io::ErrorKind::InvalidData.into())
    }

    fn reusable_listing(&self) -> bool {
        // A directory changed in this clock tick may get another entry with the same timestamp.
        let changed = self.0[7];
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| now.checked_sub(DIRECTORY_CACHE_GRACE))
            .is_some_and(|then| changed < i128::from(then.as_secs()))
    }
}

impl From<Stat> for Stamp {
    fn from(s: Stat) -> Self {
        Self([
            s.st_dev.into(),
            s.st_ino.into(),
            s.st_mode.into(),
            s.st_nlink.into(),
            s.st_size.into(),
            s.st_mtime.into(),
            s.st_mtime_nsec.into(),
            s.st_ctime.into(),
            s.st_ctime_nsec.into(),
        ])
    }
}

struct Seen {
    slot: Slot,
    stamp: Stamp,
}

impl Seen {
    fn directory_mode(&self) -> Option<u32> {
        (self.slot == Slot::Directory && self.stamp.is_dir()).then(|| self.stamp.permissions())
    }
}

#[derive(Deserialize, Serialize)]
struct SavedSlot<P, S>(
    P,
    S,
    #[serde(default, skip_serializing_if = "Option::is_none")] Option<u32>,
);

type Tree = BTreeMap<Arc<Path>, Seen>;
struct Listing {
    stamp: Stamp,
    reusable: bool,
    entries: Vec<Listed>,
    excluded: bool,
    has_git: bool,
    ignored: bool,
}

struct Listed {
    name: OsString,
    path: Arc<Path>,
    directory: bool,
    ignored: bool,
}

struct Saved {
    tree: Arc<Tree>,
    git_tree: String,
}

struct Watch<'a> {
    end: Instant,
    cancel: &'a AtomicBool,
}

impl Watch<'_> {
    fn check(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) || Instant::now() >= self.end {
            Err(io::ErrorKind::TimedOut.into())
        } else {
            Ok(())
        }
    }
}

pub(crate) struct Keep {
    folder: PathBuf,
    root: Lease,
    state: PathBuf,
    active: PathBuf,
    _lock: Lease,
    _worktree: Option<Lease>,
    git: KeptGit,
    links: BTreeMap<PathBuf, Vec<u8>>,
    index_stamp: Option<Stamp>,
    original: Arc<Tree>,
    known: BTreeSet<PathBuf>,
    known_dirs: BTreeSet<PathBuf>,
    directories: BTreeMap<PathBuf, Arc<Listing>>,
    root_ignored: bool,
    start: Mark,
    marks: BTreeMap<String, Saved>,
    last: Arc<Tree>,
    staged: Arc<Tree>,
    staged_mark: Option<Mark>,
    staged_commit: Option<String>,
    object_ids: BTreeMap<Arc<str>, String>,
    external: BTreeSet<PathBuf>,
    inside_call: bool,
    failed: Option<String>,
    private: Option<Arc<OrderSecrets>>,
}

impl Keep {
    /// Remember the project before anybody works on the message.
    #[cfg(test)]
    pub(crate) fn begin(
        folder: &Path,
        storage: &Path,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        Self::begin_with_private(folder, storage, end, cancel, None)
    }

    pub(crate) fn begin_with_private(
        folder: &Path,
        storage: &Path,
        end: Instant,
        cancel: &AtomicBool,
        private: Option<Arc<OrderSecrets>>,
    ) -> Result<Self, String> {
        let watch = Watch { end, cancel };
        let mut keep = Self::open(folder, storage, &watch, false)?;
        keep.private = private;
        if pending_exchange(&keep.state)
            || active_state(&keep.active)
                .map_err(|_| UNSAFE_STORAGE)?
                .is_some_and(|state| pending_exchange(&state))
        {
            return Err(
                "An interrupted exchange of files is not finished yet. Open a chat in this project to finish it.".into(),
            );
        }
        match crate::fusion::copy::remove_folder(&keep.state) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNSAFE_STORAGE.into()),
        }
        File::open(keep.state.parent().ok_or(UNSAFE_STORAGE)?)
            .and_then(|file| file.sync_all())
            .map_err(|_| UNSAFE_STORAGE)?;
        let scope = keep
            .state
            .parent()
            .and_then(Path::file_name)
            .ok_or(UNSAFE_STORAGE)?;
        replace_record(&keep.active, &mut || Ok(()), |file| {
            file.write_all(scope.as_bytes())
        })
        .map_err(|_| UNSAFE_STORAGE)?;
        match keep.first_copies(&watch) {
            Ok(()) => Ok(keep),
            Err(why) => {
                keep.forget();
                Err(why)
            }
        }
    }

    fn first_copies(&mut self, watch: &Watch<'_>) -> Result<(), String> {
        private_dir(&self.state)
            .and_then(|()| private_dir(&self.state.join("raw")))
            .map_err(|_| UNSAFE_STORAGE)?;
        self.git.check_merge()?;
        self.git.init(watch.end, watch.cancel)?;
        let known = self.read_index(watch)?;
        self.set_known(known);
        self.last = Arc::new(self.capture(watch, true)?);
        self.original = self.last.clone();
        self.start = self.save(watch)?;
        Ok(())
    }

    fn open(
        folder: &Path,
        storage: &Path,
        watch: &Watch<'_>,
        swapping: bool,
    ) -> Result<Self, String> {
        let folder = folder.canonicalize().map_err(|_| CAPTURE_FAILED)?;
        let storage = absolute_storage(storage).map_err(|_| UNSAFE_STORAGE)?;
        let home = home_for(&folder, &storage);
        let state = home.join(MESSAGE);
        let git = KeptGit::discover(&folder, &storage, &state.join(GIT), watch.end, watch.cancel)?;
        let worktree = git.worktree().canonicalize().map_err(|_| CAPTURE_FAILED)?;
        let active = home_for(&worktree, &storage).join(ACTIVE);
        let check_offer = || {
            if swapping
                && (!state.join(OFFER).exists()
                    || active_state(&active).map_err(|_| EXCHANGE_FAILED)?.as_ref() != Some(&state))
            {
                Err(NO_OFFER)
            } else {
                Ok(())
            }
        };
        check_offer()?;
        let worktree_lock = (worktree != folder)
            .then(|| project_lease(&worktree))
            .transpose()
            .map_err(|_| BUSY)?;
        let root = project_lease(&folder).map_err(|_| BUSY)?;
        check_offer()?;
        private_dir(&storage)
            .and_then(|()| private_dir(&home))
            .map_err(|_| UNSAFE_STORAGE)?;
        let lock = lock_home(&home).map_err(|_| BUSY)?;
        if worktree_lock.is_some() {
            let common_home = active.parent().ok_or(UNSAFE_STORAGE)?;
            private_dir(common_home)
                .and_then(|()| private_home(common_home).map(drop))
                .map_err(|_| UNSAFE_STORAGE)?;
        }
        Ok(Self {
            folder,
            root,
            state,
            active,
            _lock: lock,
            _worktree: worktree_lock,
            git,
            links: BTreeMap::new(),
            index_stamp: None,
            original: Arc::default(),
            known: BTreeSet::new(),
            known_dirs: BTreeSet::new(),
            directories: BTreeMap::new(),
            root_ignored: false,
            start: Mark(String::new()),
            marks: BTreeMap::new(),
            last: Arc::default(),
            staged: Arc::default(),
            staged_mark: None,
            staged_commit: None,
            object_ids: BTreeMap::new(),
            external: BTreeSet::new(),
            inside_call: false,
            failed: None,
            private: None,
        })
    }

    fn set_known(&mut self, known: BTreeSet<PathBuf>) {
        self.known_dirs = known
            .iter()
            .flat_map(|path| ancestors(path))
            .map(Path::to_owned)
            .collect();
        self.known = known;
    }

    fn read_index(&mut self, watch: &Watch<'_>) -> Result<BTreeSet<PathBuf>, String> {
        let stamp = index_stamp(self.git.index())?;
        self.git.recopy_index(watch.end, watch.cancel)?;
        let tracked = self.git.tracked(watch.end, watch.cancel)?;
        if index_stamp(self.git.index())? != stamp {
            return Err(CAPTURE_FAILED.into());
        }
        self.index_stamp = stamp;
        self.links = tracked
            .iter()
            .filter_map(|(path, link)| Some((path.clone(), link.as_ref()?.clone())))
            .collect();
        Ok(tracked.into_keys().collect())
    }

    /// Around each call of a tool that can change files, so that NUVO's changes and those of
    /// somebody else stay apart.
    pub(crate) fn before_call(&mut self, end: Instant, cancel: &AtomicBool) {
        if self.inside_call {
            self.failed = Some(CAPTURE_FAILED.into());
        }
        let _ = self.observe(&Watch { end, cancel }, true);
        self.inside_call = true;
    }

    pub(crate) fn after_call(&mut self, end: Instant, cancel: &AtomicBool) {
        if !self.inside_call {
            self.failed = Some(CAPTURE_FAILED.into());
        }
        let _ = self.observe(&Watch { end, cancel }, false);
        self.inside_call = false;
    }

    pub(crate) fn start(&self) -> Mark {
        self.start.clone()
    }

    /// The project as it is now.
    pub(crate) fn mark(&mut self, end: Instant, cancel: &AtomicBool) -> Result<Mark, String> {
        let watch = Watch { end, cancel };
        if self.inside_call {
            return Err(CAPTURE_FAILED.into());
        }
        self.observe(&watch, true)?;
        self.save(&watch)
    }

    /// Mark the files as they were last seen, without reading the project again.
    pub(super) fn observed(&mut self, end: Instant, cancel: &AtomicBool) -> Result<Mark, String> {
        if self.inside_call || self.failed.is_some() {
            return Err(CAPTURE_FAILED.into());
        }
        self.save(&Watch { end, cancel })
    }

    /// At most `budget` bytes of diff, cleaned by `clean` before anything is cut.
    pub(crate) fn change(
        &self,
        from: &Mark,
        to: &Mark,
        budget: usize,
        clean: &dyn Fn(String) -> String,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Change, String> {
        let from = self.marks.get(&from.0).ok_or(CAPTURE_FAILED)?;
        let to = self.marks.get(&to.0).ok_or(CAPTURE_FAILED)?;
        let mut git = self.git.detached()?;
        git.args([
            "diff",
            "--raw",
            "--no-abbrev",
            "-z",
            "--patch",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &from.git_tree,
            &to.git_tree,
            "--",
        ]);
        let (text, shown) = kept_diff(
            git,
            (&self.folder, self.private.as_deref()),
            budget,
            clean,
            end,
            cancel,
        )?;
        let shown: BTreeSet<_> = shown.into_iter().collect();
        let mut change = Change {
            id: to.git_tree.clone(),
            text,
            ..Change::default()
        };
        for (path, old, new) in differences(&from.tree, &to.tree) {
            if cancel.load(Ordering::Relaxed) || Instant::now() >= end {
                return Err(CAPTURE_FAILED.into());
            }
            let hidden = |list: &Arc<OrderSecrets>| list.hides_host_path(&self.folder.join(path));
            if !ordinary_change(old, new)
                || private_path(path)
                || git_path(path)
                || self.private.as_ref().is_some_and(hidden)
            {
                continue;
            }
            let name = diff_name(&clean(path.to_string_lossy().into_owned()));
            if !shown.contains(&name) {
                change.left_out.push(PathBuf::from(&name));
            }
            change.files.push(PathBuf::from(name));
        }
        change.files.sort();
        change.left_out.sort();
        Ok(change)
    }

    /// Put NUVO's own changes since `to` back. Files that somebody else changed stay, and then
    /// nothing at all is put back.
    pub(crate) fn put_back(
        &mut self,
        to: &Mark,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<(), Refused> {
        self.exchange(to, &Watch { end, cancel }, &mut || Ok(()))
    }

    pub(super) fn restore_info(
        &mut self,
        mark: &Mark,
        end: Instant,
        cancel: &AtomicBool,
    ) -> String {
        let observed = self.observe(&Watch { end, cancel }, false).is_ok();
        let Some(saved) = self.marks.get(&mark.0) else {
            return String::new();
        };
        let mut text = String::new();
        if observed {
            let files: Vec<_> = differences(&self.last, &saved.tree)
                .filter(|(path, old, new)| {
                    ordinary_change(*old, *new) && !private_path(path) && !git_path(path)
                })
                .map(|(path, ..)| diff_name(&path.to_string_lossy()))
                .collect();
            if !files.is_empty() {
                text = format!(
                    " Files still different from the saved result: {}.",
                    files.join(", ")
                );
            }
        }
        let git = self.state.join(GIT);
        format!(
            "{text} Copy the saved result from Git tree {} in {} before sending another message.",
            saved.git_tree,
            git.display()
        )
    }

    /// Leave the other result available when this project is opened again. `by` is the message, and
    /// `names` are the models whose result is in the project now, and whose is not.
    pub(crate) fn offer(
        &mut self,
        other: &Mark,
        by: &str,
        names: [&str; 2],
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        if pending_exchange(&self.state) || !self.marks.contains_key(&other.0) {
            return Err(EXCHANGE_FAILED.into());
        }
        let current = self.mark(end, cancel)?;
        if !self.external.is_empty() {
            return Err(OUTSIDE_CHANGE.into());
        }
        let offer = Offer {
            by: by.to_owned(),
            names: names.map(str::to_owned),
            root: identity(&self.root).map_err(|_| EXCHANGE_FAILED)?,
            start: self.start.0.clone(),
            current: current.0,
            other: other.0.clone(),
            known: self.known.iter().map(|path| bytes(path)).collect(),
            root_ignored: self.root_ignored,
            observed: self
                .last
                .iter()
                .map(|(path, seen)| (bytes(path), seen.stamp.clone()))
                .collect(),
            exchange: None,
        };
        offer
            .write(&self.state, &mut || Ok(()))
            .map_err(|_| EXCHANGE_FAILED.into())
    }

    /// The copies are of no use any more. An exchange that was cut off still needs them.
    pub(crate) fn forget(self) {
        if !pending_exchange(&self.state)
            && let Err(error) = crate::fusion::copy::remove_folder(&self.state)
            && error.kind() != io::ErrorKind::NotFound
        {
            log(&format!(
                "NUVO's copies of the project were not removed: {error}"
            ));
        }
    }

    fn load_mark(&self, name: &str, watch: &Watch<'_>) -> Result<Arc<Tree>, String> {
        if KeptGit::object(name.as_bytes())? != name {
            return Err(CAPTURE_FAILED.into());
        }
        let state = self.git.run(
            &["cat-file", "blob", &format!("{name}:state")],
            &[],
            watch.end,
            watch.cancel,
        )?;
        let mut tree = Tree::new();
        let state = if state.is_empty() {
            &state[..]
        } else {
            state.strip_suffix(b"\n").ok_or(CAPTURE_FAILED)?
        };
        for line in state
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            watch.check().map_err(|_| CAPTURE_FAILED)?;
            let SavedSlot(name, slot, mode): SavedSlot<Vec<u8>, Slot> =
                serde_json::from_slice(line).map_err(|_| CAPTURE_FAILED)?;
            if !valid_relative(&name)
                || blob(Some(&slot))
                    .is_some_and(|blob| !valid_blob(blob) || private_path(relative(&name)))
                || mode.is_some_and(|mode| slot != Slot::Directory || mode > 0o7777)
            {
                return Err(CAPTURE_FAILED.into());
            }
            let stamp = match &slot {
                Slot::Protected(stamp) => stamp.clone(),
                Slot::Directory if let Some(mode) = mode => {
                    let mut stamp = Stamp::default();
                    stamp.0[2] = i128::from(FileType::Directory.as_raw_mode()) | i128::from(mode);
                    stamp
                }
                _ => Stamp::default(),
            };
            tree.insert(Arc::from(relative(&name)), Seen { slot, stamp });
        }
        Ok(Arc::new(tree))
    }

    fn observe(&mut self, watch: &Watch<'_>, outside: bool) -> Result<(), String> {
        if let Some(why) = &self.failed {
            return Err(why.clone());
        }
        match self.capture(watch, false) {
            Ok(new) => {
                if outside {
                    self.external.extend(
                        pairs(&self.last, &new)
                            .filter(|&(_, old, new)| {
                                old.map(|seen| &seen.slot) != new.map(|seen| &seen.slot)
                                    || replaced(old, new)
                            })
                            .map(|(path, ..)| path.to_owned()),
                    );
                }
                self.last = Arc::new(new);
                Ok(())
            }
            Err(why) => {
                self.failed = Some(why.clone());
                Err(why)
            }
        }
    }

    fn capture(&mut self, watch: &Watch<'_>, first: bool) -> Result<Tree, String> {
        self.git.check_merge()?;
        self.check_root().map_err(|_| CAPTURE_FAILED)?;
        let before = index_stamp(self.git.index())?;
        if before != self.index_stamp {
            if first {
                return Err(CAPTURE_FAILED.into());
            }
            self.read_index(watch)?;
        }
        let path = Path::new("");
        let mut scope = Scope::new(path, self.git.ignore_rules()?);
        if first {
            scope.check = self.git.freeze_ignores(watch.end, watch.cancel)?;
        }
        let raw = unix::open(self.state.join("raw"), DIRECTORY, Mode::empty())
            .map_err(|_| CAPTURE_FAILED)?;
        let mut scan = Scan {
            keep: self,
            raw,
            nested_known: BTreeSet::new(),
            nested_dirs: BTreeSet::new(),
            first,
            watch,
            tree: Tree::new(),
            directories: BTreeMap::new(),
            count: 0,
        };
        let directory = unix::openat(&*scan.keep.root, ".", DIRECTORY, Mode::empty())
            .map_err(|_| CAPTURE_FAILED)?;
        let root_ignored = if first && !scope.rules.at_root() {
            scope.ignored(path, true, watch)?
        } else {
            self.root_ignored
        };
        let stamp = unix::fstat(&directory)
            .map(Stamp::from)
            .map_err(|_| CAPTURE_FAILED)?;
        scan.walk(&directory, path, stamp, false, root_ignored, &mut scope)?;
        for (path, link) in &scan.keep.links {
            if !scan.tree.contains_key(path.as_path()) && scan.keep.known.contains(path) {
                scan.tree.insert(
                    Arc::from(path.as_path()),
                    Seen {
                        slot: Slot::Nested(Some(link.clone()), None, None),
                        stamp: Stamp([0; 9]),
                    },
                );
            }
        }
        if index_stamp(scan.keep.git.index())? != before {
            return Err(CAPTURE_FAILED.into());
        }
        scan.keep.check_root().map_err(|_| CAPTURE_FAILED)?;
        let Scan {
            tree,
            directories,
            nested_known,
            nested_dirs,
            ..
        } = scan;
        self.known.extend(nested_known);
        self.known_dirs.extend(nested_dirs);
        self.directories = directories;
        self.root_ignored = root_ignored;
        Ok(tree)
    }

    fn check_root(&self) -> io::Result<()> {
        let named = files::folder(&self.folder)?;
        if identity(&self.root)? != identity(&named)? {
            return Err(io::Error::other(CAPTURE_FAILED));
        }
        Ok(())
    }

    fn save(&mut self, watch: &Watch<'_>) -> Result<Mark, String> {
        let delta: Vec<_> = differences(&self.staged, &self.last).collect();
        if delta.is_empty()
            && let Some(mark) = &self.staged_mark
            && pairs(&self.staged, &self.last).all(|(_, old, new)| {
                old.and_then(Seen::directory_mode) == new.and_then(Seen::directory_mode)
            })
        {
            return Ok(mark.clone());
        }
        let mut deletes = Vec::new();
        let mut installs = Vec::new();
        let mut wanted = BTreeSet::new();
        for (path, old, new) in delta {
            watch.check().map_err(|_| CAPTURE_FAILED)?;
            if let Some(Slot::File(blob)) = new {
                installs.push((path, blob));
                if !self.object_ids.contains_key(&blob.hash) {
                    wanted.insert(blob.hash.clone());
                }
            } else if matches!(old, Some(Slot::File(_))) {
                deletes.push(path);
            }
        }

        let run = |args: &[&str], input: &[u8]| self.git.run(args, input, watch.end, watch.cancel);
        let mut commit = self.staged_commit.clone();
        let git_tree = if deletes.is_empty()
            && installs.is_empty()
            && let Some(saved) = self
                .staged_mark
                .as_ref()
                .and_then(|mark| self.marks.get(&mark.0))
        {
            saved.git_tree.clone()
        } else {
            let mut commands = Vec::new();
            writeln!(
                commands,
                "commit refs/heads/files\nmark :{}\ncommitter <> 0 +0000\ndata 0",
                wanted.len() + 1,
            )
            .map_err(|_| CAPTURE_FAILED)?;
            if let Some(parent) = &commit {
                writeln!(commands, "from {parent}").map_err(|_| CAPTURE_FAILED)?;
            } else {
                commands.extend_from_slice(b"deleteall\n");
            }
            let new_ids: BTreeMap<_, _> = wanted
                .iter()
                .enumerate()
                .map(|(at, hash)| (hash, at + 1))
                .collect();
            // Removing old paths first lets a file and a directory trade places.
            for path in deletes {
                commands.extend_from_slice(b"D ");
                import_path(&mut commands, path)?;
            }
            for (path, blob) in installs {
                let mode = if blob.mode & 0o100 == 0 {
                    "100644"
                } else {
                    "100755"
                };
                if let Some(id) = self.object_ids.get(&blob.hash) {
                    write!(commands, "M {mode} {id} ")
                } else {
                    let id = new_ids.get(&blob.hash).ok_or(CAPTURE_FAILED)?;
                    write!(commands, "M {mode} :{id} ")
                }
                .map_err(|_| CAPTURE_FAILED)?;
                import_path(&mut commands, path)?;
            }
            commands.push(b'\n');
            let mut ids = self.git.import_files(
                &self.state,
                wanted.iter().map(AsRef::as_ref),
                &commands,
                watch.end,
                watch.cancel,
            )?;
            let tip = ids.pop().ok_or(CAPTURE_FAILED)?;
            if wanted.len() != ids.len() {
                return Err(CAPTURE_FAILED.into());
            }
            self.object_ids.extend(wanted.into_iter().zip(ids));
            let tree = run(&["rev-parse", "--verify", &format!("{tip}^{{tree}}")], &[])?;
            commit = Some(tip);
            KeptGit::object(&tree)?.to_owned()
        };

        // Git's file modes only record execution. Keep the actual permissions and directory
        // layout with the tree, including metadata for paths we cannot restore.
        let mut manifest = Vec::new();
        for (path, seen) in self.last.iter() {
            watch.check().map_err(|_| CAPTURE_FAILED)?;
            serde_json::to_writer(
                &mut manifest,
                &SavedSlot(
                    path.as_os_str().as_bytes(),
                    &seen.slot,
                    seen.directory_mode(),
                ),
            )
            .map_err(|_| CAPTURE_FAILED)?;
            manifest.push(b'\n');
        }
        let meta = run(&["hash-object", "-w", "--stdin"], &manifest)?;
        let meta = KeptGit::object(&meta)?;
        let tree = run(
            &["mktree"],
            format!("040000 tree {git_tree}\tfiles\n100644 blob {meta}\tstate\n").as_bytes(),
        )?;
        let name = KeptGit::object(&tree)?.to_owned();
        self.staged = self.last.clone();
        let mark = Mark(name.clone());
        self.staged_mark = Some(mark.clone());
        self.staged_commit = commit;
        self.marks.entry(name.clone()).or_insert_with(|| Saved {
            tree: self.last.clone(),
            git_tree,
        });
        Ok(mark)
    }
}

fn import_path(out: &mut Vec<u8>, path: &Path) -> Result<(), String> {
    out.push(b'"');
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'\\' | b'"' => out.extend_from_slice(&[b'\\', byte]),
            b' '..=b'~' => out.push(byte),
            _ => write!(out, "\\{byte:03o}").map_err(|_| CAPTURE_FAILED)?,
        }
    }
    out.extend_from_slice(b"\"\n");
    Ok(())
}

fn pairs<'a>(
    old: &'a Tree,
    new: &'a Tree,
) -> impl Iterator<Item = (&'a Path, Option<&'a Seen>, Option<&'a Seen>)> {
    use std::cmp::Ordering::{Equal, Greater, Less};
    let mut old = old.iter().peekable();
    let mut new = new.iter().peekable();
    std::iter::from_fn(move || match (old.peek(), new.peek()) {
        (Some((a, _)), Some((b, _))) => match a.cmp(b) {
            Equal => old
                .next()
                .zip(new.next())
                .map(|((path, old), (_, new))| (path.as_ref(), Some(old), Some(new))),
            Less => old
                .next()
                .map(|(path, old)| (path.as_ref(), Some(old), None)),
            Greater => new
                .next()
                .map(|(path, new)| (path.as_ref(), None, Some(new))),
        },
        (Some(_), None) => old
            .next()
            .map(|(path, old)| (path.as_ref(), Some(old), None)),
        (None, Some(_)) => new
            .next()
            .map(|(path, new)| (path.as_ref(), None, Some(new))),
        (None, None) => None,
    })
}

fn differences<'a>(
    old: &'a Tree,
    new: &'a Tree,
) -> impl Iterator<Item = (&'a Path, Option<&'a Slot>, Option<&'a Slot>)> {
    pairs(old, new).filter_map(|(path, old, new)| {
        let old = old.map(|seen| &seen.slot);
        let new = new.map(|seen| &seen.slot);
        (old != new).then_some((path, old, new))
    })
}

fn replaced(old: Option<&Seen>, new: Option<&Seen>) -> bool {
    let (Some(old), Some(new)) = (old, new) else {
        return false;
    };
    match (&old.slot, &new.slot) {
        (Slot::File(_), Slot::File(_)) => old.stamp != new.stamp,
        (Slot::Directory, Slot::Directory) => old.stamp.identity() != new.stamp.identity(),
        _ => false,
    }
}

fn ordinary_change(old: Option<&Slot>, new: Option<&Slot>) -> bool {
    [old, new]
        .into_iter()
        .flatten()
        .any(|slot| *slot != Slot::Directory)
}

fn stat(folder: &OwnedFd, name: &OsStr) -> io::Result<Stat> {
    Ok(unix::statat(folder, name, AtFlags::SYMLINK_NOFOLLOW)?)
}

fn identity(folder: &OwnedFd) -> io::Result<Identity> {
    let stat = unix::fstat(folder)?;
    Ok([stat.st_dev.into(), stat.st_ino.into()])
}

fn index_stamp(path: &Path) -> Result<Option<Stamp>, String> {
    match unix::statat(unix::CWD, path, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(s) => Ok(Some(s.into())),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(_) => Err(CAPTURE_FAILED.into()),
    }
}

fn git_path(path: &Path) -> bool {
    path.components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
}

struct Scan<'a> {
    keep: &'a Keep,
    raw: OwnedFd,
    nested_known: BTreeSet<PathBuf>,
    nested_dirs: BTreeSet<PathBuf>,
    first: bool,
    watch: &'a Watch<'a>,
    tree: Tree,
    directories: BTreeMap<PathBuf, Arc<Listing>>,
    count: usize,
}

struct Scope {
    at: PathBuf,
    rules: IgnoreRules,
    check: Option<IgnoreCheck>,
    require_clean: bool,
}

impl Scope {
    fn new(at: &Path, rules: IgnoreRules) -> Self {
        Self {
            at: at.to_owned(),
            rules,
            check: None,
            require_clean: false,
        }
    }

    fn local<'b>(&self, path: &'b Path) -> Result<&'b Path, String> {
        path.strip_prefix(&self.at)
            .map_err(|_| CAPTURE_FAILED.into())
    }

    fn ignored(&mut self, path: &Path, directory: bool, watch: &Watch<'_>) -> Result<bool, String> {
        let local = self.local(path)?;
        if self.check.is_none() {
            self.check = Some(self.rules.checker()?);
        }
        self.check.as_mut().ok_or(CAPTURE_FAILED)?.ignored(
            local,
            directory,
            watch.end,
            watch.cancel,
        )
    }
}

impl Scan<'_> {
    fn listing(
        &mut self,
        parent: &OwnedFd,
        relative: &Path,
        stamp: Stamp,
        ignored: bool,
        scope: &mut Scope,
    ) -> Result<Arc<Listing>, String> {
        if let Some(old) = self.keep.directories.get(relative)
            && old.reusable
            && old.stamp == stamp
        {
            return Ok(old.clone());
        }
        if self.first && !ignored {
            let name = OsStr::new(".gitignore");
            let rule = match unix::openat(parent, name, OFlags::RDONLY | NOFOLLOW, Mode::empty()) {
                Ok(rule) => Some(File::from(rule)),
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => None,
                Err(_) => return Err(CAPTURE_FAILED.into()),
            };
            if let Some(mut rule) = rule
                && rule.metadata().map_err(|_| CAPTURE_FAILED)?.is_file()
            {
                let before = unix::fstat(&rule)
                    .map(Stamp::from)
                    .map_err(|_| CAPTURE_FAILED)?;
                let folder = scope.rules.directory(scope.local(relative)?);
                fs::create_dir_all(&folder).map_err(|_| CAPTURE_FAILED)?;
                let mut frozen = File::create(folder.join(name)).map_err(|_| CAPTURE_FAILED)?;
                digest(&mut rule, &mut frozen, Some(self.watch)).map_err(|_| CAPTURE_FAILED)?;
                if Stamp::from(stat(parent, name).map_err(|_| CAPTURE_FAILED)?) != before {
                    return Err(CAPTURE_FAILED.into());
                }
            }
        }
        let mut entries = Vec::new();
        let mut excluded = false;
        let mut has_git = false;
        let old = self.keep.directories.get(relative).cloned();
        let reusable = stamp.reusable_listing();
        for entry in Dir::read_from(parent).map_err(|_| CAPTURE_FAILED)? {
            self.watch.check().map_err(|_| CAPTURE_FAILED)?;
            let entry = entry.map_err(|_| CAPTURE_FAILED)?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if matches!(name.as_bytes(), b"." | b"..") {
                continue;
            }
            if name.eq_ignore_ascii_case(".git") {
                excluded = true;
                has_git = true;
                continue;
            }
            let path = relative.join(name);
            let tracked = self.keep.known.contains(&path) || self.nested_known.contains(&path);
            let ancestor = self.keep.known_dirs.contains(&path) || self.nested_dirs.contains(&path);
            let directory = match entry.file_type() {
                FileType::Directory => true,
                FileType::Unknown => stat(parent, name)
                    .map(|info| FileType::from_raw_mode(info.st_mode) == FileType::Directory)
                    .map_err(|_| CAPTURE_FAILED)?,
                _ => false,
            };
            let cached = old.as_ref().and_then(|old| {
                old.entries
                    .binary_search_by(|entry| entry.name.as_os_str().cmp(name))
                    .ok()
                    .map(|index| &old.entries[index])
                    .filter(|entry| entry.directory == directory)
            });
            let ignored = if let Some(cached) = cached {
                cached.ignored
            } else {
                ignored || (!tracked || directory) && scope.ignored(&path, directory, self.watch)?
            };
            if tracked || ancestor && directory || !ignored {
                entries.push(Listed {
                    name: name.to_owned(),
                    path: path.into(),
                    directory,
                    ignored,
                });
            } else {
                excluded = true;
            }
        }
        entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Ok(Arc::new(Listing {
            stamp,
            reusable,
            entries,
            excluded,
            has_git,
            ignored,
        }))
    }

    fn walk(
        &mut self,
        parent: &OwnedFd,
        relative: &Path,
        stamp: Stamp,
        nested: bool,
        ignored: bool,
        scope: &mut Scope,
    ) -> Result<(), String> {
        let listing = self.listing(parent, relative, stamp, ignored, scope)?;
        for Listed {
            name,
            path,
            directory,
            ignored,
        } in &listing.entries
        {
            self.watch.check().map_err(|_| CAPTURE_FAILED)?;
            let child = directory
                .then(|| unix::openat(parent, name, DIRECTORY, Mode::empty()))
                .transpose()
                .map_err(|_| CAPTURE_FAILED)?;
            let info = match &child {
                Some(child) => unix::fstat(child).map_err(|_| CAPTURE_FAILED)?,
                None => stat(parent, name).map_err(|_| CAPTURE_FAILED)?,
            };
            let stamp = Stamp::from(info);
            let kind = FileType::from_raw_mode(info.st_mode);
            if *directory != (kind == FileType::Directory) {
                return Err(CAPTURE_FAILED.into());
            }
            if kind != FileType::Directory {
                if scope.require_clean && !self.nested_known.contains(path.as_ref()) {
                    return Err(CHANGED_SUBMODULE.into());
                }
                self.count += 1;
                if self.count > KEEP_FILES {
                    return Err(FILE_LIMIT.into());
                }
            }
            let link = self.keep.links.get(path.as_ref());
            let private =
                self.keep.private.as_ref().is_some_and(|private| {
                    private.protects(info.st_dev as u64, info.st_ino as u64)
                });
            let slot = if let Some(child) = child {
                let marker = if self
                    .keep
                    .directories
                    .get(path.as_ref())
                    .is_none_or(|old| old.stamp != stamp || old.has_git)
                {
                    match stat(&child, OsStr::new(".git")) {
                        Ok(s) => Some(s),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                        Err(_) => return Err(CAPTURE_FAILED.into()),
                    }
                } else {
                    None
                };
                let repo = link.is_some() || marker.is_some();
                if repo && scope.require_clean && !self.nested_known.contains(path.as_ref()) {
                    return Err(CHANGED_SUBMODULE.into());
                }
                let was_repo = matches!(slot(&self.keep.original, path), Some(Slot::Nested(..)));
                let head = if let (Some(link), Some(marker)) = (link, marker) {
                    if !matches!(
                        FileType::from_raw_mode(marker.st_mode),
                        FileType::Directory | FileType::RegularFile
                    ) {
                        return Err(CHANGED_SUBMODULE.into());
                    }
                    Some(self.keep.git.submodule(
                        &self.keep.folder.join(path),
                        link,
                        self.first,
                        self.watch.end,
                        self.watch.cancel,
                    )?)
                } else {
                    None
                };
                let before = self.tree.len();
                if self.first
                    && marker.is_some_and(|info| {
                        matches!(
                            FileType::from_raw_mode(info.st_mode),
                            FileType::Directory | FileType::RegularFile
                        )
                    })
                    && let Some(tracked) =
                        self.keep
                            .git
                            .freeze_nested(path, self.watch.end, self.watch.cancel)?
                {
                    for member in tracked {
                        let member = path.join(member);
                        self.nested_dirs
                            .extend(ancestors(&member).map(Path::to_owned));
                        self.nested_known.insert(member);
                    }
                }
                if self.first || was_repo || !repo {
                    let mut rules = None;
                    if marker.is_some() || was_repo {
                        let saved = self.keep.git.nested_rules(path);
                        if saved.exists() {
                            let mut scope = Scope::new(path, saved);
                            scope.require_clean = self.first && link.is_some();
                            rules = Some(scope);
                        }
                    }
                    let child_ignored = *ignored && rules.is_none();
                    self.walk(
                        &child,
                        path,
                        stamp.clone(),
                        nested || repo || was_repo,
                        child_ignored,
                        rules.as_mut().unwrap_or(scope),
                    )?;
                }
                let empty_at_start = if self.first {
                    !ignored
                        && self
                            .directories
                            .get(path.as_ref())
                            .is_some_and(|listing| listing.entries.is_empty() && !listing.excluded)
                } else {
                    slot(&self.keep.original, path) == Some(&Slot::Directory)
                };
                if repo || empty_at_start || self.tree.len() > before {
                    self.tree.insert(
                        path.clone(),
                        Seen {
                            slot: if repo {
                                Slot::Nested(link.cloned(), marker.map(Stamp::from), head)
                            } else {
                                Slot::Directory
                            },
                            stamp,
                        },
                    );
                }
                continue;
            } else if kind != FileType::RegularFile
                || info.st_nlink != 1
                || nested
                || link.is_some()
                || private
            {
                Slot::Protected(stamp.clone())
            } else if let Some(Seen {
                slot: Slot::File(blob),
                stamp: old,
            }) = self.keep.last.get(path.as_ref())
                && old == &stamp
            {
                Slot::File(blob.clone())
            } else if private_path(path)
                || self.first && !self.keep.known.contains(path.as_ref())
                || matches!(
                    slot(&self.keep.original, path),
                    Some(Slot::Protected(_) | Slot::Nested(..))
                )
            {
                Slot::Protected(stamp.clone())
            } else {
                Slot::File(
                    self.copy(parent, name, &stamp)
                        .map_err(|_| CAPTURE_FAILED)?,
                )
            };
            self.tree.insert(path.clone(), Seen { slot, stamp });
        }
        self.directories.insert(relative.to_owned(), listing);
        Ok(())
    }

    fn copy(&self, parent: &OwnedFd, name: &OsStr, stamp: &Stamp) -> io::Result<Blob> {
        let mut file = open_file(parent, name, stamp)?.take(stamp.size()?);
        let incoming = ".incoming";
        let mut copy = File::from(unix::openat(
            &self.raw,
            incoming,
            NOFOLLOW | OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC,
            Mode::from_bits_truncate(0o600),
        )?);
        let hash = digest(&mut file, &mut copy, Some(self.watch))?;
        if Stamp::from(stat(parent, name)?) != *stamp {
            return Err(io::Error::other(CAPTURE_FAILED));
        }
        match unix::renameat_with(
            &self.raw,
            incoming,
            &self.raw,
            hash.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {}
            Err(rustix::io::Errno::EXIST) => unix::unlinkat(&self.raw, incoming, AtFlags::empty())?,
            Err(error) => return Err(error.into()),
        }
        Ok(Blob {
            hash: hash.into(),
            mode: stamp.permissions(),
        })
    }
}

fn open_file(parent: &OwnedFd, name: &OsStr, want: &Stamp) -> io::Result<File> {
    let file = File::from(unix::openat(
        parent,
        name,
        OFlags::RDONLY | NOFOLLOW,
        Mode::empty(),
    )?);
    if Stamp::from(unix::fstat(&file)?) != *want {
        return Err(io::Error::other(PROTECTED));
    }
    Ok(file)
}

fn digest(
    read: &mut impl Read,
    out: &mut impl Write,
    watch: Option<&Watch<'_>>,
) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        if let Some(watch) = watch {
            watch.check()?;
        }
        let n = read.read(&mut buffer)?;
        if n == 0 {
            return Ok(format!("{:x}", hash.finalize()));
        }
        hash.update(&buffer[..n]);
        out.write_all(&buffer[..n])?;
    }
}

fn absolute_storage(storage: &Path) -> io::Result<PathBuf> {
    match storage.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = storage
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            let name = storage.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            Ok(absolute_storage(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

fn home_for(folder: &Path, storage: &Path) -> PathBuf {
    let key = Sha256::digest(folder.as_os_str().as_bytes());
    storage.join(format!("{HOME_PREFIX}{key:x}"))
}

fn active_state(active: &Path) -> io::Result<Option<PathBuf>> {
    let home = active.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let home_fd = match private_home(home) {
        Ok(fd) => fd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let file = match unix::openat(home_fd, ACTIVE, OFlags::RDONLY | NOFOLLOW, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut name = Vec::new();
    file.take(HOME_PREFIX.len() as u64 + 65)
        .read_to_end(&mut name)?;
    if !name
        .strip_prefix(HOME_PREFIX.as_bytes())
        .is_some_and(|key| key.len() == 64 && key.iter().all(u8::is_ascii_hexdigit))
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let storage = home.parent().ok_or(io::ErrorKind::InvalidInput)?;
    Ok(Some(storage.join(OsStr::from_bytes(&name)).join(MESSAGE)))
}

fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
    {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

struct Lease(OwnedFd);

impl Lease {
    fn lock(fd: OwnedFd) -> io::Result<Self> {
        unix::flock(&fd, FlockOperation::NonBlockingLockExclusive)?;
        Ok(Self(fd))
    }
}

impl Deref for Lease {
    type Target = OwnedFd;

    fn deref(&self) -> &OwnedFd {
        &self.0
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A Git child may still have a copy of the descriptor until it starts.
        let _ = unix::flock(&self.0, FlockOperation::Unlock);
    }
}

fn private_home(home: &Path) -> io::Result<OwnedFd> {
    let fd = unix::open(home, DIRECTORY, Mode::empty())?;
    let info = unix::fstat(&fd)?;
    if info.st_mode & 0o777 != 0o700 || info.st_uid != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other(UNSAFE_STORAGE));
    }
    Ok(fd)
}

fn lock_home(home: &Path) -> io::Result<Lease> {
    Lease::lock(private_home(home)?)
}

fn project_lease(folder: &Path) -> io::Result<Lease> {
    Lease::lock(unix::openat(
        files::folder(folder)?,
        ".",
        DIRECTORY,
        Mode::empty(),
    )?)
}

const JOURNAL_NEXT: &str = "exchange.next";
const CREATED: &str = "created";
const OFFER: &str = "offer.json";
pub(super) const NO_OFFER: &str = "There is no other result to take back.";
const READY: &str = "ready";
const WRITING: &str = "writing";

#[derive(Deserialize, Serialize)]
struct Offer {
    /// Another chat in the same folder does not take back the work of this one.
    by: String,
    /// Exchanged together with the files, so that they are right also after NUVO was ended.
    names: [String; 2],
    root: Identity,
    start: String,
    current: String,
    other: String,
    known: Vec<Vec<u8>>,
    root_ignored: bool,
    observed: Vec<(Vec<u8>, Stamp)>,
    exchange: Option<String>,
}

impl Offer {
    fn read(state: &Path) -> io::Result<Self> {
        Ok(serde_json::from_reader(io::BufReader::new(File::open(
            state.join(OFFER),
        )?))?)
    }

    fn write(&self, state: &Path, step: &mut Step<'_>) -> io::Result<()> {
        replace_record(&state.join(OFFER), step, |file| {
            Ok(serde_json::to_writer(file, self)?)
        })
    }

    fn baseline(&self, state: &Tree) -> Result<Tree, String> {
        let mut tree = Tree::new();
        for (name, stamp) in &self.observed {
            if !valid_relative(name) {
                return Err(CAPTURE_FAILED.into());
            }
            let path = relative(name);
            let slot = match slot(state, path) {
                Some(slot) => slot.clone(),
                None if stamp.is_dir() => Slot::Directory,
                None => return Err(CAPTURE_FAILED.into()),
            };
            tree.insert(
                Arc::from(path),
                Seen {
                    slot,
                    stamp: stamp.clone(),
                },
            );
        }
        if state
            .iter()
            .any(|(path, seen)| seen.slot != Slot::Directory && !tree.contains_key(path))
        {
            return Err(CAPTURE_FAILED.into());
        }
        Ok(tree)
    }
}

fn replace_record(
    path: &Path,
    step: &mut Step<'_>,
    write: impl FnOnce(&mut io::BufWriter<&File>) -> io::Result<()>,
) -> io::Result<()> {
    let next = path.with_extension("next");
    match fs::remove_file(&next) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&next)?;
    let mut out = io::BufWriter::new(&file);
    write(&mut out)?;
    out.flush()?;
    file.sync_all()?;
    step()?;
    fs::rename(next, path)?;
    File::open(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
    step()
}

/// Exchange the two saved results, even when the original chat has closed. Says whose is in the
/// project now.
pub(crate) fn swap(
    folder: &Path,
    storage: &Path,
    by: &str,
    end: Instant,
    cancel: &AtomicBool,
) -> Result<String, Refused> {
    swap_with_step(folder, storage, by, &Watch { end, cancel }, &mut || Ok(()))
}

fn swap_with_step(
    folder: &Path,
    storage: &Path,
    by: &str,
    watch: &Watch<'_>,
    step: &mut Step<'_>,
) -> Result<String, Refused> {
    let fail = |why: String| Refused::new(why, Vec::new());
    let folder = folder
        .canonicalize()
        .map_err(|_| fail(CAPTURE_FAILED.into()))?;
    let storage = absolute_storage(storage).map_err(|_| fail(UNSAFE_STORAGE.into()))?;
    let state = home_for(&folder, &storage).join(MESSAGE);
    if !state.join(OFFER).exists() {
        return Err(fail(NO_OFFER.into()));
    }
    let mut keep = Keep::open(&folder, &storage, watch, true).map_err(fail)?;
    let read = || {
        Offer::read(&state).map_err(|error| {
            fail(
                if error.kind() == io::ErrorKind::NotFound {
                    NO_OFFER
                } else {
                    EXCHANGE_FAILED
                }
                .into(),
            )
        })
    };
    if read()?.by != by {
        return Err(fail(NO_OFFER.into()));
    }
    if pending_exchange(&state)
        && let Some(conflicts) =
            resume_exchange(&keep.folder, &keep.root, &state, step).map_err(exchange_refused)?
    {
        return if conflicts.is_empty() {
            Ok(read()?.names[0].clone())
        } else {
            Err(Refused::new(
                OUTSIDE_CHANGE,
                conflicts.into_iter().collect(),
            ))
        };
    }
    let offer = read()?;
    if identity(&keep.root).map_err(|_| fail(EXCHANGE_FAILED.into()))? != offer.root {
        return Err(fail(EXCHANGE_FAILED.into()));
    }
    if !offer.known.iter().all(|path| valid_relative(path)) {
        return Err(fail(CAPTURE_FAILED.into()));
    }
    keep.set_known(
        offer
            .known
            .iter()
            .map(|path| relative(path).to_owned())
            .collect(),
    );
    keep.root_ignored = offer.root_ignored;
    keep.read_index(watch).map_err(fail)?;
    keep.original = keep.load_mark(&offer.start, watch).map_err(fail)?;
    let current = keep.load_mark(&offer.current, watch).map_err(fail)?;
    keep.last = Arc::new(offer.baseline(&current).map_err(fail)?);
    let target = keep.load_mark(&offer.other, watch).map_err(fail)?;
    keep.exchange_to(&target, watch, step, OfferChange::Swap)?;
    Ok(offer.names[1].clone())
}

#[derive(Clone, Deserialize, Serialize)]
struct Edit {
    path: Vec<u8>,
    old: Option<Blob>,
    new: Option<Blob>,
}

#[derive(Clone, Deserialize, Serialize)]
enum Action {
    File(Edit),
    Directory {
        path: Vec<u8>,
        remove: Option<Identity>,
        #[serde(default)]
        mode: Option<u32>,
        #[serde(default)]
        cleanup: Cleanup,
    },
}

impl Action {
    fn path(&self) -> &Path {
        relative(match self {
            Self::File(edit) => &edit.path,
            Self::Directory { path, .. } => path,
        })
    }

    fn undo(&self, created: Option<Identity>) -> Self {
        match self {
            Self::File(edit) => Self::File(Edit {
                path: edit.path.clone(),
                old: edit.new.clone(),
                new: edit.old.clone(),
            }),
            Self::Directory { path, mode, .. } => Self::Directory {
                path: path.clone(),
                remove: created,
                mode: *mode,
                cleanup: Cleanup::Required,
            },
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
enum Cleanup {
    #[default]
    Required,
    IfEmpty,
    Keep,
}

#[derive(Deserialize, Serialize)]
struct Journal {
    root: Identity,
    id: String,
    actions: Vec<Action>,
    #[serde(default)]
    offer: OfferChange,
    #[serde(default)]
    rollback: bool,
}

#[derive(Clone, Copy, Default, Deserialize, Eq, PartialEq, Serialize)]
enum OfferChange {
    #[default]
    None,
    Swap,
    Refresh,
}

fn bytes(path: &Path) -> Vec<u8> {
    path.as_os_str().as_bytes().to_vec()
}

fn relative(name: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(name))
}

fn safe_relative(name: &[u8]) -> bool {
    valid_relative(name) && !private_path(relative(name))
}

fn valid_relative(name: &[u8]) -> bool {
    !name.is_empty()
        && name
            .split(|b| *b == b'/')
            .all(|p| !matches!(p, b"" | b"." | b".."))
        && !name.contains(&0)
        && !git_path(relative(name))
}

fn valid_blob(blob: &Blob) -> bool {
    blob.hash.len() == 64 && blob.hash.bytes().all(|b| b.is_ascii_hexdigit()) && blob.mode <= 0o7777
}

fn blob(slot: Option<&Slot>) -> Option<&Blob> {
    match slot {
        Some(Slot::File(blob)) => Some(blob),
        _ => None,
    }
}

fn slot<'a>(tree: &'a Tree, path: &Path) -> Option<&'a Slot> {
    tree.get(path).map(|item| &item.slot)
}

fn ancestors(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .take_while(|p| !p.as_os_str().is_empty())
}

impl Keep {
    fn exchange(
        &mut self,
        to: &Mark,
        watch: &Watch<'_>,
        step: &mut dyn FnMut() -> io::Result<()>,
    ) -> Result<(), Refused> {
        let target = self
            .marks
            .get(&to.0)
            .ok_or_else(|| Refused::new(CAPTURE_FAILED, Vec::new()))?
            .tree
            .clone();
        self.exchange_to(&target, watch, step, OfferChange::None)
    }

    fn exchange_to(
        &mut self,
        target: &Tree,
        watch: &Watch<'_>,
        step: &mut Step<'_>,
        offer: OfferChange,
    ) -> Result<(), Refused> {
        let fail = |why| Refused::new(why, Vec::new());
        if self.inside_call || pending_exchange(&self.state) {
            return Err(fail(EXCHANGE_FAILED));
        }
        self.observe(watch, true)
            .map_err(|why| Refused::new(why, Vec::new()))?;
        if !self.external.is_empty() {
            return Err(Refused::new(
                OUTSIDE_CHANGE,
                self.external.iter().cloned().collect(),
            ));
        }

        let mut deletes = Vec::new();
        let mut installs = Vec::new();
        let mut protected = BTreeSet::new();
        let mut remove = BTreeSet::new();
        let mut create = BTreeSet::new();
        let mut directory_replacements = BTreeSet::new();
        for (path, old, new) in differences(&self.last, target) {
            if new == Some(&Slot::Directory) && !self.directories.contains_key(path) {
                if private_path(path) {
                    protected.insert(path.to_owned());
                } else {
                    create.insert(path);
                }
            }
            if !ordinary_change(old, new) {
                continue;
            }
            if ![old, new]
                .into_iter()
                .flatten()
                .all(|s| matches!(s, Slot::File(_) | Slot::Directory))
            {
                protected.insert(path.to_owned());
                continue;
            }
            let (old_file, new_file) = (blob(old), blob(new));
            let edit = Action::File(Edit {
                path: bytes(path),
                old: old_file.cloned(),
                new: new_file.cloned(),
            });
            if new_file.is_none() {
                remove
                    .extend(ancestors(path).filter(|p| slot(target, p) != Some(&Slot::Directory)));
                deletes.push(edit);
            } else {
                create.extend(ancestors(path).filter(|p| !self.directories.contains_key(*p)));
                if self.directories.contains_key(path) {
                    directory_replacements.insert(path);
                }
                installs.push(edit);
            }
        }
        for (path, seen) in &*self.last {
            if ancestors(path).any(|p| directory_replacements.contains(p)) {
                match seen.slot {
                    Slot::Directory => {
                        remove.insert(path.as_ref());
                    }
                    Slot::File(_) => {}
                    _ => {
                        protected.insert(path.as_ref().to_owned());
                    }
                }
            }
        }
        remove.extend(directory_replacements.iter().copied());
        let deleted_paths: BTreeSet<_> = deletes.iter().map(Action::path).collect();
        // An ignored entry may keep its directory. Only a file that needs that path can block.
        let required = |path: &Path| {
            directory_replacements.contains(path)
                || ancestors(path).any(|p| directory_replacements.contains(p))
        };
        for path in remove.iter().copied().filter(|path| required(path)) {
            let listing = self
                .directories
                .get(path)
                .ok_or_else(|| fail(EXCHANGE_FAILED))?;
            if listing.ignored
                || listing.excluded
                || listing.entries.iter().any(|entry| {
                    !deleted_paths.contains(entry.path.as_ref())
                        && !remove.contains(entry.path.as_ref())
                })
            {
                protected.insert(path.to_owned());
            }
        }
        if !protected.is_empty() {
            return Err(Refused::new(PROTECTED, protected.into_iter().collect()));
        }
        if deletes.is_empty()
            && create.is_empty()
            && installs.is_empty()
            && offer == OfferChange::None
        {
            return Ok(());
        }
        let mut actions = deletes;
        for path in remove.into_iter().rev() {
            let seen = self
                .directories
                .get(path)
                .ok_or_else(|| fail(EXCHANGE_FAILED))?;
            actions.push(Action::Directory {
                path: bytes(path),
                remove: Some(seen.stamp.identity()),
                mode: Some(seen.stamp.permissions()),
                cleanup: if required(path) {
                    Cleanup::Required
                } else if seen.ignored || seen.excluded {
                    Cleanup::Keep
                } else {
                    Cleanup::IfEmpty
                },
            });
        }
        actions.extend(create.iter().copied().map(|path| Action::Directory {
            path: bytes(path),
            remove: None,
            mode: target.get(path).and_then(Seen::directory_mode),
            cleanup: Cleanup::Required,
        }));
        actions.extend(installs);
        let journal = Journal {
            root: identity(&self.root).map_err(|_| fail(EXCHANGE_FAILED))?,
            id: unique(),
            actions,
            offer,
            rollback: false,
        };
        let state = self.state.clone();
        let folder = self.folder.clone();
        let root = self.root.try_clone().map_err(|_| fail(EXCHANGE_FAILED))?;
        let exchange = Exchange {
            state: &state,
            folder: &folder,
            root: &root,
            journal: &journal,
        };
        exchange.check_folders(&create, watch).map_err(|error| {
            let why = ReadOnlyFolder::in_error(&error).map_or_else(
                || EXCHANGE_FAILED.into(),
                |folder| format!("NUVO changed nothing: {folder}"),
            );
            Refused::new(why, Vec::new())
        })?;
        journal
            .prepare(&state, watch, step)
            .map_err(|_| fail(EXCHANGE_FAILED))?;
        let settle = AtomicBool::new(false);
        let watch = Watch {
            end: watch.end,
            cancel: &settle,
        };
        let result = exchange.install(step, |undo| {
            // Once the journal is published, cancellation waits for a consistent project.
            match self.capture(&watch, false) {
                Ok(now) => {
                    journal.verify(&self.last, &now, undo)?;
                    self.last = Arc::new(now);
                    Ok(())
                }
                Err(why) => {
                    self.failed = Some(why.clone());
                    Err(Refused::new(why, Vec::new()))
                }
            }
        });
        if let Err(refused) = &result {
            self.external.extend(refused.files.iter().cloned());
        }
        result
    }
}

impl Journal {
    fn verify(&self, prior: &Tree, now: &Tree, undo: &[Action]) -> Result<(), Refused> {
        let edits: BTreeMap<_, _> = self
            .edits()
            .map(|edit| (relative(&edit.path), edit))
            .collect();
        let mut dirs: BTreeSet<_> = self
            .actions
            .iter()
            .filter(|action| matches!(action, Action::Directory { .. }))
            .map(Action::path)
            .collect();
        let mut external: BTreeSet<_> = pairs(prior, now)
            .filter(|(path, old, new)| {
                !edits.contains_key(path) && !dirs.contains(path) && replaced(*old, *new)
            })
            .map(|(path, ..)| path.to_owned())
            .collect();
        dirs.extend(edits.keys().flat_map(|path| ancestors(path)));
        for (path, old, seen) in differences(prior, now) {
            let expected = if let Some(edit) = edits.get(path) {
                blob(seen) == edit.new.as_ref()
                    && (edit.new.is_some() || seen.is_none() || seen == Some(&Slot::Directory))
            } else {
                dirs.contains(path) && !ordinary_change(old, seen)
            };
            if !expected {
                external.insert(path.to_owned());
            }
        }
        for (path, edit) in edits {
            let seen = slot(now, path);
            if blob(seen) != edit.new.as_ref()
                || edit.new.is_none() && !matches!(seen, None | Some(Slot::Directory))
            {
                external.insert(path.to_owned());
            }
        }
        let mut missing_folder = false;
        for action in undo {
            if let Action::Directory {
                remove: Some(created),
                mode,
                ..
            } = action
                && !now.get(action.path()).is_some_and(|seen| {
                    seen.slot == Slot::Directory
                        && seen.stamp.identity() == *created
                        && mode.is_none_or(|mode| seen.stamp.permissions() == mode)
                })
            {
                missing_folder |= !now.contains_key(action.path());
                external.insert(action.path().to_owned());
            }
        }
        if external.is_empty() {
            Ok(())
        } else {
            Err(Refused::new(
                if missing_folder {
                    MISSING_FOLDER
                } else {
                    OUTSIDE_CHANGE
                },
                external.into_iter().collect(),
            ))
        }
    }

    fn edits(&self) -> impl Iterator<Item = &Edit> {
        self.actions.iter().filter_map(|action| match action {
            Action::File(edit) => Some(edit),
            _ => None,
        })
    }

    fn valid(&self) -> bool {
        !self.id.is_empty()
            && self.id.len() <= 64
            && self.id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && self.edits().count() <= 2 * KEEP_FILES
            && self.edits().all(|edit| {
                edit.old != edit.new && [&edit.old, &edit.new].into_iter().flatten().all(valid_blob)
            }) && self.actions.iter().all(|action| {
            safe_relative(action.path().as_os_str().as_bytes())
                && !matches!(action, Action::Directory { mode: Some(mode), .. } if *mode > 0o7777)
        })
    }

    fn prepare(&self, state: &Path, watch: &Watch<'_>, step: &mut Step<'_>) -> io::Result<()> {
        if !self.valid() {
            return Err(io::Error::other(EXCHANGE_FAILED));
        }
        let raw = state.join("raw");
        let mut synced = BTreeSet::new();
        for blob in self
            .edits()
            .flat_map(|edit| [&edit.old, &edit.new])
            .flatten()
        {
            watch.check()?;
            if synced.insert(&blob.hash) {
                File::open(raw.join(blob.hash.as_ref()))?.sync_all()?;
            }
        }
        File::open(&raw)?.sync_all()?;
        File::open(state.parent().ok_or(io::ErrorKind::InvalidInput)?)?.sync_all()?;
        watch.check()?;
        self.publish(state, step)
    }

    fn publish(&self, state: &Path, step: &mut Step<'_>) -> io::Result<()> {
        let mut journal = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(state.join(JOURNAL_NEXT))?;
        serde_json::to_writer(&mut journal, self)?;
        journal.sync_all()?;
        step()?;
        fs::rename(state.join(JOURNAL_NEXT), state.join(JOURNAL))?;
        File::open(state)?.sync_all()?;
        step()
    }
}

type Step<'a> = dyn FnMut() -> io::Result<()> + 'a;

#[derive(Debug)]
struct ReadOnlyFolder(PathBuf);

impl ReadOnlyFolder {
    fn in_error(error: &io::Error) -> Option<&Self> {
        error.get_ref()?.downcast_ref()
    }
}

impl std::fmt::Display for ReadOnlyFolder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let folder = diff_name(&self.0.to_string_lossy());
        write!(
            f,
            "the folder {folder} is only for reading. Make it writable and try again."
        )
    }
}

impl std::error::Error for ReadOnlyFolder {}

fn exchange_refused(error: io::Error) -> Refused {
    let why = ReadOnlyFolder::in_error(&error).map_or_else(
        || EXCHANGE_FAILED.into(),
        |folder| format!("NUVO could not finish exchanging the files because {folder}"),
    );
    Refused::new(why, Vec::new())
}

struct Exchange<'a> {
    state: &'a Path,
    folder: &'a Path,
    root: &'a OwnedFd,
    journal: &'a Journal,
}

enum Applied {
    Changed(Option<Identity>),
    Already,
    Conflict,
}

impl Exchange<'_> {
    fn check_folders(&self, create: &BTreeSet<&Path>, watch: &Watch<'_>) -> io::Result<()> {
        let mut checked = BTreeSet::new();
        for action in &self.journal.actions {
            if matches!(
                action,
                Action::Directory {
                    cleanup: Cleanup::Keep,
                    ..
                }
            ) {
                continue;
            }
            let path = action.path();
            let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            // A folder we create stays writable until the files are in it.
            if !create.contains(folder) && checked.insert(folder) {
                watch.check()?;
                self.check_parent_access(path)?;
            }
        }
        Ok(())
    }

    fn install(
        &self,
        step: &mut Step<'_>,
        verify: impl FnOnce(&[Action]) -> Result<(), Refused>,
    ) -> Result<(), Refused> {
        let fail = exchange_refused;
        let mut undo = Vec::new();
        let mut conflicts = BTreeSet::new();
        for (index, action) in self.journal.actions.iter().enumerate() {
            match self.apply(index, action, false, step).map_err(fail)? {
                Applied::Changed(created) => undo.push(action.undo(created)),
                Applied::Already if matches!(action, Action::Directory { cleanup, .. } if *cleanup != Cleanup::Required) =>
                    {}
                Applied::Already | Applied::Conflict => {
                    conflicts.insert(action.path().to_owned());
                    break;
                }
            }
        }
        let mut failure = None;
        if conflicts.is_empty() {
            self.set_directory_modes(false, step).map_err(fail)?;
        }
        if conflicts.is_empty()
            && let Err(refused) = verify(&undo)
        {
            conflicts.extend(refused.files);
            failure = Some(refused.why);
        }
        if conflicts.is_empty() && failure.is_none() {
            self.commit_offer(step).map_err(fail)?;
            self.clear(step).map_err(fail)?;
        } else if undo.is_empty() {
            self.clear(step).map_err(fail)?;
        } else {
            // Undo only the changes we made, with the same checks used after an interruption.
            undo.reverse();
            let journal = Journal {
                root: self.journal.root,
                id: unique(),
                actions: undo,
                offer: match self.journal.offer {
                    OfferChange::None => OfferChange::None,
                    _ => OfferChange::Refresh,
                },
                rollback: true,
            };
            journal.publish(self.state, step).map_err(fail)?;
            let rollback = Exchange {
                state: self.state,
                folder: self.folder,
                root: self.root,
                journal: &journal,
            };
            conflicts.extend(rollback.finish(step).map_err(fail)?);
        }
        if let Some(why) = failure {
            Err(Refused::new(why, conflicts.into_iter().collect()))
        } else if conflicts.is_empty() {
            Ok(())
        } else {
            Err(Refused::new(
                OUTSIDE_CHANGE,
                conflicts.into_iter().collect(),
            ))
        }
    }

    fn finish(&self, step: &mut Step<'_>) -> io::Result<BTreeSet<PathBuf>> {
        // The offer records completion before the journal is removed.
        if self.journal.offer != OfferChange::None
            && Offer::read(self.state)?.exchange.as_ref() == Some(&self.journal.id)
        {
            self.clear(step)?;
            return Ok(BTreeSet::new());
        }
        let mut blocked = self.set_directory_modes(true, step)?;
        let mut conflicts: BTreeSet<_> = blocked.iter().map(|path| path.to_path_buf()).collect();
        let creates: BTreeSet<_> = self
            .journal
            .actions
            .iter()
            .filter(|action| matches!(action, Action::Directory { remove: None, .. }))
            .map(Action::path)
            .collect();
        let installed: BTreeMap<_, _> = self
            .journal
            .edits()
            .filter_map(|edit| edit.new.as_ref().map(|blob| (relative(&edit.path), blob)))
            .collect();
        for (index, action) in self.journal.actions.iter().enumerate() {
            let path = action.path();
            if path.ancestors().any(|parent| blocked.contains(parent)) {
                continue;
            }
            let removal = matches!(
                action,
                Action::Directory {
                    remove: Some(_),
                    ..
                } | Action::File(Edit { new: None, .. })
            );
            if removal
                && path.ancestors().any(|ancestor| {
                    let Some(blob) = installed.get(ancestor) else {
                        return false;
                    };
                    let Ok((parent, name)) = self.parent(ancestor) else {
                        return false;
                    };
                    current(&parent, name).is_ok_and(|seen| seen.as_ref() == Some(*blob))
                })
            {
                continue;
            }
            if matches!(
                self.apply(index, action, creates.contains(path), step)?,
                Applied::Conflict
            ) {
                conflicts.insert(path.to_owned());
                if matches!(action, Action::Directory { remove: None, .. }) {
                    blocked.insert(path);
                }
            }
        }
        conflicts.extend(
            self.set_directory_modes(false, step)?
                .into_iter()
                .map(Path::to_path_buf),
        );
        self.commit_offer(step)?;
        self.clear(step)?;
        Ok(conflicts)
    }

    fn commit_offer(&self, step: &mut Step<'_>) -> io::Result<()> {
        if self.journal.offer == OfferChange::None {
            return Ok(());
        }
        let mut offer = Offer::read(self.state)?;
        if offer.root != self.journal.root {
            return Err(io::Error::other(EXCHANGE_FAILED));
        }
        let mut observed: BTreeMap<_, _> =
            std::mem::take(&mut offer.observed).into_iter().collect();
        for action in &self.journal.actions {
            let path = action.path();
            match action {
                Action::File(Edit {
                    new: Some(blob), ..
                }) => {
                    observed.insert(bytes(path), self.observe_stamp(path, Some(blob)));
                    for parent in ancestors(path) {
                        observed
                            .entry(bytes(parent))
                            .or_insert_with(|| self.observe_stamp(parent, None));
                    }
                }
                Action::Directory { remove: None, .. } => {
                    observed.insert(bytes(path), self.observe_stamp(path, None));
                }
                _ => {
                    observed.remove(path.as_os_str().as_bytes());
                }
            }
        }
        offer.observed = observed.into_iter().collect();
        offer.exchange = Some(self.journal.id.clone());
        if self.journal.offer == OfferChange::Swap {
            std::mem::swap(&mut offer.current, &mut offer.other);
            offer.names.reverse();
        }
        offer.write(self.state, step)
    }

    fn observe_stamp(&self, path: &Path, expected: Option<&Blob>) -> Stamp {
        let stamp = || -> io::Result<Stamp> {
            let (parent, name) = self.parent(path)?;
            let before = Stamp::from(stat(&parent, name)?);
            if let Some(expected) = expected {
                if current(&parent, name)?.as_ref() == Some(expected)
                    && before == Stamp::from(stat(&parent, name)?)
                {
                    return Ok(before);
                }
            } else if before.is_dir() {
                return Ok(before);
            }
            Err(io::Error::other(EXCHANGE_FAILED))
        };
        stamp().unwrap_or_default()
    }

    fn clear(&self, step: &mut Step<'_>) -> io::Result<()> {
        match crate::fusion::copy::remove_folder(&self.state.join(CREATED)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::remove_file(self.state.join(JOURNAL))?;
        File::open(self.state)?.sync_all()?;
        step()
    }

    fn apply(
        &self,
        index: usize,
        action: &Action,
        becomes_dir: bool,
        step: &mut Step<'_>,
    ) -> io::Result<Applied> {
        let result = match action {
            Action::File(edit) => self.edit(index, edit, becomes_dir, step),
            Action::Directory {
                cleanup: Cleanup::Keep,
                ..
            } => Ok(Applied::Already),
            Action::Directory {
                remove,
                mode,
                cleanup,
                ..
            } => self.directory(index, action.path(), *remove, *mode, *cleanup, step),
        };
        result.map_err(|error| {
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) && let Err(denied) = self.check_parent_access(action.path())
                && ReadOnlyFolder::in_error(&denied).is_some()
            {
                return denied;
            }
            error
        })
    }

    fn check_parent_access(&self, path: &Path) -> io::Result<()> {
        let (parent, _) = self.parent(path)?;
        match unix::accessat(
            &parent,
            ".",
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        ) {
            Err(rustix::io::Errno::ACCESS | rustix::io::Errno::ROFS) => {
                let folder = path
                    .parent()
                    .filter(|folder| !folder.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    ReadOnlyFolder(folder.to_owned()),
                ))
            }
            result => result.map_err(Into::into),
        }
    }

    fn parent<'a>(&self, path: &'a Path) -> io::Result<(OwnedFd, &'a OsStr)> {
        if self.journal.root != identity(&files::folder(self.folder)?)? {
            return Err(io::Error::other(EXCHANGE_FAILED));
        }
        let mut dir = unix::openat(self.root, ".", DIRECTORY, Mode::empty())?;
        let mut parts = path.components().peekable();
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_none() {
                return Ok((dir, name));
            }
            dir = unix::openat(dir, name, DIRECTORY, Mode::empty())?;
        }
        Err(io::ErrorKind::InvalidInput.into())
    }

    fn directory(
        &self,
        index: usize,
        path: &Path,
        remove: Option<Identity>,
        mode: Option<u32>,
        cleanup: Cleanup,
        step: &mut Step<'_>,
    ) -> io::Result<Applied> {
        let (parent, name) = match self.parent(path) {
            Ok(pair) => pair,
            Err(error) if missing(&error) => return Ok(removed_parent(remove.is_some(), &error)),
            Err(error) => return Err(error),
        };
        if let Some(expected) = remove {
            let dir = match unix::openat(&parent, name, DIRECTORY, Mode::empty()) {
                Ok(dir) => dir,
                Err(error) if missing(&error.into()) => {
                    return Ok(removed_parent(true, &error.into()));
                }
                Err(error) => return Err(error.into()),
            };
            if identity(&dir)? != expected
                || !self.same_parent(path, &parent)?
                || !stat(&parent, name).is_ok_and(|stat| {
                    let stamp = Stamp::from(stat);
                    stamp.identity() == expected
                        && mode.is_none_or(|mode| {
                            stamp.permissions() == mode
                                || self.journal.rollback && stamp.permissions() == 0o700
                        })
                })
            {
                return Ok(Applied::Conflict);
            }
            match unix::unlinkat(&parent, name, AtFlags::REMOVEDIR) {
                Ok(()) => {}
                Err(rustix::io::Errno::NOTEMPTY | rustix::io::Errno::EXIST)
                    if cleanup == Cleanup::IfEmpty =>
                {
                    return Ok(Applied::Already);
                }
                Err(
                    rustix::io::Errno::NOENT
                    | rustix::io::Errno::NOTDIR
                    | rustix::io::Errno::NOTEMPTY
                    | rustix::io::Errno::EXIST,
                ) => return Ok(Applied::Conflict),
                Err(error) => return Err(error.into()),
            }
            unix::fsync(parent)?;
            step()?;
            return Ok(Applied::Changed(None));
        }
        self.create_directory(index, path, &parent, name, mode, step)
    }

    fn staging_name(&self, index: usize) -> String {
        format!(".nuvo-fusion-{}-{index}", self.journal.id)
    }

    fn created_record(&self, index: usize) -> PathBuf {
        self.state.join(CREATED).join(self.staging_name(index))
    }

    fn created_identity(&self, index: usize) -> io::Result<Option<Identity>> {
        match File::open(self.created_record(index)) {
            Ok(file) => Ok(Some(serde_json::from_reader(io::BufReader::new(file))?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn set_directory_modes(
        &self,
        reopen: bool,
        step: &mut Step<'_>,
    ) -> io::Result<BTreeSet<&Path>> {
        let mut dirs = Vec::new();
        for (index, action) in self.journal.actions.iter().enumerate() {
            if let Action::Directory { remove, mode, .. } = action {
                let mode = mode.unwrap_or(0o700);
                let expected = match remove {
                    None if mode != 0o700 => self.created_identity(index)?,
                    Some(id) if self.journal.rollback => Some(*id),
                    _ => None,
                };
                if let Some(id) = expected {
                    dirs.push((action.path(), id, mode, remove.is_some()));
                }
            }
        }
        dirs.sort_by_key(|(path, ..)| path.components().count());
        if !reopen {
            dirs.reverse();
        }
        let mut blocked = BTreeSet::new();
        for (path, expected, mode, removing) in dirs {
            if ancestors(path).any(|parent| blocked.contains(parent)) {
                continue;
            }
            let (parent, name) = match self.parent(path) {
                Ok(pair) => pair,
                Err(error)
                    if missing(&error) || error.kind() == io::ErrorKind::PermissionDenied =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let info = match stat(&parent, name) {
                Ok(info) => info,
                Err(error) if missing(&error) => continue,
                Err(error) => return Err(error),
            };
            let stamp = Stamp::from(info);
            if reopen
                && removing
                && stamp.is_dir()
                && (stamp.identity() != expected || ![0o700, mode].contains(&stamp.permissions()))
            {
                // A changed folder may no longer permit edits. Leave its contents alone too.
                blocked.insert(path);
                continue;
            }
            let (from, to) = if reopen { (mode, 0o700) } else { (0o700, mode) };
            let matches = |stamp: Stamp| {
                stamp.is_dir() && stamp.identity() == expected && stamp.permissions() == from
            };
            if from != to && matches(stamp) {
                let dir = match unix::openat(&parent, name, DIRECTORY, Mode::empty()) {
                    Ok(dir) => dir,
                    Err(error) if missing(&error.into()) => continue,
                    Err(error) => return Err(error.into()),
                };
                if matches(Stamp::from(unix::fstat(&dir)?))
                    && self.same_parent(path, &parent)?
                    && stat(&parent, name).is_ok_and(|info| matches(Stamp::from(info)))
                {
                    unix::fchmod(&dir, Mode::from_bits_truncate(to as rustix::fs::RawMode))?;
                    unix::fsync(&dir)?;
                    step()?;
                }
            }
            if !reopen
                && !removing
                && !stat(&parent, name).is_ok_and(|info| {
                    let stamp = Stamp::from(info);
                    stamp.identity() == expected && stamp.permissions() == mode
                })
            {
                blocked.insert(path);
            }
        }
        Ok(blocked)
    }

    fn create_directory(
        &self,
        index: usize,
        path: &Path,
        parent: &OwnedFd,
        name: &OsStr,
        mode: Option<u32>,
        step: &mut Step<'_>,
    ) -> io::Result<Applied> {
        let staging = self.staging_name(index);
        let stage_name = OsStr::new(&staging);
        let recorded = self.created_identity(index)?;
        let existing = |info: Stat| {
            let stamp = Stamp::from(info);
            if stamp.is_dir()
                && match recorded {
                    Some(id) => {
                        stamp.identity() == id
                            && (stamp.permissions() == 0o700 || mode == Some(stamp.permissions()))
                    }
                    None => mode.is_none_or(|mode| stamp.permissions() == mode),
                }
            {
                Applied::Already
            } else {
                Applied::Conflict
            }
        };
        if stat(parent, stage_name).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            if let Ok(info) = stat(parent, name) {
                return Ok(existing(info));
            }
            if recorded.is_some() {
                return Ok(Applied::Conflict);
            }
        }
        match unix::mkdirat(parent, stage_name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        let stage = unix::openat(parent, stage_name, DIRECTORY, Mode::empty())?;
        let info = unix::fstat(&stage)?;
        let stamp = Stamp::from(info);
        if info.st_uid != rustix::process::geteuid().as_raw()
            || stamp.permissions() & 0o077 != 0 && mode != Some(stamp.permissions())
            || recorded.is_some_and(|id| id != stamp.identity())
        {
            return Ok(Applied::Conflict);
        }
        let created = stamp.identity();
        let still_staged = || {
            stat(parent, stage_name).is_ok_and(|info| {
                let stamp = Stamp::from(info);
                stamp.identity() == created && stamp.permissions() == 0o700
            })
        };
        // Keep the folder private while installing its files, and remember which inode
        // can be given the final mode if NUVO stops after renaming the folder.
        unix::fchmod(&stage, Mode::RWXU)?;
        unix::fsync(&stage)?;
        if mode.is_some_and(|mode| mode != 0o700) && recorded.is_none() {
            unix::fsync(parent)?;
            let record = self.created_record(index);
            private_dir(&self.state.join(CREATED))?;
            File::open(self.state)?.sync_all()?;
            replace_record(&record, step, |file| {
                Ok(serde_json::to_writer(file, &created)?)
            })?;
        }
        let applied = if self.same_parent(path, parent)? && still_staged() {
            match unix::renameat_with(parent, stage_name, parent, name, RenameFlags::NOREPLACE) {
                Ok(()) => Applied::Changed(Some(created)),
                Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOTEMPTY) => {
                    stat(parent, name).map_or(Applied::Conflict, existing)
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            Applied::Conflict
        };
        if !matches!(applied, Applied::Changed(_)) && still_staged() {
            unix::unlinkat(parent, stage_name, AtFlags::REMOVEDIR)?;
        }
        unix::fsync(parent)?;
        step()?;
        Ok(applied)
    }

    fn edit(
        &self,
        index: usize,
        edit: &Edit,
        becomes_dir: bool,
        step: &mut Step<'_>,
    ) -> io::Result<Applied> {
        let path = relative(&edit.path);
        let (parent, name) = match self.parent(path) {
            Ok(pair) => pair,
            Err(error) if missing(&error) => return Ok(removed_parent(edit.new.is_none(), &error)),
            Err(error) => return Err(error),
        };
        let staging = self.staging_name(index);
        let stage_name = OsStr::new(&staging);
        let live = current(&parent, name);
        let complete = live.as_ref().is_ok_and(|live| live == &edit.new)
            || becomes_dir && unix::openat(&parent, name, DIRECTORY, Mode::empty()).is_ok();
        let expected = live.as_ref().is_ok_and(|live| live == &edit.old);
        let stage = match unix::openat(&parent, stage_name, DIRECTORY, Mode::empty()) {
            Ok(stage) => stage,
            Err(rustix::io::Errno::NOENT) if complete => return Ok(Applied::Already),
            Err(rustix::io::Errno::NOENT) if !expected => return Ok(Applied::Conflict),
            Err(rustix::io::Errno::NOENT) => {
                unix::mkdirat(&parent, stage_name, Mode::from_bits_truncate(0o700))?;
                unix::fsync(&parent)?;
                step()?;
                unix::openat(&parent, stage_name, DIRECTORY, Mode::empty())?
            }
            Err(error) => return Err(error.into()),
        };
        let info = File::from(stage.try_clone()?).metadata()?;
        if info.mode() & 0o777 != 0o700 || info.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::Error::other(EXCHANGE_FAILED));
        }
        let ready = OsStr::new(READY);
        let writing = OsStr::new(WRITING);
        let mut applied = if complete {
            Applied::Already
        } else {
            Applied::Conflict
        };
        if expected && !complete && self.same_parent(path, &parent)? {
            if let Some(new) = &edit.new
                && current(&stage, ready)?.as_ref() != Some(new)
            {
                remove_staged(&stage, writing, step)?;
                let mut copy = File::from(unix::openat(
                    &stage,
                    writing,
                    OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | NOFOLLOW,
                    Mode::from_bits_truncate(0o600),
                )?);
                step()?;
                let mut source = File::open(self.state.join("raw").join(new.hash.as_ref()))?;
                if digest(&mut source, &mut copy, None)? != new.hash.as_ref() {
                    return Err(io::Error::other(EXCHANGE_FAILED));
                }
                unix::fchmod(
                    &copy,
                    Mode::from_bits_truncate(new.mode as rustix::fs::RawMode),
                )?;
                copy.sync_all()?;
                step()?;
                unix::renameat(&stage, writing, &stage, ready)?;
                unix::fsync(&stage)?;
                step()?;
            }
            if current(&parent, name).is_ok_and(|live| live == edit.old)
                && self.same_parent(path, &parent)?
            {
                let result = match (&edit.old, &edit.new) {
                    (Some(_), Some(_)) => {
                        unix::renameat_with(&stage, ready, &parent, name, RenameFlags::EXCHANGE)
                    }
                    (None, Some(_)) => {
                        unix::renameat_with(&stage, ready, &parent, name, RenameFlags::NOREPLACE)
                    }
                    (Some(_), None) => {
                        unix::renameat_with(&parent, name, &stage, ready, RenameFlags::NOREPLACE)
                    }
                    (None, None) => return Err(io::Error::other(EXCHANGE_FAILED)),
                };
                match result {
                    Ok(()) => {
                        unix::fsync(&parent)?;
                        unix::fsync(&stage)?;
                        step()?;
                        applied = Applied::Changed(None);
                    }
                    Err(
                        rustix::io::Errno::NOENT
                        | rustix::io::Errno::EXIST
                        | rustix::io::Errno::NOTDIR
                        | rustix::io::Errno::ISDIR,
                    ) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }

        let displaced = stat(&stage, ready).map(|_| true).or_else(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(error)
            }
        })?;
        if displaced {
            let saved = current(&stage, ready);
            if saved.is_ok_and(|saved| saved == edit.old || saved == edit.new) {
                remove_staged(&stage, ready, step)?;
            } else if !matches!(applied, Applied::Conflict) && edit.old.is_some() {
                // An editor saved after the last check. Give its displaced file back.
                if !self.same_parent(path, &parent)?
                    || !current(&parent, name).is_ok_and(|live| live == edit.new)
                {
                    return Err(io::Error::other(EXCHANGE_FAILED));
                }
                if edit.new.is_some() {
                    unix::renameat_with(&stage, ready, &parent, name, RenameFlags::EXCHANGE)?;
                } else {
                    unix::renameat_with(&stage, ready, &parent, name, RenameFlags::NOREPLACE)?;
                }
                unix::fsync(&parent)?;
                unix::fsync(&stage)?;
                step()?;
                if edit.new.is_some()
                    && !current(&stage, ready).is_ok_and(|saved| saved == edit.new)
                {
                    return Err(io::Error::other(EXCHANGE_FAILED));
                }
                remove_staged(&stage, ready, step)?;
                applied = Applied::Conflict;
            } else {
                return Err(io::Error::other(EXCHANGE_FAILED));
            }
        }
        remove_staged(&stage, writing, step)?;
        unix::unlinkat(&parent, stage_name, AtFlags::REMOVEDIR)?;
        unix::fsync(&parent)?;
        step()?;
        Ok(applied)
    }

    fn same_parent(&self, path: &Path, parent: &OwnedFd) -> io::Result<bool> {
        match self.parent(path) {
            Ok((now, _)) => Ok(identity(parent)? == identity(&now)?),
            Err(error) if missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn removed_parent(removing: bool, error: &io::Error) -> Applied {
    if removing && error.kind() == io::ErrorKind::NotFound {
        Applied::Already
    } else {
        Applied::Conflict
    }
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

fn current(parent: &OwnedFd, name: &OsStr) -> io::Result<Option<Blob>> {
    let before = match stat(parent, name) {
        Ok(info) => info,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile || before.st_nlink != 1 {
        return Err(io::Error::other(PROTECTED));
    }
    let before = Stamp::from(before);
    let mut file = open_file(parent, name, &before)?.take(before.size()?);
    let found = Blob {
        hash: digest(&mut file, &mut io::sink(), None)?.into(),
        mode: before.permissions(),
    };
    if before != Stamp::from(stat(parent, name)?) {
        return Err(io::Error::other(EXCHANGE_FAILED));
    }
    Ok(Some(found))
}

fn remove_staged(stage: &OwnedFd, name: &OsStr, step: &mut Step<'_>) -> io::Result<()> {
    match unix::unlinkat(stage, name, AtFlags::empty()) {
        Ok(()) => {
            unix::fsync(stage)?;
            step()
        }
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn pending_exchange(state: &Path) -> bool {
    state.join(JOURNAL).exists() || state.join(JOURNAL_NEXT).exists()
}

fn resume_exchange(
    folder: &Path,
    root: &OwnedFd,
    state: &Path,
    step: &mut Step<'_>,
) -> io::Result<Option<BTreeSet<PathBuf>>> {
    let journal = state.join(JOURNAL);
    let next = state.join(JOURNAL_NEXT);
    let journal_data: Journal = if next.exists() {
        match serde_json::from_reader(File::open(&next)?) {
            Ok(data) => {
                fs::rename(&next, &journal)?;
                File::open(state)?.sync_all()?;
                data
            }
            Err(error) if error.is_eof() => {
                // Only a complete journal can start changing the files.
                fs::remove_file(&next)?;
                File::open(state)?.sync_all()?;
                if !journal.exists() {
                    return Ok(None);
                }
                serde_json::from_reader(File::open(&journal)?)?
            }
            Err(error) => return Err(error.into()),
        }
    } else if journal.exists() {
        serde_json::from_reader(File::open(&journal)?)?
    } else {
        return Ok(None);
    };
    if !journal_data.valid() || journal_data.root != identity(root)? {
        return Err(io::Error::other(EXCHANGE_FAILED));
    }
    let exchange = Exchange {
        state,
        folder,
        root,
        journal: &journal_data,
    };
    Ok(Some(exchange.finish(step)?))
}

/// Finish an exchange that was cut off when NUVO was ended. What the person has to know.
pub(crate) fn recover(folder: &Path, storage: &Path) -> Option<String> {
    let folder = folder.canonicalize().ok()?;
    let storage = storage.canonicalize().ok()?;
    if storage.starts_with(&folder) {
        return None;
    }
    let home = home_for(&folder, &storage);
    let state = home.join(MESSAGE);
    if !pending_exchange(&state) {
        return None;
    }
    let result = (|| -> io::Result<_> {
        let _lock = lock_home(&home)?;
        let root = project_lease(&folder)?;
        let root_id = identity(&root)?;
        for ancestor in storage.ancestors() {
            let info = fs::metadata(ancestor)?;
            if root_id == [info.dev().into(), info.ino().into()] {
                return Err(io::Error::other(UNSAFE_STORAGE));
            }
        }
        resume_exchange(&folder, &root, &state, &mut || Ok(()))
    })();
    match result {
        Ok(None) => None,
        Ok(Some(conflicts)) if conflicts.is_empty() => {
            Some("NUVO finished the interrupted file exchange.".into())
        }
        Ok(Some(conflicts)) => Some(format!(
            "NUVO finished the interrupted file exchange and left {} changed files alone.",
            conflicts.len()
        )),
        // Another NUVO is at work in this folder, perhaps with this very exchange.
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => None,
        Err(error) => Some(match ReadOnlyFolder::in_error(&error) {
            Some(folder) => format!(
                "Keep NUVO's saved copies. The interrupted file exchange could not finish because {folder}"
            ),
            None => {
                "Keep NUVO's saved copies because the interrupted file exchange could not finish."
                    .into()
            }
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
        time::Duration,
    };

    static RUN: AtomicBool = AtomicBool::new(false);
    const LIMIT: Duration = Duration::from_secs(15);

    fn end() -> Instant {
        Instant::now() + LIMIT
    }

    struct Project {
        _home: tempfile::TempDir,
        path: PathBuf,
        storage: PathBuf,
    }

    impl Project {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("project");
            fs::create_dir(&path).unwrap();
            let storage = home.path().join("state");
            let project = Self {
                _home: home,
                path,
                storage,
            };
            project.git(&["init", "--quiet", "--template="]);
            project
        }

        fn git(&self, args: &[&str]) {
            assert!(
                Command::new("git")
                    .current_dir(&self.path)
                    .args(["-c", "user.name=NUVO", "-c", "user.email=nuvo@example.test"])
                    .args(args)
                    .output()
                    .unwrap()
                    .status
                    .success(),
                "{args:?}"
            );
        }

        fn write(&self, name: &str, value: impl AsRef<[u8]>) {
            let path = self.path.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value).unwrap();
        }

        fn read(&self, name: &str) -> Vec<u8> {
            fs::read(self.path.join(name)).unwrap()
        }

        fn remove(&self, name: &str) {
            fs::remove_file(self.path.join(name)).unwrap();
        }

        fn keep(&self) -> Keep {
            Keep::begin(&self.path, &self.storage, end(), &RUN).unwrap()
        }

        fn saved(&self) -> PathBuf {
            home_for(&self.path.canonicalize().unwrap(), &self.storage).join(MESSAGE)
        }

        fn recover(&self) -> Option<String> {
            recover(&self.path, &self.storage)
        }

        fn swap(&self) -> Result<String, Refused> {
            swap(&self.path, &self.storage, "a message", end(), &RUN)
        }

        fn offer(&self) {
            self.write(".gitignore", "/target/\n*.tmp\n");
            self.write("one", "first");
            self.write("shape/deep/file", "first");
            self.git(&["add", "--", "."]);
            let mut keep = self.keep();
            let other = keep.start();
            call(&mut keep, || {
                self.write("one", "second");
                fs::remove_dir_all(self.path.join("shape")).unwrap();
                self.write("shape", "second");
                self.write("new/result", "second");
                self.write("target/build", "build output");
            });
            let names = ["the second", "the first"];
            keep.offer(&other, "a message", names, end(), &RUN).unwrap();
        }
    }

    fn call(keep: &mut Keep, write: impl FnOnce()) {
        keep.before_call(end(), &RUN);
        write();
        keep.after_call(end(), &RUN);
    }

    /// The project after `change` is the second result; the start is the first one.
    fn offered(p: &Project, change: impl FnOnce()) {
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, change);
        keep.offer(
            &start,
            "a message",
            ["the second", "the first"],
            end(),
            &RUN,
        )
        .unwrap();
    }

    /// What somebody mounted in NUVO's copies of a project is not NUVO's.
    #[cfg(target_os = "linux")]
    #[test]
    fn copies_with_a_mounted_folder_are_not_emptied() {
        let test = "fusion::keep::tests::copies_with_a_mounted_folder_are_not_emptied";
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
            let p = Project::new();
            p.write("file", "text");
            let keep = p.keep();
            let at = p.saved().join("mounted");
            fs::create_dir(&at).unwrap();
            mount(&witness, &at);
            keep.forget();
            is_whole(&at);
            // The next message finds the same folder.
            assert!(Keep::begin(&p.path, &p.storage, end(), &RUN).is_err());
            is_whole(&at);
        });
    }

    #[test]
    fn a_takeover_brings_the_rights_of_a_file() {
        let p = Project::new();
        p.write("run", "echo first\n");
        p.write("fixed", "first\n");
        p.git(&["add", "--", "."]);
        offered(&p, || {
            p.write("run", "echo second\n");
            fs::set_permissions(p.path.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
            p.write("fixed", "second\n");
            fs::set_permissions(p.path.join("fixed"), fs::Permissions::from_mode(0o444)).unwrap();
        });
        let mode = |name: &str| fs::metadata(p.path.join(name)).unwrap().mode() & 0o7777;
        assert_eq!(p.swap().unwrap(), "the first");
        assert_eq!(p.read("run"), b"echo first\n");
        assert_eq!(mode("run"), 0o644);
        assert_eq!(p.read("fixed"), b"first\n");
        assert_eq!(mode("fixed"), 0o644);
        assert_eq!(p.swap().unwrap(), "the second");
        assert_eq!(p.read("run"), b"echo second\n");
        assert_eq!(mode("run"), 0o755);
        assert_eq!(p.read("fixed"), b"second\n");
        assert_eq!(mode("fixed"), 0o444);
    }

    #[test]
    fn a_takeover_leaves_untouched_files_alone() {
        let p = Project::new();
        p.write("changed", "first");
        p.write("same", "first");
        p.git(&["add", "--", "."]);
        let before = fs::metadata(p.path.join("same")).unwrap();
        offered(&p, || p.write("changed", "second"));
        assert_eq!(p.swap().unwrap(), "the first");
        assert_eq!(p.read("changed"), b"first");
        assert_eq!(p.swap().unwrap(), "the second");
        assert_eq!(p.read("changed"), b"second");
        let after = fs::metadata(p.path.join("same")).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }

    /// A Mac takes both spellings for the same name.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_with_an_umlaut_is_handled_in_both_spellings() {
        let p = Project::new();
        let spelled = "gr\u{fc}n.txt";
        let separate = "gru\u{308}n.txt";
        p.write(spelled, "first\n");
        p.write(separate, "first\n");
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write(spelled, "model\n");
        });
        let now = keep.mark(end(), &RUN).unwrap();
        let change = keep
            .change(&start, &now, 1000, &|text| text, end(), &RUN)
            .unwrap();
        assert_eq!(change.files, [PathBuf::from(spelled)]);
        assert!(change.left_out.is_empty());
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(p.read(spelled), b"first\n");
        assert_eq!(p.read(separate), b"first\n");
    }

    fn cannot_write(folder: &Path) -> bool {
        match unix::accessat(
            unix::CWD,
            folder,
            Access::WRITE_OK | Access::EXEC_OK,
            AtFlags::EACCESS,
        ) {
            Ok(()) => false,
            Err(rustix::io::Errno::ACCESS) => true,
            Err(error) => panic!("Could not check the test folder: {error}"),
        }
    }

    fn while_locked<T>(folder: &Path, attempt: impl FnOnce() -> T) -> Option<T> {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o500)).unwrap();
        let result = cannot_write(folder).then(attempt);
        let mode = fs::metadata(folder).unwrap().mode() & 0o777;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(mode, 0o500);
        result
    }

    fn assert_locked(p: &Project, refused: Refused) {
        assert_eq!(
            refused.why,
            "NUVO changed nothing: the folder locked is only for reading. Make it writable and try again."
        );
        assert!(!pending_exchange(&p.saved()));
    }

    #[test]
    fn a_file_goes_into_a_folder_that_is_only_for_reading() {
        let p = Project::new();
        p.write("locked/kept", "first");
        p.write("locked/added", "first");
        p.write("file", "first");
        p.git(&["add", "--", "."]);
        let locked = p.path.join("locked");
        offered(&p, || {
            p.remove("locked/added");
            p.write("file", "second");
        });
        if let Some(result) = while_locked(&locked, || p.swap()) {
            assert_locked(&p, result.unwrap_err());
            assert_eq!(p.read("locked/kept"), b"first");
            assert!(!locked.join("added").exists());
            assert_eq!(p.read("file"), b"second");
            assert_eq!(p.recover(), None);
        }
        assert_eq!(p.swap().unwrap(), "the first");
        assert_eq!(p.read("locked/kept"), b"first");
        assert_eq!(p.read("locked/added"), b"first");
        assert_eq!(p.read("file"), b"first");
        assert_eq!(p.swap().unwrap(), "the second");
        assert!(!locked.join("added").exists());
        assert_eq!(p.read("file"), b"second");
        assert_eq!(p.recover(), None);
    }

    #[test]
    fn a_file_is_replaced_in_a_folder_that_is_only_for_reading() {
        let p = Project::new();
        p.write("locked/file", "first");
        p.git(&["add", "--", "."]);
        offered(&p, || p.write("locked/file", "second"));
        let locked = p.path.join("locked");
        if let Some(result) = while_locked(&locked, || p.swap()) {
            assert_locked(&p, result.unwrap_err());
            assert_eq!(p.read("locked/file"), b"second");
        }
        assert_eq!(p.swap().unwrap(), "the first");
        assert_eq!(p.read("locked/file"), b"first");
    }

    #[test]
    fn put_back_removes_a_file_from_a_folder_that_is_only_for_reading() {
        let p = Project::new();
        p.write("locked/kept", "first");
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || p.write("locked/added", "second"));
        let locked = p.path.join("locked");
        if let Some(result) = while_locked(&locked, || keep.put_back(&start, end(), &RUN)) {
            assert_locked(&p, result.unwrap_err());
            assert_eq!(p.read("locked/added"), b"second");
        }
        keep.put_back(&start, end(), &RUN).unwrap();
        assert!(!locked.join("added").exists());
        assert_eq!(p.read("locked/kept"), b"first");
    }

    #[test]
    fn recovery_names_a_folder_that_became_read_only() {
        let p = Project::new();
        p.write("locked/file", "first");
        p.git(&["add", "--", "."]);
        let locked = p.path.join("locked");
        let mode = |mode| fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        let denied = cannot_write(&locked);
        mode(0o700);
        if !denied {
            return;
        }
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || p.write("locked/file", "second"));
        let journal = p.saved().join(JOURNAL);
        let result = keep.exchange(
            &start,
            &Watch {
                end: end(),
                cancel: &RUN,
            },
            &mut || {
                if journal.exists() {
                    mode(0o500);
                }
                Ok(())
            },
        );
        drop(keep);
        let notice = p.recover();
        mode(0o700);
        assert!(result.unwrap_err().why.contains("the folder locked"));
        assert!(notice.unwrap().contains("the folder locked"));
        assert!(journal.exists());
        assert_eq!(p.read("locked/file"), b"second");
        assert_eq!(
            p.recover().as_deref(),
            Some("NUVO finished the interrupted file exchange.")
        );
        assert_eq!(p.read("locked/file"), b"first");
        assert!(!pending_exchange(&p.saved()));
    }

    #[test]
    fn a_full_disk_in_the_middle_is_finished_when_there_is_room_again() {
        const NAME: &str =
            "fusion::keep::tests::a_full_disk_in_the_middle_is_finished_when_there_is_room_again";
        const PROJECT: &str = "NUVO_TEST_SMALL_DISK_PROJECT";
        const STORAGE: &str = "NUVO_TEST_SMALL_DISK_STORAGE";
        if let (Some(project), Some(storage)) =
            (std::env::var_os(PROJECT), std::env::var_os(STORAGE))
        {
            let refused = swap(
                Path::new(&project),
                Path::new(&storage),
                "a message",
                end(),
                &RUN,
            )
            .unwrap_err();
            assert_eq!(refused.why, EXCHANGE_FAILED);
            return;
        }
        let p = Project::new();
        p.write("big", "first\n".repeat(40_000));
        p.write("one", "first");
        p.git(&["add", "--", "."]);
        offered(&p, || {
            p.remove("big");
            p.write("one", "second");
        });
        // The same take-over once more, where no file may grow past 50 or 100 KB.
        let done = Command::new("bash")
            .args([
                "-c",
                "ulimit -f 100; trap '' XFSZ; exec \"$0\" --exact \"$1\" 2>&1",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env(PROJECT, &p.path)
            .env(STORAGE, &p.storage)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout);
        assert!(done.status.success() && said.contains("1 passed"), "{said}");
        assert!(!p.path.join("big").exists());
        assert_eq!(p.read("one"), b"second");
        // The new file was cut off at the limit, and nothing else was changed.
        let stage: Vec<_> = fs::read_dir(&p.path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(".nuvo-fusion-")
            })
            .collect();
        assert_eq!(stage.len(), 1);
        let cut = fs::metadata(stage[0].join(WRITING)).unwrap().len();
        assert!(
            (1..240_000).contains(&cut),
            "the new file is cut off at {cut} bytes"
        );
        assert!(p.saved().join(JOURNAL).exists());
        assert_eq!(
            p.recover().as_deref(),
            Some("NUVO finished the interrupted file exchange.")
        );
        assert_eq!(p.read("big"), b"first\n".repeat(40_000));
        assert_eq!(p.read("one"), b"first");
        assert_eq!(
            fs::read_dir(&p.path).unwrap().count(),
            3,
            "no staging folder stays"
        );
        assert_eq!(p.swap().unwrap(), "the second");
        assert!(!p.path.join("big").exists());
        assert_eq!(p.read("one"), b"second");
    }

    #[test]
    fn a_dirty_project_comes_back_as_it_was() {
        let p = Project::new();
        p.write(".gitattributes", "*.txt text eol=lf filter=fixture\n");
        p.write("staged", "version in the unborn index");
        p.write("dirty.txt", "index\n");
        p.write("deleted", "index");
        p.write("removed-by-model", "restore this");
        p.git(&["add", "--", "."]);
        p.git(&["config", "filter.fixture.clean", "false"]);
        p.git(&["config", "filter.fixture.required", "true"]);
        p.write("dirty.txt", b"before\r\nafter\r\n");
        p.remove("deleted");
        p.write("existing", "untracked before Fusion");
        fs::set_permissions(p.path.join("dirty.txt"), fs::Permissions::from_mode(0o751)).unwrap();
        let mut keep = p.keep();
        let start = keep.start();

        call(&mut keep, || {
            p.write("staged", "replacement");
            p.write("dirty.txt", "LF only\n");
            fs::set_permissions(p.path.join("dirty.txt"), fs::Permissions::from_mode(0o640))
                .unwrap();
            p.write("deleted", "the deleted path returns");
            p.remove("removed-by-model");
            p.write("new/deep/file.txt", "take this away\n");
        });
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(p.read("staged"), b"version in the unborn index");
        assert_eq!(p.read("dirty.txt"), b"before\r\nafter\r\n");
        assert_eq!(
            fs::metadata(p.path.join("dirty.txt")).unwrap().mode() & 0o777,
            0o751
        );
        assert_eq!(p.read("removed-by-model"), b"restore this");
        assert_eq!(p.read("existing"), b"untracked before Fusion");
        assert!(!p.path.join("deleted").exists());
        assert!(!p.path.join("new").exists());
        assert_eq!(keep.mark(end(), &RUN).unwrap(), start);
    }

    #[test]
    fn a_recreated_folder_is_private_until_its_file_is_back() {
        let p = Project::new();
        p.write("removed/file", "before");
        p.write("kept/file", "before");
        p.git(&["add", "--", "."]);
        fs::set_permissions(&p.path, fs::Permissions::from_mode(0o2700)).unwrap();
        let removed = p.path.join("removed");
        let kept = p.path.join("kept");
        let mode = if fs::metadata(&removed).unwrap().mode() & 0o777 == 0o700 {
            0o750
        } else {
            0o700
        };
        fs::set_permissions(&removed, fs::Permissions::from_mode(mode)).unwrap();
        fs::set_permissions(&kept, fs::Permissions::from_mode(0o700)).unwrap();
        let mut keep = p.keep();
        let start = keep.start();
        let watch = Watch {
            end: end(),
            cancel: &RUN,
        };
        let saved = keep.load_mark(&start.0, &watch).unwrap();
        assert_eq!(saved[Path::new("removed")].directory_mode(), Some(mode));
        call(&mut keep, || {
            p.remove("removed/file");
            fs::remove_dir(&removed).unwrap();
            p.write("kept/file", "model");
            fs::set_permissions(&kept, fs::Permissions::from_mode(0o750)).unwrap();
        });
        keep.exchange(&start, &watch, &mut || {
            if let Ok(info) = fs::metadata(&removed)
                && !removed.join("file").is_file()
            {
                assert_eq!(info.mode() & 0o7777, 0o700);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(p.read("removed/file"), b"before");
        assert_eq!(fs::metadata(removed).unwrap().mode() & 0o7777, mode);
        assert_eq!(p.read("kept/file"), b"before");
        assert_eq!(fs::metadata(kept).unwrap().mode() & 0o777, 0o750);
    }

    #[test]
    fn read_only_folders_are_restored_after_their_files_even_after_a_restart() {
        let restore = |at| {
            let p = Project::new();
            p.write("locked/file", "before");
            p.write("locked/nested/file", "nested before");
            p.git(&["add", "--", "."]);
            let locked = p.path.join("locked");
            let nested = locked.join("nested");
            let set_mode = |path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            };
            let mode = |path: &Path| fs::metadata(path).map(|info| info.mode() & 0o7777);
            set_mode(&locked, 0o500);
            set_mode(&nested, 0o550);
            let mut keep = p.keep();
            let start = keep.start();
            call(&mut keep, || {
                set_mode(&locked, 0o700);
                set_mode(&nested, 0o700);
                fs::remove_dir_all(&locked).unwrap();
            });

            let mut steps = 0;
            let result = keep.exchange(
                &start,
                &Watch {
                    end: end(),
                    cancel: &RUN,
                },
                &mut || {
                    if let Ok(parent) = mode(&locked)
                        && (!locked.join("file").is_file() || mode(&nested).ok() != Some(0o550))
                    {
                        assert_eq!(parent, 0o700, "step {steps}");
                    }
                    if let Ok(child) = mode(&nested)
                        && !nested.join("file").is_file()
                    {
                        assert_eq!(child, 0o700, "step {steps}");
                    }
                    steps += 1;
                    if steps == at {
                        Err(io::Error::other("stop"))
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(result.is_err(), at <= steps, "step {at}: {result:?}");
            drop(keep);
            let notice = p.recover();
            assert_eq!(p.read("locked/file"), b"before", "step {at}: {notice:?}");
            assert_eq!(p.read("locked/nested/file"), b"nested before", "step {at}");
            assert_eq!(mode(&nested).unwrap(), 0o550, "step {at}");
            assert_eq!(mode(&locked).unwrap(), 0o500, "step {at}");
            assert_eq!(p.recover(), None, "step {at}");
            set_mode(&locked, 0o700);
            set_mode(&nested, 0o700);
            steps
        };
        let steps = restore(usize::MAX);
        for step in 1..=steps {
            restore(step);
        }
    }

    #[test]
    fn the_final_check_rejects_a_changed_folder_mode() {
        let p = Project::new();
        p.write("locked/file", "before");
        p.git(&["add", "--", "."]);
        let locked = p.path.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            fs::remove_dir_all(&locked).unwrap();
        });
        let refused = keep
            .exchange(
                &start,
                &Watch {
                    end: end(),
                    cancel: &RUN,
                },
                &mut || {
                    if fs::metadata(&locked).is_ok_and(|info| info.mode() & 0o7777 == 0o500) {
                        fs::set_permissions(&locked, fs::Permissions::from_mode(0o550))?;
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(refused.why, OUTSIDE_CHANGE);
        assert_eq!(refused.files, [PathBuf::from("locked")]);
        assert_eq!(p.read("locked/file"), b"before");
        assert_eq!(fs::metadata(&locked).unwrap().mode() & 0o7777, 0o550);
        drop(keep);
        assert_eq!(p.recover(), None);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[test]
    fn a_removed_empty_folder_comes_back_with_its_mode() {
        let p = Project::new();
        let folder = p.path.join("empty");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || fs::remove_dir(&folder).unwrap());
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(fs::metadata(&folder).unwrap().mode() & 0o777, 0o500);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_missing_at_the_end_of_exchange_is_reported() {
        let p = Project::new();
        let folder = p.path.join("empty");
        fs::create_dir(&folder).unwrap();
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || fs::remove_dir(&folder).unwrap());
        let refused = keep
            .exchange(
                &start,
                &Watch {
                    end: end(),
                    cancel: &RUN,
                },
                &mut || {
                    if folder.is_dir() {
                        fs::remove_dir(&folder)?;
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert_eq!(refused.why, MISSING_FOLDER);
        assert_eq!(refused.files, [PathBuf::from("empty")]);
    }

    #[test]
    fn a_file_that_the_person_changed_stops_everything() {
        for change_between_calls in [false, true] {
            let p = Project::new();
            p.write("one", "first");
            p.write("two", "first");
            p.git(&["add", "--", "."]);
            let mut keep = p.keep();
            let start = keep.start();
            call(&mut keep, || {
                p.write("one", "model");
                p.write("two", "model");
            });
            p.write("one", "person");
            if change_between_calls {
                call(&mut keep, || p.write("one", "model again"));
            }
            let refused = keep.put_back(&start, end(), &RUN).unwrap_err();
            assert_eq!(refused.files, [PathBuf::from("one")]);
            assert_eq!(refused.why, OUTSIDE_CHANGE);
            assert_eq!(
                p.read("one"),
                if change_between_calls {
                    &b"model again"[..]
                } else {
                    b"person"
                }
            );
            assert_eq!(p.read("two"), b"model");
            assert!(!keep.state.join(JOURNAL).exists());
        }
    }

    #[test]
    fn a_refused_restore_names_the_files_and_where_the_leaders_tree_is_saved() {
        let p = Project::new();
        p.write("one", "first");
        p.write("two", "first");
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write("one", "leader");
            p.write("two", "leader");
        });
        let leader = keep.mark(end(), &RUN).unwrap();
        keep.put_back(&start, end(), &RUN).unwrap();
        p.write("one", "person");
        assert!(keep.put_back(&leader, end(), &RUN).is_err());
        assert_eq!(p.read("one"), b"person");
        assert_eq!(p.read("two"), b"first");
        let info = keep.restore_info(&leader, end(), &RUN);
        assert!(info.contains("one, two."), "{info}");
        let git = p.saved().join(GIT);
        assert!(
            git.is_dir() && info.contains(git.to_str().unwrap()),
            "{info}"
        );
        let tree = &keep.marks[&leader.0].git_tree;
        assert!(info.contains(tree), "{info}");
        let saved = keep
            .git
            .run(&["show", &format!("{tree}:one")], &[], end(), &RUN)
            .unwrap();
        assert_eq!(saved, b"leader");
    }

    #[test]
    fn a_save_during_exchange_undoes_what_has_already_changed() {
        for edited in ["b", "unrelated"] {
            let p = Project::new();
            for name in ["a", "b", "unrelated"] {
                p.write(name, "before");
            }
            p.git(&["add", "--", "."]);
            let mut keep = p.keep();
            let start = keep.start();
            call(&mut keep, || {
                p.write("a", "model");
                p.write("b", "model");
            });
            let mut saved = false;
            let refused = keep
                .exchange(
                    &start,
                    &Watch {
                        end: end(),
                        cancel: &RUN,
                    },
                    &mut || {
                        if !saved && p.read("a") == b"before" {
                            p.write(edited, "person");
                            saved = true;
                        }
                        Ok(())
                    },
                )
                .unwrap_err();
            assert!(saved);
            assert_eq!(refused.files, [PathBuf::from(edited)]);
            assert_eq!(p.read("a"), b"model");
            assert_eq!(p.read(edited), b"person");
            if edited != "b" {
                assert_eq!(p.read("b"), b"model");
            }
            drop(keep);
            assert_eq!(p.recover(), None);
        }
    }

    #[test]
    fn what_git_does_not_know_is_never_touched() {
        let p = Project::new();
        p.write(".gitignore", "*.ignored\n");
        p.write("tracked", "original");
        p.git(&["add", "--", "."]);
        p.write("local", "local data");
        p.write("cache/sample.ignored", "cache data");
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write("tracked", "model");
            p.remove("local");
            p.write("cache/sample.ignored", "changed cache");
            p.write("new", "new data");
            p.write("new.ignored", "new build output");
            p.git(&["add", "--", "new"]);
        });
        let refused = keep.put_back(&start, end(), &RUN).unwrap_err();
        assert_eq!(refused.why, PROTECTED);
        assert_eq!(refused.files, [PathBuf::from("local")]);
        assert!(!p.path.join("local").exists());
        assert_eq!(p.read("cache/sample.ignored"), b"changed cache");
        assert_eq!(p.read("tracked"), b"model");
        assert_eq!(p.read("new"), b"new data");
        assert_eq!(p.read("new.ignored"), b"new build output");
    }

    #[test]
    fn a_build_folder_does_not_stop_a_takeover() {
        let p = Project::new();
        p.write(".gitignore", "/target/\n/node_modules/\n*.tmp\n");
        p.write("source", "before");
        p.git(&["add", "--", "."]);
        p.write("target/forced", "tracked even under the ignored folder");
        p.git(&["add", "-f", "--", "target/forced"]);
        p.write("target/old", "build output");
        p.write("node_modules/old", "installed");
        let modules = p.path.join("node_modules");
        fs::set_permissions(&modules, fs::Permissions::from_mode(0o000)).unwrap();
        let mut keep = p.keep();
        call(&mut keep, || {
            p.write("source", "model");
            p.write("target/forced", "model");
            p.write("target/old", "new build output");
            fs::set_permissions(&modules, fs::Permissions::from_mode(0o755)).unwrap();
            p.write("node_modules/dependency", "installed");
            p.write("new/result", "model");
        });
        p.write("target/background", "running build");
        p.write("new/build.tmp", "running build");
        p.write("build/cache.tmp", "running build");
        keep.put_back(&keep.start(), end(), &RUN).unwrap();
        assert_eq!(p.read("source"), b"before");
        assert_eq!(
            p.read("target/forced"),
            b"tracked even under the ignored folder"
        );
        assert_eq!(p.read("target/old"), b"new build output");
        assert_eq!(p.read("target/background"), b"running build");
        assert_eq!(p.read("node_modules/dependency"), b"installed");
        assert!(!p.path.join("new/result").exists());
        assert_eq!(p.read("new/build.tmp"), b"running build");
        assert_eq!(p.read("build/cache.tmp"), b"running build");
    }

    #[test]
    fn an_env_file_is_never_read_and_never_a_reason() {
        fn check(folder: &Path, fixture: &[u8]) {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    check(&entry.path(), fixture);
                } else {
                    let data = fs::read(entry.path()).unwrap();
                    assert!(!data.windows(fixture.len()).any(|part| part == fixture));
                    assert!(
                        !entry
                            .path()
                            .ends_with(format!("{:x}", Sha256::digest(fixture)))
                    );
                }
            }
        }

        let p = Project::new();
        let fixture = b"A fixture standing in for local configuration";
        p.write(".gitignore", ".env\n");
        p.write("source", "before");
        p.git(&["add", "--", "."]);
        p.write(".env", fixture);
        let mut keep = p.keep();
        call(&mut keep, || {
            p.remove(".env");
            symlink("absent", p.path.join(".env")).unwrap();
            p.write("source", "model");
        });
        keep.put_back(&keep.start(), end(), &RUN).unwrap();
        assert!(
            fs::symlink_metadata(p.path.join(".env"))
                .unwrap()
                .is_symlink()
        );
        check(&p.storage, fixture);
    }

    #[test]
    fn an_order_keeps_no_copy_of_the_target_of_a_private_link() {
        let project = Project::new();
        project.write("ordinary", "velderleaf");
        project.git(&["add", "ordinary"]);
        symlink("ordinary", project.path.join(".env")).unwrap();
        let private = Arc::new(OrderSecrets::scan(&project.path, &[], end(), &|| false).unwrap());
        let keep =
            Keep::begin_with_private(&project.path, &project.storage, end(), &RUN, Some(private))
                .unwrap();
        assert!(matches!(
            slot(&keep.original, Path::new("ordinary")),
            Some(Slot::Protected(_))
        ));
        keep.forget();
    }

    #[test]
    fn a_changed_gitignore_does_not_lose_a_file() {
        let p = Project::new();
        p.write(".gitignore", "/discard/\n");
        p.write("source", "before");
        let odd_path = p.path.join("file-\n\"\\");
        fs::write(&odd_path, "before").unwrap();
        p.write("sub/.gitignore", "*.keep\n!important.keep\n");
        p.write(".git/info/exclude", "local-data\n");
        let global = p._home.path().join("global-ignore");
        fs::write(&global, "*.local\n").unwrap();
        p.git(&["config", "core.excludesFile", global.to_str().unwrap()]);
        p.git(&["add", "--", "."]);
        p.write("discard/local", "ignored at the start");
        let mut keep = p.keep();
        call(&mut keep, || {
            p.write(".gitignore", "/new\n");
            p.remove("sub/.gitignore");
            p.write("new", "take this away");
            fs::write(&odd_path, "changed").unwrap();
            p.write("sub/important.keep", "take this away too");
            p.write("sub/local.keep", "leave this here");
            p.write("discard/local", "leave this too");
            p.write(".git/info/exclude", "/new\n");
            fs::write(&global, "/new\n").unwrap();
            p.write("local-data", "leave local data");
            p.write("fixture.local", "leave global excludes");
        });
        keep.put_back(&keep.start(), end(), &RUN).unwrap();
        assert!(!p.path.join("new").exists());
        assert_eq!(fs::read(&odd_path).unwrap(), b"before");
        assert!(!p.path.join("sub/important.keep").exists());
        assert_eq!(p.read("sub/local.keep"), b"leave this here");
        assert_eq!(p.read("discard/local"), b"leave this too");
        assert_eq!(p.read("local-data"), b"leave local data");
        assert_eq!(p.read("fixture.local"), b"leave global excludes");
        assert_eq!(p.read(".gitignore"), b"/discard/\n");
        assert_eq!(p.read("sub/.gitignore"), b"*.keep\n!important.keep\n");

        drop(keep);
        p.write(
            "discard/.gitignore",
            "these rules are inside an ignored folder\n",
        );
        p.write("discard/deeper/data", "ignored in the whole worktree");
        let inside = Keep::begin(&p.path.join("discard/deeper"), &p.storage, end(), &RUN).unwrap();
        assert!(inside.last.is_empty());
        assert!(!inside.state.join("git/ignores/discard/.gitignore").exists());
    }

    #[test]
    fn a_submodule_uses_its_own_git_ignore_rules() {
        let module = Project::new();
        module.write(".gitignore", "*.tmp\n");
        module.write("tracked.tmp", "before");
        module.git(&["add", "--", ".gitignore"]);
        module.git(&["add", "-f", "--", "tracked.tmp"]);
        module.git(&["commit", "-qm", "Start"]);

        let p = Project::new();
        p.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            module.path.to_str().unwrap(),
            "module",
        ]);
        p.write(".gitignore", "/module/\n");
        p.write("source", "before");
        p.git(&["add", "--", "."]);
        p.write(".git/modules/module/info/exclude", "/built/\n");
        p.write("module/built/cache", "before");
        p.write("module/local", "unignored");
        assert_eq!(
            Keep::begin(&p.path, &p.storage, end(), &RUN)
                .err()
                .as_deref(),
            Some(CHANGED_SUBMODULE)
        );
        p.remove("module/local");

        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write("module/built/cache", "build output");
            p.write("module/build.tmp", "build output");
            p.write("source", "model");
        });
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(p.read("module/built/cache"), b"build output");
        assert_eq!(p.read("source"), b"before");

        call(&mut keep, || p.write("module/tracked.tmp", "changed"));
        let refused = keep.put_back(&start, end(), &RUN).unwrap_err();
        assert_eq!(refused.files, [PathBuf::from("module/tracked.tmp")]);
    }

    #[test]
    #[ignore = "prints timings for a large working copy"]
    fn time_a_large_project() {
        let p = Project::new();
        p.write(".gitignore", "/target/\n");
        for folder in 0..2_000 {
            let dir = format!("project-{folder:04}");
            for file in 0..10 {
                p.write(&format!("{dir}/{file}"), format!("tracked {folder}/{file}"));
            }
        }
        p.git(&["add", "-f", "--", "."]);
        for file in 0..60_000 {
            p.write(&format!("target/{file}"), "ignored");
        }
        let now = Instant::now();
        let mut keep = Keep::begin(
            &p.path,
            &p.storage,
            Instant::now() + Duration::from_secs(60),
            &RUN,
        )
        .unwrap();
        eprintln!("begin: {:?}", now.elapsed());
        let now = Instant::now();
        call(&mut keep, || {});
        eprintln!("before_call + after_call: {:?}", now.elapsed());
        p.write("project-0000/0", "changed");
        let now = Instant::now();
        assert_ne!(keep.mark(end(), &RUN).unwrap(), keep.start());
        eprintln!("mark: {:?}", now.elapsed());
        let now = Instant::now();
        keep.capture(
            &Watch {
                end: end(),
                cancel: &RUN,
            },
            false,
        )
        .unwrap();
        eprintln!("one observation's file scan: {:?}", now.elapsed());
    }

    #[test]
    fn both_results_can_be_exchanged_more_than_once() {
        let p = Project::new();
        p.write("tracked", "start");
        p.write("shape", "file at the start");
        fs::create_dir(p.path.join("empty")).unwrap();
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write("tracked", "A");
            p.remove("shape");
            p.write("shape/deep/a", "A only");
            p.write("empty/a", "also A");
        });
        let a = keep.mark(end(), &RUN).unwrap();
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(p.read("shape"), b"file at the start");
        assert!(p.path.join("empty").is_dir());

        call(&mut keep, || {
            p.write("tracked", "B");
            p.write("b", "B only");
        });
        let b = keep.mark(end(), &RUN).unwrap();
        for _ in 0..3 {
            keep.put_back(&a, end(), &RUN).unwrap();
            assert_eq!(p.read("tracked"), b"A");
            assert_eq!(p.read("shape/deep/a"), b"A only");
            assert_eq!(p.read("empty/a"), b"also A");
            assert!(!p.path.join("b").exists());
            assert_eq!(keep.mark(end(), &RUN).unwrap(), a);
            keep.put_back(&b, end(), &RUN).unwrap();
            assert_eq!(p.read("tracked"), b"B");
            assert_eq!(p.read("b"), b"B only");
            assert_eq!(p.read("shape"), b"file at the start");
            assert!(p.path.join("empty").is_dir());
            assert!(!p.path.join("empty/a").exists());
            assert_eq!(keep.mark(end(), &RUN).unwrap(), b);
        }
    }

    #[test]
    fn the_other_result_comes_back_after_a_restart_and_again() {
        let p = Project::new();
        assert_eq!(
            p.swap().unwrap_err().why,
            "There is no other result to take back."
        );
        p.offer();
        p.write("new/still-here.tmp", "ignored under start rules");
        p.write("target/build", "later build output");
        let another = swap(&p.path, &p.storage, "another chat", end(), &RUN);
        assert_eq!(another.unwrap_err().why, NO_OFFER);
        assert_eq!(p.swap().unwrap(), "the first");
        assert_eq!(p.read("one"), b"first");
        assert_eq!(p.read("shape/deep/file"), b"first");
        assert!(!p.path.join("new/result").exists());
        assert_eq!(p.read("new/still-here.tmp"), b"ignored under start rules");
        assert_eq!(p.swap().unwrap(), "the second");
        assert_eq!(p.read("one"), b"second");
        assert_eq!(p.read("shape"), b"second");
        assert_eq!(p.read("new/result"), b"second");
        assert_eq!(p.read("target/build"), b"later build output");
        let _next_chat = Keep::begin(&p.path.join("new"), &p.storage, end(), &RUN).unwrap();
        assert_eq!(
            p.swap().unwrap_err().why,
            "There is no other result to take back."
        );
    }

    #[test]
    fn a_swap_after_the_person_changed_a_file_changes_nothing() {
        for contents in ["person", "second"] {
            let p = Project::new();
            p.offer();
            p.write("one", contents);
            let refused = p.swap().unwrap_err();
            assert_eq!(refused.why, OUTSIDE_CHANGE);
            assert_eq!(refused.files, [PathBuf::from("one")]);
            assert_eq!(p.read("one"), contents.as_bytes());
            assert_eq!(p.read("shape"), b"second");
            assert_eq!(p.read("new/result"), b"second");
            assert!(!p.saved().join(JOURNAL).exists());
        }
    }

    #[test]
    fn a_swap_is_finished_after_a_kill_at_every_step() {
        let interrupted = |at| {
            let p = Project::new();
            p.offer();
            let mut steps = 0;
            let result = swap_with_step(
                &p.path,
                &p.storage,
                "a message",
                &Watch {
                    end: end(),
                    cancel: &RUN,
                },
                &mut || {
                    steps += 1;
                    if steps == at {
                        Err(io::Error::other("stop"))
                    } else {
                        Ok(())
                    }
                },
            );
            assert_eq!(result.is_err(), at <= steps, "step {at}: {result:?}");
            let notice = p.recover();
            assert_eq!(p.read("one"), b"first", "step {at}: {notice:?}");
            assert_eq!(p.read("shape/deep/file"), b"first", "step {at}");
            assert!(!p.path.join("new").exists(), "step {at}");
            assert_eq!(p.recover(), None);
            let stays = p.swap().unwrap_or_else(|why| panic!("step {at}: {why:?}"));
            assert_eq!(stays, "the second", "step {at}");
            assert_eq!(p.read("one"), b"second", "step {at}");
            assert_eq!(p.read("shape"), b"second", "step {at}");
            assert_eq!(p.read("new/result"), b"second", "step {at}");
            steps
        };
        let steps = interrupted(usize::MAX);
        assert!(steps > 20);
        for step in 1..=steps {
            interrupted(step);
        }

        let p = Project::new();
        p.offer();
        let stopped = swap_with_step(
            &p.path,
            &p.storage,
            "a message",
            &Watch {
                end: end(),
                cancel: &RUN,
            },
            &mut || {
                if Offer::read(&p.saved())?.exchange.is_some() {
                    Err(io::Error::other("stop"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(stopped.is_err());
        p.write("one", "second");
        assert!(p.recover().is_some());
        assert_eq!(p.read("one"), b"second");
        assert_eq!(p.swap().unwrap_err().files, [PathBuf::from("one")]);
    }

    fn interrupted(at: usize) -> usize {
        let p = Project::new();
        for name in ["one", "two", "gone", "three", "four"] {
            p.write(name, name);
        }
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            for name in ["one", "two", "three", "four"] {
                p.write(name, "replacement");
            }
            p.remove("gone");
            p.write("new/deep/file", "new");
        });
        let mut steps = 0;
        let stopped = keep
            .exchange(
                &start,
                &Watch {
                    end: end(),
                    cancel: &RUN,
                },
                &mut || {
                    steps += 1;
                    if steps == at {
                        Err(io::Error::other("stop"))
                    } else {
                        Ok(())
                    }
                },
            )
            .is_err();
        assert_eq!(stopped, at <= steps, "step {at}");
        drop(keep);
        let notice = p.recover();
        if stopped && p.saved().join(JOURNAL).exists() {
            panic!("journal left at step {at}: {notice:?}");
        }
        for name in ["one", "two", "gone", "three", "four"] {
            assert_eq!(p.read(name), name.as_bytes(), "step {at}");
        }
        assert!(!p.path.join("new").exists(), "step {at}");
        assert_eq!(fs::read_dir(&p.path).unwrap().count(), 6, "step {at}");
        assert_eq!(p.recover(), None);
        steps
    }

    #[test]
    fn an_exchange_is_finished_after_a_kill_at_every_step() {
        let count = interrupted(usize::MAX);
        assert!(count > 30);
        for step in 1..=count {
            interrupted(step);
        }
    }

    #[test]
    fn recovery_leaves_a_third_version_and_finishes_the_other_files() {
        let p = Project::new();
        p.write("a", "before");
        p.write("b", "before");
        p.write("c", "before");
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            for name in ["a", "b", "c"] {
                p.write(name, "model");
            }
        });
        assert!(
            keep.exchange(
                &start,
                &Watch {
                    end: end(),
                    cancel: &RUN
                },
                &mut || {
                    if p.read("a") == b"before" {
                        Err(io::Error::other("stop"))
                    } else {
                        Ok(())
                    }
                }
            )
            .is_err()
        );
        drop(keep);
        p.write("a", "person");
        p.write("b", "also person");
        assert!(p.recover().unwrap().contains("left 2 changed files alone"));
        assert_eq!(p.read("a"), b"person");
        assert_eq!(p.read("b"), b"also person");
        assert_eq!(p.read("c"), b"before");
        assert_eq!(p.recover(), None);
    }

    #[test]
    fn unsafe_starting_states_leave_the_project_alone() {
        let p = Project::new();
        let begin = || Keep::begin(&p.path, &p.storage, end(), &RUN);
        p.write(".git/MERGE_HEAD", "merge in progress");
        assert!(begin().err().unwrap().contains("merge"));
        p.remove(".git/MERGE_HEAD");
        p.git(&["config", "core.sparseCheckout", "true"]);
        assert!(begin().err().unwrap().contains("sparse"));
        p.git(&["config", "core.sparseCheckout", "false"]);
        let elapsed = Keep::begin(&p.path, &p.storage, Instant::now(), &RUN);
        assert!(elapsed.is_err());
        // Nor do they leave copies of it behind.
        let storage = p.storage.canonicalize().unwrap();
        let home = home_for(&p.path.canonicalize().unwrap(), &storage);
        assert!(home.is_dir() && !home.join(MESSAGE).exists());
        let not_git = tempfile::tempdir().unwrap();
        assert!(
            Keep::begin(not_git.path(), &p.storage, end(), &RUN)
                .err()
                .unwrap()
                .contains("Git")
        );

        let module = Project::new();
        module.write("member", "before");
        module.git(&["add", "--", "."]);
        module.git(&["commit", "-qm", "Initial files"]);
        p.git(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            module.path.to_str().unwrap(),
            "module",
        ]);
        p.git(&["commit", "-qm", "Add submodule"]);
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || p.write("module/member", "model"));
        assert!(
            keep.put_back(&start, end(), &RUN)
                .unwrap_err()
                .files
                .contains(&PathBuf::from("module/member"))
        );
        drop(keep);
        assert_eq!(begin().err().as_deref(), Some(CHANGED_SUBMODULE));
    }

    #[test]
    fn a_link_leads_nowhere_outside() {
        let p = Project::new();
        p.write("other", "before");
        p.write("inside/item", "before");
        p.git(&["add", "--", "."]);
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("item");
        fs::write(&outside_file, "outside").unwrap();
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.remove("inside/item");
            fs::remove_dir(p.path.join("inside")).unwrap();
            symlink(outside.path(), p.path.join("inside")).unwrap();
            p.write("other", "model");
        });
        let refused = keep.put_back(&start, end(), &RUN).unwrap_err();
        assert!(refused.files.contains(&PathBuf::from("inside")));
        assert_eq!(fs::read(outside_file).unwrap(), b"outside");
        assert_eq!(p.read("other"), b"model");
    }

    #[test]
    fn the_change_has_no_secret_and_names_what_did_not_fit() {
        let p = Project::new();
        p.write(".gitignore", ".env\n");
        p.write(".env", "private fixture");
        p.write("a", "old\n");
        p.git(&["add", "--", "."]);
        let mut keep = p.keep();
        let start = keep.start();
        let placeholder = "redact this example ".repeat(500);
        call(&mut keep, || {
            p.write("a", format!("{placeholder}\n"));
            p.write("b", "long ".repeat(1000));
            p.write(".env", "hidden fixture");
        });
        let now = keep.mark(end(), &RUN).unwrap();
        let change = keep
            .change(
                &start,
                &now,
                200,
                &|s| s.replace(&placeholder, "[removed]"),
                end(),
                &RUN,
            )
            .unwrap();
        assert_eq!(change.files, ["a", "b"].map(PathBuf::from));
        assert_eq!(change.left_out, [PathBuf::from("b")]);
        assert!(change.text.contains("+[removed]\n"), "{}", change.text);
        assert!(change.text.len() <= 200);
        for removed in ["redact this example", "hidden fixture", "long long", ".env"] {
            assert!(!change.text.contains(removed));
        }
    }

    #[test]
    fn the_projects_own_git_is_not_changed() {
        fn contents(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut all = BTreeMap::new();
            for entry in fs::read_dir(path).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    all.extend(contents(&entry.path()));
                } else {
                    all.insert(entry.path(), fs::read(entry.path()).unwrap());
                }
            }
            all
        }
        let p = Project::new();
        p.write("file", "committed");
        p.git(&["add", "--", "."]);
        p.git(&["commit", "-qm", "start"]);
        p.git(&["update-index", "--split-index"]);
        let before = contents(&p.path.join(".git"));
        let mut keep = p.keep();
        let start = keep.start();
        call(&mut keep, || {
            p.write("file", "changed");
            p.write("new", "new");
        });
        let mark = keep.mark(end(), &RUN).unwrap();
        keep.change(&start, &mark, 1000, &|s| s, end(), &RUN)
            .unwrap();
        keep.put_back(&start, end(), &RUN).unwrap();
        assert_eq!(contents(&p.path.join(".git")), before);
        assert_eq!(fs::metadata(p.saved()).unwrap().mode() & 0o777, 0o700);
    }
}
