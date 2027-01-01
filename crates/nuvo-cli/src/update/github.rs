// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod recovery;
mod release;

pub(crate) use recovery::{RECOVER_COMMAND, recover};

use std::{
    fmt, fs,
    fs::File,
    io::{self, Read},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

use nuvo_chat::process::{SpawnLocked, pipe};
use rustix::{fs as unix, io::Errno, process};
use serde::Serialize;

const RELEASES: &str = "https://github.com/Kaidera-AI/NUVO/releases";
const SIGNING_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIN6TRQO6i5EFxyUDUNq7Fhq2KAcp7ihs+wmOEZTzdaa/";
const PLATFORM: Option<&str> = if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("x86_64-linux")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("macos-arm64")
} else {
    None
};
const START_TIMEOUT: Duration = Duration::from_secs(60);
const VERSION_OUTPUT_LIMIT: u64 = 256;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Install,
    Check,
    Back,
}

#[derive(Debug, Serialize)]
pub(super) struct Answer {
    ok: bool,
    output: String,
    code: &'static str,
}

impl Answer {
    fn success(code: &'static str, output: String) -> Self {
        Self {
            ok: true,
            output,
            code,
        }
    }

    fn failure(code: &'static str, output: impl Into<String>) -> Self {
        Self {
            ok: false,
            output: output.into(),
            code,
        }
    }

    pub(super) fn print(self, json: bool) -> ExitCode {
        if json {
            println!("{}", serde_json::json!(self));
        } else {
            println!("{}", self.output);
        }
        ExitCode::from(u8::from(!self.ok))
    }
}

#[derive(Debug)]
pub(super) enum Error {
    Locate,
    ChooseAction,
    Unsupported,
    Busy,
    NoConnection,
    NotGenuine,
    NotWritable(PathBuf),
    NoEarlier,
    Failed,
    Restored,
    RestoreFailed(PathBuf),
    NoSpace,
}

impl Error {
    pub(super) fn answer(self) -> Answer {
        let (code, output) = match self {
            Self::Locate => ("failed", "NUVO could not find the program to update."),
            Self::ChooseAction => ("failed", "Use either --check or --back with nuvo update."),
            Self::Unsupported => ("failed", "There is no NUVO package for this system."),
            Self::Busy => ("busy", "A NUVO update is already running."),
            Self::NoConnection => (
                "no_connection",
                "NUVO could not download the release from GitHub.",
            ),
            Self::NotGenuine => (
                "not_genuine",
                "The download is not a genuine NUVO, so nothing was changed.",
            ),
            Self::NotWritable(folder) => {
                return Answer::failure(
                    "not_writable",
                    format!("NUVO cannot change files in {:?}.", folder.as_os_str()),
                );
            }
            Self::NoEarlier => ("no_earlier", "There is no earlier NUVO on this computer."),
            Self::Failed => ("failed", "NUVO could not complete the update."),
            Self::Restored => (
                "failed",
                "The other NUVO could not start in its place, so the previous program was put back.",
            ),
            Self::RestoreFailed(file) => {
                return Answer::failure(
                    "failed",
                    format!(
                        "NUVO could not put the previous program back. The working NUVO is in {:?}.",
                        file.as_os_str()
                    ),
                );
            }
            Self::NoSpace => (
                "no_space",
                "The disk is full, so NUVO could not install the update.",
            ),
        };
        Answer::failure(code, output)
    }
}

pub(super) fn update(program: &Path, action: Action) -> Answer {
    run(program, action, RELEASES, SIGNING_KEY).unwrap_or_else(Error::answer)
}

