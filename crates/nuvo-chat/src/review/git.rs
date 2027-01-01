// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Read a review's Git changes without writing into the project's repository.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, open, openat};

use crate::{
    lanes::private_path,
    process::SpawnLocked,
    shell::{Ending, git_output, nonblocking, review_git},
    store::Store,
};

use super::{NAME, OBJECTS, SCRATCH, Start};

/// So much of what was changed before a chat began is kept for its reviews.
const START_FILES: usize = 2_000;
const START_BYTES: u64 = 64 * 1024 * 1024;

const NO_GIT: &str = "This folder is not in a Git working copy.";
pub(super) const SNAPSHOT_FAILED: &str = "NUVO could not read this folder's Git changes.";

const FUSION_FAILED: &str = "NUVO could not keep a complete copy of the project.";
pub(crate) const CHANGED_SUBMODULE: &str =
    "The Git submodules of this project have changes that are not finished.";

pub(super) fn head(
    folder: &Path,
    end: Instant,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    let mut parse = git(folder)?;
    parse.args(["rev-parse", "--verify", "HEAD^{commit}"]);
    let (found, bytes) = git_output(parse, end, cancel).ok_or(SNAPSHOT_FAILED)?;
    if found {
        let name = String::from_utf8_lossy(&bytes).trim().to_owned();
        return object_name(&name)
            .then_some(Some(name))
            .ok_or_else(|| SNAPSHOT_FAILED.into());
    }
    // An unresolved HEAD can also mean Git could not read the repository.
    let mut branch = git(folder)?;
    branch.args(["symbolic-ref", "--quiet", "HEAD"]);
    output(branch, end, cancel)?;
    let mut history = git(folder)?;
    history.args(["rev-list", "--all", "--max-count=1"]);
    if output(history, end, cancel)?.is_empty() {
        Ok(None)
    } else {
        Err(SNAPSHOT_FAILED.into())
    }
}

/// What a chat remembers instead of a commit when the project had none.
pub(super) const NO_COMMITS: &str = "none";

fn object_name(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Keeps the files as they are now. Only what the project's own repository does not have is
/// written, into `kept`. None: they are as in the commit.
pub(super) fn starting_tree(
    folder: &Path,
    kept: &Path,
    commit: &str,
    end: Instant,
    cancel: &AtomicBool,
) -> Result<Option<String>, String> {
    let project = Project::read(folder, end, cancel)?;
    let scratch = project.scratch(kept)?;
    let snapshot = Snapshot::new(&project, &scratch.0, end, cancel)?;
    snapshot.stage_worktree(true, end, cancel)?;
    snapshot.attach(&project.objects)?;
    let base = (commit != NO_COMMITS).then_some(commit);
    if !snapshot.has_changes(base, end, cancel)? {
        return Ok(None);
    }
    let mut write = snapshot.git()?;
    write.arg("write-tree");
    let name = output(write, end, cancel)?;
    let objects = scratch.0.join("objects");
    fs::remove_file(objects.join("info/alternates")).map_err(|_| SNAPSHOT_FAILED)?;
    let tree = String::from_utf8_lossy(&name).trim().to_owned();
    if !object_name(&tree) || Instant::now() >= end {
        return Err(SNAPSHOT_FAILED.into());
    }
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o700))
        .map_err(|_| SNAPSHOT_FAILED)?;
    fs::rename(objects, kept).map_err(|_| SNAPSHOT_FAILED)?;
    Ok(Some(tree))
}

pub(super) struct Comparison {
    command: Command,
    prefix: PathBuf,
    pub(super) heading: String,
    _scratch: Scratch,
}

impl Comparison {
    pub(super) fn new(
        folder: &Path,
        store: &Store,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let start: Option<Start> = store.remembered(NAME);
        Self::from_start(
            folder,
            &store.beside(OBJECTS),
            start.as_ref(),
            false,
            end,
            cancel,
        )
    }

