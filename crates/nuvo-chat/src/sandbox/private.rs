// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::{File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::Duration,
};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

use crate::{files, fusion::copy::remove_tree};

pub(super) const PREFIX: &str = "nuvo-box-";
const OLD: Duration = Duration::from_hours(1);

pub(super) fn lock(place: &Path) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let held = open(place, flags, Mode::empty())?;
    flock(&held, FlockOperation::NonBlockingLockExclusive)?;
    Ok(File::from(held))
}

fn box_name(name: &str) -> bool {
    let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
    name.strip_prefix(PREFIX)
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(time, tag)| {
            (1..=32).contains(&time.len())
                && (time.len() == 1 || !time.starts_with('0'))
                && time.bytes().all(hex)
                && tag.len() == 16
                && tag.bytes().all(hex)
        })
}

/// The folder of a box whose NUVO is gone: made by NUVO, private, and nobody holds its lock.
pub(super) fn left(place: &Path) -> Option<File> {
    if !place.file_name()?.to_str().is_some_and(box_name) {
        return None;
    }
    let held = lock(place).ok()?;
    let info = held.metadata().ok()?;
    (info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o7777 == 0o700)
        .then_some(held)
}

fn old(info: &Metadata) -> bool {
    info.modified()
        .is_ok_and(|time| time.elapsed().is_ok_and(|age| age >= OLD))
}

pub(super) fn remove(place: &Path, held: &File) {
    if let (Some(parent), Some(name)) = (place.parent(), place.file_name())
        && let Ok(parent) = files::folder(parent)
    {
        let _ = remove_tree(&parent, name, held);
    }
}

/// `end` ends what still runs in a box.
pub(super) fn sweep(temp: &Path, mut end: impl FnMut(&Path)) {
    let owner = rustix::process::geteuid().as_raw();
    // Ending a box uses its path, so other users must not be able to replace that path.
    if !temp.ancestors().all(|path| {
        path.symlink_metadata().is_ok_and(|info| {
            info.is_dir()
                && (info.uid() == 0 || info.uid() == owner)
                && (info.mode() & 0o022 == 0 || info.mode() & 0o1000 != 0)
        })
    }) {
        return;
    }
    let Ok(entries) = temp.read_dir() else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        // Looked at before the lock is tried: a NUVO that is just making its box needs it now.
        if path.symlink_metadata().is_ok_and(|info| old(&info))
            && let Some(held) = left(&path)
            && let Ok(info) = held.metadata()
            && old(&info)
            && path
                .symlink_metadata()
                .is_ok_and(|named| (named.dev(), named.ino()) == (info.dev(), info.ino()))
        {
            end(&path);
            remove(&path, &held);
        }
    }
}

#[cfg(test)]
#[test]
fn what_a_killed_nuvo_left_in_a_mac_box() {
    use std::{
        fs::{self, DirBuilder, File, FileTimes, Permissions},
        os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
        time::{Duration, SystemTime},
    };

    let temp = tempfile::tempdir().unwrap();
    let temp = temp.path().canonicalize().unwrap();
    let name = |prefix| temp.join(format!("{prefix}{}", crate::model::unique()));
    let set_age = |file: &File, age| {
        file.set_times(FileTimes::new().set_modified(SystemTime::now() - age))
            .unwrap();
    };
    let make = |path: &Path, mode, age| {
        DirBuilder::new().mode(0o700).create(path).unwrap();
        let file = File::open(path).unwrap();
        file.set_permissions(Permissions::from_mode(mode)).unwrap();
        set_age(&file, age);
        file
    };
    let old = Duration::from_hours(2);
    let (crashed, active) = (name(PREFIX), name(PREFIX));
    let (young, open) = (name(PREFIX), name(PREFIX));
    let (similar, legacy) = (temp.join("nuvo-box-other"), name("nuvo-"));
    let crashed_dir = make(&crashed, 0o700, Duration::ZERO);
    let cache = crashed.join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("leftover"), "fixture").unwrap();
    fs::set_permissions(&cache, Permissions::from_mode(0o500)).unwrap();
    set_age(&crashed_dir, old);
    drop(make(&active, 0o700, old));
    let _held = lock(&active).unwrap();
    drop(make(&young, 0o700, Duration::ZERO));
    drop(make(&open, 0o755, old));
    drop(make(&similar, 0o700, old));
    drop(make(&legacy, 0o700, old));
    let link = name(PREFIX);
    symlink(&crashed, &link).unwrap();
    let mut ended = Vec::new();
    sweep(&temp, |path| {
        assert!(path.is_dir());
        ended.push(path.to_owned());
    });
    assert_eq!(ended, std::slice::from_ref(&crashed));
    assert!(!crashed.exists());
    for kept in [active, young, open, similar, legacy] {
        assert!(kept.is_dir());
    }
    assert!(link.symlink_metadata().unwrap().is_symlink());
}

/// Two NUVOs start at the same time: the look of one never takes the lock that the other needs.
#[cfg(test)]
#[test]
fn a_box_that_is_just_made_gets_its_lock_beside_a_cleaner() {
    use std::{
        os::unix::fs::DirBuilderExt,
        sync::atomic::{AtomicBool, Ordering},
    };

    // Alone in its process: a program that another test starts holds every open file, and so also
    // the lock, for a moment.
    const ALONE: &str = "NUVO_TEST_ALONE";
    if std::env::var_os(ALONE).is_none() {
        let alone = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sandbox::private::a_box_that_is_just_made_gets_its_lock_beside_a_cleaner",
            ])
            .env(ALONE, "1")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&alone.stdout);
        assert!(
            alone.status.success() && said.contains("1 passed"),
            "{said}"
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let temp = temp.path().canonicalize().unwrap();
    let place = temp.join(format!("{PREFIX}{}", crate::model::unique()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&place)
        .unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                sweep(&temp, |_| ());
            }
        });
        let refused = (0..20_000).filter(|_| lock(&place).is_err()).count();
        done.store(true, Ordering::Relaxed);
        assert_eq!(refused, 0);
    });
}
