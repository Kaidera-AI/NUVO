// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::Metadata,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::{Mutex, atomic::AtomicBool},
    time::{Duration, Instant, SystemTime},
};

use rustix::fs::{AtFlags, FileType, statat};

mod look;
pub(crate) use look::Unsaved;

use super::{ReviewMask, Sandbox, directory_entries, hides_folder, system, walk_project};
use crate::{client::lock, files};

const SCAN_TIME: Duration = Duration::from_secs(20);
/// How long a look at the project may take before another model gets anything of it.
pub(crate) const LOOK: Duration = SCAN_TIME;
const SCAN_ENTRIES: usize = 2_000_000;
const NOTICE_NAMES: usize = 5;
const MAX_NAMES: usize = 100;
const MOST_OWN_ENTRIES: usize = 1_000;
/// NUVO needs the other open files itself. Without one, a missing name ends the box.
const MOST_HELD: usize = 128;
/// The same for private files that the order made.
const MOST_OWN_HELD: usize = 32;
/// A look at the times of so many folders takes about 30 ms.
const MOST_FOLDERS: usize = 10_000;
/// Nobody keeps private files of a project here, and there may be very many folders.
const NOT_WATCHED: [&str; 3] = [".git", "node_modules", "target"];
/// Two changes in one step of a coarse disk clock look like one.
const SETTLED: Duration = Duration::from_secs(2);

type Identity = (u64, u64);
/// Of a link also what it leads to, and of a folder what is in it.
type OwnState = (
    files::State,
    Option<SystemTime>,
    Option<files::State>,
    Option<(u64, Time)>,
);
/// Of the clock of the disk, as a file has it.
type Time = (i64, i64);

/// From the moment a program could start until it was over, by the clock of the disk. Only what is
/// new or changed in between can be its own.
#[derive(Clone, Copy)]
pub(crate) struct Span {
    pub began: SystemTime,
    pub over: SystemTime,
}

impl Span {
    fn holds(&self, time: Time) -> bool {
        let at = |time: SystemTime| {
            let since = time.duration_since(SystemTime::UNIX_EPOCH);
            since.map_or((0, 0), |time| {
                (time.as_secs().cast_signed(), i64::from(time.subsec_nanos()))
            })
        };
        let began = at(self.began);
        // Some disks know only whole seconds.
        (time >= began || time.1 == 0 && time.0 == began.0) && time <= at(self.over)
    }
}

/// What the disk writes on a file that is made now. On Linux that clock goes in steps.
pub(crate) fn disk_now() -> SystemTime {
    #[cfg(target_os = "linux")]
    {
        let now = rustix::time::clock_gettime(rustix::time::ClockId::RealtimeCoarse);
        let nanos = u32::try_from(now.tv_nsec).unwrap_or_default();
        SystemTime::UNIX_EPOCH + Duration::new(now.tv_sec.cast_unsigned(), nanos)
    }
    #[cfg(not(target_os = "linux"))]
    SystemTime::now()
}

#[derive(Clone, Copy, Debug)]
struct BoxIdentity {
    number: Identity,
    born: Option<SystemTime>,
    links: Option<u64>,
}

impl BoxIdentity {
    fn differs_from(self, before: Option<Self>) -> bool {
        before.is_none_or(|before| {
            // If the file system does not know the birth time, use its device and inode.
            self.number != before.number
                || self
                    .born
                    .zip(before.born)
                    .is_some_and(|(now, then)| now != then)
                || self
                    .links
                    .zip(before.links)
                    .is_some_and(|(now, then)| now > then)
        })
    }
}

/// A private file or folder when the box began.
#[derive(Debug)]
struct Covered {
    identity: BoxIdentity,
    /// The file itself, whatever happens to its name.
    #[cfg(target_os = "linux")]
    file: Option<std::fs::File>,
}

impl Covered {
    /// Where the system says that the file is now, with " (deleted)" behind a deleted name.
    #[cfg(target_os = "linux")]
    fn place(&self) -> Option<PathBuf> {
        use std::os::fd::AsRawFd;
        let file = self.file.as_ref()?;
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()
    }

    /// Whether the box may read the file now that its old name is gone.
    #[cfg(target_os = "linux")]
    fn open_without_its_name(&self, path: &Path, folders: &[&Self]) -> bool {
        let info = self.file.as_ref().and_then(|file| file.metadata().ok());
        let (Some(info), Some(place)) = (info, self.place()) else {
            return true;
        };
        let links = info.nlink();
        if self.identity.links.is_some_and(|before| links > before) {
            return true;
        }
        // The cover goes along with a file that is renamed. It is lost when that name is deleted.
        // Then every other name shows the file, and at a new place there may be a new one.
        if let Some(deleted) = place.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            return links != 0 || deleted != path.as_os_str().as_bytes();
        }
        // The cover of a folder does not go along with a file that leaves the folder.
        let inside = |folder: &&Self| {
            folder
                .place()
                .is_some_and(|folder| place.starts_with(folder))
        };
        !folders.iter().all(inside)
    }

    /// A Mac covers the old name. A moved file may be readable at its new one.
    #[cfg(not(target_os = "linux"))]
    fn open_without_its_name(&self, _path: &Path, _folders: &[&Self]) -> bool {
        true
    }
}

#[derive(Debug, Default)]
pub(crate) struct SecretPaths {
    hidden: usize,
    paths: BTreeMap<PathBuf, Option<Covered>>,
}

impl SecretPaths {
    pub(crate) fn hidden(&self) -> usize {
        self.hidden
    }

    pub(super) fn include<'a>(
        &mut self,
        paths: impl Iterator<Item = &'a PathBuf>,
    ) -> io::Result<()> {
        for path in paths {
            if !self.paths.contains_key(path) {
                let covered = path_identity(path)?.map(|identity| Covered {
                    identity,
                    #[cfg(target_os = "linux")]
                    file: (self.paths.len() < MOST_HELD)
                        .then(|| hold(path, identity.number))
                        .flatten(),
                });
                self.paths.insert(path.clone(), covered);
            }
        }
        Ok(())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub(crate) fn stale(&self) -> bool {
        self.paths.iter().any(|(path, before)| {
            let Ok(now) = path_identity(path) else {
                return false;
            };
            match (now, before) {
                (Some(now), before) => {
                    now.differs_from(before.as_ref().map(|before| before.identity))
                }
                (None, None) => false,
                (None, Some(before)) => {
                    let folders = path.ancestors().skip(1);
                    let folders: Vec<_> = folders
                        .filter_map(|folder| self.paths.get(folder)?.as_ref())
                        .collect();
                    before.open_without_its_name(path, &folders)
                }
            }
        })
    }
}

#[derive(Default)]
struct Names {
    paths: BTreeSet<PathBuf>,
    links: Option<u64>,
    hidden: bool,
}

/// A private file that the order made, as it was at the last look.
struct Own {
    state: OwnState,
    directory: bool,
    /// The file itself, whatever happens to its name.
    #[cfg(target_os = "linux")]
    file: Option<std::fs::File>,
}

impl Own {
    fn new(path: &Path, info: &Metadata, state: OwnState, hold: bool) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = (path, hold);
        Self {
            state,
            directory: info.is_dir(),
            #[cfg(target_os = "linux")]
            file: hold.then(|| self::hold(path, identity(info))).flatten(),
        }
    }

    fn identity(&self) -> Identity {
        let (dev, ino, ..) = self.state.0;
        (dev, ino)
    }

    /// Whether the file may still be there under some name. When it is gone, the disk may give its
    /// number to a file of the order. A Mac never gives a number again.
    fn may_remain(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self
            .file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .is_none_or(|info| info.nlink() != 0);
        #[cfg(not(target_os = "linux"))]
        true
    }
}

#[derive(Default)]
struct Known {
    files: HashMap<Identity, Names>,
    own: BTreeMap<PathBuf, Option<Own>>,
    hidden: BTreeSet<PathBuf>,
    /// How many names were hidden so far. A box that began with fewer does not hide them all.
    added: usize,
    /// Private names that are links.
    links: BTreeSet<PathBuf>,
    /// Where such links lead out of the project.
    elsewhere: look::Elsewhere,
    /// A link to something that NUVO cannot remember.
    unknown: Option<PathBuf>,
    /// The folders where a private file may appear, and how each was when NUVO read it. Without
    /// that, NUVO reads it at the next look.
    folders: BTreeMap<PathBuf, Option<files::State>>,
}

