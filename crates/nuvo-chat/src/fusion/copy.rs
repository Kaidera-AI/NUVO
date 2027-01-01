// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A copy of the project that is thrown away, for the tests of the second model.

use std::{
    ffi::OsStr,
    fs::{self, File, FileTimes, Metadata, OpenOptions, Permissions},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
        },
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use rustix::{
    fs::{
        AtFlags, Dir, FileType, FlockOperation, Mode, OFlags, flock, mkdirat, openat, readlinkat,
        statat, unlinkat,
    },
    io::Errno,
};

use crate::{
    files,
    model::unique,
    sandbox::{OrderSecrets, Sandbox},
    shell::Shell,
};

const TIME: Duration = Duration::from_secs(60);
const BYTES: u64 = 512 * 1024 * 1024;
const FILES: usize = 20_000;
const PREFIX: &str = "fusion-copy-";
const PROJECT: &str = "project";
const DIR: OFlags = OFlags::DIRECTORY
    .union(OFlags::RDONLY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The copy is gone with this value.
pub(crate) struct Copy {
    /// Works in the copy, in the closed box, under the path of the project.
    pub shell: Option<Shell>,
    // The folder of the copy. It is removed together with this value.
    #[cfg_attr(not(test), expect(dead_code))]
    tree: Tree,
}

impl Copy {
    /// None where a copy or the closed box is not possible, or the copy would take too long.
    pub(crate) fn make(
        folder: &Path,
        storage: &Path,
        secrets: Option<&OrderSecrets>,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        Self::start(folder, storage, secrets, end, cancel).ok()
    }

    /// Where the commands see the copy, when that is not the path of the project.
    pub(crate) fn elsewhere(&self) -> Option<&Path> {
        self.shell.as_ref()?.sandbox()?.elsewhere()
    }

    fn start(
        folder: &Path,
        storage: &Path,
        secrets: Option<&OrderSecrets>,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let end = end.min(Instant::now() + TIME);
        let stop = || cancel.load(Ordering::Relaxed) || Instant::now() >= end;
        let read = |error: io::Error| error.to_string();
        check(&stop).map_err(read)?;
        let original = folder.canonicalize().map_err(read)?;
        let tree = stage(&original, storage, secrets, &stop, clone_file).map_err(read)?;
        let sandbox = Sandbox::for_copy(&original, &tree.project(), &stop)?;
        check(&stop).map_err(read)?;
        let shell = Some(Shell::order(sandbox, end, cancel)?);
        let copy = Self { shell, tree };
        check(&stop).map_err(read)?;
        Ok(copy)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        if let Some(mut shell) = self.shell.take() {
            shell.end();
        }
    }
}

fn check(stop: &dyn Fn() -> bool) -> io::Result<()> {
    if stop() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

type CloneFile = fn(&File, &Path) -> io::Result<Option<File>>;

fn stage(
    original: &Path,
    storage: &Path,
    secrets: Option<&OrderSecrets>,
    stop: &dyn Fn() -> bool,
    clone: CloneFile,
) -> io::Result<Tree> {
    check(stop)?;
    let storage = storage.canonicalize()?;
    // The copy must never write to the project, even when that is where NUVO stores its chats.
    if storage.starts_with(original) || Sandbox::copy_hides(original) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let tree = Tree::new(&storage, original, stop)?;
    let project = tree.project();
    let source = File::from(openat(files::folder(original)?, ".", DIR, Mode::empty())?);
    let mut work = Work {
        bytes: BYTES,
        files: FILES,
        secrets,
        stop,
        clone,
    };
    work.directory(&source, original, &project)?;
    check(stop)?;
    Ok(tree)
}

struct Tree {
    storage: File,
    path: PathBuf,
    held: File,
}

impl Tree {
    fn new(storage: &Path, original: &Path, stop: &dyn Fn() -> bool) -> io::Result<Self> {
        if let Ok(relative) = original.strip_prefix(storage)
            && relative.iter().next().is_some_and(copy_name)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let directory = File::from(openat(files::folder(storage)?, ".", DIR, Mode::empty())?);
        // Another NUVO cannot reap a new directory between its creation and its own lock.
        loop {
            check(stop)?;
            match flock(&directory, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => break,
                Err(Errno::WOULDBLOCK | Errno::INTR) => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        }
        let name = format!("{PREFIX}{}", unique());
        mkdirat(&directory, name.as_str(), Mode::RWXU)?;
        let held = openat(&directory, name.as_str(), DIR, Mode::empty()).and_then(|held| {
            rustix::fs::fchmod(&held, Mode::RWXU)?;
            flock(&held, FlockOperation::NonBlockingLockExclusive)?;
            Ok(File::from(held))
        });
        let held = held.inspect_err(|_| {
            let _ = unlinkat(&directory, name.as_str(), AtFlags::REMOVEDIR);
        })?;
        let tree = Self {
            storage: directory,
            path: storage.join(name),
            held,
        };
        flock(&tree.storage, FlockOperation::Unlock)?;
        Ok(tree)
    }

    fn project(&self) -> PathBuf {
        self.path.join(PROJECT)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        if let Some(name) = self.path.file_name() {
            let _ = remove_tree(&self.storage, name, &self.held);
        }
    }
}

fn copy_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix(PREFIX))
        .and_then(|name| name.split_once('-'))
        .is_some_and(|(time, tag)| {
            !time.is_empty()
                && time.bytes().all(|c| c.is_ascii_hexdigit())
                && tag.len() == 16
                && tag.bytes().all(|c| c.is_ascii_hexdigit())
        })
}

pub(crate) fn clean_leftovers(storage: &Path) {
    let _ = sweep(storage, |directory, name, old| {
        _ = remove_tree(directory, name, old)
    });
}

fn sweep(storage: &Path, mut remove: impl FnMut(&OwnedFd, &OsStr, &OwnedFd)) -> io::Result<()> {
    let storage = storage.canonicalize()?;
    let cwd = std::env::current_dir()?.canonicalize()?;
    let directory = openat(files::folder(&storage)?, ".", DIR, Mode::empty())?;
    let owner = rustix::process::geteuid().as_raw();
    for entry in Dir::read_from(&directory)?.flatten() {
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if !copy_name(name) || cwd.starts_with(storage.join(name)) {
            continue;
        }
        flock(&directory, FlockOperation::LockExclusive)?;
        let old = openat(&directory, name, DIR, Mode::empty())
            .ok()
            .filter(|old| {
                rustix::fs::fstat(old)
                    .is_ok_and(|info| info.st_mode & 0o777 == 0o700 && info.st_uid == owner)
                    && flock(old, FlockOperation::NonBlockingLockExclusive).is_ok()
            });
        flock(&directory, FlockOperation::Unlock)?;
        if let Some(old) = old {
            remove(&directory, name, &old);
        }
    }
    Ok(())
}

/// Also one with folders that are only for reading, as Go's module cache leaves them. What somebody
/// mounted in it is not NUVO's: that ends the removal, and nothing in it is touched.
pub(crate) fn remove_tree(
    parent: &impl AsFd,
    name: &OsStr,
    directory: &impl AsFd,
) -> io::Result<()> {
    if mount(parent)? != mount(directory)? {
        return Err(Errno::XDEV.into());
    }
    for entry in Dir::read_from(directory)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if matches!(name.as_bytes(), b"." | b"..") {
            continue;
        }
        let info = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(info.st_mode) == FileType::Directory {
            // Go's module cache and tests can leave directories that cannot be emptied as they are.
            if !Mode::from_raw_mode(info.st_mode).contains(Mode::RWXU) {
                make_removable(directory, name)?;
            }
            let child = openat(directory, name, DIR, Mode::empty())?;
            remove_tree(directory, name, &child)?;
        } else {
            unlinkat(directory, name, AtFlags::empty())?;
        }
    }
    Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
}

