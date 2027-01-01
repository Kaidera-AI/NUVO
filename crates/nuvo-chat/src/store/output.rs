// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    fs::{self, DirBuilder, File},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
};

use rustix::{
    fs::{FlockOperation, Mode, OFlags, flock},
    process::geteuid,
};

use crate::{files, model::unique};

const LOCK: &str = "lock";
#[cfg(any(test, not(target_os = "linux")))]
const HELD: &str = "held-";
const PREFIX: &str = "chat-";
const FALLBACK_TEMP: &str = "/tmp";
const FILE_MODE: Mode = Mode::from_bits_truncate(0o600);
const MAX_CHAT_BYTES: u64 = 200 * 1_000_000;

/// The chat holds its lock until its temporary answers can be removed.
pub(crate) struct OutputDir {
    path: PathBuf,
    next: Mutex<usize>,
    _lock: File,
}

impl OutputDir {
    pub(crate) fn new(project: &Path, visible: impl Fn(&Path) -> bool) -> io::Result<Self> {
        let project = project.canonicalize()?;
        let root = roots(Some(&project))
            .find(|path| visible(path))
            .ok_or_else(|| {
                io::Error::other("No temporary folder outside the project has a shell-safe path.")
            })?;
        private_dir(&root)?;
        let lock = lock_file(&root)?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let path = root.join(format!("{PREFIX}{}", unique()));
        DirBuilder::new().mode(0o700).create(&path)?;
        let locked = lock_file(&path).and_then(|file| {
            flock(&file, FlockOperation::LockExclusive)?;
            Ok(file)
        });
        match locked {
            Ok(lock) => Ok(Self {
                path,
                next: Mutex::new(1),
                _lock: lock,
            }),
            Err(error) => {
                let _ = crate::fusion::copy::remove_folder(&path);
                Err(error)
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn file(&self) -> io::Result<(PathBuf, File, MutexGuard<'_, usize>)> {
        let mut next = self.next.lock().unwrap_or_else(|error| error.into_inner());
        let name = format!("output-{}.txt", *next);
        *next += 1;
        let file = private_file(&self.path, &name, OFlags::RDWR | OFlags::EXCL)?;
        Ok((self.path.join(name), file, next))
    }

    /// A file without a name, for output that no program may read yet.
    pub(crate) fn unnamed(&self) -> io::Result<File> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{MemfdFlags, memfd_create, open};
            let file = open(
                &self.path,
                OFlags::TMPFILE | OFlags::EXCL | OFlags::RDWR | OFlags::CLOEXEC,
                FILE_MODE,
            )
            .or_else(|_| memfd_create("nuvo-output", MemfdFlags::CLOEXEC))?;
            Ok(file.into())
        }
        #[cfg(not(target_os = "linux"))]
        self.named_for_a_moment()
    }

    /// The same for a system that gives every new file a name. It has one only for a moment, in a
    /// folder that no box can read, and is still empty when it loses it.
    #[cfg(any(test, not(target_os = "linux")))]
    fn named_for_a_moment(&self) -> io::Result<File> {
        let root = self.path.parent().ok_or(io::ErrorKind::NotFound)?;
        let name = format!("{HELD}{}", unique());
        let file = private_file(root, &name, OFlags::RDWR | OFlags::EXCL)?;
        fs::remove_file(root.join(name))?;
        Ok(file)
    }

    /// While holding the writer lock, make room for the current file's total size.
    pub(crate) fn room(&self, current: &Path, size: u64) -> io::Result<u64> {
        let mut bytes = 0u64;
        let mut older = Vec::new();
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(number) = name.to_str().and_then(|name| {
                name.strip_prefix("output-")?
                    .strip_suffix(".txt")?
                    .parse::<usize>()
                    .ok()
            }) else {
                continue;
            };
            let path = entry.path();
            if path == current {
                continue;
            }
            let info = path.symlink_metadata()?;
            if info.is_file() {
                bytes = bytes.saturating_add(info.len());
                older.push((number, path, info.len()));
            }
        }
        let room = MAX_CHAT_BYTES.saturating_sub(bytes);
        if room >= size {
            return Ok(room);
        }
        older.sort_unstable_by_key(|&(number, _, _)| number);
        for (_, path, length) in older {
            fs::remove_file(path)?;
            bytes -= length;
            let room = MAX_CHAT_BYTES.saturating_sub(bytes);
            if room >= size {
                return Ok(room);
            }
        }
        Err(io::Error::other("There is no room to save this output."))
    }
}