impl Known {
    fn hide(&mut self, path: PathBuf, id: Identity, directory: bool) {
        let names = self.files.entry(id).or_default();
        if !directory {
            // Only this name was seen. Look for any others when making the next box.
            names.links.get_or_insert(1);
        }
        names.paths.insert(path.clone());
        self.add(path);
    }

    fn add(&mut self, path: PathBuf) {
        if self.hidden.insert(path) {
            self.added += 1;
        }
    }

    /// Whether a hidden file or folder was only renamed. The cover of a running box goes along
    /// then. The box holds the file, so no other one can have its number.
    fn renamed(&self, id: &Identity) -> bool {
        cfg!(target_os = "linux")
            && self
                .files
                .values()
                .map(|names| names.paths.len())
                .sum::<usize>()
                < MOST_HELD
            && self.files.get(id).is_some_and(|names| {
                let gone = |path: &PathBuf| matches!(path_metadata(path), Ok(None));
                names.paths.iter().all(gone)
            })
    }
}

/// The private files that the order knows about.
pub(crate) struct OrderSecrets {
    folder: PathBuf,
    private_dirs: BTreeSet<PathBuf>,
    known: Mutex<Known>,
    allowed: Vec<PathBuf>,
    command_names: Vec<String>,
    deadline: Instant,
    /// By what a private file is known again under any name.
    memory: Mutex<look::Memory>,
    /// Every look takes a private name as a private file, whoever made it.
    by_name: bool,
    /// The last look did not end, so nothing here is known to be an ordinary file.
    failed: AtomicBool,
}

impl OrderSecrets {
    pub(crate) fn snapshot(&self) -> io::Result<SecretPaths> {
        let mut known = lock(&self.known);
        let mut private = SecretPaths {
            hidden: known.added,
            ..SecretPaths::default()
        };
        private.include(
            known
                .files
                .values()
                .flat_map(|names| &names.paths)
                .chain(&known.links),
        )?;
        let on_the_way: Vec<_> = known
            .links
            .iter()
            .flat_map(|link| links_from(link))
            .collect();
        private.include(on_the_way.iter())?;
        // Remember the new file at a private name so its other names can be found too.
        for (path, now) in &private.paths {
            if let Some(Covered { identity: now, .. }) = now
                && now.links.is_some()
                && known.hidden.contains(path)
                && !known
                    .files
                    .get(&now.number)
                    .is_some_and(|names| names.paths.contains(path))
            {
                known.hide(path.clone(), now.number, false);
            }
        }
        Ok(private)
    }

