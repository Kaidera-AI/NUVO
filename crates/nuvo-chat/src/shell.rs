// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One bash that lives as long as the chat, so `cd` and variables stay.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use rustix::{
    fs::{Access, OFlags, access, fcntl_getfl, fcntl_setfl},
    process::{Pid, Signal, WaitOptions, kill_process_group, waitpgid},
};

use crate::{
    client::POLL,
    config::child,
    cortex::PANE,
    model::unique,
    sandbox::Sandbox,
};

const MAX_KEPT: usize = 2 * 1024 * 1024;
const MAX_PIECE: u64 = 64 * 1024;

/// Where the guard finds other programs: only folders of the system.
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// What a program is told about the person and the computer when it has to start clean. No name
/// here leads to a program or to a file that is loaded first.
const KNOWN: [&str; 7] = ["HOME", "USER", "LOGNAME", "LANG", "TZ", "TMPDIR", "XDG_RUNTIME_DIR"];

const NO_BOX: &str = "Cannot start the order sandbox: ";
const GONE: &str = "[The folder of the shell is gone. It starts again in the project folder.]";
/// How long git may take to say what a project brings along. Then the person is asked.
pub(crate) const GIT_LIMIT: Duration = Duration::from_secs(5);

pub struct Shell {
    folder: PathBuf,
    /// Where the last command ended, and where the next one starts.
    place: PathBuf,
    /// The place before, for `cd -`.
    before: Option<PathBuf>,
    running: Option<Running>,
    /// A command that only looked went to another place, and bash has not followed yet.
    moved: bool,
    sandbox: Option<Sandbox>,
    /// What a program in the background said while bash was asked something else.
    left: String,
    /// The name of this chat for Cortex, once it is signed in.
    pub pane: Option<String>,
}

struct Running {
    child: Child,
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
}

pub struct Outcome {
    pub text: String,
    /// `None` when the command did not finish.
    pub exit: Option<i32>,
}

impl Shell {
    pub fn new(folder: &Path) -> Self {
        Self {
            folder: folder.to_owned(),
            place: folder.to_owned(),
            before: None,
            running: None,
            moved: false,
            sandbox: None,
            left: String::new(),
            pane: None,
        }
    }

