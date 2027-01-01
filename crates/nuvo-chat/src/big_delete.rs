//! The guard of KOS asks before a folder is deleted, and Full access says yes to it. A folder too
//! large to look through may hold what a rule would stop, so NUVO counts it itself.

use std::{fs, io, path::Path};

use crate::client::default_rule;

/// The guard of KOS does not look through more than this.
const MOST: usize = 20_000;

pub(crate) const REFUSED: &str = "Under Full access NUVO deletes a folder only when it can count what is in it and finds at most 20,000 files and folders. Nothing was run. Delete in smaller parts, each with a plain `rm -r <folder>` command of its own, without cd, variables, patterns or quotes.";

/// Whether the yes of Full access must not be given to this question of the guard.
pub(crate) fn refuses(reason: &str, command: &str, place: &Path) -> bool {
    reason.contains("too large to look at every file in it")
        || default_rule(reason).is_some_and(|rule| {
            (rule == "delete-folder" || deletes(command)) && !counted(command, place)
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
fn counted(command: &str, place: &Path) -> bool {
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
            if !small(&place.join(word)) {
                return false;
            }
        }
    }
    targets > 0
}

fn small(target: &Path) -> bool {
    let mut left = vec![target.to_owned()];
    let mut seen = 0;
    while let Some(path) = left.pop() {
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_dir() => {
                let Ok(entries) = fs::read_dir(&path) else {
                    return false;
                };
                for entry in entries {
                    seen += 1;
                    let Ok(entry) = entry else { return false };
                    if seen > MOST {
                        return false;
                    }
                    left.push(entry.path());
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_small_target_of_a_plain_rm_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        let place = dir.path();
        for (folder, files) in [("small", 5), ("big", MOST + 1)] {
            fs::create_dir(place.join(folder)).unwrap();
            for number in 0..files {
                fs::write(place.join(format!("{folder}/{number}")), "").unwrap();
            }
        }
        let asked = "The rule \"delete-folder\" of the Default needs a person's yes: x";
        for command in ["rm -r small", "rm -rf -- small gone"] {
            assert!(!refuses(asked, command, place), "{command}");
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
            assert!(refuses(asked, command, place), "{command}");
        }
        // Another rule of the Default may be named first.
        let other = "The rule \"inside\" of the Default needs a person's yes: x";
        for command in [
            "rm -r big",
            "/bin/rm -r ../small/../big",
            "find big -delete",
        ] {
            assert!(refuses(other, command, place), "{command}");
        }
        assert!(!refuses(other, "rm -r small", place));
        assert!(!refuses(other, "cat small/1", place));
        let large = "The rule \"keys\" of the Default needs a person's yes: The folder is too large to look at every file in it before it is deleted.";
        assert!(refuses(large, "rm -r small", place));
        assert!(!refuses(
            "The rule \"main\" of the Default needs a person's yes",
            "git push",
            place
        ));
    }
}