    pub(crate) fn scan(
        folder: &Path,
        allowed: &[PathBuf],
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let failed =
            |why| format!("NUVO could not check the project for private files because {why}.");
        let end = deadline.min(Instant::now() + SCAN_TIME);
        let stopped = || stop() || Instant::now() >= end;
        let timeout = || failed("the check ran out of time".into());
        let folder = system::real(folder).map_err(|e| failed(e.to_string()))?;
        let mut allowed_paths = Vec::new();
        for path in allowed {
            if stopped() {
                return Err(timeout());
            }
            let path = named_file(&folder, path)?;
            if !allowed_paths.contains(&path) {
                allowed_paths.push(path);
            }
        }
        let mut files = HashMap::<Identity, Names>::new();
        let mut folders = BTreeMap::from([(folder.clone(), None)]);
        let mut private_links = BTreeSet::new();
        walk_project(
            &folder,
            SCAN_ENTRIES,
            &stopped,
            |fd, name, path, kind, covered| {
                let directory = kind == FileType::Directory;
                let hidden =
                    covered || Sandbox::copy_hides(&path) && (!directory || hides_folder(&path));
                if matches!(kind, FileType::RegularFile | FileType::Symlink)
                    && (hidden
                        || name
                            .as_bytes()
                            .get(..4)
                            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b".env")))
                {
                    folders.insert(path.parent().unwrap().to_owned(), None);
                }
                if directory && !hidden && folders.len() < MOST_FOLDERS && watches(&folder, &path) {
                    let info = path_metadata(&path)?;
                    folders.insert(path.clone(), info.as_ref().and_then(as_read));
                }
                if hidden && kind == FileType::Symlink {
                    private_links.insert(path.clone());
                    match system::real(&path) {
                        Ok(target) if target.starts_with(&folder) => {
                            let info = target.symlink_metadata()?;
                            if info.is_file() {
                                let names = files.entry(identity(&info)).or_default();
                                names.hidden = true;
                                names.links = Some(info.nlink());
                                names.paths.insert(target);
                            } else if !covered {
                                return Err(uncovered_link(&path));
                            }
                        }
                        // The box shows nothing outside the project, except what was given with
                        // --read.
                        _ => {}
                    }
                } else if kind == FileType::RegularFile || hidden {
                    if !directory && kind != FileType::RegularFile {
                        return Err(io::Error::other(format!(
                            "{} is a private path of an unsupported kind",
                            path.display()
                        )));
                    }
                    let info = statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
                    if FileType::from_raw_mode(info.st_mode) != kind {
                        return Err(io::Error::other("a file changed during the check"));
                    }
                    if hidden || info.st_nlink > 1 {
                        let names = files.entry(stat_identity(&info)).or_default();
                        names.hidden |= hidden;
                        names.links = (!directory).then_some(info.st_nlink as u64);
                        names.paths.insert(path);
                    }
                }
                Ok(directory && hidden)
            },
        )
        .map_err(|error| failed(scan_error(error)))?;
        files.retain(|_, names| names.hidden);
        let mut hidden = BTreeSet::new();
        for names in files.values() {
            if stopped() {
                return Err(timeout());
            }
            if names.links.is_some() {
                folders.extend(
                    names
                        .paths
                        .iter()
                        .filter_map(|path| path.parent().map(|parent| (parent.to_owned(), None))),
                );
                hidden.extend(
                    names
                        .paths
                        .iter()
                        .filter(|path| !allowed_paths.contains(path))
                        .cloned(),
                );
            }
        }
        let command_names = allowed_paths
            .iter()
            .flat_map(|path| [relative(&folder, path), path])
            .filter_map(Path::to_str)
            .map(str::to_owned)
            .collect();
        if stopped() {
            return Err(timeout());
        }
        let private_dirs: BTreeSet<PathBuf> = files
            .values()
            .filter(|names| names.links.is_none())
            .flat_map(|names| names.paths.iter().cloned())
            .collect();
        folders.retain(|path, _| !path.ancestors().any(|path| private_dirs.contains(path)));
        let list = Self {
            folder,
            private_dirs,
            known: Mutex::new(Known {
                files,
                own: BTreeMap::new(),
                added: hidden.len(),
                hidden,
                links: private_links,
                elsewhere: Default::default(),
                unknown: None,
                folders,
            }),
            allowed: allowed_paths,
            command_names,
            deadline,
            memory: Mutex::new(look::Memory::new()?),
            by_name: false,
            failed: AtomicBool::new(false),
        };
        // A copy that stands there already is as private.
        let left = end.saturating_duration_since(Instant::now());
        list.look_now(None, left, stop)
            .map_err(|error| failed(scan_error(error)))?;
        let known = lock(&list.known);
        for path in &list.allowed {
            let info = path.symlink_metadata().map_err(|e| failed(e.to_string()))?;
            if !info.is_file()
                || !known
                    .files
                    .get(&identity(&info))
                    .is_some_and(|names| names.paths.contains(path))
            {
                return Err(format!(
                    "--may-read {} is unnecessary because programs can already read this file.",
                    relative(&list.folder, path).display()
                ));
            }
        }
        drop(known);
        Ok(list)
    }

    /// What is new or changed since the last look belongs to the order only while a program of it
    /// is running. Otherwise it may be the person's.
    pub(crate) fn observe(&self, during: bool, tell: impl FnMut(&str)) -> io::Result<usize> {
        self.observe_until(during, None, tell)
    }

    /// What is new or changed before or after `span` is not the program's own: the next look says
    /// whose it is.
    pub(crate) fn observe_until(
        &self,
        during: bool,
        span: Option<Span>,
        mut tell: impl FnMut(&str),
    ) -> io::Result<usize> {
        let foreign = |time: Time| during && span.is_some_and(|span| !span.holds(time));
        let mut known = lock(&self.known);
        // A private link may lead to another file by now.
        for path in known.links.clone() {
            if let Some(info) = path_metadata(&path)?.filter(Metadata::is_symlink) {
                self.cover(&mut known, path, &info);
            }
        }
        let seen = known
            .own
            .keys()
            .map(|path| path_metadata(path).map(|info| (path.clone(), info)))
            .collect::<io::Result<Vec<_>>>()?;
        let mut found = Vec::new();
        let mut own = Vec::new();
        let mut open = Vec::new();
        for (folder, before) in &known.folders {
            match path_metadata(folder) {
                Ok(Some(info)) if info.is_dir() && Some(files::state(&info)) != *before => {
                    // Another folder may stand at the name now.
                    let other = before.is_some_and(|old| (old.0, old.1) != identity(&info));
                    let foreign_folder = other && foreign(files::state(&info).3[1]);
                    open.push((folder.clone(), info, foreign_folder));
                }
                Ok(_) => {}
                Err(error) if closed(&error) => {}
                Err(error) => return Err(error),
            }
        }
        while let Some((folder, info, in_foreign)) = open.pop() {
            let (_, entries) = match directory_entries(&folder) {
                Ok(opened) => opened,
                Err(error)
                    if missing(&error)
                        || closed(&error)
                        || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            known.folders.insert(folder.clone(), as_read(&info));
            let mut left = false;
            for entry in entries {
                let entry = entry?;
                let name = entry.file_name();
                if matches!(name.to_bytes(), b"." | b"..") {
                    continue;
                }
                let path = folder.join(std::ffi::OsStr::from_bytes(name.to_bytes()));
                if matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
                    && known.folders.len() < MOST_FOLDERS
                    && !known.folders.contains_key(&path)
                    && watches(&self.folder, &path)
                    && let Some(info) = path_metadata(&path)?.filter(Metadata::is_dir)
                {
                    // What is in a folder that somebody else brought came with it, however old it is.
                    let late = in_foreign || foreign(files::state(&info).3[1]);
                    open.push((path.clone(), info, late));
                }
                if known.hidden.contains(&path)
                    || known.links.contains(&path)
                    || known.own.contains_key(&path)
                    || self.private_dirs.contains(&path)
                    || self.allows(&path)
                    || !Sandbox::copy_hides(&path)
                {
                    continue;
                }
                let Some(info) = path_metadata(&path)? else {
                    continue;
                };
                let folder = info.is_dir() && hides_folder(&path);
                if !(info.is_file() || info.is_symlink() || folder) {
                    continue;
                }
                if !during {
                    found.push((path, info));
                } else if !known.files.contains_key(&identity(&info)) {
                    let state = own_state(&path, &info);
                    if in_foreign || foreign(changed_at(&state)) {
                        left = true;
                    } else {
                        own.push((path, info, state));
                    }
                }
            }
            if left {
                known.folders.insert(folder, None);
            }
        }
        let mut changed = Vec::new();
        let hold = known.own.len() + own.len() <= MOST_OWN_HELD;
        for (path, info) in seen {
            let before = known.own[&path].as_ref();
            let now = info.as_ref().map(|info| own_state(&path, info));
            if now == before.map(|before| before.state)
                && before.is_none_or(|before| !before.directory || before.state.3.is_some())
            {
                continue;
            }
            if now.as_ref().is_some_and(|now| foreign(changed_at(now))) {
                continue;
            }
            if during {
                let now = info
                    .zip(now)
                    .map(|(info, state)| Own::new(&path, &info, state, hold));
                known.own.insert(path, now);
                continue;
            }
            // Hide what stands there now, and also the old file: it may have another name. What an
            // old link led to is still there.
            let before = known.own.remove(&path).flatten();
            let new = info.as_ref().map(identity);
            let old = before.filter(|old| Some(old.identity()) != new && old.may_remain());
            if new.is_none() && old.is_none() {
                continue;
            }
            if let Some(info) = info {
                self.cover(&mut known, path.clone(), &info);
            }
            if let Some(old) = old {
                known.hide(path.clone(), old.identity(), old.directory);
                if let Some((dev, ino, ..)) = old.state.2 {
                    known.hide(path.clone(), (dev, ino), false);
                }
            }
            changed.push(path);
        }
        for (path, info) in found {
            let id = identity(&info);
            if known.renamed(&id) {
                // Whatever stands at the new name later is as private.
                known
                    .files
                    .entry(id)
                    .or_default()
                    .paths
                    .insert(path.clone());
                known.hidden.insert(path);
            } else {
                self.cover(&mut known, path, &info);
            }
        }
        for (path, info, state) in &own {
            let own = Own::new(path, info, *state, hold);
            known.own.insert(path.clone(), Some(own));
        }
        let hidden = known.added;
        drop(known);
        for (path, ..) in own.iter().take(NOTICE_NAMES) {
            tell(&format!(
                "A private file {} appeared during this command; commands of this run can read it.",
                self.name_in_line(path)
            ));
        }
        if own.len() > NOTICE_NAMES {
            tell(&format!(
                "{} more private files appeared during this command; commands of this run can read them.",
                own.len() - NOTICE_NAMES
            ));
        }
        for path in changed {
            tell(&format!(
                "The private file {} was changed while no command ran; it is hidden from this run now.",
                self.name_in_line(&path)
            ));
        }
        Ok(hidden)
    }

    /// A file tool has changed this file. If it is one of the order's private files, or one that
    /// a private link of the order leads to, it stays the order's.
    pub(crate) fn changed_by_order(&self, file: &Path) -> io::Result<()> {
        let file = files::real(file);
        let mut known = lock(&self.known);
        for (path, own) in &mut known.own {
            let now = path_metadata(path)?;
            // A file with two names is changed under one of them. The other keeps what it held:
            // of its state only the last time differs, because it has a name less.
            let lost_a_name = own.as_ref().zip(now.as_ref()).is_some_and(|(own, now)| {
                let (before, now) = (own.state.0, files::state(now));
                (before.0, before.1, before.2, before.3[0]) == (now.0, now.1, now.2, now.3[0])
            });
            if lost_a_name || files::real(path) == file {
                *own = now.map(|info| Own::new(path, &info, own_state(path, &info), true));
            }
        }
        Ok(())
    }

    /// Hide what stands at a private name now. Of a link, that is the file or folder it leads to.
    fn cover(&self, known: &mut Known, path: PathBuf, info: &Metadata) {
        if !info.is_symlink() {
            known.hide(path, identity(info), info.is_dir());
            return;
        }
        // The box shows nothing outside the project, except what was given with --read.
        if let Ok(target) = system::real(&path)
            && target != self.folder
            && target.starts_with(&self.folder)
            && !self.allows(&target)
            && let Ok(info) = target.symlink_metadata()
        {
            known.hide(target, identity(&info), info.is_dir());
        }
        if known.links.insert(path.clone()) {
            known.add(path);
        }
    }

    pub(crate) fn has_files(&self) -> bool {
        let known = lock(&self.known);
        !known.links.is_empty() || !known.files.is_empty() || !known.elsewhere.is_empty()
    }

    pub(crate) fn protects(&self, dev: u64, ino: u64) -> bool {
        lock(&self.known).files.contains_key(&(dev, ino))
    }

    pub(crate) fn command_names(&self) -> &[String] {
        &self.command_names
    }

    pub(crate) fn allowed(&self) -> &[PathBuf] {
        &self.allowed
    }

    pub(crate) fn hides_host_path(&self, path: &Path) -> bool {
        if self.has_failed() {
            return true;
        }
        if !self.has_files() {
            return false;
        }
        let real = files::real(path);
        self.refuses(path, &real, real.metadata().ok().as_ref(), false)
            // Another file may stand there by now, or none.
            || lock(&self.known).files.values().any(|names| names.paths.contains(path))
    }

    pub(crate) fn relative(&self, path: &Path) -> String {
        relative(&self.folder, path).display().to_string()
    }

    pub(super) fn allows(&self, path: &Path) -> bool {
        self.allowed
            .iter()
            .any(|allowed| allowed.as_os_str() == path.as_os_str())
    }

    pub(crate) fn notice(&self) -> Option<String> {
        let known = lock(&self.known);
        let hidden = if known.hidden.is_empty() {
            // An empty private folder should be reported too.
            known
                .files
                .values()
                .filter(|names| names.links.is_none())
                .flat_map(|names| &names.paths)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        } else {
            known.hidden.iter().collect::<Vec<_>>()
        };
        if hidden.is_empty() {
            return None;
        }
        let mut list = hidden
            .iter()
            .take(NOTICE_NAMES)
            .map(|path| self.name_in_line(path))
            .collect::<Vec<_>>()
            .join(", ");
        if hidden.len() > NOTICE_NAMES {
            list.push_str(&format!(" and {} more", hidden.len() - NOTICE_NAMES));
        }
        Some(format!(
            "\nThese files are hidden from every program in this order: {list}. If the work needs one of them, end with a line that starts with \"QUESTION FOR THE LEAD:\" and names it.\n"
        ))
    }

    /// The names of the hidden files, at most `MAX_NAMES`.
    pub(crate) fn hidden(&self) -> Vec<String> {
        let known = lock(&self.known);
        let names = known.hidden.iter().take(MAX_NAMES);
        names.map(|path| self.relative(path)).collect()
    }

    /// The last lines of the result file: what was `hidden` when it may matter, and what was allowed.
    pub(crate) fn result_lines(&self, hidden: &[String]) -> Vec<String> {
        let one = |name: &String| {
            let name = in_one_line(name);
            format!(
                "{name} was hidden from the programs of this order. To allow it: --may-read {name}"
            )
        };
        let mut lines: Vec<_> = hidden.iter().take(NOTICE_NAMES).map(one).collect();
        if hidden.len() > NOTICE_NAMES {
            lines.push(format!(
                "Hidden as well: {} more. The last line of the output names them.",
                lock(&self.known).hidden.len() - NOTICE_NAMES
            ));
        }
        lines.extend(self.allowed.iter().map(|path| {
            format!(
                "{} could be read by the programs of this order.",
                self.name_in_line(path)
            )
        }));
        lines
    }

    fn name_in_line(&self, path: &Path) -> String {
        in_one_line(&self.relative(path))
    }

    /// File tools run outside the box, so they check the file and its parents themselves.
    pub(super) fn refuses(
        &self,
        named: &Path,
        real: &Path,
        info: Option<&Metadata>,
        allow: bool,
    ) -> bool {
        let known = lock(&self.known);
        if known.files.is_empty() && known.links.is_empty() && known.elsewhere.is_empty() {
            return false;
        }
        if allow && self.allows(named) {
            return named != real
                || !info.is_some_and(|info| {
                    info.is_file()
                        && known
                            .files
                            .get(&identity(info))
                            .is_none_or(|names| names.paths.contains(real))
                });
        }
        known.hidden.contains(named)
            || known.hidden.contains(real)
            || known.elsewhere.covers(info)
            || named.ancestors().chain(real.ancestors()).any(|path| {
                known.links.contains(path)
                    && path.symlink_metadata().is_ok_and(|info| !info.is_symlink())
            })
            || info.is_some_and(|info| known.files.contains_key(&identity(info)))
            || real
                .ancestors()
                .skip(1)
                .take_while(|path| path.starts_with(&self.folder))
                .any(|path| {
                    path.metadata()
                        .is_ok_and(|info| known.files.contains_key(&identity(&info)))
                })
    }

    /// What a new box hides, and which files it shows although they are private. A file that got
    /// another place since the order began is looked for by its identity.
    pub(super) fn masks(&self, worker: bool) -> io::Result<(Vec<ReviewMask>, Vec<PathBuf>)> {
        let known = lock(&self.known);
        let end = self.deadline.min(Instant::now() + SCAN_TIME);
        let timed_out = || Instant::now() >= end;
        let same = |path: &Path, id, links: Option<u64>| {
            !timed_out()
                && path.symlink_metadata().is_ok_and(|info| {
                    identity(&info) == id && links.is_none_or(|links| info.nlink() == links)
                })
                && path.canonicalize().is_ok_and(|real| real == path)
        };
        let mut moved = HashMap::<Identity, BTreeSet<PathBuf>>::new();
        let as_before = known.files.iter().all(|(&id, names)| {
            // The count may include names outside the project that we never saw.
            let links = names.links.map(|count| count.min(names.paths.len() as u64));
            names.paths.iter().all(|path| same(path, id, links))
        });
        if !as_before {
            walk_project(
                &self.folder,
                SCAN_ENTRIES,
                &timed_out,
                |fd, name, path, kind, _| {
                    let directory = kind == FileType::Directory;
                    if directory || kind == FileType::RegularFile {
                        let info = statat(fd, name, AtFlags::SYMLINK_NOFOLLOW)?;
                        let id = stat_identity(&info);
                        if known.files.contains_key(&id) {
                            moved.entry(id).or_default().insert(path);
                        }
                    }
                    Ok(false)
                },
            )?;
        }
        let mut paths = BTreeMap::new();
        let mut shown = Vec::new();
        for (id, names) in &known.files {
            // No program in the box can replace a hidden file. When it is gone, somebody outside
            // did it, for example by saving it anew, and what is in its place now is as private.
            // Its identity elsewhere proves nothing: a disk gives it to the next new file.
            let mut there = moved.remove(id).unwrap_or_default();
            there.extend(names.paths.iter().cloned());
            let allowed = worker && names.paths.iter().any(|path| self.allows(path));
            let in_place = allowed
                && there
                    .iter()
                    .any(|path| self.allows(path) && path.symlink_metadata().is_ok());
            for path in there {
                let info = match path.symlink_metadata() {
                    Ok(info) => info,
                    Err(error) if missing(&error) => {
                        // A Mac rule can name a place even while it is empty.
                        if cfg!(target_os = "macos") && !(worker && self.allows(&path)) {
                            paths.insert(path, names.links.is_none());
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if allowed
                    && info.is_file()
                    && (!in_place || self.allows(&path))
                    && path.canonicalize().is_ok_and(|real| real == path)
                {
                    shown.push(path);
                } else {
                    paths.insert(path, info.is_dir());
                }
            }
        }
        // Leave the links alone. A file or folder put in their place is still private.
        for path in &known.links {
            match path.symlink_metadata() {
                // On a Mac the rule names this place even if it still holds a link.
                Ok(_) if cfg!(target_os = "macos") => {
                    paths.insert(path.clone(), true);
                }
                Ok(info) if info.is_file() || info.is_dir() => {
                    paths.insert(path.clone(), info.is_dir());
                }
                Err(error) if missing(&error) && cfg!(target_os = "macos") => {
                    paths.insert(path.clone(), true);
                }
                Ok(_) => {}
                Err(error) if missing(&error) => {}
                Err(error) => return Err(error),
            }
        }
        // What is private under another name of the list was not allowed by the person.
        shown.retain(|path| self.allows(path) || !paths.contains_key(path));
        let mut masks: Vec<ReviewMask> = Vec::new();
        let mut dirs = BTreeSet::new();
        for (path, directory) in paths {
            if timed_out() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if !path.ancestors().skip(1).any(|parent| dirs.contains(parent)) {
                if directory {
                    dirs.insert(path.clone());
                }
                masks.push(ReviewMask {
                    private_link: cfg!(target_os = "macos") && known.links.contains(&path),
                    path,
                    directory,
                });
            }
        }
        Ok((masks, shown))
    }
}

fn in_one_line(name: &str) -> String {
    name.replace('\r', "\\r").replace('\n', "\\n")
}

fn relative<'a>(folder: &Path, path: &'a Path) -> &'a Path {
    path.strip_prefix(folder).unwrap_or(path)
}

fn identity(info: &Metadata) -> Identity {
    (info.dev(), info.ino())
}

#[allow(clippy::unnecessary_cast)]
fn stat_identity(info: &rustix::fs::Stat) -> Identity {
    (info.st_dev as u64, info.st_ino as u64)
}

/// A folder that NUVO may not read is closed for the programs of the order too. When that changes,
/// its state is another one.
fn closed(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
}

fn missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn path_identity(path: &Path) -> io::Result<Option<BoxIdentity>> {
    Ok(path_metadata(path)?.map(|info| BoxIdentity {
        number: identity(&info),
        born: info.created().ok(),
        links: info.is_file().then(|| info.nlink()),
    }))
}

/// How a folder was that NUVO reads now, unless it has just changed: then it is read again.
fn as_read(info: &Metadata) -> Option<files::State> {
    let age = info.modified().ok()?.elapsed().ok()?;
    (age > SETTLED).then(|| files::state(info))
}

/// Whether a private file may appear in this folder. The one of a hidden folder is hidden with it.
fn watches(project: &Path, path: &Path) -> bool {
    !relative(project, path)
        .components()
        .any(|part| NOT_WATCHED.iter().any(|name| part.as_os_str() == *name))
        && !(Sandbox::copy_hides(path) && hides_folder(path))
}

/// The file at this path without reading it, if it is still the same one.
#[cfg(target_os = "linux")]
fn hold(path: &Path, number: Identity) -> Option<std::fs::File> {
    use rustix::fs::{Mode, OFlags, open};
    let file = std::fs::File::from(
        open(
            path,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?,
    );
    file.metadata()
        .is_ok_and(|info| identity(&info) == number)
        .then_some(file)
}

fn own_state(path: &Path, info: &Metadata) -> OwnState {
    let target = info.is_symlink().then(|| path.metadata().ok()).flatten();
    (
        files::state(info),
        info.created().ok(),
        target.as_ref().map(files::state),
        info.is_dir().then(|| own_folder_state(path)).flatten(),
    )
}

/// When it last changed, or what it leads to or holds.
fn changed_at(state: &OwnState) -> Time {
    let (file, _, target, folder) = state;
    let target = target.map(|target| target.3[1]);
    let folder = folder.map(|(_, newest)| newest);
    file.3[1].max(target.max(folder).unwrap_or(file.3[1]))
}

fn own_folder_state(folder: &Path) -> Option<(u64, Time)> {
    let mut entries = BTreeMap::new();
    let mut newest = (0, 0);
    walk_project(
        folder,
        MOST_OWN_ENTRIES,
        &|| false,
        |fd, name, path, _, _| {
            let state = files::state_at(fd, name)?;
            newest = newest.max(state.3[1]);
            entries.insert(path.into_os_string(), state);
            Ok(false)
        },
    )
    .ok()?;
    let hash = BuildHasherDefault::<DefaultHasher>::default().hash_one(entries);
    Some((hash, newest))
}

/// Every other link that the system follows on the way from this one, folders too. Pointed
/// elsewhere, it changes what is private, even if it leads back before anybody looks.
fn links_from(link: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut at = PathBuf::new();
    let mut open: Vec<_> = link
        .components()
        .rev()
        .map(|part| part.as_os_str().to_owned())
        .collect();
    while let Some(part) = open.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        at.push(part);
        let Ok(target) = std::fs::read_link(&at) else {
            continue;
        };
        // The system gives up after as many.
        if found.len() == 40 {
            break;
        }
        found.push(at.clone());
        at.pop();
        open.extend(
            target
                .components()
                .rev()
                .map(|part| part.as_os_str().to_owned()),
        );
    }
    found.retain(|path| path != link);
    found
}

fn path_metadata(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(info) => Ok(Some(info)),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn scan_error(error: io::Error) -> String {
    if error.kind() == io::ErrorKind::TimedOut {
        "the check ran out of time".into()
    } else {
        error.to_string()
    }
}

fn uncovered_link(path: &Path) -> io::Error {
    io::Error::other(format!(
        "the private link {} does not lead to a file in the project",
        path.display()
    ))
}

fn named_file(folder: &Path, name: &Path) -> Result<PathBuf, String> {
    let invalid = |why| format!("--may-read {:?} {why}.", name);
    if name.as_os_str().is_empty() {
        return Err("--may-read needs a path and cannot be empty.".into());
    }
    if name.is_absolute() {
        return Err(invalid("must be relative to the project"));
    }
    if name.components().any(|part| part == Component::ParentDir) {
        return Err(invalid("must not contain .."));
    }
    let mut path = folder.to_owned();
    let mut info = path
        .symlink_metadata()
        .map_err(|_| invalid("cannot be inspected"))?;
    for part in name.components() {
        if let Component::Normal(part) = part {
            path.push(part);
            info = path
                .symlink_metadata()
                .map_err(|error| match error.kind() {
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                        invalid("does not exist")
                    }
                    _ => invalid("cannot be inspected"),
                })?;
            if info.is_symlink() {
                return Err(invalid("is or goes through a link"));
            }
        }
    }
    if !info.is_file() {
        return Err(invalid("must name a file"));
    }
    let real = if info.nlink() > 1 {
        // On a Mac the descriptor may report another name for the same inode.
        path.canonicalize()
    } else {
        system::real(&path)
    };
    real.map_err(|_| invalid("cannot be resolved"))
}
#[cfg(test)]
mod order_secret_tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn a_private_link_place_refuses_a_file_or_folder_that_replaces_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("project");
        fs::create_dir(&folder).unwrap();
        let target = root.join("outside");
        fs::write(&target, []).unwrap();
        let path = folder.join(".env");
        symlink(&target, &path).unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let refuses = |named: &Path, real: &Path| {
            secrets.refuses(named, real, Some(&real.metadata().unwrap()), true)
        };
        assert!(!refuses(&path, &target));
        fs::remove_file(&path).unwrap();
        fs::write(&path, []).unwrap();
        assert!(refuses(&path, &path));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(refuses(&path, &path));
        let inside = path.join("inside");
        fs::write(&inside, []).unwrap();
        assert!(refuses(&inside, &inside));
        fs::remove_file(&inside).unwrap();
        symlink(&target, &inside).unwrap();
        assert!(refuses(&inside, &target));
    }

    fn private_link_replaced(name: &str, target: &str, directory: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("project");
        fs::create_dir(&folder).unwrap();
        fs::create_dir(root.join("outside-folder")).unwrap();
        fs::write(root.join("outside-file"), []).unwrap();
        fs::write(folder.join("settings"), []).unwrap();
        let path = folder.join(name);
        symlink(target, &path).unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        assert!(!box_paths.stale());
        let masks = secrets.masks(true).unwrap().0;
        assert_eq!(
            masks.iter().any(|mask| mask.path == path),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            masks
                .iter()
                .any(|mask| mask.path == folder.join("settings")),
            target == "settings"
        );

        let replacement = folder.join("replacement");
        symlink(target, &replacement).unwrap();
        fs::rename(&replacement, &path).unwrap();
        assert!(box_paths.stale(), "link replaced");
        let box_paths = secrets.snapshot().unwrap();
        if directory {
            fs::create_dir(&replacement).unwrap();
            fs::write(replacement.join("inside"), []).unwrap();
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&replacement, []).unwrap();
        }
        fs::rename(&replacement, &path).unwrap();
        assert!(box_paths.stale(), "file or folder replaced the link");
        secrets
            .observe(true, |_| panic!("replacement counted as the order's own"))
            .unwrap();
        assert!(!lock(&secrets.known).own.contains_key(&path));
        for worker in [true, false] {
            let (masks, shown) = secrets.masks(worker).unwrap();
            let mac = cfg!(target_os = "macos");
            assert!(masks.iter().any(|mask| {
                mask.path == path
                    && mask.directory == (directory || mac)
                    && mask.private_link == mac
            }));
            assert!(shown.is_empty());
        }
        let file = if directory { path.join("inside") } else { path };
        let info = file.symlink_metadata().unwrap();
        assert!(secrets.refuses(&file, &file, Some(&info), true));
        assert!(secrets.refuses(&file, &file, Some(&info), false));
    }

    #[test]
    fn a_private_link_to_a_project_file_keeps_its_place_private() {
        private_link_replaced(".env", "settings", false);
    }

    #[test]
    fn a_private_link_to_an_outside_file_keeps_its_place_private() {
        private_link_replaced(".env", "../outside-file", false);
    }

    #[test]
    fn a_dangling_private_link_keeps_its_place_private() {
        private_link_replaced(".env.link", "nowhere", false);
    }

    #[test]
    fn a_private_folder_link_keeps_its_place_private() {
        private_link_replaced(".ssh", "../outside-folder", true);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn birth_distinguishes_files_with_the_same_number() {
        let before = BoxIdentity {
            number: (1, 2),
            born: Some(std::time::SystemTime::UNIX_EPOCH),
            links: None,
        };
        let after = BoxIdentity {
            born: before.born.map(|time| time + Duration::from_secs(1)),
            ..before
        };
        assert!(after.differs_from(Some(before)));
        assert!(!before.differs_from(Some(before)));
        assert!(
            !BoxIdentity {
                born: None,
                ..after
            }
            .differs_from(Some(before))
        );
    }

    #[test]
    fn an_orders_own_private_file_stays_out_of_later_masks_and_is_reported_once() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let mut lines = Vec::new();
        let mut tell = |line: &str| lines.push(line.to_owned());
        fs::write(folder.join(".env"), []).unwrap();
        assert_eq!(secrets.observe(true, &mut tell).unwrap(), 0);
        let path = folder.join(".env");
        for _ in 0..3 {
            assert_eq!(secrets.observe(false, &mut tell).unwrap(), 0);
            assert!(secrets.masks(true).unwrap().0.is_empty());
            assert!(!secrets.refuses(&path, &path, Some(&path.metadata().unwrap()), true));
            assert_eq!(secrets.observe(true, &mut tell).unwrap(), 0);
        }
        assert_eq!(
            lines,
            ["A private file .env appeared during this command; commands of this run can read it."]
        );
    }

    /// What was there before a program began is not its own, whoever looks first.
    #[test]
    fn what_is_older_than_a_command_is_hidden_by_the_next_look() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        fs::write(folder.join(".env.person"), []).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let began = disk_now();
        fs::write(folder.join(".env.own"), []).unwrap();
        let over = SystemTime::now();
        let span = Some(Span { began, over });
        assert_eq!(secrets.observe_until(true, span, |_| ()).unwrap(), 0);
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 1);
        assert_eq!(secrets.hidden(), [".env.person"]);
    }

    /// What comes after the end of a program is not its own, also when a folder brings it.
    #[test]
    fn what_changes_after_the_end_of_a_command_is_hidden_by_the_next_look() {
        let temp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir_in(temp.path().parent().unwrap()).unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        fs::create_dir(folder.join(".ssh")).unwrap();
        for name in [".env", ".env.kept", ".ssh/config"] {
            fs::write(folder.join(name), []).unwrap();
        }
        fs::create_dir_all(other.path().join("moved/deep")).unwrap();
        fs::write(other.path().join("moved/deep/.env"), []).unwrap();
        let wait = || std::thread::sleep(std::time::Duration::from_millis(20));
        wait();
        let over = SystemTime::now();
        let ran = |began| Some(Span { began, over });
        let look = |during, span| secrets.observe_until(during, span, |_| ()).unwrap();
        // All of it is there since before the program began.
        assert_eq!(look(true, ran(over)), 0);
        assert_eq!(look(true, ran(SystemTime::UNIX_EPOCH)), 0);
        assert_eq!(look(false, None), 0, "what the command made is its own");
        wait();
        fs::write(folder.join(".env"), "ordinary test data").unwrap();
        fs::write(folder.join(".env.person"), []).unwrap();
        fs::write(folder.join(".ssh/known"), []).unwrap();
        fs::rename(other.path().join("moved"), folder.join("moved")).unwrap();
        assert_eq!(
            look(true, ran(SystemTime::UNIX_EPOCH)),
            0,
            "left for the next look"
        );
        look(false, None);
        assert_eq!(
            secrets.hidden(),
            [".env", ".env.person", ".ssh", "moved/deep/.env"]
        );
    }

    fn an_orders_own_private_file_changes(replace: bool, during: bool) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        fs::write(&path, []).unwrap();
        let mut lines = Vec::new();
        let mut tell = |line: &str| lines.push(line.to_owned());
        assert_eq!(secrets.observe(true, &mut tell).unwrap(), 0);
        assert_eq!(secrets.observe(false, &mut tell).unwrap(), 0);
        if replace {
            let new = folder.join("new");
            fs::write(&new, []).unwrap();
            fs::rename(&new, &path).unwrap();
        } else {
            fs::write(&path, "ordinary test data").unwrap();
        }
        let hidden = usize::from(!during);
        assert_eq!(secrets.observe(during, &mut tell).unwrap(), hidden);
        for during in [false, true, false] {
            assert_eq!(secrets.observe(during, &mut tell).unwrap(), hidden);
            let masks = secrets.masks(true).unwrap().0;
            assert_eq!(masks.len(), hidden);
            assert_eq!(
                masks.first().map(|mask| &mask.path),
                (hidden == 1).then_some(&path)
            );
            assert_eq!(
                secrets.refuses(&path, &path, Some(&path.metadata().unwrap()), true),
                hidden == 1
            );
        }
        assert_eq!(lines.len(), hidden + 1);
        if !during {
            assert_eq!(
                lines[1],
                "The private file .env was changed while no command ran; it is hidden from this run now."
            );
        }
    }

    #[test]
    fn an_idle_order_hides_its_own_private_file_when_written_in_place() {
        an_orders_own_private_file_changes(false, false);
    }

    #[test]
    fn an_idle_order_hides_its_own_private_file_when_replaced() {
        an_orders_own_private_file_changes(true, false);
    }

    #[test]
    fn an_idle_order_hides_its_own_private_file_under_every_new_name() {
        type Way = fn(&Path, &Path);
        let ways: [(&str, Way, &[&str]); 5] = [
            (
                "renamed",
                |env, other| fs::rename(env, other).unwrap(),
                &["settings"],
            ),
            (
                "changed and renamed",
                |env, other| {
                    fs::write(env, "ordinary test data").unwrap();
                    fs::rename(env, other).unwrap();
                },
                &["settings"],
            ),
            (
                "linked",
                |env, other| fs::hard_link(env, other).unwrap(),
                &[".env", "settings"],
            ),
            (
                "linked, the old name deleted",
                |env, other| {
                    fs::hard_link(env, other).unwrap();
                    fs::remove_file(env).unwrap();
                },
                &["settings"],
            ),
            (
                "renamed, a new one made",
                |env, other| {
                    fs::rename(env, other).unwrap();
                    fs::write(env, "ordinary test data").unwrap();
                },
                &[".env", "settings"],
            ),
        ];
        for (name, act, places) in ways {
            for during in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let folder = temp.path().canonicalize().unwrap();
                let (env, other) = (folder.join(".env"), folder.join("settings"));
                let secrets =
                    OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false)
                        .unwrap();
                fs::write(&env, []).unwrap();
                let mut lines = 0;
                secrets.observe(true, |_| lines += 1).unwrap();
                act(&env, &other);
                secrets.observe(during, |_| lines += 1).unwrap();
                secrets.observe(false, |_| lines += 1).unwrap();
                let masks = secrets.masks(true).unwrap().0;
                let mut hidden: Vec<_> = masks
                    .iter()
                    .map(|mask| secrets.relative(&mask.path))
                    .collect();
                // A Mac also names the empty old place.
                if cfg!(target_os = "macos") && !places.contains(&".env") {
                    hidden.retain(|path| path != ".env");
                }
                let expected = if during { &[][..] } else { places };
                assert_eq!(hidden, expected, "{name}, during a command: {during}");
                let info = other.metadata().unwrap();
                assert_eq!(secrets.refuses(&other, &other, Some(&info), true), !during);
                assert_eq!(lines, 1 + usize::from(!during), "{name}");
            }
        }
    }

    /// A private folder and a private link, made by the person or by a command of the order.
    #[test]
    fn a_private_folder_and_a_private_link_are_found_during_an_order() {
        for link in [false, true] {
            for during in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                let folder = temp.path().canonicalize().unwrap();
                let settings = folder.join("settings");
                fs::write(&settings, []).unwrap();
                let secrets =
                    OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false)
                        .unwrap();
                let hidden = |place: &Path| {
                    let masks = secrets.masks(true).unwrap().0;
                    let info = place.metadata().unwrap();
                    let masked = masks.iter().any(|mask| place.starts_with(&mask.path));
                    assert_eq!(secrets.refuses(place, place, Some(&info), true), masked);
                    masked
                };
                let place = if link {
                    symlink("settings", folder.join(".env")).unwrap();
                    settings
                } else {
                    fs::create_dir(folder.join(".ssh")).unwrap();
                    fs::write(folder.join(".ssh/config"), []).unwrap();
                    folder.join(".ssh/config")
                };
                secrets.observe(during, |_| ()).unwrap();
                secrets.observe(false, |_| ()).unwrap();
                assert_eq!(hidden(&place), !during);

                // The person changes what the order made: through the link, or a file more.
                if link {
                    fs::write(folder.join(".env"), "ordinary test data").unwrap();
                } else {
                    fs::write(folder.join(".ssh/known"), []).unwrap();
                }
                secrets.observe(false, |_| ()).unwrap();
                assert!(hidden(&place), "link {link}, during a command: {during}");
                if link {
                    let other = folder.join("other");
                    fs::write(&other, []).unwrap();
                    fs::remove_file(folder.join(".env")).unwrap();
                    symlink("other", folder.join(".env")).unwrap();
                    secrets.observe(true, |_| ()).unwrap();
                    assert!(hidden(&other) && hidden(&place), "the link leads elsewhere");
                }
            }
        }
    }

    fn an_orders_own_private_folder_changes(nested: bool, during: bool) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let private = folder.join(".ssh");
        let place = if nested {
            private.join("norp")
        } else {
            private.clone()
        };
        fs::create_dir_all(&place).unwrap();
        let file = place.join("vemb");
        fs::write(&file, "flarn").unwrap();
        assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 0);

        fs::write(&file, "zindle").unwrap();
        let hidden = usize::from(!during);
        let tell = |line: &str| {
            assert!(
                !["norp", "vemb", "flarn", "zindle"]
                    .iter()
                    .any(|word| line.contains(word))
            );
        };
        assert_eq!(secrets.observe(during, tell).unwrap(), hidden);
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), hidden);
        let masks = secrets.masks(true).unwrap().0;
        assert_eq!(
            masks.first().map(|mask| &mask.path),
            (!during).then_some(&private)
        );
        assert_eq!(
            secrets.refuses(&file, &file, Some(&file.metadata().unwrap()), true),
            !during
        );
    }

    #[test]
    fn an_idle_order_hides_its_own_private_folder_when_a_file_is_written() {
        an_orders_own_private_folder_changes(false, false);
    }

    #[test]
    fn an_idle_order_hides_its_own_private_folder_when_a_nested_file_is_written() {
        an_orders_own_private_folder_changes(true, false);
    }

    #[test]
    fn an_order_keeps_its_own_private_folder_when_its_command_writes_a_file() {
        an_orders_own_private_folder_changes(true, true);
    }

    #[test]
    fn a_link_in_an_orders_own_private_folder_does_not_follow_its_target() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let target = folder.join("norp");
        fs::write(&target, "flarn").unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let private = folder.join(".ssh");
        fs::create_dir(&private).unwrap();
        symlink(&target, private.join("vemb")).unwrap();
        assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        fs::write(&target, "zindle").unwrap();
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 0);
    }

    #[test]
    fn an_order_hides_its_own_private_folder_when_part_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let nested = folder.join(".ssh/norp");
        fs::create_dir_all(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read_dir(&nested).is_err();
        let during = secrets.observe(true, |_| ());
        let idle = secrets.observe(false, |_| ());
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(during.unwrap(), 0);
        assert_eq!(idle.unwrap(), usize::from(unreadable));
    }

    #[test]
    fn an_order_hides_its_own_private_folder_past_the_entry_limit() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let private = folder.join(".ssh");
        fs::create_dir(&private).unwrap();
        for entry in 0..1_000 {
            fs::write(private.join(entry.to_string()), "flarn").unwrap();
        }
        assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 0);

        fs::write(private.join("vemb"), "zindle").unwrap();
        for _ in 0..2 {
            assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        }
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 1);
        assert_eq!(secrets.masks(true).unwrap().0[0].path, private);
    }

    #[test]
    fn a_folder_that_nobody_may_read_does_not_stop_the_order() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let place = folder.join("place");
        fs::create_dir_all(place.join("inner")).unwrap();
        fs::create_dir_all(place.join("target/debug")).unwrap();
        assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        let allow = |mode| fs::set_permissions(&place, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        for during in [true, false] {
            assert_eq!(secrets.observe(during, |_| ()).unwrap(), 0);
        }
        allow(0o700);
        for name in ["inner/.env", "target/debug/.env"] {
            fs::write(place.join(name), []).unwrap();
        }
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 1);
        // The look at the start leaves out the same folders.
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let known = lock(&secrets.known);
        let watched: Vec<_> = known
            .folders
            .keys()
            .map(|path| secrets.relative(path))
            .collect();
        // The last one has a private file already, so it is watched like the others.
        assert_eq!(watched, ["", "place", "place/inner", "place/target/debug"]);
    }

    #[test]
    fn a_file_that_leaves_a_hidden_folder_makes_the_box_stale() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let hidden = folder.join(".ssh");
        fs::create_dir(&hidden).unwrap();
        for name in ["config", "known"] {
            fs::write(hidden.join(name), []).unwrap();
        }
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        fs::remove_file(hidden.join("known")).unwrap();
        assert_eq!(box_paths.stale(), cfg!(target_os = "macos"), "deleted");
        let box_paths = secrets.snapshot().unwrap();
        fs::rename(&hidden, folder.join("moved")).unwrap();
        assert_eq!(
            box_paths.stale(),
            cfg!(target_os = "macos"),
            "the whole folder moved"
        );
        let settings = folder.join("settings");
        fs::rename(folder.join("moved/config"), &settings).unwrap();
        assert!(box_paths.stale(), "left the moved folder");
        fs::rename(folder.join("moved"), &hidden).unwrap();
        fs::rename(&settings, hidden.join("config")).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        fs::rename(hidden.join("config"), &settings).unwrap();
        assert!(box_paths.stale(), "left the folder");
        let masks = secrets.masks(true).unwrap().0;
        assert!(masks.iter().any(|mask| mask.path == settings));
    }

    #[test]
    fn what_a_link_of_the_order_led_to_is_hidden_when_a_person_renames_the_link() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        fs::write(folder.join("settings"), []).unwrap();
        symlink("settings", folder.join(".env")).unwrap();
        secrets.observe(true, |_| ()).unwrap();
        assert!(secrets.masks(true).unwrap().0.is_empty());
        fs::rename(folder.join(".env"), folder.join("alias")).unwrap();
        secrets.observe(false, |_| ()).unwrap();
        let masks = secrets.masks(true).unwrap().0;
        assert!(
            masks
                .iter()
                .any(|mask| mask.path == folder.join("settings"))
        );
    }

    /// The disk may give the number of the deleted file to the next one, which hides nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_order_goes_on_when_its_own_private_file_was_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        fs::write(folder.join(".env"), []).unwrap();
        secrets.observe(true, |_| ()).unwrap();
        fs::remove_file(folder.join(".env")).unwrap();
        let mut lines = 0;
        assert_eq!(secrets.observe(false, |_| lines += 1).unwrap(), 0);
        for name in ["report", "notes", "table"] {
            fs::write(folder.join(name), []).unwrap();
        }
        assert!(secrets.masks(true).unwrap().0.is_empty());
        assert_eq!(lines, 0);
    }

    #[test]
    fn an_order_keeps_its_own_private_file_when_a_command_changes_it() {
        an_orders_own_private_file_changes(false, true);
        an_orders_own_private_file_changes(true, true);
    }

    #[test]
    fn allowing_a_file_does_not_allow_a_directory_put_in_its_place() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        fs::write(&path, []).unwrap();
        let secrets = OrderSecrets::scan(
            &folder,
            &[".env".into()],
            Instant::now() + SCAN_TIME,
            &|| false,
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("inside"), []).unwrap();
        let (masks, allowed) = secrets.masks(true).unwrap();
        assert!(allowed.is_empty());
        assert!(masks.iter().any(|mask| mask.path == path && mask.directory));
    }

    #[test]
    fn an_idle_box_will_hide_new_files_in_every_folder_of_the_project() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        for name in ["sample/nested", "ordinary", "elsewhere", "link"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        for name in ["sample/.env.example", "link/.env.example", ".env.allowed"] {
            fs::write(folder.join(name), []).unwrap();
        }
        let secrets = OrderSecrets::scan(
            &folder,
            &[".env.allowed".into()],
            Instant::now() + SCAN_TIME,
            &|| false,
        )
        .unwrap();
        fs::rename(folder.join("link"), folder.join("moved")).unwrap();
        std::os::unix::fs::symlink("elsewhere", folder.join("link")).unwrap();
        for name in [
            ".env",
            "sample/.env",
            "sample/nested/.env",
            "ordinary/.env",
            "elsewhere/.env",
        ] {
            fs::write(folder.join(name), []).unwrap();
        }
        std::os::unix::fs::symlink("elsewhere/.env", folder.join(".env.link")).unwrap();
        assert_eq!(
            secrets
                .observe(false, |_| panic!("unexpected notice"))
                .unwrap(),
            6
        );
        let (masks, allowed) = secrets.masks(true).unwrap();
        // A Mac also names the place of the link.
        let paths: Vec<_> = masks
            .into_iter()
            .map(|mask| mask.path)
            .filter(|path| *path != folder.join(".env.link"))
            .collect();
        let places = [
            ".env",
            "elsewhere/.env",
            "ordinary/.env",
            "sample/.env",
            "sample/nested/.env",
        ];
        assert_eq!(paths, places.map(|name| folder.join(name)));
        assert_eq!(allowed, [folder.join(".env.allowed")]);
        #[cfg(target_os = "macos")]
        {
            fs::remove_file(folder.join(".env")).unwrap();
            assert_eq!(secrets.masks(true).unwrap().0[0].path, folder.join(".env"));
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_box_checks_the_identity_of_each_known_path() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let file = folder.join(".env");
        let allowed = folder.join(".env.allowed");
        let hidden = folder.join(".private");
        let new = folder.join("new");
        fs::write(&file, []).unwrap();
        fs::write(&allowed, []).unwrap();
        fs::create_dir(&hidden).unwrap();
        let secrets = OrderSecrets::scan(
            &folder,
            &[".env.allowed".into()],
            Instant::now() + SCAN_TIME,
            &|| false,
        )
        .unwrap();

        let box_paths = secrets.snapshot().unwrap();
        fs::write(&file, "ordinary test data").unwrap();
        assert!(!box_paths.stale(), "write in place");
        for path in [&file, &allowed] {
            let box_paths = secrets.snapshot().unwrap();
            fs::write(&new, []).unwrap();
            fs::rename(&new, path).unwrap();
            assert!(box_paths.stale(), "file replaced");
        }
        let box_paths = secrets.snapshot().unwrap();
        fs::remove_file(&file).unwrap();
        assert!(!box_paths.stale(), "file removed");

        let box_paths = secrets.snapshot().unwrap();
        assert!(!box_paths.stale(), "file still missing");
        fs::write(&file, []).unwrap();
        assert!(box_paths.stale(), "file created");

        let box_paths = secrets.snapshot().unwrap();
        fs::rename(&hidden, &new).unwrap();
        assert!(!box_paths.stale(), "folder renamed");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("inside"), []).unwrap();
        assert!(box_paths.stale(), "folder replaced");
        assert!(
            secrets
                .masks(true)
                .unwrap()
                .0
                .iter()
                .any(|mask| { mask.path == hidden && mask.directory })
        );
    }

    #[test]
    fn a_box_is_stale_when_a_private_file_gets_another_name() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        let second = folder.join("second");
        fs::write(&path, []).unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        for replaced in [false, true] {
            if replaced {
                fs::write(&second, []).unwrap();
                fs::rename(&second, &path).unwrap();
            }
            let box_paths = secrets.snapshot().unwrap();
            fs::hard_link(&path, &second).unwrap();
            assert!(box_paths.stale());
            let masks = secrets.masks(true).unwrap().0;
            assert_eq!(
                masks.iter().map(|mask| &mask.path).collect::<Vec<_>>(),
                [&path, &second]
            );
            let box_paths = secrets.snapshot().unwrap();
            fs::remove_file(&path).unwrap();
            assert!(box_paths.stale(), "only the other name is left");
            fs::rename(&second, &path).unwrap();
        }
    }

    #[test]
    fn a_box_stays_current_when_a_private_file_loses_a_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let folder = root.join("project");
        fs::create_dir(&folder).unwrap();
        let path = folder.join(".env");
        let second = root.join("outside");
        fs::write(&path, []).unwrap();
        fs::hard_link(&path, &second).unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        fs::remove_file(&second).unwrap();
        assert!(!box_paths.stale());

        let box_paths = secrets.snapshot().unwrap();
        let second = folder.join("second");
        fs::hard_link(&path, &second).unwrap();
        assert!(box_paths.stale());
        assert!(
            secrets
                .masks(true)
                .unwrap()
                .0
                .iter()
                .any(|mask| mask.path == second)
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_box_is_stale_when_a_private_file_moves() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        let new = folder.join("new");
        fs::write(&path, []).unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        assert!(!box_paths.stale());
        fs::rename(&path, &new).unwrap();
        assert!(box_paths.stale());
        assert!(
            secrets
                .masks(true)
                .unwrap()
                .0
                .iter()
                .any(|mask| mask.path == new)
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_box_detects_a_deleted_file_whose_number_is_reused() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let path = folder.join(".env");
        fs::write(&path, []).unwrap();
        let before = fs::symlink_metadata(&path).unwrap();
        let Ok(born) = before.created() else { return };
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let box_paths = secrets.snapshot().unwrap();
        std::thread::sleep(Duration::from_millis(10));
        for _ in 0..300 {
            fs::remove_file(&path).unwrap();
            fs::write(&path, []).unwrap();
            let after = fs::symlink_metadata(&path).unwrap();
            if identity(&before) == identity(&after) && after.created().is_ok_and(|t| t != born) {
                assert!(box_paths.stale());
                break;
            }
        }
    }

    /// `.env` leads to a link that leads to the file. Somebody points the one in the middle
    /// elsewhere and back while a command runs, which may have read the other file.
    #[test]
    fn a_link_in_the_middle_that_was_elsewhere_for_a_moment_makes_the_box_stale() {
        for folder_link in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let folder = temp.path().canonicalize().unwrap();
            for place in ["here", "there"] {
                fs::create_dir(folder.join(place)).unwrap();
                fs::write(folder.join(place).join("file"), "SAMPLE=flarn").unwrap();
            }
            let (from, to) = if folder_link {
                symlink("middle/file", folder.join(".env")).unwrap();
                ("here", "there")
            } else {
                symlink("middle", folder.join(".env")).unwrap();
                ("here/file", "there/file")
            };
            let middle = folder.join("middle");
            symlink(from, &middle).unwrap();
            let secrets =
                OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
            let private = secrets.snapshot().unwrap();
            assert!(!private.stale());
            for target in [to, from] {
                fs::remove_file(&middle).unwrap();
                symlink(target, &middle).unwrap();
            }
            assert!(private.stale(), "through a folder: {folder_link}");
        }
        // One that leads to itself ends.
        let temp = tempfile::tempdir().unwrap();
        let link = temp.path().canonicalize().unwrap().join("round");
        symlink("round", &link).unwrap();
        assert!(links_from(&link).is_empty());
    }

    /// The file tools change a file with two names under one of them. The `.env` of the order at
    /// the other name keeps what it held, and the order keeps it.
    #[test]
    fn an_order_keeps_its_own_private_file_when_its_second_name_is_changed() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let secrets =
            OrderSecrets::scan(&folder, &[], Instant::now() + SCAN_TIME, &|| false).unwrap();
        let (own, other) = (folder.join(".env"), folder.join("settings"));
        fs::write(&own, "SAMPLE=norp").unwrap();
        fs::hard_link(&own, &other).unwrap();
        assert_eq!(secrets.observe(true, |_| ()).unwrap(), 0);
        let new = folder.join("new");
        fs::write(&new, "SAMPLE=vemb").unwrap();
        fs::rename(&new, &other).unwrap();
        secrets.changed_by_order(&other).unwrap();
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 0);
        // What a person writes into it afterwards is theirs all the same.
        fs::write(&own, "SAMPLE=zindle, by hand").unwrap();
        assert_eq!(secrets.observe(false, |_| ()).unwrap(), 1);
    }
}