/// The mount that an open folder lies on. The number of the disk is not enough: a folder of the
/// same disk can be mounted at a second place.
#[cfg(target_os = "linux")]
fn mount(folder: &impl AsFd) -> io::Result<u64> {
    use rustix::fs::{StatxFlags, statx};
    let info = statx(folder, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)?;
    if info.stx_mask & StatxFlags::MNT_ID.bits() == 0 {
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(info.stx_mnt_id)
}

/// A Mac mounts no folder of the same disk at a second place.
#[cfg(target_os = "macos")]
fn mount(folder: &impl AsFd) -> io::Result<rustix::fs::Dev> {
    Ok(rustix::fs::fstat(folder)?.st_dev)
}

/// For every folder that NUVO removes whole. The one of the standard library also empties what
/// somebody mounted in it.
pub(crate) fn remove_folder(path: &Path) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let parent = files::folder(&parent.canonicalize()?)?;
    let folder = openat(&parent, name, DIR, Mode::empty())?;
    remove_tree(&parent, name, &folder)
}

#[cfg(target_os = "linux")]
fn make_removable(parent: &impl AsFd, name: &OsStr) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    // chmod on its descriptor path cannot follow a new link at the directory's old name.
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let held = openat(parent, name, flags, Mode::empty())?;
    if mount(parent)? != mount(&held)? {
        return Err(Errno::XDEV.into());
    }
    fs::set_permissions(
        format!("/proc/self/fd/{}", held.as_raw_fd()),
        Permissions::from_mode(0o700),
    )
}

