// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Whether a file with an ordinary name is a private one under a second name (a hard link). Tools
//! such as pnpm and linked copies give nearly every file a second name, so NUVO compares it by its
//! number on the disk with the private files of the project and of the person's home.

use std::{
    cell::OnceCell,
    collections::{HashSet, VecDeque},
    fs::{self, Metadata},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use crate::lanes::{Left, private_path};
use std::time::Instant;

/// Nobody keeps private files of a project here, and there may be very many others.
const NOT_SEARCHED: [&str; 5] = [".git", "node_modules", "target", ".venv", "venv"];
/// So many entries NUVO looks at, and not longer than for a command. The folders at the top come first.
const MOST: usize = 500_000;
#[cfg(test)]
pub(crate) static SMALL: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
/// Folders of the home whose files are private by the folder they lie in.
const OF_HOME: [&str; 5] = [".config", ".docker", ".codex", ".pi", ".local/share"];

type Number = (u64, u64);

pub(crate) struct Twin {
    project: PathBuf,
    home: Option<PathBuf>,
    end: Instant,
    /// The private files that have a second name, and whether NUVO saw all there is.
    known: OnceCell<(HashSet<Number>, bool)>,
}

impl Twin {
    pub(crate) fn new(project: &Path, end: Instant) -> Self {
        Self {
            project: project.canonicalize().unwrap_or_else(|_| project.into()),
            home: std::env::home_dir(),
            end,
            known: OnceCell::new(),
        }
    }

    /// Whether it really is such a file. `is_private` also says yes where the look did not end.
    pub(crate) fn knows(&self, file: &Path) -> bool {
        let number = fs::metadata(file).ok().as_ref().and_then(second);
        number.is_some_and(|number| self.known.get_or_init(|| self.look()).0.contains(&number))
    }

    /// One look at the project serves all files of a command.
    pub(crate) fn is_private(&self, file: &Path) -> bool {
        let Some(number) = fs::metadata(file).ok().as_ref().and_then(second) else {
            return false;
        };
        let (known, all) = self.known.get_or_init(|| self.look());
        let left_out = |part| NOT_SEARCHED.iter().any(|name| part == *name);
        let below = file.strip_prefix(&self.project);
        // What cannot be told is asked, but not for each file of a package.
        known.contains(&number) || !all && !below.is_ok_and(|below| below.iter().any(left_out))
    }

    fn look(&self) -> (HashSet<Number>, bool) {
        let most = MOST;
        // A test stands for a project that is too large with a few files.
        #[cfg(test)]
        let most = if SMALL.lock().unwrap().contains(&self.project) {
            2
        } else {
            most
        };
        let (mut known, mut left) = (HashSet::new(), Left::new(most, self.end));
        if let Some(home) = &self.home {
            let private = |path: &Path| private_path(path.strip_prefix(home).unwrap_or(path));
            for entry in fs::read_dir(home).into_iter().flatten().flatten() {
                let path = entry.path();
                if private(&path) {
                    look_into(path, usize::MAX, &private, &mut known, &mut left);
                }
            }
            for folder in OF_HOME {
                look_into(home.join(folder), 2, &private, &mut known, &mut left);
            }
        }
        let private = |path: &Path| private_path(path.strip_prefix(&self.project).unwrap_or(path));
        let top = self.project.clone();
        let all = look_into(top, usize::MAX, &private, &mut known, &mut left);
        (known, all)
    }
}

fn second(info: &Metadata) -> Option<Number> {
    (info.is_file() && info.nlink() > 1).then(|| (info.dev(), info.ino()))
}

/// Whether it saw everything.
fn look_into(
    top: PathBuf,
    depth: usize,
    private: &dyn Fn(&Path) -> bool,
    known: &mut HashSet<Number>,
    left: &mut Left,
) -> bool {
    let mut paths = VecDeque::from([(top, 0)]);
    while let Some((path, at)) = paths.pop_front() {
        // A link leads to a file with a name of its own.
        let Ok(kind) = fs::symlink_metadata(&path).map(|info| info.file_type()) else {
            continue;
        };
        if !kind.is_dir() {
            known.extend(fs::metadata(&path).ok().as_ref().and_then(second));
            continue;
        }
        for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
            if left.one().is_none() {
                return false;
            }
            let (path, name) = (entry.path(), entry.file_name());
            let folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
            if folder && at < depth && !NOT_SEARCHED.iter().any(|skip| name == *skip)
                || !folder && private(&path)
            {
                paths.push_back((path, at + 1));
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_private_file_under_a_second_name_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        let (project, home) = (top.join("project"), top.join("home"));
        for folder in [
            "project/src/deep",
            "project/node_modules/a",
            "home/.aws/x",
            "home/.config/gh",
            "home/work",
            "store",
        ] {
            fs::create_dir_all(top.join(folder)).unwrap();
        }
        let second = |of: &str, name: &str| {
            fs::write(top.join(of), "x").unwrap();
            fs::hard_link(top.join(of), project.join(name)).unwrap();
        };
        second("project/src/deep/.env", "a.txt");
        second("home/.netrc", "b.txt");
        second("home/.aws/x/keys", "c.txt");
        second("home/.config/gh/hosts.yml", "d.txt");
        second("project/server.key", "node_modules/a/e.js");
        second("store/f.js", "node_modules/a/f.js");
        second("store/g.txt", "g.txt");
        second("home/work/.env", "h.txt");
        fs::write(project.join("plain.txt"), "x").unwrap();
        let look = Twin {
            project: project.clone(),
            home: Some(home),
            end: crate::lanes::look_end(),
            known: OnceCell::new(),
        };
        for name in ["a.txt", "b.txt", "c.txt", "d.txt", "node_modules/a/e.js"] {
            assert!(look.is_private(&project.join(name)), "{name}");
        }
        // The last one is a limit: a private file of another project.
        for name in [
            "g.txt",
            "plain.txt",
            "node_modules/a/f.js",
            "none",
            "src",
            "h.txt",
        ] {
            assert!(!look.is_private(&project.join(name)), "{name}");
        }
        // Too many files to look at: all is asked about but the packages of the project.
        let few = Twin {
            known: OnceCell::from((HashSet::new(), false)),
            ..look
        };
        assert!(few.is_private(&project.join("g.txt")));
        assert!(!few.is_private(&project.join("node_modules/a/f.js")));
        assert!(few.is_private(&top.join("store/f.js")));
    }
}