impl Drop for OutputDir {
    fn drop(&mut self) {
        let _ = crate::fusion::copy::remove_folder(&self.path);
    }
}

/// Only one start or directory creation holds the root lock at a time.
pub(crate) fn clean_leftovers() {
    for root in roots(None) {
        let _ = sweep(&root);
    }
}

fn sweep(root: &Path) -> io::Result<()> {
    check_dir(root)?;
    let lock = lock_file(root)?;
    flock(&lock, FlockOperation::LockExclusive)?;
    for entry in fs::read_dir(root)?.flatten() {
        let path = entry.path();
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PREFIX))
            && check_dir(&path).is_ok()
            && let Ok(file) = lock_file(&path)
            && flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok()
        {
            let _ = crate::fusion::copy::remove_folder(&path);
        }
    }
    Ok(())
}

fn roots(project: Option<&Path>) -> impl Iterator<Item = PathBuf> {
    [env::temp_dir(), PathBuf::from(FALLBACK_TEMP)]
        .into_iter()
        .filter_map(move |temp| root_at(&temp, project))
}

fn root_at(temp: &Path, project: Option<&Path>) -> Option<PathBuf> {
    let owner = geteuid().as_raw();
    let root = temp
        .canonicalize()
        .ok()?
        .join(format!("nuvo-output-{owner}"));
    let name = root.to_str()?;
    (!project.is_some_and(|project| root.starts_with(project) || project.starts_with(&root))
        && !crate::lanes::private_path(&root)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
        && root.ancestors().skip(1).all(|path| {
            path.symlink_metadata().is_ok_and(|info| {
                info.is_dir()
                    && (info.uid() == 0 || info.uid() == owner)
                    && (info.mode() & 0o022 == 0 || info.mode() & 0o1000 != 0)
            })
        }))
    .then_some(root)
}

fn private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => check_dir(path),
        Err(error) => Err(error),
    }
}