fn run(program: &Path, action: Action, releases: &str, key: &str) -> Result<Answer, Error> {
    let platform = PLATFORM.ok_or(Error::Unsupported)?;
    let files = Installation::lock(program)?;
    if matches!(action, Action::Back) && !files.has_backup()? {
        return Err(Error::NoEarlier);
    }
    let current = probe(program).ok_or(Error::Failed)?;
    if matches!(action, Action::Back) {
        files.prepare()?;
        return files.back(current);
    }

    let source = release::Source::new(releases, key)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Error::Failed)?;
    let asset = runtime.block_on(source.latest(platform))?;
    let version = asset.version;
    if version <= current {
        return Ok(Answer::success(
            "newest",
            format!("NUVO {current} is the newest."),
        ));
    }
    if matches!(action, Action::Check) {
        return Ok(Answer::success(
            "available",
            format!("NUVO {version} is there. Get it with: nuvo update"),
        ));
    }
    files.prepare()?;
    let package = runtime.block_on(source.download(&asset))?;
    files.install(version, &package)?;
    Ok(Answer::success(
        "updated",
        format!("NUVO {version} is installed. An open chat goes on with {current}."),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version([u64; 3], u64);

/// In place of the number of a test build. So a version comes after its test builds.
const FINAL: u64 = u64::MAX;

impl Version {
    /// `0.2.30`, or `0.2.30-0.t0001` for a test build.
    fn parse(text: &str) -> Option<Self> {
        let number = |part: &str| {
            let digits = part.bytes().all(|byte| byte.is_ascii_digit());
            let plain = digits && (part == "0" || !part.starts_with('0'));
            plain.then(|| part.parse().ok()).flatten()
        };
        let (text, test) = match text.split_once("-0.t") {
            Some((text, test)) => {
                let digits = test.len() == 4 && test.bytes().all(|byte| byte.is_ascii_digit());
                (text, test.parse().ok().filter(|test| digits && *test > 0)?)
            }
            None => (text, FINAL),
        };
        let mut parts = text.split('.');
        let mut numbers = [0; 3];
        for place in &mut numbers {
            *place = number(parts.next()?)?;
        }
        parts.next().is_none().then_some(Self(numbers, test))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [major, minor, patch] = self.0;
        write!(f, "{major}.{minor}.{patch}")?;
        match self.1 {
            FINAL => Ok(()),
            test => write!(f, "-0.t{test:04}"),
        }
    }
}

struct Installation<'a> {
    program: &'a Path,
    folder: &'a Path,
    directory: File,
    unlock_on_drop: bool,
    before: PathBuf,
    candidate: PathBuf,
    backup: PathBuf,
}

impl<'a> Installation<'a> {
    fn lock(program: &'a Path) -> Result<Self, Error> {
        let folder = program.parent().ok_or(Error::Locate)?;
        let directory = File::open(folder).map_err(|err| write_error(folder, &err))?;
        let files = Self::with_lock(program, directory, true)?;
        files.recover_temporary()?;
        Ok(files)
    }

    fn with_lock(program: &'a Path, directory: File, unlock_on_drop: bool) -> Result<Self, Error> {
        let folder = program.parent().ok_or(Error::Locate)?;
        let name = program.file_name().ok_or(Error::Locate)?;
        let beside = |suffix| {
            let mut name = name.to_os_string();
            name.push(suffix);
            folder.join(name)
        };
        // Lock the folder so a rename cannot let another updater take a second lock.
        unix::flock(&directory, unix::FlockOperation::NonBlockingLockExclusive).map_err(|err| {
            if err == Errno::WOULDBLOCK {
                Error::Busy
            } else {
                write_error(folder, &err.into())
            }
        })?;
        Ok(Self {
            program,
            folder,
            directory,
            unlock_on_drop,
            before: beside(".before"),
            candidate: beside(".update-new"),
            backup: beside(".update-old"),
        })
    }

    fn write<T>(&self, result: io::Result<T>) -> Result<T, Error> {
        result.map_err(|err| write_error(self.folder, &err))
    }

    /// A program left by an interrupted swap is the most recent way back.
    fn recover_temporary(&self) -> Result<(), Error> {
        let current = identity(self.program).ok();
        let regular_and_other = |path: &Path| {
            path.symlink_metadata().is_ok_and(|meta| {
                meta.is_file() && current.is_none_or(|current| current != (meta.dev(), meta.ino()))
            })
        };
        if regular_and_other(&self.backup) {
            self.write(fs::rename(&self.backup, &self.before))?;
        } else if regular_and_other(&self.candidate)
            && probe(&self.candidate)
                .is_some_and(|old| probe(self.program).is_some_and(|new| old < new))
        {
            self.write(fs::rename(&self.candidate, &self.before))?;
        }
        self.write(unix::fsync(&self.directory).map_err(Into::into))
    }

    /// The folder can be changed, and nothing of a broken try lies in the way.
    fn prepare(&self) -> Result<(), Error> {
        self.write(
            unix::accessat(
                &self.directory,
                ".",
                unix::Access::WRITE_OK | unix::Access::EXEC_OK,
                unix::AtFlags::EACCESS,
            )
            .map_err(Into::into),
        )?;
        self.clean()
    }

    fn has_backup(&self) -> Result<bool, Error> {
        match self.before.symlink_metadata() {
            Ok(meta) if meta.is_file() => Ok(true),
            Ok(_) => Err(Error::Failed),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(write_error(self.folder, &err)),
        }
    }

    fn clean(&self) -> Result<(), Error> {
        for path in [&self.candidate, &self.backup] {
            match fs::remove_file(path) {
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                result => self.write(result)?,
            }
        }
        Ok(())
    }

    fn install(&self, version: Version, package: &[u8]) -> Result<(), Error> {
        let metadata = self.write(self.program.metadata())?;
        let mode = metadata.permissions().mode() & 0o777;
        let mut candidate = self.write(
            File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&self.candidate),
        )?;
        let result = release::unpack(package, version, &mut candidate, self.folder)
            .and_then(|()| {
                // An administrator must not take the program away from its owner.
                let changed =
                    unsafe { libc::fchown(candidate.as_raw_fd(), metadata.uid(), metadata.gid()) };
                if changed == 0 || !process::geteuid().is_root() {
                    Ok(())
                } else {
                    self.write(Err(io::Error::last_os_error()))
                }
            })
            .and_then(|()| self.write(candidate.set_permissions(fs::Permissions::from_mode(mode))))
            .and_then(|()| self.write(candidate.sync_all()));
        drop(candidate);
        let result = result.and_then(|()| self.replace(version));
        if !matches!(result, Err(Error::RestoreFailed(_))) {
            let _ = self.clean();
        }
        result
    }

    fn replace(&self, version: Version) -> Result<(), Error> {
        if probe(&self.candidate) != Some(version) {
            return Err(Error::Failed);
        }
        self.commit(version, || {
            // Keep the old program reachable and durable before publishing the new one. Where the
            // folder allows no second name for it, the two change places.
            if fs::hard_link(self.program, &self.backup).is_err() {
                return self.exchange(&self.candidate);
            }
            unix::fsync(&self.directory)?;
            fs::rename(&self.candidate, self.program)
        })
    }

    fn back(&self, current: Version) -> Result<Answer, Error> {
        let earlier = probe(&self.before).ok_or(Error::Failed)?;
        // As an update does, so that it also works where two names cannot change places, or a file
        // has only one.
        if fs::hard_link(&self.before, &self.candidate).is_err() {
            self.write(fs::copy(&self.before, &self.candidate))?;
        }
        self.replace(earlier)?;
        Ok(Answer::success(
            "back",
            format!("NUVO {earlier} runs again. `nuvo update --back` leads back to {current}."),
        ))
    }

    fn commit(
        &self,
        version: Version,
        publish: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), Error> {
        let original = self.write(identity(self.program))?;
        let watcher = recovery::Watcher::start(self)?;
        let published = self.write(publish());
        let started = published.is_ok()
            && probe(self.program) == Some(version)
            && unix::fsync(&self.directory).is_ok();
        // Let the watcher finish before replacing the older backup. If this updater dies, its
        // restore then leaves both the running program and the way back intact.
        let confirmed = watcher.finish(started || published.is_err());
        published?;
        let verified = started
            && confirmed
            && self.keep(original).is_ok()
            && unix::fsync(&self.directory).is_ok();
        if verified {
            Ok(())
        } else if self.restore(original).is_ok() {
            Err(Error::Restored)
        } else {
            let working = self.previous(original).unwrap_or(self.program).to_owned();
            Err(Error::RestoreFailed(working))
        }
    }

    fn restore(&self, original: (u64, u64)) -> io::Result<()> {
        if identity(self.program)? != original {
            fs::rename(self.previous(original)?, self.program)?;
        }
        unix::fsync(&self.directory).map_err(Into::into)
    }

    /// Only a new NUVO that has started takes the place of the one before in `.before`.
    fn keep(&self, original: (u64, u64)) -> io::Result<()> {
        fs::rename(self.previous(original)?, &self.before)
    }

    /// The name under which the program from before this change lies now.
    fn previous(&self, original: (u64, u64)) -> io::Result<&Path> {
        [&self.backup, &self.candidate, &self.before]
            .into_iter()
            .find(|path| identity(path).is_ok_and(|found| found == original))
            .map(PathBuf::as_path)
            .ok_or_else(|| io::Error::other("previous NUVO is missing"))
    }

    fn exchange(&self, other: &Path) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return unix::renameat_with(
            &self.directory,
            self.program,
            &self.directory,
            other,
            unix::RenameFlags::EXCHANGE,
        )
        .map_err(Into::into);

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Drop for Installation<'_> {
    fn drop(&mut self) {
        // The updater releases the shared lock after recovery has finished.
        if self.unlock_on_drop && !thread::panicking() {
            let _ = unix::flock(&self.directory, unix::FlockOperation::Unlock);
        }
    }
}

