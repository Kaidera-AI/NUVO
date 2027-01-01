// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod release;
mod store;

pub(crate) use store::in_store;

use std::{
    fmt, fs,
    fs::File,
    io::{self, Read},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Component, Path, PathBuf},
    process::{ExitCode, Stdio},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use nuvo_chat::process::{SpawnLocked, pipe};
use rustix::{fs as unix, process};
use serde::Serialize;
use sha2::Digest;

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
const PACKAGE_LIMIT: u64 = release::PACKAGE_LIMIT as u64;
/// At most one look for a new version a day.
const DAY: u64 = 24 * 60 * 60;
/// A look that started and did not finish is not started again within this time.
const HOUR: u64 = 60 * 60;
const CHOICE: &str = ".update.mode";
const LOOKED: &str = ".update.checked";
const LOOKING: &str = ".update.looking";
const AVAILABLE: &str = ".update.there";
const FRESH: &str = ".update.new";
const TEXT_LIMIT: u64 = 64;

/// How NUVO gets a newer version: by itself, or only when the person asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    ByItself,
    Ask,
}

impl Mode {
    fn name(self) -> &'static str {
        match self {
            Self::ByItself => "by-itself",
            Self::Ask => "ask",
        }
    }

    fn chosen(self) -> &'static str {
        match self {
            Self::ByItself => {
                "NUVO installs a new version by itself at the next start and says so at the start after."
            }
            Self::Ask => {
                "At the next start NUVO says when a new version is there; get it with: nuvo update"
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Action<'a> {
    /// The newest release from GitHub.
    Install,
    /// A package with its signed list beside it, and no network.
    File(&'a Path),
    Check,
    Back,
    /// The look at a start, in the background: by itself installs; ask only says that it is there.
    Background(Mode),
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
    NoFile,
    Unsupported,
    Busy,
    NoConnection,
    NotGenuine,
    NotWritable(PathBuf),
    Older(Version),
    NoEarlier,
    Failed,
    NoSpace,
    OwnPlace,
}

impl Error {
    pub(super) fn answer(self) -> Answer {
        let (code, output) = match self {
            Self::Locate => ("failed", "NUVO could not find the program to update."),
            Self::ChooseAction => (
                "failed",
                "Use either --check, --back or --file with nuvo update.",
            ),
            Self::NoFile => (
                "failed",
                "Use --file with the path of a NUVO package, as in: nuvo update --file nuvo-0.3.0-x86_64-linux.tar.gz",
            ),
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
            Self::Older(version) => {
                return Answer::failure(
                    "older",
                    format!(
                        "NUVO {version} is not newer than the NUVO in use, so nothing was changed."
                    ),
                );
            }
            Self::NoEarlier => ("no_earlier", "There is no earlier NUVO on this computer."),
            Self::Failed => ("failed", "NUVO could not complete the update."),
            Self::NoSpace => (
                "no_space",
                "The disk is full, so NUVO could not install the update.",
            ),
            Self::OwnPlace => (
                "not_ours",
                "This NUVO does not run from NUVO's own place, so it does not choose how NUVO updates itself.",
            ),
        };
        Answer::failure(code, output)
    }
}

pub(super) fn update(program: &Path, action: Action<'_>) -> Answer {
    let places = store::places();
    let places = match &places {
        Ok((root, command)) => (root.as_path(), command.as_path()),
        Err(Error::Locate) => {
            return Error::Locate.answer();
        }
        Err(_) => return Error::Failed.answer(),
    };
    run(program, action, RELEASES, SIGNING_KEY, places).unwrap_or_else(Error::answer)
}

fn run(
    program: &Path,
    action: Action<'_>,
    releases: &str,
    key: &str,
    (root, command): (&Path, &Path),
) -> Result<Answer, Error> {
    let platform = PLATFORM.ok_or(Error::Unsupported)?;
    let current = probe(program).ok_or(Error::Failed)?;
    if matches!(action, Action::Back) {
        let mut store = store::Store::open(root, platform)?;
        store.lock()?;
        // What the command leads to is what the person leaves, also when it is damaged: --back
        // goes down from there.
        let current = current.max(command_target(root, command).unwrap_or(current));
        return store.back(command, program, current, key);
    }

    // The place is taken before anything is fetched, so a second update says busy at once.
    let mut store = match action {
        Action::Check => None,
        _ => {
            let mut store = store::Store::open(root, platform)?;
            store.lock()?;
            Some(store)
        }
    };
    // Never lead the command down: an older process may ask for less than the command runs.
    let current = if store.is_some() {
        current.max(command_version(root, platform, command, key).unwrap_or(current))
    } else {
        current
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Error::Failed)?;
    let source = match action {
        Action::File(_) => None,
        _ => Some(release::Source::new(releases, key)?),
    };
    // The signature of the list comes first; every other check stands on it.
    let (list, signature, asset) = match (action, &source) {
        (Action::File(file), _) => {
            let folder = file
                .parent()
                .filter(|folder| !folder.as_os_str().is_empty());
            let folder = folder.unwrap_or(Path::new("."));
            let list = read(&folder.join(release::CHECKSUMS)).ok_or(Error::NotGenuine)?;
            let signature = read(&folder.join(release::SIGNATURE)).ok_or(Error::NotGenuine)?;
            if release::verify(&list, &signature, key).is_none() {
                return Err(Error::NotGenuine);
            }
            let asset = release::Asset::parse(&list, platform)?;
            let name = file.file_name().and_then(|name| name.to_str());
            if name != Some(asset.file.as_str()) {
                return Err(Error::NotGenuine);
            }
            (list, signature, asset)
        }
        (_, Some(source)) => runtime.block_on(source.signed(platform))?,
        (_, None) => return Err(Error::Failed),
    };

    let version = asset.version;
    let equal = version == current;
    // The version in use that no longer passes its signed list is installed again. A damaged
    // program that still runs is its own `current`, as `nuvo update` does not check itself.
    let damaged = equal
        && root.join(version.to_string()).is_dir()
        && !store::passes(root, platform, version, key);
    // Asked to install the very version that a program outside the place runs, NUVO puts that
    // version in the place and leads the command to it. A look of its own only installs a newer
    // one, so a person who wrote a program to the command keeps the version it runs.
    let outside = equal
        && matches!(action, Action::Install | Action::File(_))
        && stored_version(root, program).is_none()
        && hand_put(program, command);
    if version < current || (equal && !damaged && !outside) {
        return Ok(match action {
            Action::File(_) => return Err(Error::Older(version)),
            _ => Answer::success("newest", format!("NUVO {current} is the newest.")),
        });
    }
    if matches!(action, Action::Check) {
        return Ok(Answer::success(
            "available",
            format!("NUVO {version} is there. Get it with: nuvo update"),
        ));
    }
    // A version the person left with --back is not put back by a look of its own: only a newer
    // one, or the person's own `nuvo update`.
    let left = store.as_ref().and_then(store::Store::left);
    let left_behind =
        matches!(action, Action::Background(_)) && left.is_some_and(|left| version <= left);
    // Ask only says that it is there; by itself installs below.
    if matches!(action, Action::Background(Mode::Ask)) {
        if left_behind {
            return Ok(left_stays(version, current));
        }
        let store = store.as_ref().ok_or(Error::Failed)?;
        store.record(AVAILABLE, &version.to_string())?;
        return Ok(Answer::success(
            "available",
            format!("NUVO {version} is there. Get it with: nuvo update"),
        ));
    }
    let package = match (&source, action) {
        (Some(source), _) => runtime.block_on(source.download(&asset))?,
        (None, Action::File(file)) => read_package(file, &asset)?,
        (None, _) => return Err(Error::Failed),
    };

    let store = store.as_mut().ok_or(Error::Failed)?;
    if left_behind {
        return Ok(left_stays(version, current));
    }
    let switched = store.install(
        version, &package, &list, &signature, current, program, command, key,
    )?;
    if switched && matches!(action, Action::Background(Mode::ByItself)) {
        store.record(FRESH, &version.to_string())?;
    }
    Ok(if switched {
        Answer::success(
            "updated",
            format!("NUVO {version} is installed. An open chat goes on with {current}."),
        )
    } else {
        Answer::success(
            "updated",
            format!(
                "NUVO {version} is in the place, but NUVO did not put {} there, so it was left as it is.",
                command.display()
            ),
        )
    })
}

/// The start of a chat or a run: the version in NUVO's own place checks itself, says what the last
/// look found, and looks for a new version once a day, in the background.
pub(crate) fn start(program: &Path) {
    let _ = start_at(program, RELEASES, SIGNING_KEY);
}

fn start_at(program: &Path, releases: &str, key: &str) -> Option<thread::JoinHandle<()>> {
    let (root, command) = store::places().ok()?;
    start_in(program, releases, key, &root, &command)
}

fn start_in(
    program: &Path,
    releases: &str,
    key: &str,
    root: &Path,
    command: &Path,
) -> Option<thread::JoinHandle<()>> {
    let platform = PLATFORM?;
    let in_place = stored_version(root, program);
    // KOS and a package manager keep their own versions; only NUVO's own place checks itself.
    if in_place.is_some() && !store::own_place(root) {
        return None;
    }
    // A program a person put at the command itself is looked at like one in the place, also when
    // the place is not made yet. A look then makes it as Store::open does. No signed list of the
    // place covers a program outside it, so none is checked there.
    if in_place.is_none() && !hand_put(program, command) {
        return None;
    }
    // A place that others can open says nothing to this start.
    if in_place.is_none() && root.exists() {
        store::tighten(root);
        if !store::own_place(root) {
            return None;
        }
    }
    // A program anywhere else than at `root/<version>/nuvo` or at the command is nobody's here.
    let current = match in_place {
        Some(current) => {
            match step(root, platform, current, key) {
                Step::Current => {}
                Step::Earlier(earlier) => {
                    eprintln!("{}", falls_back(current, earlier));
                    let program = root.join(earlier.to_string()).join("nuvo");
                    let failed = nuvo_chat::command(&program)
                        .args(std::env::args_os().skip(1))
                        .exec_locked();
                    // Only a program that did not start comes back here. The one that failed its
                    // check does not go on either.
                    eprintln!("NUVO {earlier} did not start: {failed}");
                    eprintln!("{}", again(current));
                    std::process::exit(1);
                }
                Step::Nothing => eprintln!("{}", again(current)),
            }
            current
        }
        None => probe(program)?,
    };
    if let Some(line) = said(root, current) {
        eprintln!("{line}");
    }
    look(root, program, command, platform, releases, key)
}

/// What the check at a start says to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Step {
    /// This program passes its own signed list.
    Current,
    /// This one does not; the newest earlier version that passes starts instead.
    Earlier(Version),
    /// Nothing in the place passes.
    Nothing,
}

fn step(root: &Path, platform: &str, current: Version, key: &str) -> Step {
    if store::passes(root, platform, current, key) {
        return Step::Current;
    }
    store::previous_passing(root, platform, current, key).map_or(Step::Nothing, Step::Earlier)
}

/// The version the command leads to, when that is a link into NUVO's own place and that version
/// passes its signed list: the person runs that one next, so no update may lead it down. A broken
/// version leads nowhere, so the next update repairs it instead of keeping the command there.
fn command_version(root: &Path, platform: &str, command: &Path, key: &str) -> Option<Version> {
    command_target(root, command).filter(|version| store::passes(root, platform, *version, key))
}

/// The version the command leads to, checked or not.
fn command_target(root: &Path, command: &Path) -> Option<Version> {
    let root = root.canonicalize().ok()?;
    let command = command.canonicalize().ok()?;
    stored_version(&root, &command)
}

/// A version the person went back to is not installed again by a look of its own.
fn left_stays(version: Version, current: Version) -> Answer {
    Answer::success(
        "newest",
        format!(
            "NUVO {current} stays, because you went back to it; NUVO {version} is not newer. Get it with: nuvo update"
        ),
    )
}

/// The version whose program this is: a program at `root/<version>/nuvo` and nowhere else.
fn stored_version(root: &Path, program: &Path) -> Option<Version> {
    let mut parts = program.strip_prefix(root).ok()?.components();
    let version = Version::parse(parts.next()?.as_os_str().to_str()?)?;
    let named = parts.next()? == Component::Normal("nuvo".as_ref());
    (named && parts.next().is_none()).then_some(version)
}

/// The program that runs is the command itself: a plain file a person put at that name, and no
/// version of the place. Such a program is looked at like one in the place; any other program
/// outside the place is left to itself.
fn hand_put(program: &Path, command: &Path) -> bool {
    command
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
        && store::same(program, command)
}

/// One sentence on standard error, and never on standard output where a chat speaks.
fn falls_back(current: Version, earlier: Version) -> String {
    format!("NUVO {current} does not pass its own signed list, so NUVO {earlier} starts instead.")
}

fn again(current: Version) -> String {
    format!(
        "NUVO {current} does not pass its own signed list and no earlier NUVO does; install NUVO again from {RELEASES}."
    )
}

/// What the last look found, said once and then forgotten.
fn said(root: &Path, current: Version) -> Option<String> {
    let fresh = text(root, FRESH);
    if fresh.is_some() {
        forget(root, FRESH);
    }
    if fresh.as_deref().and_then(Version::parse) == Some(current) {
        forget(root, AVAILABLE);
        return Some(format!("NUVO {current} runs, and it is new."));
    }
    let version = Version::parse(&text(root, AVAILABLE)?)?;
    forget(root, AVAILABLE);
    (version > current).then(|| format!("NUVO {version} is there. Get it with: nuvo update"))
}

/// The look for a new version: at most once a day, at a start, in the background, and never in
/// the way of the chat or the run. Without a network it fails quickly and says nothing.
fn look(
    root: &Path,
    program: &Path,
    command: &Path,
    platform: &'static str,
    releases: &str,
    key: &str,
) -> Option<thread::JoinHandle<()>> {
    let now = seconds()?;
    // The day counts as looked once a look is done; a look that started is not started again
    // within the hour, also when it never finished.
    if recent(root, LOOKED, DAY, now) || recent(root, LOOKING, HOUR, now) {
        return None;
    }
    // The mark is written before the thread starts, so a start in between reads it.
    if !started(root, platform, now) {
        return None;
    }
    let mode = mode(root);
    let (root, program, command) = (root.to_owned(), program.to_owned(), command.to_owned());
    let (releases, key) = (releases.to_owned(), key.to_owned());
    thread::Builder::new()
        .name("nuvo-update".to_owned())
        .spawn(move || {
            let _ = run(
                &program,
                Action::Background(mode),
                &releases,
                &key,
                (&root, &command),
            );
            // The day counts as looked only once the look is done, not when it starts.
            if let Ok(mut store) = store::Store::open(&root, platform)
                && store.lock().is_ok()
                && let Some(done) = seconds()
            {
                let _ = store.record(LOOKED, &done.to_string());
            }
            // A finished look leaves the day mark; the start mark only covers the hour.
            forget(&root, LOOKING);
        })
        .ok()
}

/// Whether a mark is younger than `limit` seconds.
fn recent(root: &Path, name: &str, limit: u64, now: u64) -> bool {
    text(root, name)
        .and_then(|last| last.parse().ok())
        .is_some_and(|last: u64| now.saturating_sub(last) < limit)
}

/// The mark that a look has started. The look begins only when it can be written, so a start
/// within the hour after it starts no second look, not even when the first one never finished.
fn started(root: &Path, platform: &'static str, now: u64) -> bool {
    let Ok(mut store) = store::Store::open(root, platform) else {
        return false;
    };
    store.lock().is_ok() && store.record(LOOKING, &now.to_string()).is_ok()
}

fn seconds() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
}