fn check_dir(path: &Path) -> io::Result<()> {
    let info = path.symlink_metadata()?;
    if info.is_dir() && info.uid() == geteuid().as_raw() && info.mode() & 0o777 == 0o700 {
        Ok(())
    } else {
        Err(io::Error::other("The output folder is not private."))
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    private_file(path, LOCK, OFlags::WRONLY)
}

fn private_file(path: &Path, name: &str, flags: OFlags) -> io::Result<File> {
    files::open_below(
        &files::folder(path)?,
        Path::new(name),
        flags | OFlags::CREATE,
        FILE_MODE,
    )
}

#[cfg(test)]
mod answers {
    use super::*;
    use std::{
        io::{Read, Write},
        sync::atomic::AtomicBool,
        time::Duration,
    };

    use crate::{sandbox::Sandbox, shell::Shell};

    #[test]
    fn a_held_file_loses_its_name_at_once() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let before = fs::read_dir(dir.path()).unwrap().count();
        let mut file = dir.named_for_a_moment().unwrap();
        file.write_all(b"ordinary output").unwrap();
        assert_eq!(file.metadata().unwrap().nlink(), 0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), before);
    }

    #[test]
    fn the_kept_file_is_removed_with_the_chat() {
        let project = tempfile::tempdir().unwrap();
        let stop = AtomicBool::new(false);
        let path = {
            let mut chat = Shell::new(project.path());
            let done = chat
                .tool(
                    "printf '%s\\n' 'first line'; printf 'row %s\\n' {1..20000}",
                    Duration::from_secs(5),
                    &stop,
                    false,
                    &[],
                )
                .unwrap();
            assert_eq!(done.exit, Some(0));
            let (_, path) = done.text.split_once("; all of it is in ").unwrap();
            let (path, _) = path.split_once("]\n").unwrap();
            let path = PathBuf::from(path);
            let folder = path.parent().unwrap();
            assert!(!path.starts_with(project.path()));
            assert_eq!(folder.metadata().unwrap().mode() & 0o777, 0o700);
            assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);

            let orphan = folder
                .parent()
                .unwrap()
                .join(format!("{PREFIX}{}", unique()));
            private_dir(&orphan).unwrap();
            drop(lock_file(&orphan).unwrap());
            clean_leftovers();
            assert!(!orphan.exists());
            assert!(path.is_file());
            for command in [
                format!("grep '^first line$' {path}", path = path.display()),
                format!("sed -n 1p {path}", path = path.display()),
            ] {
                assert_eq!(crate::lanes::lane(&command), crate::lanes::Lane::Fast);
                let found = chat
                    .tool(&command, Duration::from_secs(5), &stop, true, &[])
                    .unwrap();
                assert_eq!(found.text, "first line");
            }
            path
        };
        assert!(!path.parent().unwrap().exists());

        let sandbox = Sandbox::new(project.path(), &[], Vec::new(), &|| false).unwrap();
        let (path, mut file, writing) = sandbox.output.as_ref().unwrap().file().unwrap();
        file.write_all(b"kept").unwrap();
        let mut text = String::new();
        sandbox
            .read(&path)
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "kept");
        assert!(
            sandbox
                .change(&path, |_| Ok("changed".into()), || {})
                .is_err()
        );
        let peer = sandbox.beside().unwrap();
        assert!(peer.read(&path).is_err());
        assert_ne!(
            peer.output.as_ref().unwrap().path(),
            sandbox.output.as_ref().unwrap().path()
        );
        drop(peer);
        assert!(path.is_file());
        drop(writing);
        drop(sandbox);
        assert!(!path.exists());
    }

    /// At its start NUVO removes only what a crashed NUVO left: the folder of a chat that
    /// nobody holds a lock on.
    #[test]
    fn the_cleanup_removes_only_a_crashed_chats_folder() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        // The temporary folder of a Mac lies behind a link.
        let root = home.path().canonicalize().unwrap();
        let root = root.join("nuvo-output-fixture");
        private_dir(&root).unwrap();
        let chat = |name: &str| root.join(format!("{PREFIX}{name}"));
        // A chat that still runs holds the lock of its folder.
        let running = chat("running");
        private_dir(&running).unwrap();
        let held = lock_file(&running).unwrap();
        flock(&held, FlockOperation::LockExclusive).unwrap();
        // A crashed NUVO left this one; its lock is free.
        let crashed = chat("crashed");
        private_dir(&crashed).unwrap();
        fs::write(crashed.join("output-1.txt"), "left over\n").unwrap();
        // What is not a chat's folder: a file, a link and a folder with open rights.
        let file = chat("file");
        fs::write(&file, "not a folder\n").unwrap();
        let link = chat("link");
        std::os::unix::fs::symlink(&crashed, &link).unwrap();
        let open = chat("open");
        private_dir(&open).unwrap();
        fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).unwrap();
        let other = root.join("other");
        private_dir(&other).unwrap();

        sweep(&root).unwrap();
        assert!(running.is_dir());
        assert!(!crashed.exists());
        assert!(file.is_file());
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert!(open.is_dir());
        assert!(other.is_dir());
    }

    #[test]
    fn the_cleanup_stays_out_of_folders_that_are_not_private() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        // The temporary folder of a Mac lies behind a link.
        let root = home.path().canonicalize().unwrap();
        let root = root.join("nuvo-output-fixture");
        private_dir(&root).unwrap();
        let crashed = root.join(format!("{PREFIX}crashed"));
        private_dir(&crashed).unwrap();
        // A folder others may write to is not a place for NUVO's files.
        fs::set_permissions(&root, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(sweep(&root).is_err());
        assert!(crashed.is_dir());
        assert!(!root.join(LOCK).exists());

        // Only a private temporary folder of this user gives the root its place.
        let uid = geteuid().as_raw();
        assert!(root_at(&root, None).is_none());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let place = root_at(&root, None).unwrap();
        assert_eq!(
            place,
            root.canonicalize()
                .unwrap()
                .join(format!("nuvo-output-{uid}"))
        );
        // Neither in the project that NUVO works on nor above it.
        assert!(root_at(&root, Some(&place)).is_none());
        assert!(root_at(&root, Some(&root)).is_none());
    }
}