fn identity(path: &Path) -> io::Result<(u64, u64)> {
    let file = path.symlink_metadata()?;
    Ok((file.dev(), file.ino()))
}

fn write_error(folder: &Path, error: &io::Error) -> Error {
    if error.raw_os_error() == Some(libc::ENOSPC) {
        return Error::NoSpace;
    }
    match error.kind() {
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            Error::NotWritable(folder.to_owned())
        }
        _ => Error::Failed,
    }
}

fn probe(program: &Path) -> Option<Version> {
    let deadline = Instant::now() + START_TIMEOUT;
    let (mut stdout, writer) = pipe().ok()?;
    unix::fcntl_setfl(&stdout, unix::OFlags::NONBLOCK).ok()?;
    let mut command = nuvo_chat::command(program);
    command
        .arg("--version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = loop {
        match command.spawn_locked() {
            Ok(child) => break child,
            // A concurrent fork can briefly inherit the file before close-on-exec.
            Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
        }
    };
    drop(command);

    let mut output = Vec::new();
    loop {
        let status = child.try_wait();
        let capacity = VERSION_OUTPUT_LIMIT + 1 - output.len() as u64;
        let read = (&mut stdout).take(capacity).read_to_end(&mut output);
        if (output.len() as u64 <= VERSION_OUTPUT_LIMIT)
            && (read.is_ok() || matches!(read, Err(err) if err.kind() == io::ErrorKind::WouldBlock))
        {
            match status {
                Ok(Some(status)) => {
                    return status
                        .success()
                        .then(|| reported_version(&output))
                        .flatten();
                }
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                _ => {}
            }
        }
        if !matches!(status, Ok(Some(_))) {
            let _ = process::kill_process_group(
                process::Pid::from_child(&child),
                process::Signal::KILL,
            );
            let _ = child.wait();
        }
        return None;
    }
}

fn reported_version(output: &[u8]) -> Option<Version> {
    let text = std::str::from_utf8(output)
        .ok()?
        .trim_end_matches('\n')
        .strip_prefix("nuvo ")?;
    let version = match text.split_once(" (") {
        Some((version, commit)) => {
            let commit = commit.strip_suffix(')')?;
            if commit.is_empty() || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            version
        }
        None => text,
    };
    Version::parse(version)
}

#[cfg(test)]
mod tests;