#[cfg(target_os = "macos")]
fn make_removable(parent: &impl AsFd, name: &OsStr) -> io::Result<()> {
    if statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_dev != mount(parent)? {
        return Err(Errno::XDEV.into());
    }
    Ok(rustix::fs::chmodat(
        parent,
        name,
        Mode::RWXU,
        AtFlags::SYMLINK_NOFOLLOW,
    )?)
}

struct Work<'a> {
    bytes: u64,
    files: usize,
    /// What an order hides has other names too, and those say nothing of a secret.
    secrets: Option<&'a OrderSecrets>,
    stop: &'a dyn Fn() -> bool,
    clone: CloneFile,
}

impl Work<'_> {
    fn hides(&self, info: &Metadata) -> bool {
        self.secrets
            .is_some_and(|secrets| secrets.protects(info.dev(), info.ino()))
    }

    fn directory(&mut self, source: &File, original: &Path, dest: &Path) -> io::Result<()> {
        check(self.stop)?;
        fs::create_dir(dest)?;
        let directory = File::open(dest)?;
        for entry in Dir::read_from(source)? {
            check(self.stop)?;
            let entry = entry?;
            let name = OsStr::from_bytes(entry.file_name().to_bytes());
            if matches!(name.as_bytes(), b"." | b"..") {
                continue;
            }
            let path = original.join(name);
            // What the person's box hides must stay out of the copy, even for shell commands.
            if Sandbox::copy_hides(&path) {
                continue;
            }
            let target = dest.join(name);
            let kind = if entry.file_type() == FileType::Unknown {
                let info = statat(source, name, AtFlags::SYMLINK_NOFOLLOW)?;
                FileType::from_raw_mode(info.st_mode)
            } else {
                entry.file_type()
            };
            match kind {
                FileType::Directory => {
                    let child = File::from(openat(source, name, DIR, Mode::empty())?);
                    if self.hides(&child.metadata()?) {
                        continue;
                    }
                    self.directory(&child, &path, &target)?;
                }
                FileType::Symlink => {
                    let link = readlinkat(source, name, Vec::new())?;
                    symlink(OsStr::from_bytes(link.as_bytes()), target)?;
                }
                FileType::RegularFile => {
                    let flags =
                        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
                    let input = File::from(openat(source, name, flags, Mode::empty())?);
                    let info = input.metadata()?;
                    if !info.is_file() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    if self.hides(&info) {
                        continue;
                    }
                    let output = match (self.clone)(&input, &target)? {
                        Some(output) => output,
                        None => self.stream(input, &info, &target)?,
                    };
                    metadata(&output, &info)?;
                }
                _ => {}
            }
        }
        metadata(&directory, &source.metadata()?)
    }

    fn stream(&mut self, mut input: File, info: &Metadata, dest: &Path) -> io::Result<File> {
        let too_big = || io::Error::other("The project is too large to copy without file cloning.");
        self.files = self.files.checked_sub(1).ok_or_else(too_big)?;
        if info.len() > self.bytes {
            return Err(too_big());
        }
        let mut output = new_file(dest)?;
        let mut buffer = [0; 64 * 1024];
        loop {
            check(self.stop)?;
            let read = input.read(&mut buffer)?;
            if read == 0 {
                return Ok(output);
            }
            self.bytes = self.bytes.checked_sub(read as u64).ok_or_else(too_big)?;
            output.write_all(&buffer[..read])?;
        }
    }
}

fn metadata(file: &File, info: &Metadata) -> io::Result<()> {
    let times = FileTimes::new()
        .set_modified(info.modified()?)
        .set_accessed(info.accessed()?);
    file.set_times(times)?;
    file.set_permissions(Permissions::from_mode(info.permissions().mode() & 0o777))
}

fn new_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

fn cannot_clone(error: Errno) -> bool {
    error == Errno::NOTSUP
        || matches!(
            error,
            Errno::OPNOTSUPP | Errno::XDEV | Errno::NOTTY | Errno::INVAL | Errno::NOSYS
        )
}

