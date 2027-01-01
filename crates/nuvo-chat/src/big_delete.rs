//! The guard of KOS asks before a folder is deleted, and Full access says yes to it. A folder too
//! large to look through may hold what a rule would stop, so NUVO counts it itself.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

use crate::{client::default_rule, lanes::private_path};

/// What the guard of KOS looks through since 0.2.31, and how long it may take.
const MOST: usize = 1_000_000;
const MOST_TIME: Duration = Duration::from_secs(3);
/// An older guard looks through no more than this, so above it NUVO looks for private files.
const OLD_MOST: usize = 20_000;

pub(crate) const REFUSED: &str = "Under Full access NUVO deletes a folder only when it can count what is in it and finds at most 20,000 files and folders, or with KOS 0.2.31 or newer at most 1,000,000 (above 20,000 none of them private). Nothing was run. Delete in smaller parts, each with a plain `rm -r <folder>` command of its own, without cd, variables, patterns or quotes.";

/// How much the guard of the KOS that started NUVO looks through. Not known: the older guard.
fn most(kos: Option<&str>) -> usize {
    let number = kos.and_then(|kos| {
        let core = kos.split(['-', '+']).next()?;
        let mut parts = core.split('.').map(|part| part.parse::<u32>().ok());
        Some((parts.next()??, parts.next()??, parts.next()??))
    });
    if number >= Some((0, 2, 31)) {
        MOST
    } else {
        OLD_MOST
    }
}

/// Whether the yes of Full access must not be given to this question of the guard.
pub(crate) fn refuses(reason: &str, command: &str, place: &Path) -> bool {
    let most = most(std::env::var("KOS_APP_VERSION").ok().as_deref());
    refuses_above(most, reason, command, place)
}

fn refuses_above(most: usize, reason: &str, command: &str, place: &Path) -> bool {
    reason.contains("too large to look at every file in it")
        || default_rule(reason).is_some_and(|rule| {
            (rule == "delete-folder" || deletes(command)) && !counted(command, place, most)
        })
}

/// Whether one of the words of a command takes files away.
fn deletes(command: &str) -> bool {
    let words = || {
        command
            .split(|c: char| c.is_whitespace() || "'\";|&<>()`$".contains(c))
            .map(|word| word.rsplit('/').next().unwrap_or(word))
    };
    words().any(|word| ["rm", "rmdir", "-delete"].contains(&word))
        || words().any(|word| word == "git") && words().any(|word| word == "clean")
}

/// One plain `rm` whose every target is small enough. Everything else cannot be named for sure.
fn counted(command: &str, place: &Path, most: usize) -> bool {
    let plain = |c: char| c.is_alphanumeric() || " -_./+,:=@%".contains(c);
    let mut words = command.split(' ').filter(|word| !word.is_empty());
    if !command.chars().all(plain) || words.next() != Some("rm") {
        return false;
    }
    let mut options = true;
    let mut targets = 0;
    for word in words {
        if options && word == "--" {
            options = false;
        } else if !(options && word.starts_with('-')) {
            targets += 1;
            if !small(&place.join(word), most) {
                return false;
            }
        }
    }
    targets > 0
}

/// Like the guard, what lies below `.git` and `node_modules` is no private file of the project.
fn small(target: &Path, most: usize) -> bool {
    let end = Instant::now() + MOST_TIME;
    let mut left = vec![(target.to_owned(), false)];
    let mut seen = 0;
    let mut private = false;
    while let Some((path, others)) = left.pop() {
        if Instant::now() > end || private && seen > OLD_MOST {
            return false;
        }
        private |= !others && private_path(&path);
        let others = others
            || path
                .file_name()
                .is_some_and(|name| name == ".git" || name == "node_modules");
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_dir() => {
                let Ok(entries) = fs::read_dir(&path) else {
                    return false;
                };
                for entry in entries {
                    seen += 1;
                    let Ok(entry) = entry else { return false };
                    if seen > most {
                        return false;
                    }
                    left.push((entry.path(), others));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    !(private && seen > OLD_MOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kos_0_2_31_or_newer_has_the_guard_that_looks_through_more() {
        for old in [None, Some(""), Some("0.2.30"), Some("0.2.31x"), Some("1")] {
            assert_eq!(most(old), OLD_MOST, "{old:?}");
        }
        for new in ["0.2.31", "0.2.31-rc.1", "0.3.0", "1.0.0"] {
            assert_eq!(most(Some(new)), MOST, "{new}");
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("plain")).unwrap();
        for number in 0..=OLD_MOST {
            fs::write(dir.path().join(format!("plain/{number}")), "").unwrap();
        }
        let asked = "The rule \"delete-folder\" of the Default needs a person's yes: x";
        assert!(refuses_above(OLD_MOST, asked, "rm -r plain", dir.path()));
        assert!(!refuses_above(MOST, asked, "rm -r plain", dir.path()));
    }

    #[test]
    fn only_a_small_target_of_a_plain_rm_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path();
        for (folder, files) in [("small", 5), ("big", OLD_MOST + 1), ("plain", OLD_MOST + 1)] {
            fs::create_dir(place.join(folder)).unwrap();
            for number in 0..files {
                fs::write(place.join(format!("{folder}/{number}")), "").unwrap();
            }
        }
        fs::write(place.join("big/.env"), "").unwrap();
        fs::create_dir_all(place.join("plain/node_modules/x")).unwrap();
        fs::write(place.join("plain/node_modules/x/.env"), "").unwrap();
        let asked = "The rule \"delete-folder\" of the Default needs a person's yes: x";
        for command in ["rm -r small", "rm -rf -- small gone", "rm -r plain"] {
            assert!(!refuses_above(MOST, asked, command, place), "{command}");
        }
        for command in [
            "rm -r big",
            "rm -r small big",
            "rm -r .",
            "cd small && rm -r .",
            "rm -r $X",
            "rm -r sm*",
            "rm -r 'small'",
            "find small -delete",
            "git clean -fdx",
        ] {
            assert!(refuses_above(MOST, asked, command, place), "{command}");
        }
        // Another rule of the Default may be named first.
        let other = "The rule \"inside\" of the Default needs a person's yes: x";
        for command in [
            "rm -r big",
            "/bin/rm -r ../small/../big",
            "find big -delete",
        ] {
            assert!(refuses_above(MOST, other, command, place), "{command}");
        }
        assert!(!refuses_above(MOST, other, "rm -r small", place));
        assert!(!refuses_above(MOST, other, "cat small/1", place));
        let large = "The rule \"keys\" of the Default needs a person's yes: The folder is too large to look at every file in it before it is deleted.";
        assert!(refuses_above(MOST, large, "rm -r small", place));
        assert!(!refuses_above(
            MOST,
            "The rule \"main\" of the Default needs a person's yes",
            "git push",
            place
        ));
    }
}