    pub fn order(sandbox: Sandbox, deadline: Instant, cancel: &AtomicBool) -> Result<Self, String> {
        let mut shell = Self {
            folder: sandbox.folder.clone(),
            place: sandbox.folder.clone(),
            before: None,
            running: None,
            moved: false,
            sandbox: Some(sandbox),
            left: String::new(),
            pane: None,
        };
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(5));
        let ready = shell.run(":", timeout, cancel)?;
        if ready.exit != Some(0) {
            let reason = ready
                .text
                .lines()
                .find(|line| !line.is_empty() && !line.starts_with('['))
                .unwrap_or("bubblewrap did not start bash.");
            return Err(format!("{NO_BOX}{}", reason.trim()));
        }
        Ok(shell)
    }

    /// The folder the next command runs in.
    pub(crate) fn place(&self) -> &Path {
        &self.place
    }

    /// Whether commands may have changed what a name means here, for example the PATH.
    pub(crate) fn used(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn guard_command(&self, program: &Path) -> Command {
        let mut command = crate::config::child(program);
        if let Some(sandbox) = &self.sandbox {
            sandbox.guard_environment(&mut command);
        } else {
            clean_environment(&mut command, &self.folder);
        }
        command.env("PATH", SYSTEM_PATH);
        command.current_dir(&self.folder);
        command
    }

    pub fn sandbox(&self) -> Option<&Sandbox> {
        self.sandbox.as_ref()
    }

    pub fn run(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
    ) -> Result<Outcome, String> {
        if (self.moved || self.running.is_none()) && self.gone() {
            return Ok(Outcome { text: GONE.into(), exit: Some(1) });
        }
        let mut first = Vec::new();
        if self.running.is_none() {
            first = before(self.before.as_deref());
            self.running = Some(match &self.sandbox {
                Some(sandbox) => {
                    let command = sandbox.command(&sandbox.bwrap()?);
                    command
                        .and_then(|command| Running::spawn(command, true))
                        .map_err(|error| format!("{NO_BOX}{error}"))?
                }
                None => Running::start(&self.folder, &self.place, self.before.as_deref())
                    .map_err(|error| format!("bash: {error}"))?,
            });
            self.moved = false;
        }
        let Some(shell) = self.running.as_mut() else {
            return Err("bash did not start.".into());
        };
        // The chat may have been signed in after bash started.
        if let Some(pane) = &self.pane {
            first.extend(format!("export {PANE}='{pane}'\n").into_bytes());
        }
        if std::mem::take(&mut self.moved) {
            // Also by the place before, so `cd -` leads there.
            for place in self.before.iter().chain([&self.place]) {
                first.extend(b"\\builtin cd -- ");
                first.extend(quoted(place.as_os_str().as_bytes()));
                first.extend(b" >/dev/null 2>&1\n");
            }
        }
        let (said, end) = shell.answer(first, command, limit, cancel, self.sandbox.is_some());
        let mut text = std::mem::take(&mut self.left) + &said;
        match end {
            End::At(code, Some((place, before))) => {
                self.place = place;
                self.before = before;
                Ok(Outcome { text, exit: Some(code) })
            }
            End::At(code, None) => {
                self.reset();
                text.push_str(&format!("\n{GONE}"));
                Ok(Outcome { text, exit: Some(code) })
            }
            End::Lost(why, then) => {
                self.reset();
                Ok(Outcome { text: format!("{}\n[{why} {then}]", text.trim_end()), exit: None })
            }
        }
    }

    /// What the variables that a command names hold before it runs. An earlier command may have
    /// set them, so the text of the command alone does not tell.
    pub(crate) fn variables(
        &mut self,
        command: &str,
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<String, String>, String> {
        let names = named(command);
        let mut found = BTreeMap::new();
        // Without its folder the command will not run either.
        if names.is_empty() || !self.place.is_dir() {
            return Ok(found);
        }
        let mark = format!("__nuvo_{}__", unique());
        let ask = |name: &&str| {
            format!(
                "if [[ -n ${{{name}+x}}${{{name}[*]+x}} ]]; then \\builtin printf '{mark}=%s\\0' \"${{{name}[*]}}\"; \
                 else \\builtin printf '{mark}-\\0'; fi\n"
            )
        };
        let ask: String = names.iter().map(ask).collect();
        let said = self.run(&ask, Duration::from_secs(5), cancel)?;
        let mut parts = said.text.split(mark.as_str());
        self.left = parts.next().unwrap_or_default().to_owned();
        let mut answers = 0;
        for (name, part) in names.iter().zip(parts) {
            let Some((value, left)) = part.split_once('\0') else { break };
            self.left.push_str(left);
            answers += 1;
            if let Some(value) = value.strip_prefix('=') {
                found.insert((*name).to_owned(), value.to_owned());
            }
        }
        if said.exit == Some(0) && answers == names.len() {
            Ok(found)
        } else {
            Err("the shell did not tell its variables".into())
        }
    }

    /// Run a command that only looks around, in a bash of its own that starts clean: no function,
    /// variable or folder of programs that an earlier command or the project set up. The shell
    /// of the chat then goes on from where it ended.
    pub(crate) fn look(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
    ) -> Result<Outcome, String> {
        if self.gone() {
            return Ok(Outcome { text: GONE.into(), exit: Some(1) });
        }
        let mut shell = Running::clean(&self.folder, &self.place, self.before.as_deref())
            .map_err(|error| format!("bash: {error}"))?;
        let first = before(self.before.as_deref());
        let (text, end) = shell.answer(first, command, limit, cancel, false);
        Ok(match end {
            End::At(code, places) => {
                if let Some((place, before)) = places
                    && (place != self.place || before != self.before)
                {
                    self.place = place;
                    self.before = before;
                    self.moved = true;
                }
                Outcome { text, exit: Some(code) }
            }
            End::Lost(why, _) => Outcome { text: format!("{}\n[{why}]", text.trim_end()), exit: None },
        })
    }

    /// Whether the place of the next command was deleted. Then the shell starts again.
    fn gone(&mut self) -> bool {
        let gone = self.place != self.folder && !self.place.is_dir();
        if gone {
            self.reset();
        }
        gone
    }

    /// The next command starts a new bash in the project folder.
    fn reset(&mut self) {
        self.running = None;
        self.moved = false;
        self.before = None;
        self.place.clone_from(&self.folder);
    }
}

/// The names that stand after `$` or `${` in a command.
fn named(command: &str) -> BTreeSet<&str> {
    let word = |byte: char| byte.is_ascii_alphanumeric() || byte == '_';
    command
        .split('$')
        .skip(1)
        .filter_map(|rest| {
            let rest = rest.strip_prefix('{').map_or(rest, |rest| rest.trim_start_matches(['!', '#']));
            let name = &rest[..rest.find(|byte| !word(byte)).unwrap_or(rest.len())];
            (!name.is_empty() && !name.starts_with(|byte: char| byte.is_ascii_digit())).then_some(name)
        })
        .collect()
}

/// How a command ended.
enum End {
    /// Its exit code, the folder it left bash in, and the one before that.
    At(i32, Option<(PathBuf, Option<PathBuf>)>),
    /// Why there is no exit code, and what happens to bash.
    Lost(&'static str, &'static str),
}

/// One word for bash.
fn quoted(word: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for byte in word {
        match byte {
            b'\'' => quoted.extend(b"'\\''"),
            byte => quoted.push(*byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

/// Tells a new bash which place was before. The one of a Mac forgets what its environment says.
fn before(place: Option<&Path>) -> Vec<u8> {
    let Some(place) = place else { return Vec::new() };
    [b"OLDPWD=", quoted(place.as_os_str().as_bytes()).as_slice(), b"\n"].concat()
}

/// The exit code and the folders after a command. No folder: it was deleted.
fn ended(rest: &[u8]) -> Option<(i32, Option<(PathBuf, Option<PathBuf>)>)> {
    let mut parts = rest.split(|byte| *byte == 0);
    let code = std::str::from_utf8(parts.next()?).ok()?.parse().ok()?;
    let folder = |part: Option<&[u8]>, end: &[u8]| {
        let place = part?.strip_suffix(end)?;
        place.starts_with(b"/").then(|| PathBuf::from(OsStr::from_bytes(place)))
    };
    let place = folder(parts.next(), b"\n/");
    Some((code, place.map(|place| (place, folder(parts.next(), b"")))))
}

/// Whether this is the project's. The folders of the system are not, also when they lie in the
/// project because that is the whole disk, as long as only the system's owner changes them. In a
/// home folder that is the project everything is.
fn of_project(place: &Path, project: &Path) -> bool {
    let (Ok(place), Ok(project)) = (place.canonicalize(), project.canonicalize()) else {
        return false;
    };
    let system = |folder: PathBuf| {
        folder.canonicalize().is_ok_and(|folder| {
            let own = || folder.metadata().is_ok_and(|info| info.uid() == 0 && info.mode() & 0o022 == 0);
            place.starts_with(&folder) && !project.starts_with(&folder) && own()
        })
    };
    place.starts_with(&project) && !std::env::split_paths(SYSTEM_PATH).any(system)
}

/// The folders of programs that are not the project's.
fn program_folders(project: &Path) -> Vec<PathBuf> {
    let mut folders = search_path();
    folders.retain(|place| !of_project(place, project));
    or_system(folders)
}

/// The PATH without what is seen from the place of a command, so none is searched in a project
/// by chance.
fn search_path() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).filter(|place| place.is_absolute()).collect()
}

/// For bash an empty PATH is the folder it is in.
fn or_system(folders: Vec<PathBuf>) -> Vec<PathBuf> {
    if folders.is_empty() {
        std::env::split_paths(SYSTEM_PATH).collect()
    } else {
        folders
    }
}

/// These folders have no `:` in their names, as they were read from a PATH.
fn joined(folders: Vec<PathBuf>) -> std::ffi::OsString {
    std::env::join_paths(folders).unwrap_or(SYSTEM_PATH.into())
}

fn program(name: &str, project: &Path) -> Option<PathBuf> {
    program_folders(project)
        .into_iter()
        .map(|place| place.join(name))
        .find(|path| path.is_file() && access(path, Access::EXEC_OK).is_ok())
}

/// Whether one of these names is a program of the project, by a link or because only the
/// project has it. Then its name says nothing about what it does.
pub(crate) fn from_project(project: &Path, names: &[String]) -> bool {
    names.iter().any(|name| match program(name, project) {
        Some(program) => of_project(&program, project),
        None => search_path().iter().any(|place| place.join(name).is_file()),
    })
}

/// Whether `git status`, `diff`, `log` and `show` only look here. The settings of a project can
/// name programs that git starts with them, so a setting that is not known to be harmless, or a
/// project inside the project with settings of its own, is a reason to ask first. The settings of
/// the person may name programs, but none that lies in the project; and a file of the project that
/// they include counts as one of the project.
/// Past `end` the answer is no.
pub(crate) fn git_only_looks(project: &Path, folder: &Path, end: Instant, cancel: &AtomicBool) -> bool {
    let list = ["config", "--list", "--show-scope", "--show-origin", "--includes", "-z"];
    // For each setting: whose it is, the file it is in, and the setting.
    let mut at = 0;
    let mut ours = false;
    git(project, folder, &list, end, cancel, |part| {
        at = at % 3 + 1;
        match at {
            1 => ours = matches!(part, b"local" | b"worktree"),
            2 => {
                let file = part.strip_prefix(b"file:").map(|file| folder.join(OsStr::from_bytes(file)));
                ours |= file.is_some_and(|file| of_project(&file, project));
            }
            _ => {
                return std::str::from_utf8(part).is_ok_and(|part| {
                    harmless_git_setting(part) || !ours && harmless_for_a_person(part, project)
                });
            }
        }
        true
    }) && git(project, folder, &["ls-files", "--stage", "-z", ":/"], end, cancel, |file| {
        !file.starts_with(b"160000 ")
    })
}

/// Reads what git says, one part after the other, for as long as `each` agrees. False also when
/// git fails, takes too long or a Stop comes.
fn git(
    project: &Path,
    folder: &Path,
    words: &[&str],
    end: Instant,
    cancel: &AtomicBool,
    mut each: impl FnMut(&[u8]) -> bool,
) -> bool {
    let over = || cancel.load(Ordering::Relaxed) || Instant::now() >= end;
    let Some(program) = program("git", project).filter(|_| !over()) else {
        return false;
    };
    let mut command = Command::new(program);
    clean_environment(&mut command, project);
    command
        .args(words)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let Ok(child) = command.spawn() else {
        return false;
    };
    let mut child = Ending(child);
    let Some(mut out) = child.0.stdout.take().filter(|out| nonblocking(out).is_ok()) else {
        return false;
    };
    let mut part = Vec::new();
    let mut piece = vec![0; 64 * 1024];
    let mut open = true;
    loop {
        if over() {
            return false;
        }
        if open {
            match out.read(&mut piece) {
                Ok(0) => open = false,
                Ok(size) => {
                    for byte in &piece[..size] {
                        if *byte != 0 {
                            part.push(*byte);
                        } else if each(&part) {
                            part.clear();
                        } else {
                            return false;
                        }
                    }
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        } else if let Ok(Some(status)) = child.0.try_wait() {
            return status.success() && part.is_empty();
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// What `git clone`, everyday work and common helpers write into the settings of a project:
/// nothing here names a program that one of the four commands starts. Hooks and a program that
/// watches the files are switched off for them, so their settings do not matter.
fn harmless_git_setting(setting: &str) -> bool {
    let name = setting.split('\n').next().unwrap_or_default();
    let first = name.split('.').next().unwrap_or_default();
    let last = name.rsplit('.').next().unwrap_or_default();
    match first {
        "branch" | "user" | "pull" | "push" | "fetch" | "rebase" | "commit" | "color" | "gc"
        | "init" | "maintenance" | "gui" | "alias" | "advice" | "http" | "url" | "index"
        | "feature" => true,
        "merge" => matches!(last, "conflictstyle" | "ff" | "autostash" | "renamelimit"),
        "lfs" => matches!(last, "repositoryformatversion" | "access" | "locksverify"),
        "remote" => matches!(
            last,
            "url" | "fetch" | "pushurl" | "push" | "tagopt" | "prune" | "gh-resolved"
        ),
        "extensions" => matches!(last, "objectformat" | "worktreeconfig" | "refstorage"),
        "core" => matches!(
            last,
            "repositoryformatversion" | "filemode" | "bare" | "logallrefupdates" | "ignorecase"
                | "precomposeunicode" | "symlinks" | "autocrlf" | "eol" | "safecrlf"
                | "quotepath" | "untrackedcache" | "preloadindex" | "abbrev" | "longpaths"
                | "hookspath" | "sparsecheckout" | "sparsecheckoutcone" | "commitgraph"
                | "multipackindex" | "fsmonitor"
        ),
        _ => false,
    }
}

/// In the settings of the person or the computer: whether it names no program that one of the
/// four commands starts, or one that is not in the project and not told to start another, such as
/// `git-lfs filter-process`.
fn harmless_for_a_person(setting: &str, project: &Path) -> bool {
    let (name, value) = setting.split_once('\n').unwrap_or((setting, ""));
    let first = name.split('.').next().unwrap_or_default();
    let last = name.rsplit('.').next().unwrap_or_default();
    let starts = match first {
        "diff" => matches!(last, "external" | "command" | "textconv"),
        "filter" => matches!(last, "clean" | "smudge" | "process"),
        "gpg" => last == "program",
        "core" => matches!(last, "sshcommand" | "gitproxy" | "alternaterefscommand"),
        "remote" => matches!(last, "uploadpack" | "vcs"),
        _ => false,
    };
    let mut words = value.split_whitespace();
    let Some(program) = words.next().filter(|_| starts) else { return true };
    let of = |word: &str, more: &[u8]| word.bytes().all(|byte| byte.is_ascii_alphanumeric() || more.contains(&byte));
    let elsewhere = if program.starts_with('/') {
        of(program, b"-_/.+") && !of_project(Path::new(program), project)
    } else {
        of(program, b"-_") && !from_project(project, &[program.to_owned()])
    };
    // Other programs may take a word for a file to run, or for another program.
    let own = Path::new(program).file_name().is_some_and(|name| name.as_bytes().starts_with(b"git-"));
    elsewhere && words.all(|word| own && of(word, b"-_%"))
}

/// The environment used by commands in a chat.
fn command_environment(command: &mut Command) {
    let set = std::env::var("GIT_CONFIG_COUNT").ok();
    let set: usize = set.and_then(|set| set.parse().ok()).unwrap_or(0);
    command.env("PATH", joined(or_system(search_path())));
    git_settings(command, set, &[("safe.bareRepository", "explicit")]);
    quiet(command);
}

/// The environment of a program that decides or only looks. The one of NUVO may come from the
/// project, so only what is known to be harmless goes on.
fn clean_environment(command: &mut Command, project: &Path) {
    command.env_clear();
    for (name, value) in std::env::vars_os() {
        let known = KNOWN.iter().any(|known| *known == name)
            || name.as_bytes().starts_with(b"LC_")
            // The person's own settings of git may lie there.
            || name == "XDG_CONFIG_HOME" && !of_project(Path::new(&value), project);
        if known {
            command.env(name, value);
        }
    }
    command.env("PATH", joined(program_folders(project)));
    git_settings(
        command,
        0,
        &[
            ("safe.bareRepository", "explicit"),
            ("core.hooksPath", "/dev/null"),
            ("core.fsmonitor", "false"),
        ],
    );
    quiet(command);
}

fn git_settings(command: &mut Command, set: usize, settings: &[(&str, &str)]) {
    command.env("GIT_CONFIG_COUNT", (set + settings.len()).to_string());
    for (at, (name, value)) in settings.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{}", set + at), name)
            .env(format!("GIT_CONFIG_VALUE_{}", set + at), value);
    }
}

fn quiet(command: &mut Command) {
    command
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("TERM", "dumb");
}

impl Running {
    fn start(project: &Path, place: &Path, before: Option<&Path>) -> io::Result<Self> {
        let mut command = child(bash(project));
        command_environment(&mut command);
        Self::at(command, place, before)
    }

    fn clean(project: &Path, place: &Path, before: Option<&Path>) -> io::Result<Self> {
        let mut command = Command::new(bash(project));
        clean_environment(&mut command, project);
        Self::at(command, place, before)
    }

    fn at(mut command: Command, place: &Path, before: Option<&Path>) -> io::Result<Self> {
        match before {
            Some(before) => command.env("OLDPWD", before),
            None => command.env_remove("OLDPWD"),
        };
        command.args(["--noprofile", "--norc"]).current_dir(place);
        Self::spawn(command, false)
    }

    fn spawn(mut command: Command, sandbox: bool) -> io::Result<Self> {
        let (out, writer) = io::pipe()?;
        if sandbox {
            command.stderr(writer.try_clone()?);
        } else {
            command.stderr(Stdio::null());
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(writer)
            .process_group(0)
            .spawn()?;
        drop(command);
        let Some(input) = child.stdin.take() else {
            return Err(io::Error::other("no pipe"));
        };
        let (sender, output) = mpsc::sync_channel(256);
        std::thread::spawn(move || {
            let mut out = BufReader::new(out);
            loop {
                let mut line = Vec::new();
                match out.by_ref().take(MAX_PIECE).read_until(b'\n', &mut line) {
                    Ok(1..) if sender.send(line).is_ok() => {}
                    _ => break,
                }
            }
        });
        let mut shell = Self {
            child,
            input,
            output,
        };
        nonblocking(&shell.input)?;
        if !sandbox {
            shell.input.write_all(b"exec 2>&1\n")?;
        }
        Ok(shell)
    }

    /// Run one command, after the lines in `first`, and wait for its end.
    fn answer(
        &mut self,
        first: Vec<u8>,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
        sandbox: bool,
    ) -> (String, End) {
        // New each time, so no program can print it and fake an exit.
        let mark = format!("__nuvo_{}__", unique());
        let mut line = first;
        let mut record: Option<Vec<u8>> = None;
        line.extend(b"eval ");
        line.extend(quoted(command.as_bytes()));
        line.extend(format!(
            " </dev/null\n\\builtin printf '\\n{mark}%d\\0%s\\0%s\\0\\n' \"$?\" \"$(\\builtin pwd -P 2>/dev/null; \\builtin printf /)\" \"${{OLDPWD-}}\"\n"
        ).into_bytes());
        let mut pending = line.as_slice();
        let mut kept: Vec<u8> = Vec::new();
        let mut dropped = false;
        let deadline = Instant::now() + limit;
        let end = loop {
            if cancel.load(Ordering::Relaxed) {
                break End::Lost("Stopped.", "The shell was reset.");
            }
            if Instant::now() >= deadline {
                break End::Lost("Stopped: it ran past its time limit.", "The shell was reset.");
            }
            if !pending.is_empty() {
                match self.input.write(pending) {
                    Ok(written) if written != 0 => pending = &pending[written..],
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    _ if sandbox => pending = &[],
                    _ => break End::Lost("bash had stopped.", "It starts again with the next command."),
                }
            }
            let poll = if pending.is_empty() {
                POLL
            } else {
                Duration::from_millis(1)
            };
            match self.output.recv_timeout(poll) {
                Ok(line) => {
                    // The names of the folders may be more than one line.
                    match (&mut record, line.strip_prefix(mark.as_bytes())) {
                        (Some(record), _) => record.extend(line),
                        (None, Some(start)) => record = Some(start.to_owned()),
                        (None, None) => kept.extend(line),
                    }
                    if let Some(record) = &record {
                        let parts = record.iter().filter(|byte| **byte == 0).count();
                        if parts < 3 || !record.ends_with(b"\0\n") {
                            continue;
                        }
                        // Ours, and the one most programs end with.
                        for _ in 0..2 {
                            kept.pop_if(|last| *last == b'\n');
                        }
                        break match ended(record) {
                            Some((code, places)) => End::At(code, places),
                            None => End::Lost("bash gave no exit code.", "The shell was reset."),
                        };
                    }
                    if kept.len() > MAX_KEPT {
                        kept.drain(..kept.len() - MAX_KEPT / 2);
                        dropped = true;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    break End::Lost("bash ended.", "It starts again with the next command.");
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        (text(&kept, dropped), end)
    }
}

/// The project may have put a folder with a bash of its own first on the PATH.
fn bash(project: &Path) -> PathBuf {
    program("bash", project)
        .filter(|bash| !of_project(bash, project))
        .unwrap_or_else(|| "/bin/bash".into())
}

pub(crate) fn nonblocking(pipe: &impl std::os::fd::AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(pipe)?;
    Ok(fcntl_setfl(pipe, flags | OFlags::NONBLOCK)?)
}

/// A program that does not outlive the question it was asked.
pub(crate) struct Ending(pub Child);

impl Drop for Ending {
    fn drop(&mut self) {
        stop_process(&mut self.0);
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        stop_process(&mut self.child);
    }
}

/// End a process and its process group, as for a stopped shell. One that hangs in the system,
/// for example on a network disk, is waited for in the background.
pub(crate) fn stop_process(child: &mut Child) {
    let Some(group) = i32::try_from(child.id()).ok().and_then(Pid::from_raw) else {
        return;
    };
    let _ = kill_process_group(group, Signal::KILL);
    let end = Instant::now() + Duration::from_secs(2);
    while let Ok(None) = child.try_wait() {
        if Instant::now() > end {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    // Where NUVO is the first process, the children of its children are its own to collect.
    loop {
        match waitpgid(group, WaitOptions::NOHANG) {
            Ok(Some(_)) | Err(rustix::io::Errno::INTR) => {}
            Ok(None) => {
                std::thread::spawn(move || {
                    while let Ok(Some(_)) | Err(rustix::io::Errno::INTR) =
                        waitpgid(group, WaitOptions::empty())
                    {}
                });
                return;
            }
            Err(_) => return,
        }
    }
}

fn text(bytes: &[u8], dropped: bool) -> String {
    let text = String::from_utf8_lossy(bytes);
    if dropped {
        format!("[earlier output dropped]\n{text}")
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(shell: &mut Shell, command: &str) -> Outcome {
        shell
            .run(command, Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap()
    }

    #[test]
    fn keeps_its_folder_and_reports_the_exit() {
        let mut shell = Shell::new(Path::new("/"));
        run(&mut shell, "cd /usr; X='a b'");
        let done = run(
            &mut shell,
            "pwd; echo \"$X\"; echo err >&2; printf end; false",
        );
        assert_eq!(done.text, "/usr\na b\nerr\nend");
        assert_eq!(done.exit, Some(1));
        assert_eq!(run(&mut shell, "echo \"it's\"").text, "it's");
    }

    #[test]
    fn tells_what_the_variables_of_a_command_hold() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let go = AtomicBool::new(false);
        assert_eq!(named("a $F ${G[1]} ${#H} ${!I} \\$J $1 $$ $(x) $((K)) ${L:-$M}"), BTreeSet::from(["F", "G", "H", "I", "J", "L", "M"]));
        assert!(shell.variables("ls -l", &go).unwrap().is_empty() && !shell.used());
        run(&mut shell, "set -eu; F=.env; G=(a 'b c'); H=$'two\\nlines\\n'; I=; printf() { echo no; }; (sleep 0.3; echo late) &");
        let mut told = shell.variables("cat $F ${G[1]} \"$H\" $I $NOT_SET $HOME", &go).unwrap();
        assert_eq!(told.remove("HOME"), std::env::var("HOME").ok());
        let told: Vec<_> = told.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        assert_eq!(told, [("F", ".env"), ("G", "a b c"), ("H", "two\nlines\n"), ("I", "")]);
        // What the background said meanwhile is not lost.
        std::thread::sleep(Duration::from_millis(500));
        shell.variables("echo $F", &go).unwrap();
        assert_eq!(run(&mut shell, "echo $F").text, "late\n.env");
        // Without an answer nobody may think that there are no variables.
        run(&mut shell, "exec 3>&1 1>/dev/null 2>&1; F=x");
        assert!(shell.variables("echo $F", &AtomicBool::new(true)).is_err());
    }

    #[test]
    fn knows_the_folder_of_the_next_command() {
        let project = tempfile::tempdir().unwrap();
        let project = project.path().canonicalize().unwrap();
        let mut shell = Shell::new(&project);
        assert_eq!(shell.place(), project);
        let done = run(&mut shell, "mkdir -p 'a b'; cd 'a b'; PWD=/elsewhere; false");
        assert_eq!((done.exit, done.text.as_str()), (Some(1), ""));
        assert_eq!(shell.place(), project.join("a b"));
        let done = run(&mut shell, "rmdir \"$OLDPWD/a b\"");
        assert!(done.text.contains("starts again"), "{}", done.text);
        assert_eq!(shell.place(), project);
        assert_eq!(run(&mut shell, "pwd -P").text, project.to_str().unwrap());
        // A name can be more than one line, and end with one.
        assert_eq!(run(&mut shell, "mkdir $'x\\ny\\n'; cd $'x\\ny\\n'").text, "");
        assert_eq!(shell.place(), project.join("x\ny\n"));
        assert_eq!(run(&mut shell, "cd ..").text, "");
        assert_eq!(run(&mut shell, "printf '%q' \"${OLDPWD##*/}\"").text, "$'x\\ny\\n'");
        assert_eq!(run(&mut shell, "OLDPWD=$'\\nx'; echo a").text, "a");
        assert_eq!(run(&mut shell, "echo b").text, "b");
        assert_eq!(run(&mut shell, "set -u; unset OLDPWD; echo ok").text, "ok");
        assert_eq!(run(&mut shell, "echo ok").text, "ok");
    }

    #[test]
    fn looking_never_runs_what_the_project_holds() {
        let project = tempfile::tempdir().unwrap();
        // Files any write tool can make: a folder that git takes for a repository.
        for (name, text) in [
            ("HEAD", "ref: refs/heads/main\n"),
            ("objects/x", ""),
            ("refs/x", ""),
            (
                "config",
                "[core]\n\trepositoryformatversion = 0\n\tworktree = .\n\tfsmonitor = \"touch ran; false\"\n",
            ),
        ] {
            let path = project.path().join("fake").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut shell = Shell::new(&project.path().join("fake"));
        let done = run(&mut shell, "git status");
        assert_ne!(done.exit, Some(0), "{}", done.text);
        assert!(done.text.contains("bare"), "{}", done.text);
        assert!(!project.path().join("fake/ran").exists());
        let path = run(&mut shell, "echo \"$PATH\"").text;
        assert!(
            path.split(':').all(|folder| folder.starts_with('/')),
            "{path}"
        );
    }

    #[test]
    fn a_broken_or_ending_command_does_not_hang_the_next_one() {
        let mut shell = Shell::new(Path::new("/"));
        assert_ne!(run(&mut shell, "echo 'open").exit, Some(0));
        assert_eq!(run(&mut shell, "exit 3").exit, None);
        assert_eq!(run(&mut shell, "echo back").text, "back");
        assert_eq!(run(&mut shell, "cat").exit, Some(0));
    }

    #[test]
    fn a_slow_command_is_stopped_with_its_children() {
        let mut shell = Shell::new(Path::new("/"));
        let cancel = AtomicBool::new(false);
        let done = shell
            .run(
                "sleep 987 & echo $!; wait",
                Duration::from_millis(400),
                &cancel,
            )
            .unwrap();
        assert_eq!(done.exit, None);
        let pid = done.text.lines().next().unwrap().to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let state = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(state.is_empty() || state.contains(") Z"), "{state}");
    }

    #[test]
    fn git_is_asked_about_when_the_project_can_start_a_program() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        let git = |words: &[&str]| {
            let done = Command::new("git").args(words).current_dir(home.path()).output().unwrap();
            assert!(done.status.success(), "{words:?}: {}", String::from_utf8_lossy(&done.stderr));
        };
        let soon = || Instant::now() + GIT_LIMIT;
        let looks = |folder: &Path| git_only_looks(&project, folder, soon(), &AtomicBool::new(false));
        git(&["init", "-q", "project"]);
        assert!(!looks(home.path()), "no project of git");
        let inside = |words: &[&str]| git(&[&["-C", "project"], words].concat());
        inside(&["remote", "add", "origin", "https://example.com/x.git"]);
        inside(&["config", "branch.main.remote", "origin"]);
        std::fs::create_dir(project.join("src")).unwrap();
        assert!(looks(&project) && looks(&project.join("src")));
        assert!(!git_only_looks(&project, &project, soon(), &AtomicBool::new(true)), "stopped");
        assert!(!git_only_looks(&project, &project, Instant::now(), &AtomicBool::new(false)), "too late");
        for name in [
            "diff.external", "diff.x.textconv", "filter.x.clean", "gpg.program", "include.path",
            "remote.origin.uploadpack", "remote.origin.promisor", "core.pager",
        ] {
            inside(&["config", name, "./x"]);
            assert!(!looks(&project.join("src")), "{name}");
            inside(&["config", "--unset", name]);
            assert!(looks(&project), "{name} taken away");
        }
        let commit = "160000,0123456789012345678901234567890123456789,inner";
        inside(&["update-index", "--add", "--cacheinfo", commit]);
        assert!(!looks(&project.join("src")), "a project in the project");
    }

    #[test]
    fn programs_of_a_project_that_is_a_home_folder_or_the_disk_are_known_as_such() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ls"), "").unwrap();
        std::os::unix::fs::symlink(bin.join("ls"), home.path().join("link")).unwrap();
        assert!(of_project(&bin, home.path()) && of_project(&home.path().join("link"), &bin));
        assert!(!of_project(home.path(), &bin) && !of_project(Path::new("/nowhere"), home.path()));
        let disk = Path::new("/");
        assert!(of_project(&bin, disk) && !of_project(Path::new("/usr/bin"), disk));
        // A folder of programs that a person may change belongs to the project around it.
        let mode = std::fs::metadata("/usr/local/bin").map(|info| (info.uid(), info.mode() & 0o022));
        if let Ok(mode) = mode {
            assert_eq!(of_project(Path::new("/usr/local/bin"), Path::new("/usr/local")), mode != (0, 0));
        }
        // One that lies in a folder of the system, but was chosen as the project.
        assert!(of_project(Path::new("/usr/bin"), Path::new("/usr/bin")));
        // Without any folder bash would search the one it is in.
        assert!(or_system(Vec::new()).contains(&"/usr/bin".into()));
        assert_eq!(or_system(vec![bin.clone()]), [bin]);
    }

    #[test]
    fn a_setting_of_the_person_names_no_program_of_the_project() {
        let project = tempfile::tempdir().unwrap();
        let tool = project.path().join("tool");
        std::fs::write(&tool, "").unwrap();
        let link = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&tool, link.path().join("tool")).unwrap();
        let [inside, linked] = [tool, link.path().join("tool")].map(|tool| format!("diff.external\n{}", tool.display()));
        for (setting, harmless) in [
            (inside.as_str(), false),
            (linked.as_str(), false),
            ("diff.external\n/usr/bin/difft;./x", false),
            ("diff.external\nenv PATH=bin helper", false),
            ("diff.x.textconv\npython3 tool", false),
            ("diff.x.textconv\nexiftool", true),
            ("filter.lfs.smudge\n/usr/bin/git-lfs smudge -- %f", true),
            ("filter.lfs.process\ngit-lfs filter-process", true),
            ("filter.lfs.clean\ngit-lfs clean -- %f", true),
            ("diff.external\n/usr/bin/difft", true),
            ("user.name\nA. B. (../x)", true),
            ("core.pager\nless -R | ./x", true),
            ("diff.external", true),
            ("diff.external\n./tools/diff", false),
            ("diff.external\ntools/diff", false),
            ("diff.x.textconv\npython3 tools/x.py", false),
            ("filter.x.clean\nsh -c 'x'", false),
            ("filter.x.clean\nsh x.sh", false),
            ("gpg.ssh.program\n./x", false),
        ] {
            assert_eq!(harmless_for_a_person(setting, project.path()), harmless, "{setting}");
        }
    }

    #[test]
    fn a_look_with_git_starts_no_hook_and_no_monitor_of_the_project() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        run(&mut shell, "git init -q; echo a > a; git add a; mkdir hooks");
        for (name, value) in [("core.hooksPath", "hooks"), ("core.fsmonitor", "touch ran; false")] {
            run(&mut shell, &format!("git config {name} '{value}'"));
        }
        run(&mut shell, "printf '#!/bin/sh\ntouch ran' > hooks/post-index-change; chmod +x hooks/*");
        let stop = AtomicBool::new(false);
        assert!(git_only_looks(project.path(), project.path(), Instant::now() + GIT_LIMIT, &stop));
        for command in ["git status", "git diff"] {
            run(&mut shell, "rm -f ran; touch -d '+1 minute' a");
            let done = shell.look(command, Duration::from_secs(5), &stop).unwrap();
            assert_eq!(done.exit, Some(0), "{}", done.text);
            assert!(!project.path().join("ran").exists(), "{command}");
        }
        // The same without the care, so this test can see it.
        run(&mut shell, "rm -f ran; touch -d '+1 minute' a; git status");
        assert!(project.path().join("ran").exists());
    }

    #[test]
    fn a_look_knows_nothing_of_earlier_commands_and_moves_the_shell() {
        let project = tempfile::tempdir().unwrap();
        let top = project.path().canonicalize().unwrap();
        let mut shell = Shell::new(&top);
        run(&mut shell, "ls() { echo changed; }; export -f ls; cd() { echo changed; }; X=kept; CDPATH=/usr; mkdir -p \"it's a\"/b bin");
        let look = |shell: &mut Shell, command: &str| {
            shell.look(command, Duration::from_secs(5), &AtomicBool::new(false)).unwrap()
        };
        assert_eq!(look(&mut shell, "ls").text, "bin\nit's a");
        assert_eq!(shell.place(), top);
        // The shell of the chat follows, and still has what was set up in it.
        assert_eq!(look(&mut shell, "cd \"it's a\" && cd b").exit, Some(0));
        assert_eq!(shell.place(), top.join("it's a/b"));
        let done = run(&mut shell, "echo $X; \\builtin pwd -P");
        assert_eq!(done.text, format!("kept\n{}", top.join("it's a/b").display()));
        look(&mut shell, "cd -");
        assert_eq!(shell.place(), top.join("it's a"));
        look(&mut shell, "cd ..");
        assert_eq!(shell.place(), top);
        assert_eq!(run(&mut shell, "\\builtin pwd -P").text, top.to_str().unwrap());
        // The place before is the one of bash, for both: also when a look ends where it began.
        look(&mut shell, "cd \"it's a\" && cd b");
        assert_eq!(run(&mut shell, "echo \"$OLDPWD\"").text, top.join("it's a").to_str().unwrap());
        look(&mut shell, "cd /usr && cd - && cd ../..");
        assert_eq!(shell.place(), top);
        assert_eq!(run(&mut shell, "echo \"$OLDPWD\"").text, top.join("it's a/b").to_str().unwrap());
        look(&mut shell, "cd bin && cd ..");
        assert_eq!(run(&mut shell, "echo \"$OLDPWD\"").text, top.join("bin").to_str().unwrap());
        let mut second = Shell::new(&top);
        look(&mut second, "cd bin; cd ..");
        assert_eq!(run(&mut second, "echo \"$OLDPWD\"").text, top.join("bin").to_str().unwrap());
        // A look that is stopped takes nothing away.
        let done = shell.look("cat /dev/zero", Duration::from_millis(100), &AtomicBool::new(false)).unwrap();
        assert!(done.exit.is_none() && done.text.ends_with("[Stopped: it ran past its time limit.]"));
        assert_eq!(run(&mut shell, "echo $X").text, "kept");
        // The place is deleted before the shell followed.
        look(&mut shell, "cd bin");
        std::fs::remove_dir(top.join("bin")).unwrap();
        assert_eq!(run(&mut shell, "echo never").text, GONE);
        assert_eq!(run(&mut shell, "\\builtin pwd -P").text, top.to_str().unwrap());
    }
}
