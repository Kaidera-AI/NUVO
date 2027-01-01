// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashSet,
    ffi::OsString,
    fs::{File, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

use rustix::{
    fs::{AtFlags, FlockOperation, Mode, OFlags, flock, openat, renameat, unlinkat},
    process::geteuid,
};
use serde::{Deserialize, Serialize};

use crate::{disk, files, model::unique};

const LIST: &str = "allowed.json";
const LOCK: &str = "allowed.lock";
const PRIVATE: u32 = 0o600;
/// Far more than a person allows, and little enough to read at every command.
const LIMIT: u64 = 1024 * 1024;
const BROKEN: &str =
    "No saved command approvals were used. Check allowed.json in NUVO's state folder.";
const SAVE_FAILED: &str = "NUVO could not save command approvals. Check NUVO's state folder.";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Project {
    folder: Folder,
    made: Made,
    commands: Vec<String>,
}

/// The number and the birth of a folder. A new project in the place of an old one has another.
type Made = (u64, u64);

pub(crate) fn made(folder: &Path) -> Option<Made> {
    let info = folder.metadata().ok()?;
    let born = info.created().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((info.ino(), born.as_nanos().try_into().ok()?))
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Folder {
    Text(String),
    Unix(OsString),
}

impl Folder {
    fn path(&self) -> &Path {
        match self {
            Self::Text(text) => Path::new(text),
            Self::Unix(bytes) => Path::new(bytes),
        }
    }
}

pub(crate) struct Allowed {
    home: File,
    project: PathBuf,
    made: Made,
}

impl Allowed {
    pub(crate) fn open(home: &Path, project: PathBuf) -> Result<Self, &'static str> {
        let message = "No saved command approvals were used. Keep NUVO's state in a folder you own outside this project.";
        let real = home.canonicalize().map_err(|_| message)?;
        if home.starts_with(&project) || real.starts_with(&project) {
            return Err(message);
        }
        let held = files::folder(&real).map_err(|_| message)?;
        let home = openat(
            &held,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|_| message)?;
        let info = home.metadata().map_err(|_| message)?;
        if info.uid() != geteuid().as_raw() || info.mode() & 0o022 != 0 {
            return Err(message);
        }
        let made = made(&project)
            .ok_or("Command approvals cannot be saved for this project: its drive does not tell when a folder was made.")?;
        Ok(Self {
            home,
            project,
            made,
        })
    }

    pub(crate) fn commands(&self) -> Result<Vec<String>, &'static str> {
        Ok(self
            .read()?
            .into_iter()
            .find(|entry| entry.folder.path() == self.project && entry.made == self.made)
            .map_or_else(Vec::new, |entry| entry.commands))
    }

    pub(crate) fn add(&self, command: &str) -> Result<(), String> {
        let _lock = self.hold()?;
        let mut list = self.read()?;
        list.retain(|entry| entry.folder.path() != self.project || entry.made == self.made);
        if let Some(entry) = list
            .iter_mut()
            .find(|entry| entry.folder.path() == self.project)
        {
            if entry.commands.iter().any(|saved| saved == command) {
                return Ok(());
            }
            entry.commands.push(command.to_owned());
        } else {
            let folder = match self.project.to_str() {
                Some(text) => Folder::Text(text.to_owned()),
                None => Folder::Unix(self.project.clone().into_os_string()),
            };
            list.push(Project {
                folder,
                made: self.made,
                commands: vec![command.to_owned()],
            });
        }
        self.save(&list)
    }

    pub(crate) fn clear(&self) -> Result<(), String> {
        let _lock = self.hold()?;
        let mut list = self.read()?;
        let before = list.len();
        list.retain(|entry| entry.folder.path() != self.project);
        if list.len() != before {
            self.save(&list)?;
        }
        Ok(())
    }

    fn read(&self) -> Result<Vec<Project>, &'static str> {
        let file = match self.private_file(LIST, OFlags::RDONLY) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(BROKEN),
        };
        let mut text = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut text)
            .map_err(|_| BROKEN)?;
        if text.len() as u64 > LIMIT {
            return Err(BROKEN);
        }
        let list: Vec<Project> = serde_json::from_slice(&text).map_err(|_| BROKEN)?;
        let mut folders = HashSet::new();
        for entry in &list {
            let folder = entry.folder.path();
            let mut commands = HashSet::new();
            if !folder.is_absolute()
                || folder.components().any(|part| part == Component::ParentDir)
                || !folders.insert(folder)
                || entry.commands.is_empty()
                || !entry
                    .commands
                    .iter()
                    .all(|command| commands.insert(command))
            {
                return Err(BROKEN);
            }
        }
        Ok(list)
    }

    fn private_file(&self, name: &str, flags: OFlags) -> io::Result<File> {
        let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(&self.home, name, flags, Mode::RUSR | Mode::WUSR)?);
        let info = file.metadata()?;
        // A reader can still have the old list open after another chat replaced it.
        if !info.is_file()
            || info.nlink() > 1
            || info.uid() != geteuid().as_raw()
            || info.mode() & 0o7777 != PRIVATE
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(file)
    }

    /// Two chats hold the same lock across reading and replacing the list.
    fn hold(&self) -> Result<File, String> {
        // When two make the file at once, a Mac tells one of them that there is none.
        let file = (0..100)
            .map(|_| self.private_file(LOCK, OFlags::RDWR | OFlags::CREATE))
            .find(|file| !matches!(file, Err(why) if why.kind() == io::ErrorKind::NotFound))
            .ok_or(SAVE_FAILED)?
            .map_err(|error| disk::note(SAVE_FAILED, &error))?;
        flock(&file, FlockOperation::LockExclusive).map_err(|_| SAVE_FAILED)?;
        Ok(file)
    }

    fn save(&self, list: &[Project]) -> Result<(), String> {
        let text = serde_json::to_vec(list).map_err(|_| SAVE_FAILED)?;
        if text.len() as u64 > LIMIT {
            return Err(
                "NUVO's list of command approvals is full. Type /allowed clear in projects you no longer need.".into(),
            );
        }
        let name = format!(".allowed-{}.new", unique());
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mut file = openat(&self.home, &name, flags, Mode::RUSR | Mode::WUSR)
            .map(File::from)
            .map_err(|error| disk::note(SAVE_FAILED, &error.into()))?;
        let saved = file
            .set_permissions(Permissions::from_mode(PRIVATE))
            .and_then(|()| file.write_all(&text))
            .and_then(|()| file.sync_all())
            .and_then(|()| Ok(renameat(&self.home, &name, &self.home, LIST)?));
        if let Err(error) = saved {
            let _ = unlinkat(&self.home, &name, AtFlags::empty());
            return Err(disk::note(SAVE_FAILED, &error));
        }
        super::sync_folder(self.home.try_clone()).map_err(|error| disk::note(
            "NUVO could not confirm that it saved command approvals. Check NUVO's state folder.",
            &error,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn two_chats_can_save_at_the_same_time() {
        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().canonicalize().unwrap();
        let start = Barrier::new(2);
        let store = || Allowed::open(home.path(), folder.clone()).unwrap();
        std::thread::scope(|scope| {
            for command in ["cargo test", "cargo check"] {
                let store = store();
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    store.add(command).unwrap();
                });
            }
        });
        let mut commands = store().commands().unwrap();
        commands.sort();
        assert_eq!(commands, ["cargo check", "cargo test"]);
        assert_eq!(
            std::fs::metadata(home.path().join(LIST)).unwrap().mode() & 0o7777,
            PRIVATE
        );
    }

    #[test]
    fn a_new_project_in_the_same_place_starts_without_leave() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap().join("project");
        let store = || Allowed::open(home.path(), folder.clone()).unwrap();
        std::fs::create_dir(&folder).unwrap();
        store().add("cargo test").unwrap();
        std::fs::remove_dir(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        assert!(store().commands().unwrap().is_empty());
        store().add("cargo check").unwrap();
        assert_eq!(store().commands().unwrap(), ["cargo check"]);
    }

    #[test]
    fn a_list_that_is_too_long_is_neither_read_nor_written() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let store = Allowed::open(home.path(), folder).unwrap();
        store.add("cargo test").unwrap();
        let long = "x".repeat(usize::try_from(LIMIT).unwrap());
        assert!(store.add(&long).unwrap_err().contains("is full"));
        assert_eq!(store.commands().unwrap(), ["cargo test"]);
        let list = File::options()
            .write(true)
            .open(home.path().join(LIST))
            .unwrap();
        list.set_len(1 << 40).unwrap();
        assert_eq!(store.commands().unwrap_err(), BROKEN);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_folder_name_can_contain_bytes_that_are_not_text() {
        use std::os::unix::ffi::OsStringExt;

        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join(OsString::from_vec(vec![b'p', 0xff]));
        std::fs::create_dir(&project).unwrap();
        let folder = project.canonicalize().unwrap();
        let store = || Allowed::open(home.path(), folder.clone()).unwrap();
        store().add("cargo test").unwrap();
        assert_eq!(store().commands().unwrap(), ["cargo test"]);
    }
}