    pub(super) fn from_start(
        folder: &Path,
        kept: &Path,
        start: Option<&Start>,
        require_start: bool,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let project = Project::read(folder, end, cancel)?;
        let scratch = project.scratch(kept)?;
        let snapshot = Snapshot::new(&project, &scratch.0, end, cancel)?;
        snapshot.stage_worktree(false, end, cancel)?;

        // Attach the alternate after staging. Git can update an existing object's
        // timestamp when it writes the same object.
        snapshot.attach(&project.objects)?;
        let remembered = start.map(Start::commit);
        let kept_tree = match (start, kept.canonicalize().ok()) {
            (
                Some(Start::Captured {
                    folder: at,
                    tree: Some(tree),
                    ..
                }),
                Some(kept),
            ) if at == folder => {
                snapshot.attach(&kept)?;
                if snapshot.has_all_of(tree, end, cancel)? {
                    snapshot.keep_ignored(tree, end, cancel)?;
                    Some(tree.clone())
                } else {
                    None
                }
            }
            _ => None,
        };
        let unborn = remembered == Some(NO_COMMITS);
        let mut has_start = false;
        let has_kept = kept_tree.is_some();
        let base = if has_kept {
            kept_tree
        } else if unborn {
            let mut empty = snapshot.git()?;
            empty.args(["hash-object", "-t", "tree", "--stdin"]);
            let name = output(empty, end, cancel)?;
            let name = String::from_utf8_lossy(&name).trim().to_owned();
            Some(name).filter(|name| object_name(name))
        } else if let Some(commit) = remembered.filter(|name| object_name(name)) {
            let mut check = snapshot.git()?;
            check.args(["cat-file", "-e", &format!("{commit}^{{tree}}")]);
            has_start = git_output(check, end, cancel).ok_or(SNAPSHOT_FAILED)?.0;
            has_start.then(|| commit.to_owned())
        } else {
            None
        };
        let captured = has_kept
            || base.is_some()
                && matches!(start, Some(Start::Captured { folder: at, tree: None, .. }) if at == folder);
        let (base, heading) = if require_start {
            if !captured {
                return Err(SNAPSHOT_FAILED.into());
            }
            (base, String::new())
        } else if captured && snapshot.has_changes(base.as_deref(), end, cancel)? {
            (base, "Changes since this chat began.".into())
        } else {
            let commit = if !captured && (has_start || unborn) {
                base
            } else {
                head(folder, end, cancel)?
            };
            let mut heading = match &commit {
                _ if unborn && !captured => {
                    "This project had no commits when this chat began, so every file counts as new."
                        .into()
                }
                Some(commit) => {
                    let when = if has_start && !captured {
                        "the commit when this chat began"
                    } else {
                        "the last commit"
                    };
                    format!("Changes since {}, {when}.", &commit[..7])
                }
                None => "This project has no commits yet, so every file counts as new.".into(),
            };
            if !captured {
                if remembered.is_some() && !has_start && !unborn {
                    heading.push_str("\nGit no longer has the commit from the start of this chat.");
                }
                heading.push_str("\nThis review also shows changes from before this chat.");
            }
            (commit, heading)
        };
        let mut command = snapshot.git()?;
        command
            .args([
                "diff",
                "--cached",
                "--raw",
                "--no-abbrev",
                "-z",
                "--patch",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "--relative",
            ])
            .current_dir(folder)
            .args(base)
            .arg("--");
        let prefix = project.prefix()?;
        Ok(Self {
            command,
            heading,
            prefix: prefix.to_owned(),
            _scratch: scratch,
        })
    }

    pub(super) fn read<T>(self, read: impl FnOnce(Command, &Path) -> T) -> T {
        read(self.command, &self.prefix)
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(path: &Path) -> Result<Self, String> {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|_| SNAPSHOT_FAILED)?;
        Ok(Self(path.to_owned()))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = crate::fusion::copy::remove_folder(&self.0);
    }
}

struct Project {
    folder: PathBuf,
    root: PathBuf,
    index: PathBuf,
    objects: PathBuf,
    format: Vec<u8>,
}

impl Project {
    fn read(folder: &Path, end: Instant, cancel: &AtomicBool) -> Result<Self, String> {
        let parse = |args: &[&str]| rev_parse(folder, args, end, cancel);
        let path =
            |args: &[&str]| parse(args).map(|bytes| PathBuf::from(OsString::from_vec(bytes)));
        Ok(Self {
            folder: folder.to_owned(),
            root: project_root(folder, end, cancel)?,
            index: path(&["--path-format=absolute", "--git-path", "index"])?,
            objects: path(&["--path-format=absolute", "--git-path", "objects"])?,
            format: parse(&["--show-object-format"])?,
        })
    }

    fn prefix(&self) -> Result<&Path, String> {
        self.folder
            .strip_prefix(&self.root)
            .map_err(|_| SNAPSHOT_FAILED.into())
    }

    fn scratch(&self, kept: &Path) -> Result<Scratch, String> {
        let storage = kept.parent().ok_or(SNAPSHOT_FAILED)?;
        let storage = storage.canonicalize().map_err(|_| SNAPSHOT_FAILED)?;
        self.check_storage(&storage)?;
        Scratch::new(&storage.join(format!("{SCRATCH}{}", crate::model::unique())))
    }

