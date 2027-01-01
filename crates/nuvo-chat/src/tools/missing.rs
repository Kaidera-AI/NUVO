// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Help find a missing file without showing private or ignored names.

use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use nuvo_answers::similar_name;
use rustix::fs::FileType;
use rustix::process::{Pid, Signal, kill_process_group};

use crate::{
    lanes::private_path,
    process::SpawnLocked,
    sandbox::{Sandbox, directory_entries},
    shell,
};

const MAX_NAMES: usize = 2_000;
const MAX_DEPTH: usize = 2;
const IGNORE_LIMIT: Duration = Duration::from_secs(2);

pub(super) fn is_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

pub(super) fn answer(
    project: &Path,
    path: &Path,
    requested: &str,
    sandbox: Option<&Sandbox>,
    cancel: &AtomicBool,
) -> String {
    let mut answer = format!("No file {requested} here.");
    let end = Instant::now() + IGNORE_LIMIT;
    let stopped = || cancel.load(Ordering::Relaxed) || Instant::now() >= end;
    let Some((similar, entries)) = nearby(project, path, sandbox, &stopped, end, cancel) else {
        return answer;
    };
    if !similar.is_empty() {
        answer.push_str(&format!(" There is {}.", similar.join(", ")));
    } else if !entries.is_empty() {
        answer.push_str(&format!(" Here: {}.", entries.join(", ")));
    }
    answer
}