/// A small sentence in the place: a file, and nothing else.
fn text(root: &Path, name: &str) -> Option<String> {
    let path = root.join(name);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > TEXT_LIMIT {
        return None;
    }
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_owned())
}

fn forget(root: &Path, name: &str) {
    let _ = fs::remove_file(root.join(name));
}

/// The choice how NUVO updates itself lies in NUVO's own place and nowhere else.
pub(super) fn mode(root: &Path) -> Mode {
    match text(root, CHOICE).as_deref() {
        Some("ask") => Mode::Ask,
        _ => Mode::ByItself,
    }
}

/// Writes the choice into the place; no file of a project and no variable can reach it.
pub(super) fn set_mode(root: &Path, mode: Mode) -> Result<Answer, Error> {
    let platform = PLATFORM.ok_or(Error::Unsupported)?;
    let mut store = store::Store::open(root, platform)?;
    store.lock()?;
    store.record(CHOICE, mode.name())?;
    Ok(Answer::success("mode", mode.chosen().to_owned()))
}

/// The same for the command: a NUVO that runs from its own place chooses, and so does one a person
/// put at the command, which looks by itself like it. The place is made for its choice.
pub(super) fn set_mode_for(program: &Path, mode: Mode) -> Answer {
    match store::places() {
        Ok((root, command)) => set_mode_at(program, mode, &root, &command),
        Err(error) => error.answer(),
    }
}

fn set_mode_at(program: &Path, mode: Mode, root: &Path, command: &Path) -> Answer {
    if !program.starts_with(root) && !hand_put(program, command) {
        return Error::OwnPlace.answer();
    }
    set_mode(root, mode).unwrap_or_else(Error::answer)
}

fn read(path: &Path) -> Option<Vec<u8>> {
    let limit = release::INDEX_LIMIT as u64;
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn read_package(file: &Path, asset: &release::Asset) -> Result<Vec<u8>, Error> {
    let meta = fs::symlink_metadata(file).map_err(|_| Error::NotGenuine)?;
    if !meta.is_file() || meta.len() > PACKAGE_LIMIT {
        return Err(Error::NotGenuine);
    }
    let package = fs::read(file).map_err(|_| Error::NotGenuine)?;
    if !format!("{:x}", sha2::Sha256::digest(&package)).eq_ignore_ascii_case(&asset.checksum) {
        return Err(Error::NotGenuine);
    }
    Ok(package)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Version([u64; 3], u64);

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

pub(super) fn probe(program: &Path) -> Option<Version> {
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