    fn check_storage(&self, repo: &Path) -> Result<(), String> {
        let outside = "Keep NUVO's chat storage outside the project to review changes.";
        if repo.starts_with(&self.root)
            || [self.index.parent(), self.objects.parent()]
                .into_iter()
                .flatten()
                .any(|folder| {
                    repo.starts_with(folder)
                        || folder
                            .canonicalize()
                            .is_ok_and(|actual| repo.starts_with(actual))
                })
        {
            return Err(outside.into());
        }
        // On a case-insensitive volume two spellings can refer to the same directory.
        let identity = |path: &Path| fs::metadata(path).map(|m| (m.dev(), m.ino()));
        for directory in [
            Some(self.root.as_path()),
            self.index.parent(),
            self.objects.parent(),
        ]
        .into_iter()
        .flatten()
        {
            let forbidden = identity(directory).map_err(|_| outside)?;
            for ancestor in repo.ancestors() {
                match identity(ancestor) {
                    Ok(found) if found == forbidden => return Err(outside.into()),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(_) => return Err(outside.into()),
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn project_root(
    folder: &Path,
    end: Instant,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    rev_parse(folder, &["--show-toplevel"], end, cancel)
        .map(|bytes| PathBuf::from(OsString::from_vec(bytes)))
}

fn rev_parse(
    folder: &Path,
    args: &[&str],
    end: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    let mut git = git(folder)?;
    git.arg("rev-parse").args(args);
    let (ok, mut bytes) = git_output(git, end, cancel).ok_or(SNAPSHOT_FAILED)?;
    if !ok {
        return Err(NO_GIT.into());
    }
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    Ok(bytes)
}

struct Snapshot<'a> {
    project: &'a Project,
    state: &'a Path,
}

impl<'a> Snapshot<'a> {
    fn new(
        project: &'a Project,
        state: &'a Path,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let snapshot = Self { project, state };
        snapshot.init(end, cancel)?;
        snapshot.copy_project_index("index", end, cancel)?;
        Ok(snapshot)
    }

    fn init(&self, end: Instant, cancel: &AtomicBool) -> Result<(), String> {
        let mut init = isolated(&self.project.folder)?;
        init.args(["init", "--bare", "--template=", "--object-format"])
            .arg(OsStr::from_bytes(&self.project.format))
            .arg(self.state);
        output(init, end, cancel)?;
        Ok(())
    }

    fn copy_project_index(
        &self,
        index: &str,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let index = self.state.join(index);
        match fs::remove_file(&index) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(SNAPSHOT_FAILED.into()),
        }
        if copy_index(&self.project.index, &index).map_err(|_| SNAPSHOT_FAILED)? {
            self.unsplit_index(&index, end, cancel)?;
        }
        Ok(())
    }

    fn unsplit_index(&self, index: &Path, end: Instant, cancel: &AtomicBool) -> Result<(), String> {
        let folder = self.project.index.parent().ok_or(SNAPSHOT_FAILED)?;
        let mut split = false;
        // Git updates a shared index's timestamp when it reads it, so it only reads our copies.
        for entry in fs::read_dir(folder).map_err(|_| SNAPSHOT_FAILED)? {
            let entry = entry.map_err(|_| SNAPSHOT_FAILED)?;
            let name = entry.file_name();
            let Some(hash) = name.as_bytes().strip_prefix(b"sharedindex.") else {
                continue;
            };
            if !matches!(hash.len(), 40 | 64) || !hash.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            if cancel.load(Ordering::Relaxed) || Instant::now() >= end {
                return Err(SNAPSHOT_FAILED.into());
            }
            fs::copy(entry.path(), self.state.join(name)).map_err(|_| SNAPSHOT_FAILED)?;
            split = true;
        }
        if split {
            let mut git = self.git()?;
            git.env("GIT_INDEX_FILE", index)
                .args(["update-index", "--no-split-index"]);
            output(git, end, cancel)?;
        }
        Ok(())
    }

    fn git(&self) -> Result<Command, String> {
        let mut git = isolated(&self.project.root)?;
        git.env("GIT_DIR", self.state)
            .env("GIT_WORK_TREE", &self.project.root);
        Ok(git)
    }

    fn attach(&self, objects: &Path) -> Result<(), String> {
        let mut alternates = File::options()
            .append(true)
            .create(true)
            .open(self.state.join("objects/info/alternates"))
            .map_err(|_| SNAPSHOT_FAILED)?;
        write_alternate(&mut alternates, objects).map_err(|_| SNAPSHOT_FAILED.into())
    }

    fn has_all_of(&self, tree: &str, end: Instant, cancel: &AtomicBool) -> Result<bool, String> {
        if !object_name(tree) {
            return Ok(false);
        }
        let mut git = self.git()?;
        git.args([
            "rev-list",
            "--objects",
            "--no-object-names",
            "--missing=print",
            tree,
        ]);
        Ok(git_output(git, end, cancel).is_some_and(|(ok, names)| {
            ok && !names.is_empty()
                && !names
                    .split(|byte| *byte == b'\n')
                    .any(|name| name.starts_with(b"?"))
        }))
    }

    /// A file that Git began to ignore during the chat is still there, so it does not count as
    /// deleted.
    fn keep_ignored(&self, tree: &str, end: Instant, cancel: &AtomicBool) -> Result<(), String> {
        let mut gone = self.git()?;
        gone.args([
            "diff-index",
            "--cached",
            "-z",
            "--diff-filter=D",
            tree,
            "--",
        ]);
        let gone = output(gone, end, cancel)?;
        let mut back = Vec::new();
        let mut parts = gone.split(|byte| *byte == 0);
        // `:<old mode> <new mode> <old object> <new object> D`, then the path.
        while let (Some(entry), Some(path)) = (parts.next(), parts.next()) {
            let mut words = entry.split(|byte| *byte == b' ');
            let (Some(mode), Some(object)) = (words.next(), words.nth(1)) else {
                return Err(SNAPSHOT_FAILED.into());
            };
            let there = fs::symlink_metadata(self.project.root.join(OsStr::from_bytes(path)))
                .is_ok_and(|meta| !meta.is_dir());
            if there {
                let mode = mode.strip_prefix(b":").ok_or(SNAPSHOT_FAILED)?;
                back.extend([mode, b" ", object, b"\t", path, b"\0"].concat());
            }
        }
        if back.is_empty() {
            return Ok(());
        }
        let list = self.state.join("ignored");
        fs::write(&list, back).map_err(|_| SNAPSHOT_FAILED)?;
        let mut update = self.git()?;
        update
            .args(["update-index", "-z", "--index-info"])
            .stdin(File::open(list).map_err(|_| SNAPSHOT_FAILED)?);
        output(update, end, cancel).map(drop)
    }

    fn has_changes(
        &self,
        base: Option<&str>,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<bool, String> {
        let prefix = self.project.prefix()?;
        let mut git = self.git()?;
        git.current_dir(&self.project.folder)
            .args([
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--relative",
                "--no-renames",
            ])
            .args(base)
            .arg("--");
        let names = output(git, end, cancel)?;
        Ok(names
            .split(|byte| *byte == 0)
            .any(|name| !name.is_empty() && !private_path(&prefix.join(OsStr::from_bytes(name)))))
    }

    fn stage_worktree(
        &self,
        for_start: bool,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let mut list = git(&self.project.folder)?;
        list.env("GIT_INDEX_FILE", self.state.join("index"))
            .args(["ls-files", "--full-name", "--others", "--exclude-standard"])
            .args((!for_start).then_some("--cached"))
            .args(["-z", "--"]);
        let mut paths = output(list, end, cancel)?;
        if for_start {
            // Git may run a program from the project's settings to see whether a file changed.
            let mut changed = self.git()?;
            changed.current_dir(&self.project.folder).args([
                "ls-files",
                "--full-name",
                "--modified",
                "-z",
                "--",
            ]);
            paths.extend(output(changed, end, cancel)?);
        }
        let mut input = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.state.join("paths"))
            .map_err(|_| SNAPSHOT_FAILED)?;
        let mut writer = BufWriter::new(&mut input);
        let (mut files, mut bytes) = (START_FILES, START_BYTES);
        for path in paths
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty() && !private_path(Path::new(OsStr::from_bytes(path))))
        {
            if cancel.load(Ordering::Relaxed) || Instant::now() >= end {
                return Err(SNAPSHOT_FAILED.into());
            }
            if for_start {
                files = files.checked_sub(1).ok_or(SNAPSHOT_FAILED)?;
                // A file that is gone has no size.
                if let Ok(meta) =
                    fs::symlink_metadata(self.project.root.join(OsStr::from_bytes(path)))
                {
                    bytes = bytes.checked_sub(meta.len()).ok_or(SNAPSHOT_FAILED)?;
                }
            }
            writer
                .write_all(path)
                .and_then(|()| writer.write_all(b"\0"))
                .map_err(|_| SNAPSHOT_FAILED)?;
        }
        writer.into_inner().map_err(|_| SNAPSHOT_FAILED)?;
        input.rewind().map_err(|_| SNAPSHOT_FAILED)?;
        let mut update = self.git()?;
        update
            .args([
                "update-index",
                "--add",
                "--remove",
                "--replace",
                "-z",
                "--stdin",
            ])
            .stdin(input);
        output(update, end, cancel)?;
        Ok(())
    }
}

/// A private object store and one index for all the worktree states in a Fusion message.
pub(crate) struct KeptGit {
    project: Project,
    repo: PathBuf,
    merge: PathBuf,
}

const PROJECT_INDEX: &str = "project-index";

impl KeptGit {
    pub(crate) fn discover(
        folder: &Path,
        storage: &Path,
        repo: &Path,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let project = Project::read(folder, end, cancel)?;
        let outside = "Use private NUVO storage outside the project.";
        project.check_storage(storage).map_err(|_| outside)?;
        let mut git = git(folder)?;
        git.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "MERGE_HEAD",
        ]);
        let mut merge = output(git, end, cancel)?;
        if merge.last() == Some(&b'\n') {
            merge.pop();
        }
        Ok(Self {
            project,
            repo: repo.to_owned(),
            merge: PathBuf::from(OsString::from_vec(merge)),
        })
    }