fn nearby(
    project: &Path,
    path: &Path,
    sandbox: Option<&Sandbox>,
    stopped: &impl Fn() -> bool,
    end: Instant,
    cancel: &AtomicBool,
) -> Option<(Vec<String>, Vec<String>)> {
    let root = sandbox
        .map_or(project, Sandbox::host_folder)
        .canonicalize()
        .ok()?;
    let relative = path.strip_prefix(project).ok()?;
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
        || private_path(relative)
        || relative
            .components()
            .any(|part| part.as_os_str().to_string_lossy().starts_with('.'))
    {
        return None;
    }
    let name = relative.file_name()?.to_str()?;
    let wanted = root.join(relative.parent()?);
    let mut nearest = root.clone();
    for part in relative.parent()?.components() {
        let candidate = nearest.join(part.as_os_str());
        match fs::symlink_metadata(&candidate) {
            Ok(info) if info.is_dir() => nearest = candidate,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            _ => return None,
        }
    }
    let start = nearest
        .parent()
        .filter(|dir| dir.starts_with(&root))
        .unwrap_or(&nearest);
    let ancestor = root.ancestors().find(|dir| {
        (sandbox.is_none_or(|box_| !box_.is_copy()) || *dir == root)
            && dir.join(".git").symlink_metadata().is_ok()
    });
    let git_root = if let Some(ancestor) = ancestor {
        let metadata = fs::symlink_metadata(ancestor.join(".git")).ok()?;
        if sandbox.is_some() && (ancestor != root || !metadata.is_dir()) {
            // The enclosing repository may be outside the box.
            return None;
        }
        if !metadata.is_dir() && !metadata.is_file() {
            return None;
        }
        let found = if sandbox.is_some() {
            root.clone()
        } else {
            crate::review::project_root(ancestor, end, cancel).ok()?
        };
        if found != ancestor {
            return None;
        }
        Some(found)
    } else {
        None
    };
    let has_git = git_root.is_some();
    let mut queue = VecDeque::from([(start.to_path_buf(), 0)]);
    let mut seen = 0;
    let mut matches = Vec::new();
    let mut entries = Vec::new();
    while let Some((dir, depth)) = queue.pop_front() {
        if stopped() {
            return None;
        }
        if seen >= MAX_NAMES || !safe_folder(&root, &dir, has_git) {
            continue;
        }
        let mut found = Vec::new();
        let Ok((_fd, read)) = directory_entries(&dir) else {
            continue;
        };
        for entry in read {
            if stopped() {
                return None;
            }
            if seen >= MAX_NAMES {
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            seen += 1;
            let file_name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
            let Some(label) = file_name.to_str() else {
                continue;
            };
            let candidate = dir.join(file_name);
            if label.starts_with('.') || private_path(&candidate) {
                continue;
            }
            let kind = entry.file_type();
            if matches!(kind, FileType::RegularFile | FileType::Directory) {
                found.push((candidate, kind == FileType::Directory));
            }
        }
        found.sort_by(|a, b| a.0.cmp(&b.0));
        let ignored = ignored(
            git_root.as_deref().unwrap_or(&root),
            &found,
            has_git,
            sandbox,
            stopped,
        )?;
        for (candidate, is_dir) in found {
            if stopped() {
                return None;
            }
            if ignored.contains(&candidate) {
                continue;
            }
            let label = candidate.file_name()?.to_str()?;
            if dir == nearest && entries.len() < 10 {
                entries.push(label.to_owned());
            }
            if is_dir {
                if depth < MAX_DEPTH {
                    queue.push_back((candidate, depth + 1));
                }
                continue;
            }
            let rank = similar_name(name, label, dir == wanted);
            if let Some(rank) = rank {
                matches.push((
                    rank,
                    candidate
                        .strip_prefix(&root)
                        .ok()?
                        .to_string_lossy()
                        .into_owned(),
                ));
            }
        }
    }
    matches.sort();
    Some((
        matches.into_iter().take(3).map(|(_, name)| name).collect(),
        entries,
    ))
}

fn safe_folder(root: &Path, dir: &Path, has_git: bool) -> bool {
    if dir.canonicalize().ok().as_deref() != Some(dir)
        || dir != root && dir.join(".git").symlink_metadata().is_ok()
    {
        return false;
    }
    for ancestor in dir.ancestors().take_while(|part| part.starts_with(root)) {
        if ancestor.join(".ignore").symlink_metadata().is_ok()
            || ancestor.join(".rgignore").symlink_metadata().is_ok()
            || !has_git && ancestor.join(".gitignore").symlink_metadata().is_ok()
        {
            return false;
        }
    }
    true
}

fn ignored(
    root: &Path,
    entries: &[(PathBuf, bool)],
    has_git: bool,
    sandbox: Option<&Sandbox>,
    stopped: &impl Fn() -> bool,
) -> Option<HashSet<PathBuf>> {
    if !has_git || entries.is_empty() {
        return Some(HashSet::new());
    }
    let private = sandbox.map(Sandbox::beside).transpose().ok()?;
    let worktree = sandbox.map_or(root, |sandbox| sandbox.folder.as_path());
    let mut command = if let Some(sandbox) = &private {
        let mut command = sandbox.command(&sandbox.launcher().ok()?).ok()?;
        command.args(["-c", "exec git \"$@\"", "git"]);
        command
    } else {
        shell::review_git(root)?
    };
    command
        .current_dir(root)
        .process_group(0)
        .arg("--git-dir")
        .arg(worktree.join(".git"))
        .arg("--work-tree")
        .arg(worktree)
        .args(["-c", "core.fsmonitor=false"])
        .args(["check-ignore", "--no-index", "-z", "--stdin"]);
    let mut names = Vec::new();
    for (path, _) in entries {
        if stopped() {
            return None;
        }
        names.extend_from_slice(path.strip_prefix(root).ok()?.as_os_str().as_bytes());
        names.push(0);
    }
    if stopped() {
        return None;
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_locked()
        .ok()?;
    let output = (|| {
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take()?;
        shell::nonblocking(stdin.as_ref()?).ok()?;
        shell::nonblocking(&stdout).ok()?;
        let mut sent = 0;
        let mut output = Vec::new();
        let mut buf = [0; 8192];
        let mut open = true;
        while !stopped() {
            if let Some(input) = &mut stdin {
                match input.write(&names[sent..]) {
                    Ok(n) => sent += n,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
                if sent == names.len() {
                    stdin = None;
                }
            }
            if open {
                match stdout.read(&mut buf) {
                    Ok(0) => open = false,
                    Ok(n) => output.extend_from_slice(&buf[..n]),
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            || error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => return None,
                }
            }
            if !open && let Some(status) = child.try_wait().ok()? {
                return Some((status, output, sent));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        None
    })();
    if output.is_none() {
        let _ = kill_process_group(Pid::from_child(&child), Signal::KILL);
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    let (status, output, sent) = output?;
    if sent != names.len() || !matches!(status.code(), Some(0 | 1)) {
        return None;
    }
    Some(
        output
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| root.join(std::ffi::OsStr::from_bytes(name)))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::Cell,
        process::Command,
        sync::{Arc, mpsc},
        time::Duration,
    };

    #[test]
    fn enclosing_gitignore_hides_names_in_a_project_subfolder() {
        for separate in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().join("repo");
            fs::create_dir(&repo).unwrap();
            let mut git = Command::new("git");
            git.args(["init", "--quiet", "--template="])
                .current_dir(&repo);
            if separate {
                git.arg("--separate-git-dir")
                    .arg(dir.path().join("git-data"));
            }
            assert!(git.status().unwrap().success());
            fs::write(repo.join(".gitignore"), "app/hidden.txt\n").unwrap();
            let app = repo.join("app");
            fs::create_dir(&app).unwrap();
            fs::write(app.join("hidden.txt"), "").unwrap();
            fs::write(app.join("visible.txt"), "").unwrap();
            let said = answer(
                &app,
                &app.join("hidde.txt"),
                "hidde.txt",
                None,
                &AtomicBool::new(false),
            );
            assert!(!said.contains("hidden.txt"), "{said}");
            assert!(said.contains("visible.txt"), "{said}");
        }
    }

    #[test]
    fn stopping_during_a_missing_search_inside_one_folder_returns_no_names() {
        let dir = tempfile::tempdir().unwrap();
        for number in 0..128 {
            fs::write(dir.path().join(format!("entry-{number}")), "").unwrap();
        }
        let checks = Cell::new(0);
        let stopped = || {
            checks.set(checks.get() + 1);
            checks.get() > 8
        };
        assert!(
            nearby(
                dir.path(),
                &dir.path().join("missing"),
                None,
                &stopped,
                Instant::now() + IGNORE_LIMIT,
                &AtomicBool::new(false)
            )
            .is_none()
        );
    }

    #[test]
    fn a_missing_file_in_fusions_copy_suggests_only_names_in_the_copy() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let copy = temp.path().join("copy");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&copy).unwrap();
        fs::write(original.join("one.txt"), "in the original").unwrap();
        fs::write(copy.join("ones.txt"), "in the copy").unwrap();
        let sandbox = Sandbox::for_copy_with(&original, &copy, &|| false, &|_| None).unwrap();
        let wanted = sandbox.folder.join("one.txt");
        let said = answer(
            &sandbox.folder,
            &wanted,
            "one.txt",
            Some(&sandbox),
            &AtomicBool::new(false),
        );
        assert_eq!(said, "No file one.txt here. There is ones.txt.");
    }

    fn fifo_project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join("visible"), "").unwrap();
        let fifo = dir.path().join(".git/info/exclude");
        fs::remove_file(&fifo).unwrap();
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        (dir, fifo)
    }

    #[test]
    fn a_stuck_ignore_check_does_not_hold_the_answer() {
        let (dir, fifo) = fifo_project();
        let project = dir.path().to_owned();
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let text = answer(
                &project,
                &project.join("missing"),
                "missing",
                None,
                &AtomicBool::new(false),
            );
            send.send(text).unwrap();
        });
        let result = receive.recv_timeout(Duration::from_secs(3));
        if result.is_err() {
            drop(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&fifo)
                    .unwrap(),
            );
        }
        worker.join().unwrap();
        assert_eq!(result.unwrap(), "No file missing here.");
    }

    #[test]
    fn stopping_a_stuck_ignore_check_returns_without_suggestions() {
        let (dir, fifo) = fifo_project();
        let project = dir.path().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&cancel);
        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            send.send(answer(
                &project,
                &project.join("missing"),
                "missing",
                None,
                &stop,
            ))
            .unwrap();
        });
        std::thread::sleep(Duration::from_millis(200));
        cancel.store(true, Ordering::Relaxed);
        let result = receive.recv_timeout(Duration::from_secs(1));
        if result.is_err() {
            drop(
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&fifo)
                    .unwrap(),
            );
        }
        worker.join().unwrap();
        assert_eq!(result.unwrap(), "No file missing here.");
    }

    #[test]
    fn many_ignored_names_do_not_fill_the_pipes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join(".gitignore"), "*\n").unwrap();
        let entries: Vec<_> = (0..1500)
            .map(|n| (dir.path().join(format!("{n:04}{}", "a".repeat(150))), false))
            .collect();
        let end = Instant::now() + IGNORE_LIMIT;
        let ignored = ignored(dir.path(), &entries, true, None, &|| Instant::now() >= end).unwrap();
        assert_eq!(ignored.len(), entries.len());
    }
}