#[cfg(target_os = "linux")]
fn clone_file(input: &File, dest: &Path) -> io::Result<Option<File>> {
    let output = new_file(dest)?;
    match rustix::fs::ioctl_ficlone(&output, input) {
        Ok(()) => Ok(Some(output)),
        Err(error) if cannot_clone(error) => {
            fs::remove_file(dest)?;
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "macos")]
fn clone_file(input: &File, dest: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{CWD, CloneFlags, fclonefileat};
    match fclonefileat(input, CWD, dest, CloneFlags::NOOWNERCOPY) {
        Ok(()) => Ok(Some(File::open(dest)?)),
        Err(error) if cannot_clone(error) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::fs::MetadataExt, process::Command};

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn copy(project: &Path, storage: &Path) -> Copy {
        Copy::start(
            project,
            storage,
            None,
            Instant::now() + TIME,
            &AtomicBool::new(false),
        )
        .unwrap_or_else(|error| {
            assert_eq!(fs::read_dir(storage).unwrap().count(), 0, "{error}");
            panic!("{error}");
        })
    }

    fn run(copy: &mut Copy, command: &str) -> String {
        let done = copy
            .shell
            .as_mut()
            .unwrap()
            .run(command, Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(done.exit, Some(0), "{}", done.text);
        done.text
    }

    fn git(project: &Path, args: &[&str]) {
        let output = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .arg("-C")
            .arg(project)
            .args([
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn answers_from_the_copy_are_read_only_and_go_away_with_it() {
        let project = temp();
        let storage = temp();
        let mut copy = copy(project.path(), storage.path());
        let host = copy.tree.project();
        let shell = copy.shell.as_mut().unwrap();
        let stop = AtomicBool::new(false);
        let limit = Duration::from_secs(5);
        let answer = shell
            .tool("printf 'row %s\\n' {1..20000}", limit, &stop, false, &[])
            .unwrap();
        assert_eq!(answer.exit, Some(0), "{}", answer.text);
        let (_, after) = answer.text.split_once("; all of it is in ").unwrap();
        let (path, _) = after.split_once("]\n").unwrap();
        let path = PathBuf::from(path);
        let sandbox = shell.sandbox().unwrap();
        assert!(!path.starts_with(&host) && !path.starts_with(&sandbox.folder));
        let mut output = String::new();
        sandbox
            .read(&path)
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        assert!(output.contains("row 10000\n"));
        assert!(
            sandbox
                .change(&path, |_| Ok("changed".into()), || {})
                .is_err()
        );
        let read = shell
            .tool(
                &format!(
                    "grep -x 'row 10000' {} && ! touch {}",
                    path.display(),
                    path.display()
                ),
                limit,
                &stop,
                true,
                &[],
            )
            .unwrap();
        assert_eq!(read.exit, Some(0), "{}", read.text);
        assert!(read.text.starts_with("row 10000"));
        drop(copy);
        assert!(!path.exists());
        assert!(!host.exists());
    }

    #[test]
    fn nothing_can_be_written_into_the_persons_home() {
        let temp = temp();
        let top = temp.path().canonicalize().unwrap();
        let home = top.join("home");
        let original = home.join("project");
        let storage = top.join("storage");
        let bin = home.join(".cargo/bin");
        let registry = home.join(".cargo/registry");
        let python = home.join(".pyenv/bin");
        for dir in [
            original.join(".venv/bin"),
            storage.clone(),
            bin.clone(),
            registry.clone(),
            python.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        symlink("/usr/bin/true", bin.join("fixture-tool")).unwrap();
        symlink("/usr/bin/true", python.join("python")).unwrap();
        symlink(python.join("python"), original.join(".venv/bin/python")).unwrap();
        fs::write(registry.join("credentials.toml"), "installed").unwrap();
        fs::write(home.join(".cargo/credentials.toml"), "fixture").unwrap();
        fs::write(home.join("personal"), "fixture").unwrap();
        let tree = stage(&original, &storage, None, &|| false, clone_file).unwrap();
        let sandbox =
            Sandbox::for_copy_with(&original, &tree.project(), &|| false, &|name| match name {
                "HOME" => Some(home.clone().into()),
                "PATH" => Some(
                    std::env::join_paths([bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                        .unwrap(),
                ),
                "CARGO_HOME" => Some(home.join(".cargo").into()),
                "VIRTUAL_ENV" => Some(original.join(".venv").into()),
                "PYENV_ROOT" => Some(home.join("personal").into()),
                "UNRELATED" => Some("fixture".into()),
                _ => None,
            })
            .unwrap();
        let shell = Shell::order(sandbox, Instant::now() + TIME, &AtomicBool::new(false)).unwrap();
        let mut copy = Copy {
            shell: Some(shell),
            tree,
        };
        run(
            &mut copy,
            "fixture-tool && \"$VIRTUAL_ENV/bin/python\" && test -z \"${PYENV_ROOT}${UNRELATED}\" &&
             test \"$GOCACHE\" = \"$TMPDIR/go-build\" && mkdir -p \"$GOCACHE\" && touch \"$GOCACHE/probe\" &&
             test \"$CARGO_HOME\" = \"$HOME/.cargo\" && test -r \"$CARGO_HOME/registry/credentials.toml\" &&
             touch \"$HOME/personal\" && touch \"$CARGO_HOME/new\" && test ! -s \"$HOME/personal\" &&
             test ! -r \"$CARGO_HOME/credentials.toml\" && ! touch \"$CARGO_HOME/registry/new\"",
        );
        drop(copy);
        assert_eq!(
            fs::read_to_string(home.join("personal")).unwrap(),
            "fixture"
        );
        assert!(!home.join(".cargo/new").exists());
        assert!(!registry.join("new").exists());
        assert_eq!(fs::read_dir(storage).unwrap().count(), 0);
    }

    #[test]
    fn the_installed_test_tools_can_start_in_the_copy() {
        let (project, storage) = (temp(), temp());
        let project = project.path().canonicalize().unwrap();
        for dir in ["rust/src", "go", "node", "python"] {
            fs::create_dir_all(project.join(dir)).unwrap();
        }
        for (file, content) in [
            (
                "rust/Cargo.toml",
                "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
            ),
            ("rust/src/lib.rs", "#[test] fn fixture() {}\n"),
            ("go/go.mod", "module example.invalid/fixture\n\ngo 1.18\n"),
            (
                "go/fixture_test.go",
                "package fixture\n\nimport \"testing\"\n\nfunc TestFixture(t *testing.T) {}\n",
            ),
            ("node/package.json", r#"{"scripts":{"test":"true"}}"#),
            ("python/example.txt", ">>> 1 + 1\n2\n"),
        ] {
            fs::write(project.join(file), content).unwrap();
        }
        let mut copy = copy(&project, storage.path());
        let shell = copy.shell.as_mut().unwrap();
        for (tool, directory, args) in [
            ("cargo", "rust", "test --offline"),
            ("go", "go", "test"),
            ("npm", "node", "test"),
            ("pytest", "python", "--doctest-glob=example.txt example.txt"),
        ] {
            let command = format!("cd {directory} && {tool} {args}");
            // What does not run on this computer cannot run in the copy, and one that the person
            // keeps at a place of their own cannot be seen there. Cargo's choice for this test
            // run does not reach the copy, and without a default it hides that nothing is chosen.
            let here = Command::new("bash")
                .env_remove("RUSTUP_TOOLCHAIN")
                .args(["-c", &format!("type -P {tool} && {command}")])
                .current_dir(&project)
                .output()
                .unwrap();
            let place = String::from_utf8_lossy(&here.stdout);
            let place = Path::new(place.lines().next().unwrap_or_default());
            let shown = shell.sandbox().unwrap().skill_path(place).is_some();
            if !here.status.success() || !shown {
                continue;
            }
            let command = format!("({command})");
            let done = shell
                .run(&command, Duration::from_secs(30), &AtomicBool::new(false))
                .unwrap();
            assert_eq!(done.exit, Some(0), "{tool}: {}", done.text);
        }
    }

    #[test]
    fn a_test_in_the_copy_leaves_nothing_in_the_project() {
        let (project, storage) = (temp(), temp());
        let original = project.path().canonicalize().unwrap();
        fs::write(original.join("input"), "before\n").unwrap();
        let mut copy = copy(&original, storage.path());
        let sandbox = copy.shell.as_ref().unwrap().sandbox().unwrap();
        sandbox
            .change(
                &sandbox.folder.join("from-tool"),
                |_| Ok("copied".into()),
                || {},
            )
            .unwrap();
        run(
            &mut copy,
            "test -f input && test -f from-tool && echo after > input && touch test-output",
        );
        run(
            &mut copy,
            "mkdir -p cache/inner && touch cache/inner/output && chmod 500 cache/inner && chmod 500 cache",
        );
        #[cfg(target_os = "linux")]
        let held = {
            run(
                &mut copy,
                "setsid flock process-lock bash -c 'touch process-ready; exec sleep 60' </dev/null >/dev/null 2>&1 &
                 for ((i=0; i<100; i++)); do
                     test ! -e process-ready || break
                     sleep 0.01
                 done
                 test -f process-ready",
            );
            let held = OpenOptions::new()
                .read(true)
                .write(true)
                .open(copy.tree.project().join("process-lock"))
                .unwrap();
            assert_eq!(
                flock(&held, FlockOperation::NonBlockingLockExclusive),
                Err(Errno::WOULDBLOCK)
            );
            held
        };
        assert_eq!(
            fs::metadata(&copy.tree.path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(copy);
        #[cfg(target_os = "linux")]
        {
            let end = Instant::now() + Duration::from_secs(2);
            loop {
                match flock(&held, FlockOperation::NonBlockingLockExclusive) {
                    Ok(()) => break,
                    Err(Errno::WOULDBLOCK) => {
                        assert!(
                            Instant::now() < end,
                            "A background process outlived the shell."
                        );
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        }
        assert_eq!(
            fs::read_to_string(original.join("input")).unwrap(),
            "before\n"
        );
        assert!(!original.join("test-output").exists());
        assert!(!original.join("from-tool").exists());
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    }

    #[test]
    fn the_copy_stands_at_the_same_path_with_ignored_files() {
        let (project, storage) = (temp(), temp());
        let original = project.path().canonicalize().unwrap();
        git(&original, &["init", "-q"]);
        fs::write(original.join(".gitignore"), "node_modules/\n").unwrap();
        fs::create_dir(original.join("node_modules")).unwrap();
        let file = original.join("node_modules/payload");
        fs::write(&file, "installed\n").unwrap();
        symlink(&file, original.join("absolute-link")).unwrap();
        let mut copy = copy(&original, storage.path());
        assert_eq!(
            run(&mut copy, "git check-ignore node_modules/payload"),
            "node_modules/payload"
        );
        assert_eq!(run(&mut copy, "cat node_modules/payload"), "installed");
        let place = run(&mut copy, "pwd -P");
        if cfg!(target_os = "linux") {
            assert_eq!(place, original.to_str().unwrap());
            assert_eq!(run(&mut copy, "cat absolute-link"), "installed");
            run(&mut copy, "echo changed > absolute-link");
        } else {
            assert_eq!(place, copy.tree.project().to_str().unwrap());
            run(&mut copy, "test ! -e absolute-link");
        }
        assert_eq!(fs::read_to_string(file).unwrap(), "installed\n");
        run(&mut copy, "mkdir copied-only && cd copied-only");
        assert!(run(&mut copy, "pwd -P").ends_with("/copied-only"));
    }

    #[test]
    fn a_copy_that_is_too_big_is_given_up_quickly_and_cleaned() {
        let (project, storage) = (temp(), temp());
        let original = project.path().canonicalize().unwrap();
        let started = Instant::now();
        let end = started + Duration::from_secs(2);
        let stop = || Instant::now() >= end;
        let input = original.join("too-big");
        File::create(&input).unwrap().set_len(BYTES + 1).unwrap();
        // Exercise the byte-copy limit on disks with file cloning too.
        let no_clone = |_: &File, _: &Path| Ok(None);
        assert!(stage(&original, storage.path(), None, &stop, no_clone).is_err());
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
        let tree = Tree::new(&storage.path().canonicalize().unwrap(), &original, &stop).unwrap();
        let mut work = Work {
            bytes: BYTES,
            files: 0,
            secrets: None,
            stop: &stop,
            clone: no_clone,
        };
        let staged = tree.project();
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join("already-copied"), "").unwrap();
        File::create(&input).unwrap();
        let file = File::open(&input).unwrap();
        let info = file.metadata().unwrap();
        assert!(work.stream(file, &info, &staged.join("too-big")).is_err());
        assert!(!staged.join("too-big").exists());
        drop(tree);
        assert!(Instant::now() < end);
        assert!(
            Copy::make(
                &original,
                storage.path(),
                None,
                started,
                &AtomicBool::new(false)
            )
            .is_none()
        );
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_worktree_and_its_git_stay_as_they_are() {
        let (main, outside, storage) = (temp(), temp(), temp());
        let main = main.path().canonicalize().unwrap();
        let linked = outside.path().canonicalize().unwrap().join("linked");
        git(&main, &["init", "-q"]);
        fs::write(main.join("tracked"), "before\n").unwrap();
        git(&main, &["add", "tracked"]);
        git(&main, &["commit", "-qm", "Initial"]);
        git(
            &main,
            &["worktree", "add", "--detach", linked.to_str().unwrap()],
        );
        let data = main.join(".git/worktrees/linked");
        let index = fs::read(data.join("index")).unwrap();
        let gitfile = fs::read(linked.join(".git")).unwrap();
        let original_link = data.join("original-link");
        symlink(linked.join("tracked"), &original_link).unwrap();
        let mut copy = copy(&linked, storage.path());
        let sandbox = copy.shell.as_ref().unwrap().sandbox().unwrap();
        assert!(sandbox.read(&original_link).is_err());
        assert!(
            run(&mut copy, "echo changed > tracked && git diff -- tracked").contains("+changed")
        );
        run(
            &mut copy,
            "gitdir=$(git rev-parse --absolute-git-dir) && test -f \"$gitdir/index\" && ! touch \"$gitdir/check-output\"",
        );
        drop(copy);
        assert_eq!(fs::read(data.join("index")).unwrap(), index);
        assert!(!data.join("check-output").exists());
        assert_eq!(fs::read(linked.join(".git")).unwrap(), gitfile);
        assert_eq!(
            fs::read_to_string(linked.join("tracked")).unwrap(),
            "before\n"
        );
    }

    #[test]
    fn private_files_are_not_in_the_copy() {
        let (project, storage) = (temp(), temp());
        let original = project.path().canonicalize().unwrap();
        fs::create_dir(original.join(".ssh")).unwrap();
        for path in [".env", ".ssh/config", ".env.example", "file"] {
            fs::write(original.join(path), "").unwrap();
        }
        fs::hard_link(original.join("file"), original.join("second")).unwrap();
        fs::hard_link(original.join(".env"), original.join("also")).unwrap();
        symlink(".env", original.join("link")).unwrap();
        #[cfg(target_os = "linux")]
        rustix::fs::mkfifoat(rustix::fs::CWD, original.join("pipe"), Mode::RUSR).unwrap();
        let end = Instant::now() + TIME;
        let secrets = OrderSecrets::scan(&original, &[], end, &|| false).unwrap();
        let tree = stage(
            &original,
            storage.path(),
            Some(&secrets),
            &|| false,
            clone_file,
        )
        .unwrap();
        let copied = tree.project();
        assert!(copied.join(".env.example").is_file());
        for path in [".env", "also", ".ssh", "pipe"] {
            assert!(copied.join(path).symlink_metadata().is_err(), "{path}");
        }
        assert_eq!(
            fs::read_link(copied.join("link")).unwrap(),
            Path::new(".env")
        );
        for path in ["file", "second"] {
            assert_eq!(fs::metadata(copied.join(path)).unwrap().nlink(), 1);
        }
    }

    #[test]
    fn what_a_killed_nuvo_left_is_removed() {
        use std::os::unix::fs::DirBuilderExt;

        let (project, storage) = (temp(), temp());
        let original = project.path().canonicalize().unwrap();
        let active = Tree::new(&storage.path().canonicalize().unwrap(), &original, &|| {
            false
        })
        .unwrap();
        let stale = storage.path().join(format!("{PREFIX}{}", unique()));
        fs::DirBuilder::new().mode(0o700).create(&stale).unwrap();
        fs::create_dir_all(stale.join("project/cache")).unwrap();
        fs::write(stale.join("project/cache/output"), "fixture").unwrap();
        fs::set_permissions(stale.join("project/cache"), Permissions::from_mode(0o500)).unwrap();
        let excluded = original.join("outside");
        fs::create_dir(&excluded).unwrap();
        symlink(&excluded, stale.join("project/link")).unwrap();
        let latest = stage(&original, storage.path(), None, &|| false, clone_file).unwrap();
        assert!(stale.is_dir());
        crate::Config::clean_leftovers(storage.path().to_owned())
            .unwrap()
            .join()
            .unwrap();
        assert!(!stale.exists());
        assert!(active.path.exists() && latest.path.exists() && excluded.is_dir());
        drop((active, latest));
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    }

    /// What somebody mounted in a copy is not the copy's. Everything here lies in a mount
    /// namespace of its own.
    #[test]
    fn a_mounted_folder_in_a_copy_is_never_emptied() {
        use std::{os::unix::fs::DirBuilderExt, process::Command};

        let test = "fusion::copy::tests::a_mounted_folder_in_a_copy_is_never_emptied";
        crate::small_disk::mounted(test, |disk| {
            let mount = |words: &[&str], at: &Path| {
                let done = Command::new("mount").args(words).arg(at).status().unwrap();
                assert!(done.success(), "{words:?}");
            };
            let folder = |path: &Path, mode| {
                fs::DirBuilder::new().mode(mode).create(path).unwrap();
            };
            let storage = disk.join("storage");
            folder(&storage, 0o700);
            // The same disk under a second place, another disk, and one that only can be read.
            for (at, (kind, mode)) in [("bind", 0o700), ("disk", 0o700), ("bind", 0o500)]
                .into_iter()
                .enumerate()
            {
                let witness = disk.join(format!("witness-{at}"));
                folder(&witness, 0o700);
                if kind == "disk" {
                    mount(&["-t", "tmpfs", "-o", "size=64k", "tmpfs"], &witness);
                }
                fs::create_dir(witness.join("inner")).unwrap();
                fs::write(witness.join("inner/file"), "invented").unwrap();
                fs::write(witness.join("file"), "invented").unwrap();
                fs::set_permissions(&witness, Permissions::from_mode(mode)).unwrap();
                let from = witness.to_str().unwrap();
                let is_whole = |when: &str| {
                    for name in ["file", "inner/file"] {
                        let text = fs::read_to_string(witness.join(name));
                        assert_eq!(text.unwrap(), "invented", "{kind} {mode:o} {when}");
                    }
                    let now = fs::metadata(&witness).unwrap().mode() & 0o777;
                    assert_eq!(now, mode, "{kind} {when}");
                };
                let is_there = |at: &Path| {
                    let list = fs::read_to_string("/proc/self/mountinfo").unwrap();
                    assert!(list.contains(at.to_str().unwrap()), "{}", at.display());
                };
                // A leftover with it inside, and one that is itself a mounted folder.
                let stale = storage.join(format!("{PREFIX}{}", unique()));
                folder(&stale, 0o700);
                folder(&stale.join("project"), 0o700);
                folder(&stale.join("project/data"), 0o700);
                mount(&["--bind", from], &stale.join("project/data"));
                let itself = storage.join(format!("{PREFIX}{}", unique()));
                folder(&itself, 0o700);
                mount(&["--bind", from], &itself);
                clean_leftovers(&storage);
                is_whole("after the leftovers");
                is_there(&stale.join("project/data"));
                is_there(&itself);
                // The copy of a running NUVO.
                let tree = Tree::new(&storage, Path::new("/nowhere"), &|| false).unwrap();
                let data = tree.path.join("data");
                folder(&data, 0o700);
                mount(&["--bind", from], &data);
                drop(tree);
                is_whole("after the own copy");
                is_there(&data);
            }
            // An ordinary leftover still goes.
            let plain = storage.join(format!("{PREFIX}{}", unique()));
            folder(&plain, 0o700);
            fs::create_dir_all(plain.join("a/b")).unwrap();
            clean_leftovers(&storage);
            assert!(!plain.exists());
        });
    }

    #[test]
    fn what_a_killed_nuvo_left_can_be_cleaned_beside_a_new_copy() {
        use std::{os::unix::fs::DirBuilderExt, sync::mpsc, thread};

        let fixture = temp();
        let storage = fixture.path().canonicalize().unwrap();
        let original = temp();
        let original_path = original.path().canonicalize().unwrap();
        fs::write(original_path.join("source"), "fixture").unwrap();
        let stale = storage.join(format!("{PREFIX}{}", unique()));
        fs::DirBuilder::new().mode(0o700).create(&stale).unwrap();
        for index in 0..4096 {
            fs::write(stale.join(index.to_string()), "fixture").unwrap();
        }
        let (started, removing) = mpsc::channel();
        let (created, resume) = mpsc::channel();
        let storage_ref = &storage;
        thread::scope(|scope| {
            let cleaner = scope.spawn(move || {
                sweep(storage_ref, |parent, name, old| {
                    let probe = openat(parent, ".", DIR, Mode::empty()).unwrap();
                    flock(&probe, FlockOperation::NonBlockingLockExclusive).unwrap();
                    drop(probe);
                    unlinkat(old, "0", AtFlags::empty()).unwrap();
                    started.send(()).unwrap();
                    resume.recv().unwrap();
                    remove_tree(parent, name, old).unwrap();
                })
                .unwrap();
            });
            removing.recv().unwrap();
            let copy = stage(&original_path, &storage, None, &|| false, clone_file);
            let still_removing = stale.join("1").is_file();
            created.send(()).unwrap();
            cleaner.join().unwrap();
            assert!(still_removing && !stale.exists());
            assert!(copy.unwrap().project().join("source").is_file());
        });
    }

    #[test]
    fn what_a_killed_nuvo_left_is_removed_at_start() {
        use std::{io::BufRead, process::Stdio};

        const STORAGE: &str = "NUVO_TEST_COPY_STORAGE";
        const RESTART: &str = "NUVO_TEST_COPY_RESTART";
        const READY: &str = "copy ready";
        if let Some(storage) = std::env::var_os(STORAGE) {
            if std::env::var_os(RESTART).is_some() {
                crate::Config::clean_leftovers(storage.into())
                    .unwrap()
                    .join()
                    .unwrap();
            } else {
                let original = std::env::current_dir().unwrap();
                let tree =
                    stage(&original, Path::new(&storage), None, &|| false, clone_file).unwrap();
                println!("{READY}");
                io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
                drop(tree);
            }
            return;
        }

        let (project, storage) = (temp(), temp());
        fs::write(project.path().join("source"), "fixture").unwrap();
        let child = || {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "fusion::copy::tests::what_a_killed_nuvo_left_is_removed_at_start",
                    "--nocapture",
                ])
                .env(STORAGE, storage.path())
                .env_remove("NUVO_PROVIDER_KEY");
            command
        };
        let mut nuvo = child()
            .current_dir(project.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = nuvo.stdout.take().unwrap();
        if !io::BufReader::new(stdout)
            .lines()
            .any(|line| line.unwrap() == READY)
        {
            nuvo.wait().unwrap();
            panic!("The copy did not start.");
        }
        let copy = fs::read_dir(storage.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let start = |cwd: &Path| {
            assert!(
                child()
                    .env(RESTART, "1")
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        start(project.path());
        let was_kept = copy.join("project/source").is_file();
        nuvo.kill().unwrap();
        nuvo.wait().unwrap();
        assert!(was_kept && copy.is_dir());
        start(&copy.join("project"));
        assert!(copy.is_dir());
        start(project.path());
        assert_eq!(fs::read_dir(storage.path()).unwrap().count(), 0);
    }
}