    pub(crate) fn init(&self, end: Instant, cancel: &AtomicBool) -> Result<(), String> {
        Snapshot {
            project: &self.project,
            state: &self.repo,
        }
        .init(end, cancel)
    }

    pub(crate) fn check_merge(&self) -> Result<(), String> {
        match self.merge.symlink_metadata() {
            Ok(_) => Err("Finish the Git merge before using Fusion takeover.".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(FUSION_FAILED.into()),
        }
    }

    pub(crate) fn index(&self) -> &Path {
        &self.project.index
    }

    pub(crate) fn worktree(&self) -> &Path {
        &self.project.root
    }

    /// Keep the classifier current when a tool stages or commits files. Git only opens copies.
    pub(crate) fn recopy_index(&self, end: Instant, cancel: &AtomicBool) -> Result<(), String> {
        Snapshot {
            project: &self.project,
            state: &self.repo,
        }
        .copy_project_index(PROJECT_INDEX, end, cancel)
    }

    pub(crate) fn tracked(
        &self,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<PathBuf, Option<Vec<u8>>>, String> {
        let mut config = git(&self.project.folder)?;
        config.args(["config", "--bool", "--get", "core.sparseCheckout"]);
        let (ok, value) = git_output(config, end, cancel).ok_or(FUSION_FAILED)?;
        let sparse = "Turn off sparse checkout before using Fusion takeover.";
        if ok && value == b"true\n" {
            return Err(sparse.into());
        }
        let mut list = git(&self.project.folder)?;
        list.env("GIT_INDEX_FILE", self.repo.join(PROJECT_INDEX))
            .args(["ls-files", "-v", "--stage", "--sparse", "-z", "--"]);
        let mut tracked = BTreeMap::new();
        for record in kept_records(list, end, cancel)? {
            let tab = record
                .iter()
                .position(|byte| *byte == b'\t')
                .ok_or(FUSION_FAILED)?;
            let meta: Vec<_> = record[..tab].split(|byte| *byte == b' ').collect();
            let [tag, mode, oid, stage] = meta[..] else {
                return Err(FUSION_FAILED.into());
            };
            if tag.eq_ignore_ascii_case(b"S") || mode == b"040000" {
                return Err(sparse.into());
            }
            if stage != b"0" {
                return Err("Resolve the Git conflicts before using Fusion takeover.".into());
            }
            tracked.insert(
                PathBuf::from(OsString::from_vec(record[tab + 1..].to_vec())),
                (mode == b"160000").then(|| oid.to_vec()),
            );
        }
        Ok(tracked)
    }

    pub(crate) fn freeze_ignores(
        &self,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<IgnoreCheck>, String> {
        let config = |kind: &str, key: &str| -> Result<Option<OsString>, String> {
            let mut command = git(&self.project.folder)?;
            command.args(["config", "--null", kind, "--get", key]);
            let (ok, mut bytes) = git_output(command, end, cancel).ok_or(FUSION_FAILED)?;
            Ok((ok && bytes.pop() == Some(0)).then(|| OsString::from_vec(bytes)))
        };
        let work = self.repo.join("ignores");
        let info = self.repo.join("info");
        let global = config("--path", "core.excludesFile")?.map(PathBuf::from);
        let command = git(&self.project.folder)?;
        let env = |key: &str| {
            command
                .get_envs()
                .find_map(|(name, value)| (name == key).then_some(value).flatten())
                .map(PathBuf::from)
        };
        let global = global.or_else(|| {
            env("XDG_CONFIG_HOME")
                .filter(|path| !path.as_os_str().is_empty())
                .or_else(|| env("HOME").map(|home| home.join(".config")))
                .map(|path| path.join("git/ignore"))
        });
        fs::create_dir_all(&work).map_err(|_| FUSION_FAILED)?;
        if let Some(global) = global.filter(|path| !path.as_os_str().is_empty()) {
            copy_excludes(
                &self.project.root.join(global),
                &self.repo.join("global-ignore"),
                OFlags::empty(),
            )?;
        }
        let mut command = git(&self.project.folder)?;
        command.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ]);
        let mut exclude = output(command, end, cancel)?;
        if exclude.pop() != Some(b'\n') {
            return Err(FUSION_FAILED.into());
        }
        copy_excludes(
            &PathBuf::from(OsString::from_vec(exclude)),
            &info.join("exclude"),
            OFlags::empty(),
        )?;
        if config("--bool", "core.ignoreCase")?.as_deref() == Some(OsStr::new("true")) {
            self.run(&["config", "core.ignoreCase", "true"], &[], end, cancel)?;
        }
        let mut check: Option<IgnoreCheck> = None;
        let mut path = PathBuf::new();
        for part in self.prefix()?.components() {
            if !path.as_os_str().is_empty() {
                if check.is_none() {
                    let mut rules = self.ignore_rules()?;
                    rules.prefix.clear();
                    check = Some(rules.checker()?);
                }
                if check
                    .as_mut()
                    .ok_or(FUSION_FAILED)?
                    .ignored(&path, true, end, cancel)?
                {
                    break;
                }
            }
            let file = path.join(".gitignore");
            copy_excludes(
                &self.project.root.join(&file),
                &work.join(file),
                OFlags::NOFOLLOW,
            )?;
            path.push(part);
        }
        if let Some(check) = &mut check {
            check.prefix = self.prefix()?.to_owned();
        }
        Ok(check)
    }

    fn prefix(&self) -> Result<&Path, String> {
        self.project
            .folder
            .strip_prefix(&self.project.root)
            .map_err(|_| FUSION_FAILED.into())
    }

    pub(crate) fn ignore_rules(&self) -> Result<IgnoreRules, String> {
        Ok(IgnoreRules {
            folder: self.project.folder.clone(),
            repo: self.repo.clone(),
            prefix: self.prefix()?.to_owned(),
        })
    }

    pub(crate) fn nested_rules(&self, path: &Path) -> IgnoreRules {
        IgnoreRules {
            folder: self.project.folder.clone(),
            repo: self.repo.join("nested").join(path).join(".git"),
            prefix: PathBuf::new(),
        }
    }

    pub(crate) fn freeze_nested(
        &self,
        path: &Path,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Option<BTreeSet<PathBuf>>, String> {
        let folder = self.project.folder.join(path);
        let Ok(project) = Project::read(&folder, end, cancel) else {
            return Ok(None);
        };
        if project.root != folder {
            return Ok(None);
        }
        project.check_storage(&self.repo)?;
        let nested = Self {
            project,
            repo: self.nested_rules(path).repo,
            merge: PathBuf::new(),
        };
        fs::create_dir_all(nested.repo.parent().ok_or(FUSION_FAILED)?)
            .map_err(|_| FUSION_FAILED)?;
        nested.init(end, cancel)?;
        nested.recopy_index(end, cancel)?;
        drop(nested.freeze_ignores(end, cancel)?);
        Ok(Some(nested.tracked(end, cancel)?.into_keys().collect()))
    }

    pub(crate) fn submodule(
        &self,
        folder: &Path,
        expected: &[u8],
        initial: bool,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        let commit = head(folder, end, cancel)?.ok_or(CHANGED_SUBMODULE)?;
        if initial {
            if commit.as_bytes() != expected {
                return Err(CHANGED_SUBMODULE.into());
            }
            let project = Project::read(folder, end, cancel)?;
            if project.root != folder {
                return Err(CHANGED_SUBMODULE.into());
            }
            let scratch = Scratch::new(&self.repo.join("submodule"))?;
            let snapshot = Snapshot::new(&project, &scratch.0, end, cancel)?;
            let mut alternates = File::create(scratch.0.join("objects/info/alternates"))
                .map_err(|_| FUSION_FAILED)?;
            write_alternate(&mut alternates, &project.objects).map_err(|_| FUSION_FAILED)?;
            let mut diff = snapshot.git()?;
            diff.args([
                "diff-index",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=all",
                &commit,
                "--",
            ]);
            if git_output(diff, end, cancel).is_none_or(|(ok, _)| !ok) {
                return Err(CHANGED_SUBMODULE.into());
            }
        }
        Ok(commit)
    }

    fn git(&self) -> Result<Command, String> {
        let mut git = isolated(&self.project.folder)?;
        git.env("GIT_DIR", &self.repo)
            .env("GIT_WORK_TREE", &self.project.folder);
        Ok(git)
    }

    pub(crate) fn detached(&self) -> Result<Command, String> {
        let mut git = self.git()?;
        git.current_dir(&self.repo).env("GIT_WORK_TREE", &self.repo);
        Ok(git)
    }

    pub(crate) fn run(
        &self,
        args: &[&str],
        input: &[u8],
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        let mut git = self.git()?;
        git.args(args);
        self.with_input(git, input, end, cancel)
    }

    pub(crate) fn import_files<'a>(
        &self,
        state: &Path,
        hashes: impl Iterator<Item = &'a str>,
        commands: &[u8],
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Vec<String>, String> {
        // Git packs the files and their tree using NUVO's private raw copies.
        let raw = open(
            state.join("raw"),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|_| FUSION_FAILED)?;
        let mut stream = BufWriter::new(self.input()?);
        let mut piece = [0; 64 * 1024];
        for (at, hash) in hashes.enumerate() {
            let file = File::from(
                openat(
                    &raw,
                    hash,
                    OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(|_| FUSION_FAILED)?,
            );
            let size = file.metadata().map_err(|_| FUSION_FAILED)?.len();
            let mut file = file.take(size);
            writeln!(stream, "blob\nmark :{}\ndata {size}", at + 1).map_err(|_| FUSION_FAILED)?;
            let mut copied = 0;
            loop {
                if cancel.load(Ordering::Relaxed) || Instant::now() >= end {
                    return Err(FUSION_FAILED.into());
                }
                let count = file.read(&mut piece).map_err(|_| FUSION_FAILED)?;
                if count == 0 {
                    break;
                }
                stream
                    .write_all(&piece[..count])
                    .map_err(|_| FUSION_FAILED)?;
                copied += count as u64;
            }
            if copied != size {
                return Err(FUSION_FAILED.into());
            }
            stream.write_all(b"\n").map_err(|_| FUSION_FAILED)?;
        }
        stream
            .write_all(commands)
            .and_then(|()| stream.write_all(b"done\n"))
            .map_err(|_| FUSION_FAILED)?;
        let mut input = stream.into_inner().map_err(|_| FUSION_FAILED)?;
        input.rewind().map_err(|_| FUSION_FAILED)?;
        let marks = self.repo.join("blob-marks");
        let mut export = OsString::from("--export-marks=");
        export.push(&marks);
        let mut git = self.git()?;
        git.args(["fast-import", "--quiet", "--done", "--force"])
            .arg(export)
            .stdin(input);
        output(git, end, cancel).map_err(|_| FUSION_FAILED)?;
        fs::read_to_string(marks)
            .map_err(|_| FUSION_FAILED)?
            .lines()
            .enumerate()
            .map(|(at, line)| {
                let (mark, id) = line.split_once(' ').ok_or(FUSION_FAILED)?;
                if mark.strip_prefix(':').and_then(|n| n.parse().ok()) != Some(at + 1) {
                    return Err(FUSION_FAILED.into());
                }
                Self::object(id.as_bytes()).map(str::to_owned)
            })
            .collect()
    }

    fn input(&self) -> Result<File, String> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(self.repo.join("input"))
            .map_err(|_| FUSION_FAILED.into())
    }

    fn with_input(
        &self,
        mut git: Command,
        input: &[u8],
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, String> {
        if !input.is_empty() {
            let mut file = self.input()?;
            file.write_all(input)
                .and_then(|()| file.rewind())
                .map_err(|_| FUSION_FAILED)?;
            git.stdin(file);
        }
        output(git, end, cancel).map_err(|_| FUSION_FAILED.into())
    }

    pub(crate) fn object(bytes: &[u8]) -> Result<&str, String> {
        std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|name| object_name(name))
            .ok_or_else(|| FUSION_FAILED.into())
    }
}

pub(crate) struct IgnoreRules {
    folder: PathBuf,
    repo: PathBuf,
    prefix: PathBuf,
}

impl IgnoreRules {
    pub(crate) fn at_root(&self) -> bool {
        self.prefix.as_os_str().is_empty()
    }

    pub(crate) fn directory(&self, path: &Path) -> PathBuf {
        self.repo.join("ignores").join(&self.prefix).join(path)
    }

    pub(crate) fn exists(&self) -> bool {
        self.repo.join("ignores").is_dir()
    }

    pub(crate) fn checker(&self) -> Result<IgnoreCheck, String> {
        let work = self.repo.join("ignores");
        unhide_rules(&work).map_err(|_| FUSION_FAILED)?;
        let mut command = isolated(&self.folder)?;
        let mut config = OsString::from("core.excludesFile=");
        config.push(self.repo.join("global-ignore"));
        command
            .current_dir(&work)
            .env("GIT_DIR", &self.repo)
            .env("GIT_WORK_TREE", &work)
            .env("GIT_INDEX_FILE", self.repo.join("no-index"))
            .args([OsStr::new("-c"), &config])
            .args(["check-ignore", "--no-index", "-z", "-v", "-n", "--stdin"])
            .stdin(Stdio::piped());
        IgnoreCheck::new(command, work, self.prefix.clone()).map_err(|_| FUSION_FAILED.into())
    }
}

fn copy_excludes(source: &Path, destination: &Path, flags: OFlags) -> Result<(), String> {
    let mut input = match open(
        source,
        flags | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(()),
        Err(_) => return Err(FUSION_FAILED.into()),
    };
    if input.metadata().map_err(|_| FUSION_FAILED)?.is_file() {
        fs::create_dir_all(destination.parent().ok_or(FUSION_FAILED)?)
            .map_err(|_| FUSION_FAILED)?;
        let mut output = File::create(destination).map_err(|_| FUSION_FAILED)?;
        io::copy(&mut input, &mut output).map_err(|_| FUSION_FAILED)?;
    }
    Ok(())
}

fn unhide_rules(work: &Path) -> io::Result<()> {
    let hidden = work.with_extension("hidden");
    if hidden.exists() {
        let name = work.with_extension("hidden-path");
        let dest = PathBuf::from(OsString::from_vec(fs::read(&name)?));
        if dest.as_os_str().is_empty()
            || !dest
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        fs::rename(hidden, work.join(dest))?;
        fs::remove_file(name)?;
    }
    Ok(())
}

/// Git applies the rules saved at the start to new names as NUVO finds them.
pub(crate) struct IgnoreCheck {
    _child: Ending,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    work: PathBuf,
    prefix: PathBuf,
}

impl IgnoreCheck {
    fn new(mut command: Command, work: PathBuf, prefix: PathBuf) -> io::Result<Self> {
        let mut child = Ending(command.spawn_locked()?);
        let input = child.0.stdin.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let output = child.0.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        nonblocking(&input)?;
        nonblocking(&output)?;
        Ok(Self {
            _child: child,
            input,
            output: BufReader::new(output),
            work,
            prefix,
        })
    }

    pub(crate) fn ignored(
        &mut self,
        path: &Path,
        directory: bool,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<bool, String> {
        let path = self.prefix.join(path);
        if path.as_os_str().is_empty() {
            return Ok(false);
        }
        let mut request = b"./".to_vec(); // Git treats an initial ':' as pathspec syntax.
        request.extend_from_slice(path.as_os_str().as_bytes());
        if directory && !request.ends_with(b"/") {
            request.push(b'/');
        }
        request.push(0);

        // For a file, Git would otherwise take the type from a directory holding saved rules.
        let rule_dir = self.work.join(&path);
        let hidden = self.work.with_extension("hidden");
        let moved = !directory && rule_dir.is_dir();
        if moved {
            fs::write(
                self.work.with_extension("hidden-path"),
                path.as_os_str().as_bytes(),
            )
            .map_err(|_| FUSION_FAILED)?;
            fs::rename(&rule_dir, &hidden).map_err(|_| FUSION_FAILED)?;
        }
        let result = self.query(&request, end, cancel);
        if moved {
            unhide_rules(&self.work).map_err(|_| FUSION_FAILED)?;
        }
        result.map_err(|_| FUSION_FAILED.into())
    }

    fn query(&mut self, request: &[u8], end: Instant, cancel: &AtomicBool) -> io::Result<bool> {
        let wait = |mut fd: PollFd<'_>| -> io::Result<()> {
            while !cancel.load(Ordering::Relaxed) && Instant::now() < end {
                match poll(
                    std::slice::from_mut(&mut fd),
                    Some(&Timespec {
                        tv_sec: 0,
                        tv_nsec: 10_000_000,
                    }),
                ) {
                    Ok(0) | Err(rustix::io::Errno::INTR) => {}
                    Ok(_) => return Ok(()),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(io::ErrorKind::TimedOut.into())
        };
        let mut unsent = request;
        while !unsent.is_empty() {
            wait(PollFd::new(&self.input, PollFlags::OUT))?;
            match self.input.write(unsent) {
                Ok(0) => return Err(io::ErrorKind::BrokenPipe.into()),
                Ok(size) => unsent = &unsent[size..],
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        let mut field = Vec::new();
        let mut ignored = false;
        for index in 0..4 {
            field.clear();
            loop {
                if self.output.buffer().is_empty() {
                    wait(PollFd::new(self.output.get_ref(), PollFlags::IN))?;
                }
                match self.output.read_until(0, &mut field) {
                    Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Ok(_) if field.ends_with(&[0]) => break,
                    Ok(_) => return Err(io::ErrorKind::UnexpectedEof.into()),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => return Err(error),
                }
            }
            if index == 2 {
                ignored = !matches!(field.first(), None | Some(0 | b'!'));
            }
        }
        if field != request {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(ignored)
    }
}

pub(crate) const KEEP_FILES: usize = 100_000;

fn kept_records(git: Command, end: Instant, cancel: &AtomicBool) -> Result<Vec<Vec<u8>>, String> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let ok = crate::shell::read_git(git, end, cancel, |bytes| {
        for piece in bytes.split_inclusive(|byte| *byte == 0) {
            if let Some(name) = piece.strip_suffix(&[0]) {
                record.extend(name);
                records.push(std::mem::take(&mut record));
                if records.len() > KEEP_FILES {
                    return false;
                }
            } else {
                record.extend(piece);
            }
        }
        true
    });
    if records.len() > KEEP_FILES {
        Err("NUVO can keep copies of at most 100,000 project files.".into())
    } else if ok == Some(true) && record.is_empty() {
        Ok(records)
    } else {
        Err(FUSION_FAILED.into())
    }
}

fn copy_index(from: &Path, to: &Path) -> std::io::Result<bool> {
    let mut index = match File::open(from) {
        Ok(index) => index,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let modified = index.metadata()?.modified()?;
    let mut copy = File::create(to)?;
    std::io::copy(&mut index, &mut copy)?;
    // Preserve Git's check for edits made in the same clock tick as the index.
    copy.set_times(fs::FileTimes::new().set_modified(modified))?;
    Ok(true)
}

fn write_alternate(out: &mut File, path: &Path) -> std::io::Result<()> {
    out.write_all(b"\"")?;
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'\n' => out.write_all(b"\\n")?,
            b'"' | b'\\' => out.write_all(&[b'\\', *byte])?,
            _ => out.write_all(&[*byte])?,
        }
    }
    out.write_all(b"\"\n")
}

fn git(project: &Path) -> Result<Command, String> {
    review_git(project).ok_or_else(|| "Install Git to review changes in this folder.".into())
}

fn isolated(project: &Path) -> Result<Command, String> {
    let mut git = git(project)?;
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1");
    Ok(git)
}

fn output(git: Command, end: Instant, cancel: &AtomicBool) -> Result<Vec<u8>, String> {
    git_output(git, end, cancel)
        .filter(|(ok, _)| *ok)
        .map(|(_, bytes)| bytes)
        .ok_or_else(|| SNAPSHOT_FAILED.into())
}

#[cfg(test)]
mod tests {
    use super::super::{
        starting_commit,
        tests::{commit, comparison, diff, project, project_git},
    };
    use super::*;
    use crate::{
        shell::{GIT_LIMIT, read_git},
        store::Store,
    };
    use std::{
        collections::BTreeMap,
        time::{Duration, SystemTime},
    };

    #[test]
    fn a_review_leaves_nothing_behind() {
        fn contents(folder: &Path, files: &mut BTreeMap<PathBuf, Option<(Vec<u8>, SystemTime)>>) {
            files.insert(folder.to_owned(), None);
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    contents(&path, files);
                } else {
                    files.insert(
                        path.clone(),
                        Some((
                            fs::read(path).unwrap(),
                            entry.metadata().unwrap().modified().unwrap(),
                        )),
                    );
                }
            }
        }

        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "Committed file\n").unwrap();
        commit(path, "Start");
        fs::copy(path.join("tracked"), path.join("duplicate")).unwrap();
        fs::write(path.join(".gitattributes"), "* filter=probe diff=probe\n").unwrap();
        for key in [
            "core.fsmonitor",
            "diff.external",
            "diff.probe.textconv",
            "filter.probe.clean",
        ] {
            project_git(path, &["config", key, "touch ran"]);
        }
        let stop = AtomicBool::new(false);
        let store = Store::open(home.path(), "chat").unwrap();
        let check_chat_files = || {
            let mut files = fs::read_dir(home.path().join("chats"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>();
            files.sort();
            assert_eq!(files, ["chat.review-objects", "chat.review.json"]);
        };
        let mut before = BTreeMap::new();
        contents(&path.join(".git"), &mut before);
        starting_commit(&store, path, true).unwrap();
        check_chat_files();
        let check = || {
            let mut after = BTreeMap::new();
            contents(&path.join(".git"), &mut after);
            assert_eq!(before, after);
            check_chat_files();
            assert!(!path.join("ran").exists());
        };
        let compare = || comparison(&store, path, &stop);
        assert!(diff(compare()).contains("+++ b/duplicate"));
        check();

        let changes = compare();
        let bad_index = changes._scratch.0.join("config");
        let end = || Instant::now() + GIT_LIMIT;
        assert_eq!(
            changes.read(|mut git, _| {
                git.env("GIT_INDEX_FILE", bad_index);
                read_git(git, end(), &stop, |_| true)
            }),
            Some(false)
        );
        check();

        assert_eq!(
            compare().read(|git, _| read_git(git, end(), &stop, |_| {
                stop.store(true, Ordering::Relaxed);
                true
            })),
            None
        );
        assert!(stop.load(Ordering::Relaxed));
        check();
    }

    #[test]
    fn a_review_works_in_a_linked_worktree() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        let linked = home.path().join("linked");
        fs::write(path.join("tracked"), "Committed in the project.\n").unwrap();
        commit(path, "Start");
        project_git(
            path,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                linked.to_str().unwrap(),
            ],
        );
        fs::write(linked.join("tracked"), "Staged in the linked worktree.\n").unwrap();
        project_git(&linked, &["add", "tracked"]);
        fs::write(linked.join("tracked"), "Changed in the linked worktree.\n").unwrap();
        let store = Store::open(home.path(), "linked").unwrap();
        let patch = diff(comparison(&store, &linked, &AtomicBool::new(false)));
        assert!(patch.contains("-Committed in the project.\n+Changed in the linked worktree."));
    }

    #[test]
    fn a_review_does_not_touch_the_projects_split_index() {
        let (project, home) = (project(), tempfile::tempdir().unwrap());
        let path = project.path();
        fs::write(path.join("tracked"), "Staged in the project.\n").unwrap();
        project_git(path, &["add", "tracked"]);
        project_git(path, &["update-index", "--split-index"]);
        let shared = project_git(path, &["rev-parse", "--shared-index-path"]);
        let shared = path.join(OsStr::from_bytes(shared.strip_suffix(b"\n").unwrap()));
        let stamp = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        File::options()
            .write(true)
            .open(&shared)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(stamp))
            .unwrap();
        let store = Store::open(home.path(), "split").unwrap();
        let patch = diff(comparison(&store, path, &AtomicBool::new(false)));
        assert!(patch.contains("+Staged in the project."));
        assert_eq!(shared.metadata().unwrap().modified().unwrap(), stamp);
    }
}
