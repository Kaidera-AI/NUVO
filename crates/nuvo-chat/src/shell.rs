// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One bash that lives as long as the chat, so `cd` and variables stay.

use std::{
    borrow::BorrowMut,
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant, SystemTime},
};

use rustix::{
    fs::{Access, OFlags, access, fcntl_getfl, fcntl_setfl},
    process::{
        Pid, Signal, WaitId, WaitIdOptions, WaitOptions, kill_process_group, setsid, waitid,
        waitpgid,
    },
};
use serde_json::{Value, json};

use crate::{
    client::{POLL, log, utc},
    config::{Config, child},
    cortex::PANE,
    files,
    model::unique,
    process::{SpawnLocked, pipe},
    sandbox::{Sandbox, SecretPaths, Span, disk_now},
    store::output::OutputDir,
};

mod output;
use output::{Capture, Source};
pub(crate) use output::{MOST_BEFORE_HOST, without_address_secrets};

mod processes;
use processes::Interruption;
pub(crate) use processes::Left;

const MAX_KEPT: usize = 2 * 1024 * 1024;
const MAX_PIECE: u64 = 64 * 1024;
/// How many pieces of output wait until NUVO reads them, at most.
const QUEUE: usize = 256;
/// How long NUVO waits for output after the end of the shell, when a program that left its group
/// still holds the pipe.
const LAST_OUTPUT: Duration = Duration::from_millis(500);
/// Room for the shell's final status and exit code.
const STATUS_BYTES: usize = 128;

/// Where the guard finds other programs: only folders of the system.
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// What a program is told about the person and the computer when it has to start clean. No name
/// here leads to a program or to a file that is loaded first.
const KNOWN: [&str; 7] = [
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TZ",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
];

const NO_BOX: &str = "Cannot start the order sandbox: ";
const NO_BASH: &str = "bash did not start in it.";
const SILENT_BOX: &str =
    "bash did not start in it in time. The computer may be very busy; try again.";
const BOX_FIRST: Duration = Duration::from_secs(10);
/// A busy Mac needed more than 5 seconds for the first bash.
const BOX_START: Duration = Duration::from_secs(30);
const MAX_SILENT_BOXES: usize = 100;
const GONE: &str = "[The folder of the shell is gone. It starts again in the project folder.]";
const AGAIN: &str =
    "[The shell ended. The next one starts here, with the exported variables only.]";
const PRIVATE_FILE_RESET: &str = "[A private file of this project changed. The shell was reset before this command: its variables and folder are lost.]";
const PRIVATE_FILE_ADDED: &str = "[A new private file is hidden. The shell was reset before this command: its variables and folder are lost.]";
pub(crate) const PRIVATE_FILE_REPLACED: &str = "[A private file of this project changed while this command ran. NUVO ended the command and shows nothing of its output. The shell was reset: its variables and folder are lost. Run the command again.]";
/// How long git may take to say what a project brings along. Then the person is asked.
pub(crate) const GIT_LIMIT: Duration = Duration::from_secs(5);
pub(crate) const MAX_TIMEOUT: u64 = 3600;
const SLOW_COMMAND: Duration = Duration::from_secs(60);
/// The clock of a disk goes in steps, so a file may look this much older than it is.
pub(crate) const CLOCK_STEP: Duration = Duration::from_millis(10);
const TERM_GRACE: Duration = Duration::from_millis(150);
/// How long NUVO looks after a command's time limit until the programs it started are gone
/// and Bash has answered; only then is the shell kept. A busy computer needs a few seconds for
/// that, and a shell given up here costs the person their variables and folder.
const RECOVER_LIMIT: Duration = Duration::from_secs(5);
const JOB_NAME_LIMIT: usize = 80;
const MAX_REPORTED_JOBS: usize = 5;
/// Asked like a variable: how bash reads patterns now. `shopt -p` answers in every bash, but the
/// one of a Mac has no `BASHOPTS`.
pub(crate) const PATTERNS: &str = "$__nuvo_patterns";
pub(crate) const ORDINARY_PATTERNS: &str =
    "shopt -u dotglob\nshopt -u nocaseglob\nshopt -u extglob";
/// So often NUVO hides what is new before a command, and makes a box for it.
pub(crate) const MOST_BOXES: usize = 3;
pub(crate) const PRIVATE_FILES_CHANGE: &str = "NUVO did not run this, because private files of the project kept changing while NUVO hid them. Try again when no other program changes them.";
const COMMAND_FD: u8 = 85;
const OPEN_SHELL_FDS: &[u8] = b"exec 83<&- 84<&- 85<&-; exec 2>&1 83<&0 84>&1\n";
/// What a command runs inside, so that the signal trap has a frame to return from.
pub(crate) const FRAME: &str = "eval ' \\builtin unset __nuvo_command; '\"$__nuvo_command\"";
const TIMED_OUT: i32 = 124;
const LOOK_TIMEOUT: &str = "[Stopped: it ran past its time limit.]";

#[cfg(test)]
thread_local! {
    static SLOW_COMMAND_TEST: std::cell::Cell<Duration> = const { std::cell::Cell::new(SLOW_COMMAND) };
    static BOX_TEST: std::cell::RefCell<tests::BoxTest> = std::cell::RefCell::new(tests::BoxTest::default());
    static SILENT_BOXES: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(not(test))]
static SILENT_BOXES: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn test_slow_command(after: Duration) {
    SLOW_COMMAND_TEST.set(after);
}

fn slow_command() -> Duration {
    #[cfg(test)]
    {
        SLOW_COMMAND_TEST.get()
    }
    #[cfg(not(test))]
    {
        SLOW_COMMAND
    }
}

fn with_silent_boxes<T>(edit: impl FnOnce(&mut Vec<Value>) -> T) -> T {
    #[cfg(test)]
    return SILENT_BOXES.with_borrow_mut(edit);
    #[cfg(not(test))]
    edit(&mut crate::client::lock(&SILENT_BOXES))
}

pub(crate) fn silent_boxes() -> Vec<Value> {
    with_silent_boxes(std::mem::take)
}

fn record_silent_box(at: SystemTime, waited: Duration, replaced: bool) {
    let at = utc(at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_secs()));
    let seconds = (waited.as_secs_f64() * 10.0).round() / 10.0;
    let action = if replaced {
        "NUVO ended it and started a new one before any work."
    } else {
        "NUVO ended it."
    };
    with_silent_boxes(|boxes| {
        if boxes.len() < MAX_SILENT_BOXES {
            boxes.push(json!({"at": at, "seconds": seconds, "replaced": replaced}));
        }
    });
    log(&format!(
        "{at} A closed box gave no sign of life for {seconds:.1} seconds. {action}"
    ));
}

pub struct Shell {
    folder: PathBuf,
    /// Where the last command ended, and where the next one starts.
    place: PathBuf,
    /// The place before, for `cd -`.
    before: Option<PathBuf>,
    running: Option<Running>,
    /// Processes observed while this chat's shell was running.
    recorded: Vec<Left>,
    /// How many of them were in a shell that was reset since. They are over, or about to end.
    reset: usize,
    /// A command that only looked went to another place, and bash has not followed yet.
    moved: bool,
    sandbox: Option<Arc<Sandbox>>,
    deadline: Option<Instant>,
    output: Option<Arc<OutputDir>>,
    /// What a program in the background said while bash was asked something else.
    left: String,
    /// The name of this chat for Cortex, once it is signed in.
    pub pane: Option<String>,
}

pub(crate) fn collect_background(
    background: &mut Vec<String>,
    commands: Vec<String>,
    config: &Config,
) {
    for command in commands {
        if background.len() == MAX_REPORTED_JOBS {
            break;
        }
        background.push(job_name(&command, config));
    }
}

/// A command in one line, as a person and a model may see it.
fn job_name(command: &str, config: &Config) -> String {
    let clean = config.accounts.redact(output::plain_job(command));
    let words = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let words = config.accounts.redact(words);
    words.chars().take(JOB_NAME_LIMIT).collect()
}

/// The command without the way into the project folder that many models write first. In a list
/// it takes the place of what the program is.
fn without_place<'a>(command: &'a str, folder: &Path) -> &'a str {
    let place = folder.to_string_lossy();
    [
        format!("cd {place} && "),
        format!("cd '{place}' && "),
        format!("cd \"{place}\" && "),
    ]
    .iter()
    .find_map(|way| command.trim_start().strip_prefix(way.as_str()))
    .unwrap_or(command)
}

struct Running {
    child: Child,
    private_files: SecretPaths,
    /// Where it is, to start it again from within. The one for a look ends.
    bash: Option<PathBuf>,
    /// The file with `FRAME`, where bash cannot make one by itself.
    frame: Option<PathBuf>,
    /// It does not know yet what to do at its end.
    fresh: bool,
    stopped: bool,
    input: ChildStdin,
    output: Receiver<Vec<u8>>,
    jobs: Jobs,
    /// Whether this bash knows the time, and so can say when a command was over.
    clock: bool,
    trap_echoes: [Vec<u8>; 2],
    /// Whether the person's commands run with `set -x` and `set -v`, by these letters. Bash has
    /// both off for the lines of NUVO in between.
    trace: String,
    /// How the command before ended.
    last: i32,
    #[cfg(test)]
    silent: bool,
}

#[derive(Default)]
struct Jobs {
    names: BTreeMap<i32, String>,
    /// Jobs that a Bash which restarted with exec can no longer report.
    inherited: BTreeMap<i32, String>,
    uncertain: bool,
}

impl Jobs {
    fn name(&self, pid: i32) -> Option<&str> {
        self.names
            .get(&pid)
            .or_else(|| self.inherited.get(&pid))
            .map(String::as_str)
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.inherited.is_empty()
    }
}

struct Recovery {
    until: Instant,
    sweep: Instant,
    interruption: Option<Interruption>,
}

pub struct Outcome {
    pub text: String,
    /// `None` when the command did not finish.
    pub exit: Option<i32>,
    pub(crate) started: bool,
    pub(crate) elapsed: Option<Duration>,
    source: Source,
}

impl Outcome {
    fn gone() -> Self {
        Self {
            text: GONE.into(),
            exit: Some(127),
            started: false,
            elapsed: None,
            source: Source::Inline,
        }
    }

    pub(crate) fn ran_none(&mut self) -> bool {
        let ran_none = crate::fusion::twice::ran_none;
        match &mut self.source {
            Source::Inline => ran_none(&self.text),
            Source::Saved(file) => {
                use std::io::Seek;
                let mut text = String::new();
                file.rewind()
                    .and_then(|()| {
                        file.take(output::MAX_FILE as u64 + 1)
                            .read_to_string(&mut text)
                    })
                    .is_ok()
                    && text.len() <= output::MAX_FILE
                    && ran_none(&text)
            }
            Source::Cut => false,
        }
    }
}

impl Shell {
    pub fn new(folder: &Path) -> Self {
        Self {
            folder: folder.to_owned(),
            place: folder.to_owned(),
            before: None,
            running: None,
            recorded: Vec::new(),
            reset: 0,
            moved: false,
            sandbox: None,
            deadline: None,
            output: None,
            left: String::new(),
            pane: None,
        }
    }

    pub fn order(sandbox: Sandbox, deadline: Instant, cancel: &AtomicBool) -> Result<Self, String> {
        let bash_unavailable = sandbox.bash_unavailable().is_some();
        let mut shell = Self::new(&sandbox.folder);
        shell.sandbox = Some(Arc::new(sandbox));
        shell.deadline = Some(deadline);
        if !bash_unavailable {
            shell.start_box(cancel)?;
        }
        // The copy deadline only limits making it.
        if shell.in_copy() {
            shell.deadline = None;
        }
        Ok(shell)
    }

    fn start_box(&mut self, cancel: &AtomicBool) -> Result<(), String> {
        let (first, second) = (BOX_FIRST, BOX_START);
        #[cfg(test)]
        let (first, second) = BOX_TEST
            .with_borrow(|test| test.waits())
            .unwrap_or((first, second));
        let deadline = self.deadline;
        let check_stop = || {
            if cancel.load(Ordering::Relaxed) {
                Err(format!("{NO_BOX}{NO_BASH}"))
            } else if deadline.is_some_and(|end| Instant::now() >= end) {
                Err(format!("{NO_BOX}{SILENT_BOX}"))
            } else {
                Ok(())
            }
        };
        let mut replacing = None;
        for (retry, wait) in [(false, first), (true, second)] {
            let shell = self.spawn_box(retry, check_stop);
            if let Some((at, waited)) = replacing.take() {
                record_silent_box(at, waited, shell.is_ok());
            }
            let mut shell = shell?;
            #[cfg(test)]
            BOX_TEST.with_borrow_mut(|test| test.started(&mut shell));
            let started = Instant::now();
            let until = started + wait;
            let until = deadline.unwrap_or(until).min(until);
            let (said, _, end, _) =
                shell.answer(Vec::new(), ":", Wait::Bash(until), cancel, true, None);
            if matches!(end, End::At(0, Some(_), false)) {
                self.running = Some(shell);
                return Ok(());
            }
            let (at, waited) = (SystemTime::now(), started.elapsed());
            let silent = matches!(end, End::TimedOut | End::NoInput(_));
            drop(shell);
            self.reset();
            // Words alone, perhaps a warning, are no sign that bash is ready.
            if !retry && check_stop().is_ok() {
                if silent {
                    replacing = Some((at, waited));
                    continue;
                }
                if matches!(end, End::Stale) {
                    continue;
                }
            }
            if silent {
                record_silent_box(at, waited, false);
            }
            if let Some(reason) = said
                .lines()
                .find(|line| !line.is_empty() && !line.starts_with('['))
            {
                return Err(format!("{NO_BOX}{}", reason.trim()));
            }
            return Err(match end {
                End::TimedOut => format!("{NO_BOX}{SILENT_BOX}"),
                End::NoInput(error) => format!("{NO_BOX}{error}"),
                End::Stale => {
                    format!("{NO_BOX}a private file changed while the box was starting. Try again.")
                }
                _ => format!("{NO_BOX}{NO_BASH}"),
            });
        }
        Err(format!("{NO_BOX}{SILENT_BOX}"))
    }

    fn spawn_box(
        &mut self,
        retry: bool,
        check_stop: impl Fn() -> Result<(), String>,
    ) -> Result<Running, String> {
        check_stop()?;
        let sandbox = self.sandbox.as_mut().ok_or(NO_BASH)?;
        if retry || Arc::strong_count(sandbox) > 1 {
            // A fresh shell may share the order's box before starting Bash.
            *sandbox = Arc::new(sandbox.renew()?);
        }
        #[cfg(all(test, target_os = "linux"))]
        if BOX_TEST.with_borrow(|test| test.without_bwrap()) {
            let mut shell = Running::start(&self.folder, &self.folder, None)
                .map_err(|error| format!("{NO_BOX}{error}"))?;
            if let Some(secrets) = sandbox.order_secrets() {
                shell.private_files = secrets
                    .snapshot()
                    .map_err(|error| format!("{NO_BOX}{error}"))?;
            }
            return Ok(shell);
        }
        let (command, private_files) = sandbox
            .command_with_secrets(&sandbox.launcher()?)
            .map_err(|error| format!("{NO_BOX}{error}"))?;
        check_stop()?;
        let mut shell =
            Running::spawn(command, true).map_err(|error| format!("{NO_BOX}{error}"))?;
        shell.frame = sandbox.frame();
        shell.private_files = private_files;
        Ok(shell)
    }

    /// The folder the next command runs in.
    pub(crate) fn place(&self) -> &Path {
        &self.place
    }

    /// The same, as bash names it after each command: the real folder. The app may name the project
    /// by a link. In a box the paths are its own, and are left alone.
    pub(crate) fn real_place(&self) -> PathBuf {
        if self.sandbox.is_none()
            && let Ok(real) = self.place.canonicalize()
        {
            return real;
        }
        self.place.clone()
    }

    /// Whether commands may have changed what a name means here, for example the PATH.
    pub(crate) fn used(&self) -> bool {
        self.running.is_some()
    }

    pub(crate) fn guard_command(&self, program: &Path) -> Command {
        let mut command = crate::config::child(program);
        clean_environment(&mut command, &self.folder);
        if let Some(sandbox) = &self.sandbox {
            sandbox.guard_environment(&mut command);
        }
        command.env("PATH", SYSTEM_PATH);
        command.current_dir(
            self.sandbox()
                .map_or(self.folder.as_path(), Sandbox::host_folder),
        );
        command
    }

    pub fn sandbox(&self) -> Option<&Sandbox> {
        self.sandbox.as_deref()
    }

    /// Start from the order's folder and environment, without the model's shell state.
    pub(crate) fn fresh_order(&self) -> Self {
        let mut shell = Self::new(&self.folder);
        shell.sandbox.clone_from(&self.sandbox);
        shell.deadline = self.deadline;
        shell
    }

    pub(crate) fn beside(&self) -> Result<Self, String> {
        let mut shell = Self::new(&self.folder);
        shell.sandbox = self
            .sandbox()
            .map(Sandbox::beside)
            .transpose()?
            .map(Arc::new);
        shell.deadline = self.deadline;
        Ok(shell)
    }

    pub fn run(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
    ) -> Result<Outcome, String> {
        self.run_with(command, limit, cancel, None)
    }

    #[cfg(test)]
    fn run_redacting(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
        redact: Option<&dyn Fn(String) -> String>,
    ) -> Result<Outcome, String> {
        let capture = Capture::new(None, &[], files::MAX_BYTES).with_job_redactor(redact);
        self.run_with(command, limit, cancel, Some(capture))
    }

    pub(crate) fn tool(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
        looks: bool,
        secrets: &[&str],
    ) -> Result<Outcome, String> {
        if self.sandbox.is_none() && self.output.is_none() {
            self.output = OutputDir::new(&self.folder, |_| true).ok().map(Arc::new);
        }
        let output = self
            .sandbox()
            .and_then(|sandbox| sandbox.output.clone())
            .or_else(|| self.output.clone());
        let capture = Capture::new(output.as_deref(), secrets, files::MAX_BYTES - STATUS_BYTES);
        if looks {
            self.look_with(command, limit, cancel, Some(capture))
        } else {
            self.run_with(command, limit, cancel, Some(capture))
        }
    }

    fn run_with(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
        mut capture: Option<Capture<'_>>,
    ) -> Result<Outcome, String> {
        let mut reset = self.changed_secrets()?;
        if reset.is_some() {
            self.reset();
            self.left.clear();
        }
        let mut first = Vec::new();
        let mut boxes = 0;
        let started = loop {
            if (self.moved || self.running.is_none()) && self.gone() {
                return Ok(Outcome::gone());
            }
            if self.running.is_none() {
                first = before(self.before.as_deref());
                if self.sandbox.is_some() {
                    boxes += 1;
                    self.start_box(cancel)?;
                } else {
                    self.running = Some(
                        Running::start(&self.folder, &self.place, self.before.as_deref())
                            .map_err(|error| format!("bash: {error}"))?,
                    );
                }
                self.moved = false;
            }
            let bash = self.running.as_ref().filter(|shell| shell.bash.is_some());
            let started = bash.map(|shell| {
                let until = Instant::now() + limit.min(GIT_LIMIT);
                processes::CommandStart::new(Pid::from_child(&shell.child), until, cancel)
            });
            #[cfg(all(test, target_os = "linux"))]
            BOX_TEST.with_borrow_mut(|test| test.before_the_command());
            // The last look before the command. What came meanwhile is hidden first, by a new box:
            // nobody can take back what a command has read.
            let Some(changed) = self.changed_secrets()? else {
                break started;
            };
            if boxes == 0 {
                reset = Some(changed);
                self.left.clear();
            }
            self.reset();
            if boxes == MOST_BOXES {
                return Err(PRIVATE_FILES_CHANGE.into());
            }
        };
        // Programs of an order that still run may make a private file at any time.
        let background = self.background_running();
        let Some(shell) = self.running.as_mut() else {
            return Err("bash did not start.".into());
        };
        if !shell.private_files.is_empty()
            && let Some(capture) = &mut capture
        {
            capture.defer_file();
        }
        // The chat may have been signed in after bash started.
        if let Some(pane) = &self.pane {
            first.extend(format!("export {PANE}='{pane}'\n").into_bytes());
        }
        if std::mem::take(&mut self.moved) {
            // Also by the place before, so `cd -` leads there.
            for place in self.before.iter().chain([&self.place]) {
                first.extend(b"\\builtin cd -- ");
                first.extend(quoted(place.as_os_str().as_bytes()));
                first.extend(b" >/dev/null 2>&1 || \\builtin :\n");
            }
        }
        if let Some(capture) = &mut capture {
            capture.push(std::mem::take(&mut self.left).as_bytes());
        }
        let observed = Cell::new(Ok(0));
        // Saving takes a moment. A private file that changes in it is not the command's.
        let began = shell.private_files.hidden();
        let ended = |mut span: Span| {
            if background {
                span.began = SystemTime::UNIX_EPOCH;
            }
            let hidden = self
                .sandbox
                .as_ref()
                .map_or(Ok(began), |sandbox| sandbox.observe_ended(span));
            let more = hidden.as_ref().is_ok_and(|hidden| *hidden != began);
            observed.set(hidden);
            more
        };
        let (said, source, end, elapsed) = shell.answer(
            first,
            command,
            Wait::Command(limit, started, &ended),
            cancel,
            self.sandbox.is_some(),
            capture,
        );
        let boxed = self.sandbox.is_some();
        #[cfg(all(test, target_os = "linux"))]
        let boxed = boxed && !BOX_TEST.with_borrow(|test| test.without_bwrap());
        let left = std::mem::take(&mut self.left);
        let mut text = if matches!(end, End::Stale) {
            said
        } else {
            let found = processes::left(Pid::from_child(&shell.child), boxed, &shell.jobs);
            for process in found {
                if !self.recorded.iter().any(|old| old.is(&process)) {
                    self.recorded.push(process);
                }
            }
            if let Some(reset) = reset {
                format!("{reset}\n{left}{said}")
            } else {
                left + &said
            }
        };
        let exit = match end {
            End::At(code, Some((place, before)), again) => {
                self.place = place;
                self.before = before;
                if again {
                    self.moved = true;
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(AGAIN);
                }
                Some(code)
            }
            End::At(code, None, _) => {
                self.reset();
                text.push_str(&format!("\n{GONE}"));
                Some(code)
            }
            End::Lost(why, then, exit) => {
                self.reset();
                text = format!("{}\n[{why} {then}]", text.trim_end());
                exit
            }
            End::Interrupted((place, before)) => {
                self.place = place;
                self.before = before;
                None
            }
            End::Stale | End::TimedOut | End::NoInput(_) => {
                self.reset();
                None
            }
        };
        observed.into_inner()?;
        Ok(Outcome {
            text,
            exit,
            started: true,
            elapsed,
            source,
        })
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
        if names.is_empty() || !self.in_copy() && !self.place.is_dir() {
            return Ok(found);
        }
        let mark = format!("__nuvo_{}__", unique());
        let ask = |name: &&str| {
            if *name == &PATTERNS[1..] {
                return format!(
                    "\\builtin printf '{mark}=%s\\0' \"$(\\builtin shopt -p dotglob nocaseglob extglob 2>/dev/null)\"\n"
                );
            }
            format!(
                "if [[ -n ${{{name}+x}}${{{name}[*]+x}} ]]; then \\builtin printf '{mark}=%s\\0' \"${{{name}[*]}}\"; \
                 else \\builtin printf '{mark}-\\0'; fi\n"
            )
        };
        let ask: String = names.iter().map(ask).collect();
        // This question is not the person's, so it leaves their tracing and last status alone.
        let state = self.running.as_mut().map(|running| {
            (
                running.child.id(),
                std::mem::take(&mut running.trace),
                running.last,
            )
        });
        let said = self.run(&ask, Duration::from_secs(5), cancel)?;
        if let (Some(running), Some((old, trace, last))) = (&mut self.running, state)
            && running.child.id() == old
        {
            running.trace = trace;
            running.last = last;
        }
        let mut parts = said.text.split(mark.as_str());
        self.left = parts.next().unwrap_or_default().to_owned();
        let mut answers = 0;
        for (name, part) in names.iter().zip(parts) {
            let Some((value, left)) = part.split_once('\0') else {
                break;
            };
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
        self.look_with(command, limit, cancel, None)
    }

    fn look_with(
        &mut self,
        command: &str,
        limit: Duration,
        cancel: &AtomicBool,
        capture: Option<Capture<'_>>,
    ) -> Result<Outcome, String> {
        if self.sandbox.is_some() {
            return self.run_with(command, limit, cancel, capture);
        }
        if self.gone() {
            return Ok(Outcome::gone());
        }
        let mut shell = Running::clean(&self.folder, &self.place, self.before.as_deref())
            .map_err(|error| format!("bash: {error}"))?;
        let first = before(self.before.as_deref());
        let (mut text, source, end, elapsed) = shell.answer(
            first,
            command,
            Wait::Command(limit, None, &|_| false),
            cancel,
            false,
            capture,
        );
        let exit = match end {
            End::At(code, places, _) => {
                if let Some((place, before)) = places
                    && (place != self.place || before != self.before)
                {
                    self.place = place;
                    self.before = before;
                    self.moved = true;
                }
                Some(code)
            }
            End::Lost(why, _, exit) => {
                text = format!("{}\n[{why}]", text.trim_end());
                exit
            }
            End::Interrupted(_) | End::Stale | End::TimedOut | End::NoInput(_) => None,
        };
        Ok(Outcome {
            text,
            exit,
            started: true,
            elapsed,
            source,
        })
    }

    /// Whether the place of the next command was deleted. Then the shell starts again.
    fn gone(&mut self) -> bool {
        let gone = !self.in_copy() && self.place != self.folder && !self.place.is_dir();
        if gone {
            self.reset();
        }
        gone
    }

    fn in_copy(&self) -> bool {
        self.sandbox().is_some_and(Sandbox::is_copy)
    }

    fn background(&self) -> Vec<String> {
        self.running.as_ref().map_or_else(Vec::new, |running| {
            processes::background(
                Pid::from_child(&running.child),
                self.sandbox.is_some(),
                &running.jobs,
            )
        })
    }

    fn background_running(&self) -> bool {
        let recorded = &self.recorded[self.reset..];
        !recorded.is_empty() && Left::run(&recorded.iter().collect::<Vec<_>>()).contains(&true)
    }

    /// Why the running shell must not go on: it does not hide what is private now.
    fn changed_secrets(&self) -> Result<Option<&'static str>, String> {
        let hidden = self.observe_secrets()?;
        Ok(self.running.as_ref().and_then(|shell| {
            if shell.private_files.stale() {
                Some(PRIVATE_FILE_RESET)
            } else if shell.private_files.hidden() != hidden {
                Some(PRIVATE_FILE_ADDED)
            } else {
                None
            }
        }))
    }

    pub(crate) fn observe_secrets(&self) -> Result<usize, String> {
        self.sandbox().map_or(Ok(0), |sandbox| {
            sandbox.observe_secrets(|| self.background_running())
        })
    }

    /// What the commands so far left running, with names that can be shown.
    pub(crate) fn left(&self, config: &Config) -> Vec<Left> {
        let Some(running) = &self.running else {
            return Vec::new();
        };
        let root = Pid::from_child(&running.child);
        let mut left = processes::left(root, self.sandbox.is_some(), &running.jobs);
        for program in &mut left {
            program.name = job_name(without_place(&program.name, &self.folder), config);
        }
        left
    }

    /// End the shell and its background programs before work is checked or reviewed.
    pub(crate) fn end(&mut self) -> Vec<String> {
        let over = SystemTime::now();
        let background = self.background();
        let during = !background.is_empty() || self.background_running();
        self.stop_recorded();
        self.reset();
        if during && let Some(sandbox) = self.sandbox() {
            let began = SystemTime::UNIX_EPOCH;
            let _ = sandbox.observe_ended(Span { began, over });
        }
        background
    }

    fn stop_recorded(&mut self) {
        for mut process in self.recorded.drain(..) {
            let _ = process.stop();
        }
        self.reset = 0;
    }

    /// The next command starts a new bash in the project folder.
    fn reset(&mut self) {
        self.running = None;
        self.reset = self.recorded.len();
        if let Some(sandbox) = &self.sandbox {
            sandbox.end();
        }
        self.moved = false;
        self.before = None;
        self.place.clone_from(&self.folder);
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        self.stop_recorded();
    }
}

/// The names that stand after `$` or `${` in a command.
fn named(command: &str) -> BTreeSet<&str> {
    let word = |byte: char| byte.is_ascii_alphanumeric() || byte == '_';
    command
        .split('$')
        .skip(1)
        .filter_map(|rest| {
            let rest = rest
                .strip_prefix('{')
                .map_or(rest, |rest| rest.trim_start_matches(['!', '#']));
            let name = &rest[..rest.find(|byte| !word(byte)).unwrap_or(rest.len())];
            (!name.is_empty() && !name.starts_with(|byte: char| byte.is_ascii_digit()))
                .then_some(name)
        })
        .collect()
}

/// How a command ended.
enum End {
    /// Its exit code, the folder it left bash in and the one before that, and whether it ended
    /// bash, which then started again there.
    At(i32, Option<Places>, bool),
    /// Why bash is gone, what happens next, and the exit code if there is one.
    Lost(&'static str, &'static str, Option<i32>),
    Interrupted(Places),
    Stale,
    TimedOut,
    NoInput(io::Error),
}

enum Wait<'a> {
    /// What to ask at the end, before the output is saved: could the command read something that
    /// became private in the meantime? It gets the time in which the command ran.
    Command(
        Duration,
        Option<processes::CommandStart>,
        &'a dyn Fn(Span) -> bool,
    ),
    Bash(Instant),
}

fn timeout_note(limit: Duration, what: &str) -> String {
    let seconds = format!("{:.3}", limit.as_secs_f64());
    let seconds = seconds.trim_end_matches('0').trim_end_matches('.');
    format!(
        "[Stopped after {seconds} s, this command's time limit. {what} Give `timeout` in seconds (at most {MAX_TIMEOUT}), or run it in the background with & and send its output to a file.]"
    )
}

/// One word for bash.
/// A line break is written as \n, because Bash counts one that stands in quotes a second time when
/// it runs the word: an error on line 3 would then be told as one on line 5.
fn quoted(word: &[u8]) -> Vec<u8> {
    let mut quoted = vec![b'\''];
    for byte in word {
        match byte {
            b'\'' => quoted.extend(b"'\\''"),
            b'\n' => quoted.extend(b"'$'\\n''"),
            byte => quoted.push(*byte),
        }
    }
    quoted.push(b'\'');
    quoted
}

/// Tells a new bash which place was before. The one of a Mac forgets what its environment says.
fn before(place: Option<&Path>) -> Vec<u8> {
    let Some(place) = place else {
        return Vec::new();
    };
    [
        b"OLDPWD=",
        quoted(place.as_os_str().as_bytes()).as_slice(),
        b"\n",
    ]
    .concat()
}

/// Where the shell stands, and where it stood before.
type Places = (PathBuf, Option<PathBuf>);

/// The exit code, folders and jobs after a command.
fn ended(rest: &[u8]) -> Option<(i32, Option<Places>, Jobs)> {
    let mut parts = rest.split(|byte| *byte == 0);
    let code = std::str::from_utf8(parts.next()?).ok()?.parse().ok()?;
    let folder = |part: Option<&[u8]>, end: &[u8]| {
        let place = part?.strip_suffix(end)?;
        place
            .starts_with(b"/")
            .then(|| PathBuf::from(OsStr::from_bytes(place)))
    };
    let place = folder(parts.next(), b"\n/");
    let before = folder(parts.next(), b"");
    let jobs = job_names(parts.next()?, parts.next()?);
    Some((code, place.map(|place| (place, before)), jobs))
}

/// The person's tracing after a command, from the options at the end of the report.
fn trace(rest: &[u8]) -> String {
    let options = rest.split(|byte| *byte == 0).nth(5).unwrap_or_default();
    let options = options.iter().map(|byte| char::from(*byte));
    options
        .filter(|option| matches!(option, 'x' | 'v'))
        .collect()
}

/// When the command was over, as bash saw it. The bash of a Mac does not know the time.
fn over_since(rest: &[u8]) -> Option<SystemTime> {
    let time = std::str::from_utf8(rest.split(|byte| *byte == 0).nth(6)?).ok()?;
    // The sign between them depends on the language.
    let (seconds, micros) = time.split_once(|sign: char| !sign.is_ascii_digit())?;
    let micros = micros.parse::<u32>().ok().filter(|_| micros.len() == 6)?;
    let time = Duration::from_secs(seconds.parse().ok()?);
    let time = time.checked_add(Duration::from_micros(micros.into()))?;
    SystemTime::UNIX_EPOCH.checked_add(time)
}

/// Whether this is the project's. The folders of the system are not, also when they lie in the
/// project because that is the whole disk, as long as only the system's owner changes them. In a
/// home folder that is the project everything is.
fn of_project(place: &Path, project: &Path) -> bool {
    of_project_with_system(place, project, OsStr::new(SYSTEM_PATH), 0)
}

fn of_project_with_system(place: &Path, project: &Path, system_path: &OsStr, owner: u32) -> bool {
    let (Ok(place), Ok(project)) = (place.canonicalize(), project.canonicalize()) else {
        return false;
    };
    let system = |folder: PathBuf| {
        folder.canonicalize().is_ok_and(|folder| {
            let own = || {
                folder
                    .metadata()
                    .is_ok_and(|info| info.uid() == owner && info.mode() & 0o022 == 0)
            };
            place.starts_with(&folder) && !project.starts_with(&folder) && own()
        })
    };
    place.starts_with(&project) && !std::env::split_paths(system_path).any(system)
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
    std::env::split_paths(&path)
        .filter(|place| place.is_absolute())
        .collect()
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
pub(crate) fn git_only_looks(
    project: &Path,
    folder: &Path,
    end: Instant,
    cancel: &AtomicBool,
) -> bool {
    let list = [
        "config",
        "--list",
        "--show-scope",
        "--show-origin",
        "--includes",
        "-z",
    ];
    // For each setting: whose it is, the file it is in, and the setting.
    let mut at = 0;
    let mut ours = false;
    git(project, folder, &list, end, cancel, |part| {
        at = at % 3 + 1;
        match at {
            1 => ours = matches!(part, b"local" | b"worktree"),
            2 => {
                let file = part
                    .strip_prefix(b"file:")
                    .map(|file| folder.join(OsStr::from_bytes(file)));
                ours |= file.is_some_and(|file| of_project(&file, project));
            }
            _ => {
                return std::str::from_utf8(part).is_ok_and(|part| {
                    harmless_git_setting(part) || !ours && harmless_for_a_person(part, project)
                });
            }
        }
        true
    }) && git(
        project,
        folder,
        &["ls-files", "--stage", "-z", ":/"],
        end,
        cancel,
        |file| !file.starts_with(b"160000 "),
    )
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
    let Some(mut command) = git_command(project, folder) else {
        return false;
    };
    command.args(words);
    let mut part = Vec::new();
    let status = read_git(command, end, cancel, |piece| {
        for byte in piece {
            if *byte != 0 {
                part.push(*byte);
            } else if each(&part) {
                part.clear();
            } else {
                return false;
            }
        }
        true
    });
    status == Some(true) && part.is_empty()
}

fn git_command(project: &Path, folder: &Path) -> Option<Command> {
    let mut command = crate::command(program("git", project)?);
    clean_environment(&mut command, project);
    command
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    Some(command)
}

pub(crate) fn review_git(project: &Path) -> Option<Command> {
    let mut command = git_command(project, project)?;
    if of_project(Path::new(command.get_program()), project) {
        return None;
    }
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    Some(command)
}

pub(crate) fn git_output(
    command: Command,
    end: Instant,
    cancel: &AtomicBool,
) -> Option<(bool, Vec<u8>)> {
    let mut bytes = Vec::new();
    let status = read_git(command, end, cancel, |piece| {
        bytes.extend_from_slice(piece);
        true
    })?;
    Some((status, bytes))
}

pub(crate) fn read_git(
    mut command: Command,
    end: Instant,
    cancel: &AtomicBool,
    mut read: impl FnMut(&[u8]) -> bool,
) -> Option<bool> {
    let over = || cancel.load(Ordering::Relaxed) || Instant::now() >= end;
    if over() {
        return None;
    }
    let mut child = command.spawn_locked().ok()?;
    let ending = Ending(&mut child);
    let pid = Pid::from_child(ending.0);
    let mut out = ending.0.stdout.take()?;
    nonblocking(&out).ok()?;
    let mut piece = vec![0; 64 * 1024];
    let mut open = true;
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    while !over() {
        // Keep the child's number until its remaining output is read and its group is stopped.
        let exited = waitid(WaitId::Pid(pid), options).ok()?.is_some();
        if open {
            match out.read(&mut piece) {
                Ok(0) => open = false,
                Ok(size) if read(&piece[..size]) => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                _ => return None,
            }
        }
        if exited {
            drop(ending);
            return Some(child.wait().ok()?.success());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    None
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
            "repositoryformatversion"
                | "filemode"
                | "bare"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "symlinks"
                | "autocrlf"
                | "eol"
                | "safecrlf"
                | "quotepath"
                | "untrackedcache"
                | "preloadindex"
                | "abbrev"
                | "longpaths"
                | "hookspath"
                | "sparsecheckout"
                | "sparsecheckoutcone"
                | "commitgraph"
                | "multipackindex"
                | "fsmonitor"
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
    let Some(program) = words.next().filter(|_| starts) else {
        return true;
    };
    let of = |word: &str, more: &[u8]| {
        word.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || more.contains(&byte))
    };
    let elsewhere = if program.starts_with('/') {
        of(program, b"-_/.+") && !of_project(Path::new(program), project)
    } else {
        of(program, b"-_") && !from_project(project, &[program.to_owned()])
    };
    // Other programs may take a word for a file to run, or for another program.
    let own = Path::new(program)
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(b"git-"));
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

/// No pager waits for a key and no editor for a person: `git commit` without a message or
/// `git rebase --continue` would open one and stand still until the time is up.
fn quiet(command: &mut Command) {
    for editor in ["GIT_EDITOR", "GIT_SEQUENCE_EDITOR", "VISUAL", "EDITOR"] {
        command.env(editor, "true");
    }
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
        let mut command = crate::command(bash(project));
        clean_environment(&mut command, project);
        // As in `Sandbox::environment`: bash need not ask the system who the person is.
        command.env("SHELL", "/bin/bash");
        let mut shell = Self::at(command, place, before)?;
        shell.bash = None;
        Ok(shell)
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
        let (out, writer) = pipe()?;
        if sandbox {
            command.stderr(writer.try_clone()?);
            own_session(&mut command);
        } else {
            command.stderr(Stdio::null()).process_group(0);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(writer)
            .spawn_locked()?;
        let program = PathBuf::from(command.get_program());
        drop(command);
        let Some(input) = child.stdin.take() else {
            return Err(io::Error::other("no pipe"));
        };
        let bash = if sandbox { "/bin/bash".into() } else { program };
        let (sender, output) = mpsc::sync_channel(QUEUE);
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
            private_files: SecretPaths::default(),
            bash: Some(bash),
            frame: None,
            fresh: true,
            stopped: false,
            input,
            output,
            jobs: Jobs::default(),
            clock: false,
            trap_echoes: Default::default(),
            trace: String::new(),
            last: 0,
            #[cfg(test)]
            silent: false,
        };
        nonblocking(&shell.input)?;
        if !sandbox {
            // What a command does with its own input and output does not touch these two.
            shell.input.write_all(OPEN_SHELL_FDS)?;
        }
        Ok(shell)
    }

    /// Run one command, after the lines in `first`, and wait for its end.
    fn answer(
        &mut self,
        first: Vec<u8>,
        command: &str,
        mut wait: Wait,
        cancel: &AtomicBool,
        sandbox: bool,
        mut capture: Option<Capture<'_>>,
    ) -> (String, Source, End, Option<Duration>) {
        // New each time, so no program can print it and fake an exit.
        let mark = format!("__nuvo_{}__", unique());
        let probe = matches!(wait, Wait::Bash(_));
        let mut line = Vec::new();
        if probe {
            line.extend(OPEN_SHELL_FDS);
        }
        if std::mem::take(&mut self.fresh) {
            line.extend(self.at_exit(sandbox));
            install_trap(
                &mut line,
                &mut self.trap_echoes[0],
                b"{ \\__nuvo_exit; } >/dev/null 2>&1",
                "EXIT",
                &mark,
            );
            if self.bash.is_some() {
                let interrupt = interrupt_trap(&self.frame_name());
                install_trap(
                    &mut line,
                    &mut self.trap_echoes[1],
                    &interrupt,
                    "URG",
                    &mark,
                );
            }
        }
        // After `set -a` a new value goes to every program, so that is taken back.
        let kept = format!(
            "__nuvo_mark={mark}; \\builtin export -n __nuvo_mark; \\builtin unset __nuvo_hold_trace\n"
        );
        line.extend(kept.into_bytes());
        if sandbox && self.clock {
            // No command may set the time of its own end. It still goes on by itself.
            line.extend(b"\\builtin readonly EPOCHREALTIME\n");
        }
        line.extend(first);
        let mut record: Option<Vec<u8>> = None;
        // A program that the command leaves behind does not hold the output open. The outer eval
        // gives it back when the command ends bash. A program that counts what it has open finds
        // nothing of ours. On a Mac the input stays: its old bash would free its own with it.
        // `$?` is that of the command before. In front of || it ends no shell with `set -e`.
        let mut inner = match std::mem::take(&mut self.last) {
            0 => Vec::new(),
            _ if !self.trace.is_empty() => Vec::new(),
            code => format!("(\\builtin exit {code}) || ").into_bytes(),
        };
        inner.extend(b"eval ");
        if !self.trace.is_empty() {
            // On a line of its own, or Bash would not show the first line of the command with -v.
            // Written as \n, that line moves the numbers in error messages by one and not by two.
            inner.extend(format!("$'\\\\builtin set -{}\\n'", self.trace).into_bytes());
        }
        inner.extend(quoted(command.as_bytes()));
        inner.extend(if cfg!(target_os = "macos") {
            b" </dev/null 84>&-".as_slice()
        } else {
            b" </dev/null 83<&- 84>&-"
        });
        // Parse the whole group before the user's command can turn on verbose input.
        line.extend(b"{ ");
        if self.bash.is_some() {
            line.extend(b"__nuvo_command=");
            line.extend(quoted(&inner));
            line.extend(b"; \\builtin export -n __nuvo_command; \\builtin source ");
            line.extend(self.frame_name());
            if self.frame.is_none() {
                line.extend(format!(" {COMMAND_FD}<<< ").into_bytes());
                line.extend(quoted(format!("{FRAME} {COMMAND_FD}<&-").as_bytes()));
            }
        } else {
            line.extend(b"eval ");
            line.extend(quoted(&inner));
        }
        line.extend(
            format!(
                "; {QUIET_TRACE} {}; }}\n",
                report(&mark, "", self.bash.is_some())
            )
            .into_bytes(),
        );
        let mut pending = line.as_slice();
        #[cfg(test)]
        if self.silent {
            pending = &[];
        }
        let mut kept: Vec<u8> = Vec::new();
        let mut dropped = false;
        let mut newline = false;
        let trap_echoes = self.trap_echoes.clone();
        let mut keep = |mut line: &[u8]| {
            // Bash echoes a trap's input under -v before the trap can turn tracing off.
            for echo in &trap_echoes {
                if !echo.is_empty()
                    && let Some(prefix) = line.strip_suffix(echo.as_slice())
                {
                    if prefix.is_empty() {
                        return;
                    }
                    line = prefix;
                    break;
                }
            }
            if let Some(capture) = &mut capture {
                if newline {
                    capture.push(b"\n");
                }
                let part = line.strip_suffix(b"\n");
                newline = part.is_some();
                capture.push(part.unwrap_or(line));
            } else {
                kept.extend(line);
                if kept.len() > MAX_KEPT {
                    kept.drain(..kept.len() - MAX_KEPT / 2);
                    dropped = true;
                }
            }
        };
        let mut reported = false;
        let mut over = false;
        let limit = match wait {
            Wait::Command(limit, ..) => limit,
            Wait::Bash(_) => Duration::ZERO,
        };
        let started = match &mut wait {
            Wait::Command(_, started, _) => started.take(),
            Wait::Bash(_) => None,
        };
        let began = disk_now();
        let clock = Instant::now();
        let mut check_private = clock;
        let mut check_exit = Instant::now();
        let mut closed = false;
        let mut alive = SystemTime::now();
        let mut over_at = None;
        let deadline = match wait {
            Wait::Command(limit, ..) => Instant::now() + limit,
            Wait::Bash(until) => until,
        };
        let mut write_error = None;
        let mut recovery = None;
        let mut reply = None;
        let end = loop {
            if cancel.load(Ordering::Relaxed) {
                break End::Lost("Stopped.", "The shell was reset.", None);
            }
            let now = Instant::now();
            if now >= check_private && !self.private_files.is_empty() {
                check_private = now + POLL;
                if self.private_files.stale() {
                    break End::Stale;
                }
            }
            // A background writer can keep the pipe open and readable after Bash has exited.
            if pending.is_empty()
                && (closed
                    || write_error.is_some()
                    || now >= check_exit
                    || !over && recovery.is_none() && now >= deadline)
            {
                check_exit = now + POLL;
                let asked = SystemTime::now();
                let status = self.child.try_wait();
                if matches!(status, Ok(None)) {
                    alive = asked;
                }
                #[cfg(all(test, target_os = "linux"))]
                if !probe && matches!(status, Ok(Some(_))) {
                    BOX_TEST.with_borrow_mut(|test| test.end_is_seen());
                }
                match status {
                    Ok(Some(status)) if probe || closed || over => {
                        if recovery.is_some() {
                            break End::TimedOut;
                        }
                        self.stop();
                        let until = Instant::now() + LAST_OUTPUT;
                        let until = if probe { until.min(deadline) } else { until };
                        self.last_output(&mark, &mut keep, until);
                        break End::Lost(
                            "bash ended.",
                            "It starts again with the next command.",
                            status.code(),
                        );
                    }
                    Ok(Some(_)) => over = true,
                    _ if closed && !probe => std::thread::sleep(POLL),
                    _ => {}
                }
            }
            if let Some(error) = write_error.take()
                && !over
            {
                break End::NoInput(error);
            }
            if now >= deadline && !over {
                let Some(started) = started.as_ref().filter(|_| pending.is_empty()) else {
                    break End::TimedOut;
                };
                let stop = recovery.get_or_insert_with(|| {
                    let until = now + RECOVER_LIMIT;
                    let interruption = Interruption::start(
                        Pid::from_child(&self.child),
                        sandbox,
                        &self.jobs,
                        started,
                        until,
                        cancel,
                    );
                    Recovery {
                        until,
                        sweep: Instant::now() + TERM_GRACE,
                        interruption,
                    }
                });
                if now >= stop.until {
                    break End::TimedOut;
                }
                if now >= stop.sweep {
                    stop.sweep = now + POLL;
                    if stop.interruption.as_mut().is_some_and(|interruption| {
                        interruption.done(&self.jobs, started, reply.is_some(), stop.until, cancel)
                    }) && let Some((places, jobs)) = reply.take()
                    {
                        self.remember(jobs);
                        break End::Interrupted(places);
                    }
                }
            }
            if !pending.is_empty() {
                // A program in the background may still hold the pipe, but nobody runs the command.
                let gone = matches!(self.child.try_wait(), Ok(Some(_)));
                match self.input.write(pending) {
                    Ok(written) if written != 0 && !gone => pending = &pending[written..],
                    _ if probe && gone => pending = &[],
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) if probe => {
                        write_error = Some(error);
                        pending = &[];
                    }
                    Ok(_) if probe => {
                        write_error = Some(io::ErrorKind::WriteZero.into());
                        pending = &[];
                    }
                    _ if sandbox => pending = &[],
                    _ => {
                        break End::Lost(
                            "bash had stopped.",
                            "It starts again with the next command.",
                            None,
                        );
                    }
                }
            }
            let poll = if pending.is_empty() {
                POLL
            } else {
                Duration::from_millis(1)
            };
            let poll = if probe {
                poll.min(deadline.saturating_duration_since(Instant::now()))
            } else {
                poll
            };
            closed = match self.output.recv_timeout(poll) {
                Ok(line) => {
                    // The names of the folders may be more than one line.
                    match (&mut record, line.strip_prefix(mark.as_bytes())) {
                        (Some(record), _) => record.extend(line),
                        (None, Some(start)) => record = Some(start.to_owned()),
                        (None, None) => keep(&line),
                    }
                    if let Some(frame) = &record {
                        if frame.len() > MAX_KEPT {
                            if recovery.is_some() {
                                break End::TimedOut;
                            }
                            break End::Lost(
                                "bash gave no exit code.",
                                "The shell was reset.",
                                None,
                            );
                        }
                        let parts = frame.iter().filter(|byte| **byte == 0).count();
                        if parts < 7 || !frame.ends_with(b"\0\n") {
                            continue;
                        }
                        #[cfg(all(test, target_os = "linux"))]
                        if !probe {
                            BOX_TEST.with_borrow_mut(|test| test.end_is_seen());
                        }
                        reported = true;
                        over_at = over_since(frame);
                        self.fresh = frame.starts_with(b"+");
                        self.trace = trace(frame);
                        if recovery.is_some() {
                            if let Some((_, Some(places), jobs)) = ended(frame)
                                && !self.fresh
                            {
                                reply = Some((places, jobs));
                                record = None;
                                continue;
                            }
                            break End::TimedOut;
                        }
                        break match ended(frame) {
                            Some((code, places, jobs)) => {
                                self.last = code;
                                self.remember(jobs);
                                End::At(code, places, self.fresh)
                            }
                            None => {
                                End::Lost("bash gave no exit code.", "The shell was reset.", None)
                            }
                        };
                    }
                    false
                }
                Err(why) => why == RecvTimeoutError::Disconnected,
            };
            if probe && closed && write_error.is_none() {
                std::thread::sleep(poll.min(deadline.saturating_duration_since(Instant::now())));
            }
        };
        let ended_at = match end {
            // Until NUVO sees that the person said stop, a file may already be theirs.
            End::Lost("Stopped.", ..) => SystemTime::UNIX_EPOCH,
            End::TimedOut | End::Interrupted(_) => {
                SystemTime::now() - (deadline.elapsed() + CLOCK_STEP)
            }
            // Nobody says when bash went away: some time after it was last seen.
            End::Lost(..) => alive - CLOCK_STEP,
            _ => match over_at.filter(|over| *over >= began && *over <= SystemTime::now()) {
                Some(over) => over,
                // The bash of a Mac cannot say it. Where bash can, something is wrong.
                None if self.clock => SystemTime::UNIX_EPOCH,
                None => SystemTime::now(),
            },
        };
        if probe {
            // The first answer of a box, before any command.
            self.clock = over_at.is_some();
        }
        let elapsed = clock.elapsed();
        let elapsed = (!probe
            && elapsed >= slow_command()
            && matches!(
                end,
                End::At(_, Some(_), _) | End::Lost("bash ended.", _, Some(_))
            ))
        .then_some(elapsed);
        let mut lost_jobs = Vec::new();
        if !probe && matches!(end, End::TimedOut) {
            lost_jobs = processes::stop_jobs(
                Pid::from_child(&self.child),
                sandbox,
                &self.jobs,
                // A computer with thousands of processes needs a moment to list them.
                Instant::now() + Duration::from_secs(1),
                cancel,
                recovery.as_mut().map(|stop| &mut stop.interruption),
            );
            self.stop();
            if !reported && record.is_none() {
                self.last_output(&mark, &mut keep, Instant::now() + LAST_OUTPUT);
            }
        }
        #[cfg(all(test, target_os = "linux"))]
        if !probe {
            BOX_TEST.with_borrow_mut(|test| test.before_final_check());
        }
        let mut stale = matches!(end, End::Stale) || self.private_files.stale();
        if stale {
            self.stop();
        }
        if let Wait::Command(_, _, ended) = wait {
            let over = ended_at;
            stale |= ended(Span { began, over });
        }
        if stale {
            self.stop();
            return (
                PRIVATE_FILE_REPLACED.into(),
                Source::Inline,
                End::Stale,
                None,
            );
        }
        #[cfg(all(test, target_os = "linux"))]
        if !probe {
            BOX_TEST.with_borrow_mut(|test| test.while_saving());
        }
        let note = match end {
            End::TimedOut if probe => None,
            End::Interrupted(_) => Some(timeout_note(
                limit,
                "The shell, its folder and variables, and earlier background programs were kept.",
            )),
            End::TimedOut if self.bash.is_none() => Some(LOOK_TIMEOUT.into()),
            End::TimedOut => {
                let mut lost =
                    "The shell was reset. Its variables and folder were lost.".to_owned();
                if !lost_jobs.is_empty() {
                    lost.push_str(" The reset stopped background programs.");
                    if let Some(capture) = &capture {
                        for name in lost_jobs {
                            lost.push_str("\n- ");
                            lost.extend(capture.clean_job(name).chars().take(JOB_NAME_LIMIT));
                        }
                        lost.push('\n');
                    }
                } else {
                    lost.push_str(" Earlier background programs may have stopped too.");
                }
                Some(timeout_note(limit, &lost))
            }
            _ => None,
        };
        let (said, source) = if let Some(mut capture) = capture {
            // A report starts with its own newline. It is never command output.
            if newline && !reported {
                capture.push(b"\n");
            }
            if let Some(note) = note {
                capture.finish_with_status(&note)
            } else {
                capture.finish(reported)
            }
        } else {
            if reported {
                for _ in 0..2 {
                    kept.pop_if(|last| *last == b'\n');
                }
            }
            let mut said = text(&kept, dropped);
            if let Some(note) = note {
                said.truncate(said.trim_end().len());
                if !said.is_empty() {
                    said.push('\n');
                }
                said.push_str(&note);
            }
            (said, Source::Inline)
        };
        (said, source, end, elapsed)
    }

    /// What the command wrote before the shell was stopped. Closing the pipe lets the reader
    /// deliver a final line without a newline.
    fn last_output(&self, mark: &str, keep: &mut dyn FnMut(&[u8]), until: Instant) {
        // What waits already is kept however long that takes: the queue, and the few pieces that
        // the reader and the pipe hold.
        let mut waiting = QUEUE + 4;
        while (waiting > 0 || Instant::now() < until)
            && let Ok(line) = self
                .output
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            && !line.starts_with(mark.as_bytes())
        {
            waiting = waiting.saturating_sub(1);
            keep(&line);
        }
    }

    fn remember(&mut self, mut jobs: Jobs) {
        jobs.inherited = std::mem::take(&mut self.jobs.inherited);
        if self.fresh {
            jobs.inherited.append(&mut self.jobs.names);
            jobs.inherited.append(&mut jobs.names);
        }
        self.jobs = jobs;
    }

    fn stop(&mut self) {
        if !std::mem::replace(&mut self.stopped, true) {
            stop_process(&mut self.child);
        }
    }

    /// What bash calls the frame of a command, as a word.
    fn frame_name(&self) -> Vec<u8> {
        match &self.frame {
            Some(file) => quoted(file.as_os_str().as_bytes()),
            None => quoted(format!("/dev/fd/{COMMAND_FD}").as_bytes()),
        }
    }

    /// Tells bash what to do when `exit`, or a failure after `set -e`, ends it: report, and start
    /// again as the same process. So its folder, exported variables and programs in the
    /// background are kept. A command can put a trap of its own in this place.
    fn at_exit(&self, sandbox: bool) -> Vec<u8> {
        let mut last = format!(
            "__nuvo_exit() {{ {QUIET_TRACE} {}",
            report("\"$__nuvo_mark\"", "+", self.bash.is_some())
        )
        .into_bytes();
        if let Some(bash) = &self.bash {
            // A new bash runs the file that BASH_ENV names: the person's, not the one of a command.
            match std::env::var_os("BASH_ENV").filter(|_| !sandbox) {
                Some(own) => {
                    last.extend(b" && \\builtin export BASH_ENV=");
                    last.extend(quoted(own.as_bytes()));
                }
                None => last.extend(b" && \\builtin unset BASH_ENV"),
            }
            last.extend(b" && \\builtin exec ");
            last.extend(quoted(bash.as_os_str().as_bytes()));
            last.extend(b" --noprofile --norc <&83 >&84 2>&1");
        }
        last.extend(b"; }; ");
        last
    }
}

const QUIET_TRACE: &str = "{ __nuvo_status=$? __nuvo_flags=$- __nuvo_over=${EPOCHREALTIME-}; \\builtin set +xv; } >/dev/null 2>&1; \\builtin export -n __nuvo_status __nuvo_flags __nuvo_over;";

fn install_trap(line: &mut Vec<u8>, echo: &mut Vec<u8>, body: &[u8], signal: &str, mark: &str) {
    echo.clear();
    echo.extend(body);
    echo.extend(b" # ");
    echo.extend(mark.as_bytes());
    line.extend(b"\\builtin trap ");
    line.extend(quoted(echo));
    line.extend(format!(" {signal}\n").bytes());
    echo.push(b'\n');
}

/// Leave the sourced command, even when it is inside several shell functions.
fn interrupt_trap(frame: &[u8]) -> Vec<u8> {
    let source = String::from_utf8_lossy(frame);
    let unwind = format!(
        r#"case " ${{BASH_SOURCE[*]-}} " in *{source}*) \builtin return {TIMED_OUT} ;; *) \builtin trap - DEBUG; if [[ $__nuvo_options == *e* ]]; then \builtin set -e; fi; \builtin eval "$__nuvo_debug"; \builtin unset __nuvo_options __nuvo_debug ;; esac"#
    );
    let mut trap = format!(
        r#"{QUIET_TRACE} __nuvo_hold_trace=$__nuvo_flags; \builtin export -n __nuvo_hold_trace; case " ${{BASH_SOURCE[*]-}} " in *{source}*) __nuvo_options=$__nuvo_flags; __nuvo_debug=$(\builtin trap -p DEBUG); \builtin export -n __nuvo_options __nuvo_debug; \builtin set +e; \builtin trap "#
    )
    .into_bytes();
    trap.extend(quoted(unwind.as_bytes()));
    trap.extend(format!(" DEBUG; \\builtin return {TIMED_OUT} ;; esac").into_bytes());
    trap
}

/// Bash tells us where it is and what it left in the background.
fn report(mark: &str, sign: &str, persistent: bool) -> String {
    let jobs = if persistent {
        // Under `set -u` the bash of a Mac ends at `$!` while nothing ran in the background.
        r#""$(LC_ALL=C \builtin jobs -l || \builtin printf '?')" "$(\builtin set +u; \builtin printf %s "$!")""#
    } else {
        "'' ''"
    };
    // A bash that starts again has no tracing.
    let options = if sign.is_empty() {
        r#""${__nuvo_hold_trace-$__nuvo_flags}""#
    } else {
        "''"
    };
    format!(
        "\\builtin printf '\\n%s{sign}%d\\0%s\\0%s\\0%s\\0%s\\0%s\\0%s\\0\\n' {mark} \"$__nuvo_status\" \"$(\\builtin pwd -P 2>/dev/null; \\builtin printf /)\" \"${{OLDPWD-}}\" {jobs} {options} \"$__nuvo_over\" 2>/dev/null >&84"
    )
}

fn job_names(list: &[u8], last: &[u8]) -> Jobs {
    let mut jobs = Jobs {
        uncertain: list == b"?",
        ..Jobs::default()
    };
    for line in String::from_utf8_lossy(list).lines() {
        let entry = (|| {
            let line = if let Some(header) = line.strip_prefix('[') {
                let (number, header) = header.split_once(']')?;
                number.parse::<u32>().ok()?;
                header.split_once(char::is_whitespace)?.1
            } else if line.starts_with(char::is_whitespace) {
                line
            } else {
                return None;
            };
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let command = rest.trim_start();
            let command = command
                .strip_prefix('|')
                .or_else(|| command.split_once("  ").map(|(_, command)| command))
                .unwrap_or_default()
                .trim_start();
            Some((
                pid.parse::<i32>().ok()?,
                command.trim_end_matches(" &").to_owned(),
            ))
        })();
        // A command's text may span several lines. Its job and pipeline entries carry PIDs.
        if let Some((pid, name)) = entry {
            jobs.names.insert(pid, name);
        }
    }
    // Bash also remembers the last asynchronous process, including a process substitution.
    if let Some(pid) = std::str::from_utf8(last)
        .ok()
        .and_then(|last| last.parse().ok())
    {
        jobs.names.entry(pid).or_default();
    }
    jobs
}

/// The project may have put a folder with a bash of its own first on the PATH.
fn bash(project: &Path) -> PathBuf {
    program("bash", project)
        .filter(|bash| !of_project(bash, project))
        .unwrap_or_else(|| "/bin/bash".into())
}

/// A group of its own, and no terminal: what a program in the box types into the one of the person
/// would run outside.
pub(crate) fn own_session(command: &mut Command) {
    unsafe {
        command.pre_exec(|| Ok(setsid().map(drop)?));
    }
}

pub(crate) fn nonblocking(pipe: &impl std::os::fd::AsFd) -> io::Result<()> {
    let flags = fcntl_getfl(pipe)?;
    Ok(fcntl_setfl(pipe, flags | OFlags::NONBLOCK)?)
}

/// A program that does not outlive the question it was asked.
pub(crate) struct Ending<C: BorrowMut<Child> = Child>(pub C);

impl<C: BorrowMut<Child>> Drop for Ending<C> {
    fn drop(&mut self) {
        stop_process(self.0.borrow_mut());
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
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

    // On a very busy computer a healthy box was seen to need 1.7 seconds to answer.
    const BOX_FIRST_TEST: Duration = Duration::from_secs(3);
    const BOX_SECOND_TEST: Duration = Duration::from_secs(4);
    const BOX_TEST_TIME: Duration = Duration::from_secs(20);

    #[derive(Default)]
    pub(super) struct BoxTest {
        silent: usize,
        words: bool,
        starts: Vec<(Pid, Option<PathBuf>)>,
        notify: Option<mpsc::Sender<()>>,
        #[cfg(target_os = "linux")]
        without_bwrap: bool,
        #[cfg(target_os = "linux")]
        replacement: Option<(PathBuf, PathBuf)>,
        #[cfg(target_os = "linux")]
        saved_meanwhile: Option<PathBuf>,
        #[cfg(target_os = "linux")]
        made_before_the_look: Option<PathBuf>,
        #[cfg(target_os = "linux")]
        made_before_the_end_is_seen: Option<PathBuf>,
        /// One for each time that a box is ready.
        #[cfg(target_os = "linux")]
        made_before_the_command: Vec<PathBuf>,
    }

    impl BoxTest {
        #[cfg(target_os = "linux")]
        pub(super) fn without_bwrap(&self) -> bool {
            self.without_bwrap
        }

        #[cfg(target_os = "linux")]
        pub(super) fn before_final_check(&mut self) {
            if let Some((from, to)) = self.replacement.take() {
                std::fs::rename(from, to).unwrap();
            }
            Self::make(self.made_before_the_look.take());
        }

        #[cfg(target_os = "linux")]
        pub(super) fn before_the_command(&mut self) {
            Self::make(self.made_before_the_command.pop());
        }

        #[cfg(target_os = "linux")]
        pub(super) fn end_is_seen(&mut self) {
            Self::make(self.made_before_the_end_is_seen.take());
        }

        #[cfg(target_os = "linux")]
        fn make(path: Option<PathBuf>) {
            if let Some(path) = path {
                // The clock of the disk goes in steps.
                std::thread::sleep(2 * CLOCK_STEP);
                std::fs::write(path, "ordinary test data").unwrap();
            }
        }

        #[cfg(target_os = "linux")]
        pub(super) fn while_saving(&mut self) {
            if let Some(path) = self.saved_meanwhile.take() {
                std::fs::write(path, "ordinary test data").unwrap();
            }
        }

        pub(super) fn waits(&self) -> Option<(Duration, Duration)> {
            (self.silent != 0).then_some((BOX_FIRST_TEST, BOX_SECOND_TEST))
        }

        pub(super) fn started(&mut self, shell: &mut Running) {
            if self.silent != 0
                && let [(old, _)] = self.starts.as_slice()
            {
                assert_eq!(
                    rustix::process::test_kill_process(*old),
                    Err(rustix::io::Errno::SRCH)
                );
            }
            shell.silent = self.starts.len() < self.silent;
            if shell.silent && self.words {
                shell.input.write_all(b"echo 'A first word.'\n").unwrap();
            }
            self.starts.push((
                Pid::from_child(&shell.child),
                // On a Mac it lies in the private folder of the box, on Linux inside the box.
                shell
                    .frame
                    .as_deref()
                    .filter(|_| cfg!(target_os = "macos"))
                    .and_then(Path::parent)
                    .map(Path::to_owned),
            ));
            if let Some(notify) = &self.notify {
                let _ = notify.send(());
            }
        }
    }

    fn box_fixture() -> (tempfile::TempDir, Sandbox) {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        (temp, sandbox)
    }

    #[cfg(target_os = "linux")]
    fn box_with_private_file() -> (tempfile::TempDir, Shell) {
        box_with_private_file_in(false)
    }

    #[cfg(target_os = "linux")]
    fn box_with_private_file_in(bwrap: bool) -> (tempfile::TempDir, Shell) {
        let (temp, sandbox) = box_fixture();
        let folder = &sandbox.folder;
        std::fs::write(folder.join(".env"), []).unwrap();
        std::fs::write(folder.join("new"), []).unwrap();
        (temp, box_with_secrets_in(sandbox, bwrap))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_adds_private_files_from_between_commands() {
        let (_temp, sandbox) = box_fixture();
        let folder = sandbox.folder.clone();
        std::fs::create_dir(folder.join("sample")).unwrap();
        std::fs::write(folder.join("sample/.env.example"), []).unwrap();
        std::fs::create_dir(folder.join("plain")).unwrap();
        std::fs::create_dir(folder.join("node_modules")).unwrap();
        let mut shell = box_with_secrets(sandbox);
        assert_eq!(run(&mut shell, "ready=yes").exit, Some(0));
        std::fs::create_dir(folder.join("plain/new")).unwrap();
        let places = [
            ".env",
            "plain/.env",
            "plain/new/.env",
            "sample/.env",
            "node_modules/.env",
        ];
        for name in places {
            std::fs::write(folder.join(name), []).unwrap();
        }
        assert_eq!(run(&mut shell, "test -z \"${ready-}\"").exit, Some(0));
        let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
        // Nobody keeps private files of a project in node_modules, and it may be very large.
        assert_eq!(secrets.hidden(), places[..4]);
    }

    #[cfg(target_os = "linux")]
    fn box_with_secrets(sandbox: Sandbox) -> Shell {
        box_with_secrets_in(sandbox, false)
    }

    #[cfg(target_os = "linux")]
    fn box_with_secrets_in(sandbox: Sandbox, bwrap: bool) -> Shell {
        let deadline = Instant::now() + BOX_TEST_TIME;
        let secrets =
            crate::sandbox::OrderSecrets::scan(&sandbox.folder, &[], deadline, &|| false).unwrap();
        let sandbox = sandbox.hiding(Some(Arc::new(secrets)), true).unwrap();
        BOX_TEST.with_borrow_mut(|test| test.without_bwrap = !bwrap);
        Shell::order(sandbox, deadline, &AtomicBool::new(false)).unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_keeps_output_when_a_folder_with_a_private_file_is_renamed() {
        let (_temp, sandbox) = box_fixture();
        std::fs::create_dir(sandbox.folder.join("before")).unwrap();
        std::fs::write(sandbox.folder.join("before/.env"), []).unwrap();
        let mut shell = box_with_secrets(sandbox);
        let done = run(&mut shell, "ready=yes; mv before after; printf renamed");
        assert_eq!((done.text.as_str(), done.exit), ("renamed", Some(0)));
        assert_eq!(run(&mut shell, "test \"$ready\" = yes").exit, Some(0));
        // Now the person saves the file anew at its new place.
        let folder = shell.folder.clone();
        std::fs::write(folder.join("new"), []).unwrap();
        std::fs::rename(folder.join("new"), folder.join("after/.env")).unwrap();
        let done = run(&mut shell, "true");
        assert!(done.text.starts_with(PRIVATE_FILE_RESET), "{}", done.text);
        let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
        assert!(secrets.hides_host_path(&folder.join("after/.env")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_keeps_private_files_from_foreground_and_background_commands_visible() {
        let (_temp, sandbox) = box_fixture();
        let folder = sandbox.folder.clone();
        let mut shell = box_with_secrets(sandbox);
        assert_eq!(
            run(
                &mut shell,
                "touch .env; (while [[ ! -e go ]]; do sleep 0.02; done; touch .env.job; while [[ ! -e stop ]]; do sleep 0.02; done; printf x >> .env) &"
            )
            .exit,
            Some(0)
        );
        std::fs::write(folder.join("go"), []).unwrap();
        let until = Instant::now() + BOX_FIRST_TEST;
        while !folder.join(".env.job").exists() {
            assert!(Instant::now() < until);
            std::thread::sleep(POLL);
        }
        assert!(shell.background_running());
        assert_eq!(run(&mut shell, "true").exit, Some(0));
        std::fs::write(folder.join("stop"), []).unwrap();
        let until = Instant::now() + BOX_FIRST_TEST;
        while shell.background_running() {
            assert!(Instant::now() < until);
            std::thread::sleep(POLL);
        }
        // Nobody can say who wrote this: the job has ended since NUVO looked.
        assert_eq!(std::fs::read(folder.join(".env")).unwrap(), b"x");
        shell.end();
        std::fs::write(folder.join(".env.person"), []).unwrap();
        assert_eq!(run(&mut shell, "true").exit, Some(0));
        let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
        assert_eq!(secrets.hidden(), [".env", ".env.person"]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_leaves_what_changes_while_output_is_saved_to_the_person() {
        let (_temp, sandbox) = box_fixture();
        let folder = sandbox.folder.clone();
        let mut shell = box_with_secrets(sandbox);
        assert_eq!(run(&mut shell, "touch .env").exit, Some(0));
        for name in [".env", ".env.person"] {
            BOX_TEST.with_borrow_mut(|test| test.saved_meanwhile = Some(folder.join(name)));
            assert_eq!(run(&mut shell, "true").exit, Some(0));
        }
        assert_eq!(run(&mut shell, "true").exit, Some(0));
        let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
        assert_eq!(secrets.hidden(), [".env", ".env.person"]);
    }

    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy, PartialEq)]
    enum Person {
        ReplacesAHiddenFile,
        MakesOneBeforeTheEndIsSeen,
        MakesOneBeforeTheLook,
        MakesOneWhileSaving,
    }

    /// Every way a command can end, and what the person does then: before NUVO sees that bash has
    /// ended it, before NUVO looks for the last time, or while it saves the output.
    #[cfg(target_os = "linux")]
    fn box_ends_in_every_way(person_does: Person) {
        let replaced = person_does == Person::ReplacesAHiddenFile;
        let before_it_is_seen = person_does == Person::MakesOneBeforeTheEndIsSeen;
        let before_the_look = before_it_is_seen || person_does == Person::MakesOneBeforeTheLook;
        // The command, its time in seconds, and what NUVO says about this end.
        let ways = [
            ("$long", 20, "all of it is in"),
            ("$long; exit 3", 20, "The shell ended."),
            (
                "mkdir gone; cd gone; rmdir ../gone; $long",
                20,
                "The folder of the shell is gone.",
            ),
            ("$long; kill -9 $$", 20, "bash ended."),
            ("$long; sleep 30", 1, "background programs were kept"),
            (
                "trap '' INT TERM; $long; while :; do :; done",
                1,
                "The shell was reset.",
            ),
            ("$long; touch started; sleep 30", 20, "Stopped."),
        ];
        // The other ends are NUVO's own.
        let of_bash = |says| !before_it_is_seen || ways[..4].iter().any(|way| way.2 == says);
        for (command, seconds, says) in ways.into_iter().filter(|way| of_bash(way.2)) {
            let limit = Duration::from_secs(seconds);
            let cancelled = says == "Stopped.";
            let command = command.replace("$long", "printf '%05000d\\n' 0");
            // Only a real box can stop a command and keep its shell, or refuse a file.
            let bwrap = before_the_look || says.ends_with("kept");
            // It keeps its shell also after such a loop, but not when bash itself has halted.
            let command = if bwrap && says == "The shell was reset." {
                "printf '%05000d\\n' 0; kill -STOP $$".to_owned()
            } else {
                command
            };
            let (_temp, mut shell) = box_with_private_file_in(bwrap);
            let folder = shell.folder.clone();
            assert_eq!(run(&mut shell, "true").exit, Some(0));
            BOX_TEST.with_borrow_mut(|test| {
                let made = Some(folder.join(".env.person"));
                match person_does {
                    Person::ReplacesAHiddenFile => {
                        test.replacement = Some((folder.join("new"), folder.join(".env")));
                    }
                    Person::MakesOneBeforeTheEndIsSeen => test.made_before_the_end_is_seen = made,
                    Person::MakesOneBeforeTheLook => test.made_before_the_look = made,
                    Person::MakesOneWhileSaving => test.saved_meanwhile = made,
                }
            });
            let cancel = Arc::new(AtomicBool::new(false));
            let person = cancelled.then(|| {
                let (cancel, started) = (cancel.clone(), folder.join("started"));
                std::thread::spawn(move || {
                    while !started.exists() {
                        std::thread::sleep(POLL);
                    }
                    std::thread::sleep(2 * POLL);
                    cancel.store(true, Ordering::Relaxed);
                })
            });
            let output = OutputDir::new(&folder, |_| true).unwrap();
            let capture = Capture::new(Some(&output), &[], 2_048);
            let done = shell
                .run_with(&command, limit, &cancel, Some(capture))
                .unwrap();
            if let Some(person) = person {
                person.join().unwrap();
            }
            if replaced {
                assert_eq!(done.text, PRIVATE_FILE_REPLACED, "{command}");
                assert_eq!(done.exit, None, "{command}");
                // Only the lock: nothing of the output was saved.
                assert_eq!(
                    std::fs::read_dir(output.path()).unwrap().count(),
                    1,
                    "{command}"
                );
            } else {
                assert!(done.text.contains(says), "{command}: {}", done.text);
                assert!(folder.join(".env.person").exists(), "{command}");
                let next = run(&mut shell, "cat .env.person");
                if before_the_look {
                    assert_ne!(next.exit, Some(0), "{command}: {}", next.text);
                    assert!(!next.text.contains("ordinary"), "{command}");
                }
                let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
                assert_eq!(secrets.hidden(), [".env", ".env.person"], "{command}");
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_shows_nothing_when_a_private_file_is_replaced_at_any_end() {
        box_ends_in_every_way(Person::ReplacesAHiddenFile);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_hides_what_the_person_makes_while_saving_at_any_end() {
        box_ends_in_every_way(Person::MakesOneWhileSaving);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_hides_what_the_person_makes_before_the_last_look_at_any_end() {
        box_ends_in_every_way(Person::MakesOneBeforeTheLook);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_hides_what_the_person_makes_before_the_end_of_bash_is_seen() {
        box_ends_in_every_way(Person::MakesOneBeforeTheEndIsSeen);
    }

    /// The person makes a private file when NUVO has looked and the box is ready.
    #[cfg(target_os = "linux")]
    #[test]
    fn box_hides_what_the_person_makes_before_a_command() {
        for running in [false, true] {
            let (_temp, mut shell) = box_with_private_file_in(true);
            let folder = shell.folder.clone();
            if running {
                assert_eq!(run(&mut shell, "ready=yes").exit, Some(0));
            } else {
                shell.reset();
            }
            BOX_TEST.with_borrow_mut(|test| {
                test.made_before_the_command = vec![folder.join(".env.person")];
            });
            let done = run(&mut shell, "cat .env.person; echo own > .env.own");
            assert!(folder.join(".env.person").exists());
            assert!(!done.text.contains("ordinary"), "{running}: {}", done.text);
            assert_eq!(
                done.text.contains(PRIVATE_FILE_ADDED),
                running,
                "{}",
                done.text
            );
            let next = run(&mut shell, "cat .env.own; cat .env.person");
            assert!(next.text.starts_with("own"), "{running}: {}", next.text);
            assert_ne!(next.exit, Some(0));
            assert!(!next.text.contains("ordinary"), "{running}: {}", next.text);
            let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
            assert_eq!(secrets.hidden(), [".env", ".env.person"], "{running}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_does_not_run_a_command_while_private_files_keep_coming() {
        for running in [false, true] {
            let (_temp, mut shell) = box_with_private_file_in(true);
            let folder = shell.folder.clone();
            if running {
                assert_eq!(run(&mut shell, "true").exit, Some(0));
            } else {
                shell.reset();
            }
            BOX_TEST.with_borrow_mut(|test| {
                let name = |at| folder.join(format!(".env.{at}"));
                test.made_before_the_command = (0..9).map(name).collect();
            });
            let cancel = AtomicBool::new(false);
            let refused = shell.run("touch ran", BOX_TEST_TIME, &cancel);
            assert_eq!(refused.err().unwrap(), PRIVATE_FILES_CHANGE);
            assert!(!folder.join("ran").exists());
            BOX_TEST.with_borrow_mut(|test| test.made_before_the_command.clear());
            assert_eq!(run(&mut shell, "touch ran").exit, Some(0));
        }
    }

    /// A command takes away or sets the clock that says when it was over.
    #[cfg(target_os = "linux")]
    #[test]
    fn box_trusts_no_time_that_a_command_set() {
        for clock in [
            "unset EPOCHREALTIME",
            "unset EPOCHREALTIME; EPOCHREALTIME=9999999999.999999",
            "unset EPOCHREALTIME; EPOCHREALTIME=18446744073709551615.999999",
            "unset EPOCHREALTIME; EPOCHREALTIME=1.000000",
            "f() { local EPOCHREALTIME=9999999999.999999; }; f",
        ] {
            let (_temp, mut shell) = box_with_private_file_in(true);
            let folder = shell.folder.clone();
            run(&mut shell, clock);
            for command in [clock, "true"] {
                BOX_TEST.with_borrow_mut(|test| {
                    test.made_before_the_end_is_seen = Some(folder.join(".env.person"));
                });
                run(&mut shell, &format!("printf '%05000d\\n' 0; {command}"));
                let next = run(&mut shell, "cat .env.person");
                assert_ne!(next.exit, Some(0), "{clock}");
                assert!(!next.text.contains("ordinary"), "{clock}: {}", next.text);
            }
            let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
            assert_eq!(secrets.hidden(), [".env", ".env.person"], "{clock}");
        }
    }

    /// What a command makes last is still its own: the next one can read it.
    #[cfg(target_os = "linux")]
    #[test]
    fn box_keeps_what_a_command_makes_last() {
        let (_temp, mut shell) = box_with_private_file_in(true);
        for turn in 0..20 {
            let made = run(&mut shell, &format!("echo {turn} > .env.own"));
            assert_eq!(made.exit, Some(0), "{}", made.text);
            let next = run(&mut shell, "cat .env.own");
            assert_eq!((next.text, next.exit), (turn.to_string(), Some(0)));
        }
    }

    /// The person says stop and makes the file at once, before NUVO has seen the stop.
    #[cfg(target_os = "linux")]
    #[test]
    fn box_hides_what_the_person_makes_right_after_stop() {
        for _ in 0..5 {
            let (_temp, mut shell) = box_with_private_file_in(true);
            let folder = shell.folder.clone();
            let cancel = Arc::new(AtomicBool::new(false));
            let person = {
                let (cancel, folder) = (cancel.clone(), folder.clone());
                std::thread::spawn(move || {
                    while !folder.join("started").exists() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    cancel.store(true, Ordering::Relaxed);
                    std::fs::write(folder.join(".env.person"), "ordinary test data").unwrap();
                })
            };
            let limit = Duration::from_secs(20);
            let done = shell
                .run("touch started; sleep 30", limit, &cancel)
                .unwrap();
            person.join().unwrap();
            assert!(done.text.contains("Stopped."), "{}", done.text);
            let next = run(&mut shell, "cat .env.person");
            assert_ne!(next.exit, Some(0), "{}", next.text);
            assert!(!next.text.contains("ordinary"));
            let secrets = shell.sandbox().unwrap().order_secrets().unwrap();
            assert_eq!(secrets.hidden(), [".env", ".env.person"]);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_that_is_stale_before_a_command_restarts_it_in_the_project() {
        let (_temp, mut shell) = box_with_private_file();
        assert_eq!(run(&mut shell, "old=kept; mkdir sub; cd sub").exit, Some(0));
        std::fs::rename(shell.folder.join("new"), shell.folder.join(".env")).unwrap();

        let done = run(&mut shell, "[[ -z ${old-} && -d sub ]] && echo ready");
        assert_eq!(done.exit, Some(0));
        let (notice, output) = done.text.split_once('\n').unwrap();
        assert!(notice.contains("shell was reset"));
        assert_eq!(output, "ready");
        BOX_TEST.with_borrow(|test| assert_eq!(test.starts.len(), 2));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_that_becomes_stale_during_a_command_discards_captured_output() {
        let (_temp, mut shell) = box_with_private_file();
        let folder = shell.folder.clone();
        let person = std::thread::spawn(move || {
            let until = Instant::now() + BOX_FIRST_TEST;
            while !folder.join("started").exists() {
                assert!(Instant::now() < until);
                std::thread::sleep(POLL);
            }
            std::fs::rename(folder.join("new"), folder.join(".env")).unwrap();
        });
        let output = OutputDir::new(&shell.folder, |_| true).unwrap();
        let capture = Capture::new(Some(&output), &[], 128);
        let done = shell
            .run_with(
                "printf '%010000d\n' 0; touch started; sleep 1; touch ended",
                BOX_SECOND_TEST,
                &AtomicBool::new(false),
                Some(capture),
            )
            .unwrap();
        person.join().unwrap();
        assert!(!shell.folder.join("ended").exists());
        assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 1);
        assert_box_restarts_after_discarding(&mut shell, done);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn box_that_becomes_stale_at_command_end_discards_inline_output() {
        let (_temp, mut shell) = box_with_private_file();
        BOX_TEST.with_borrow_mut(|test| {
            test.replacement = Some((shell.folder.join("new"), shell.folder.join(".env")));
        });
        let done = run(&mut shell, "echo ordinary output");
        assert_box_restarts_after_discarding(&mut shell, done);
    }

    #[cfg(target_os = "linux")]
    fn assert_box_restarts_after_discarding(shell: &mut Shell, done: Outcome) {
        assert_eq!(done.exit, None);
        assert_eq!(
            done.text,
            "[A private file of this project changed while this command ran. NUVO ended the command and shows nothing of its output. The shell was reset: its variables and folder are lost. Run the command again.]"
        );
        assert!(matches!(done.source, Source::Inline));
        assert!(shell.running.is_none());
        let next = run(shell, "echo ready");
        assert_eq!((next.text.as_str(), next.exit), ("ready", Some(0)));
        BOX_TEST.with_borrow(|test| assert_eq!(test.starts.len(), 2));
    }

    #[test]
    fn box_silence_records_when_the_wait_ended_and_rounds_to_tenths() {
        record_silent_box(SystemTime::UNIX_EPOCH, Duration::from_millis(246), false);
        assert_eq!(
            silent_boxes(),
            [serde_json::json!({"at": "1970-01-01T00:00:00Z", "seconds": 0.2, "replaced": false})]
        );
    }

    #[test]
    fn box_retries_the_first_silent_start() {
        let (_temp, sandbox) = box_fixture();
        BOX_TEST.with_borrow_mut(|test| test.silent = 1);
        let cancel = AtomicBool::new(false);
        let now = Instant::now();
        let mut shell = Shell::order(sandbox, now + 3 * BOX_SECOND_TEST, &cancel).unwrap();
        let boxes = silent_boxes();
        assert_eq!(boxes.len(), 1);
        assert_silent(&boxes[0], true, BOX_FIRST_TEST, now.elapsed());
        let done = run(&mut shell, "printf '%s\\n' \"$?\"; echo once >> ran; false");
        assert_eq!((done.text.as_str(), done.exit), ("0", Some(1)));
        assert_eq!(
            std::fs::read_to_string(shell.folder.join("ran")).unwrap(),
            "once\n"
        );
        assert_eq!(shell.place, shell.folder);
        assert_eq!(shell.before, None);
        assert!(shell.background().is_empty());
        assert_box_retry(&shell);
    }

    fn assert_silent(
        entry: &serde_json::Value,
        replaced: bool,
        shortest: Duration,
        longest: Duration,
    ) {
        assert_eq!(entry["replaced"], replaced);
        let at = entry["at"].as_str().unwrap();
        assert_eq!(at.len(), 20);
        assert!(at.ends_with('Z'));
        let seconds = entry["seconds"].as_f64().unwrap();
        let tenths = |time: Duration| (time.as_secs_f64() * 10.0).round() / 10.0;
        assert!(
            seconds >= tenths(shortest) && seconds <= tenths(longest),
            "{entry}"
        );
        assert_eq!(seconds, tenths(Duration::from_secs_f64(seconds)));
    }

    fn assert_box_retry(shell: &Shell) {
        BOX_TEST.with_borrow(|test| {
            let [(old, private), (new, current)] = test.starts.as_slice() else {
                panic!("expected two starts, got {:?}", test.starts);
            };
            assert_eq!(
                Pid::from_child(&shell.running.as_ref().unwrap().child),
                *new
            );
            assert!(rustix::process::test_kill_process(*old).is_err());
            assert!(rustix::process::test_kill_process(*new).is_ok());
            assert!(private.as_ref().is_none_or(|path| !path.exists()));
            assert!(current.as_ref().is_none_or(|path| path.is_dir()));
        });
    }

    #[test]
    fn box_reports_two_silent_starts() {
        let (_temp, sandbox) = box_fixture();
        BOX_TEST.with_borrow_mut(|test| test.silent = 2);
        let now = Instant::now();
        let why = Shell::order(sandbox, now + BOX_TEST_TIME, &AtomicBool::new(false))
            .err()
            .unwrap();
        assert_eq!(
            why,
            "Cannot start the order sandbox: bash did not start in it in time. The computer may be very busy; try again."
        );
        assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), 2);
        assert!(now.elapsed() >= BOX_FIRST_TEST + BOX_SECOND_TEST);
        let boxes = silent_boxes();
        assert_eq!(boxes.len(), 2);
        assert_silent(
            &boxes[0],
            true,
            BOX_FIRST_TEST,
            now.elapsed() - BOX_SECOND_TEST,
        );
        assert_silent(
            &boxes[1],
            false,
            BOX_SECOND_TEST,
            now.elapsed() - BOX_FIRST_TEST,
        );
    }

    #[test]
    fn box_with_words_but_no_answer_is_started_again() {
        for (silent, starts) in [(1, 2), (2, 2)] {
            let (_temp, sandbox) = box_fixture();
            BOX_TEST.set(BoxTest {
                silent,
                words: true,
                ..BoxTest::default()
            });
            let why = Shell::order(
                sandbox,
                Instant::now() + BOX_TEST_TIME,
                &AtomicBool::new(false),
            )
            .err();
            assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), starts);
            let words = "Cannot start the order sandbox: A first word.";
            assert_eq!(why.as_deref(), (silent == 2).then_some(words));
            let replaced: Vec<_> = silent_boxes()
                .iter()
                .map(|entry| entry["replaced"] == true)
                .collect();
            assert_eq!(replaced, [true, false][..silent]);
        }
    }

    #[test]
    fn box_keeps_the_words_when_the_deadline_ends_it() {
        let (_temp, sandbox) = box_fixture();
        BOX_TEST.set(BoxTest {
            silent: 1,
            words: true,
            ..BoxTest::default()
        });
        let end = Instant::now() + BOX_FIRST_TEST / 2;
        let why = Shell::order(sandbox, end, &AtomicBool::new(false)).err();
        assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), 1);
        let words = "Cannot start the order sandbox: A first word.";
        assert_eq!(why.as_deref(), Some(words));
        let boxes = silent_boxes();
        assert_eq!(boxes.len(), 1);
        assert_eq!(boxes[0]["replaced"], false);
    }

    #[test]
    fn box_deadline_cuts_the_second_wait_short() {
        let (_temp, sandbox) = box_fixture();
        BOX_TEST.with_borrow_mut(|test| test.silent = 2);
        let now = Instant::now();
        let limit = BOX_FIRST_TEST + BOX_SECOND_TEST / 2;
        let why = Shell::order(sandbox, now + limit, &AtomicBool::new(false))
            .err()
            .unwrap();
        assert_eq!(why, format!("{NO_BOX}{SILENT_BOX}"));
        assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), 2);
        assert!(now.elapsed() >= limit);
        assert!(now.elapsed() < BOX_FIRST_TEST + BOX_SECOND_TEST);
        let boxes = silent_boxes();
        assert_eq!(boxes.len(), 2);
        assert_silent(&boxes[0], true, BOX_FIRST_TEST, now.elapsed());
        assert_silent(
            &boxes[1],
            false,
            Duration::ZERO,
            now.elapsed() - BOX_FIRST_TEST,
        );
    }

    #[test]
    fn box_cancel_stops_either_wait() {
        for attempt in 1..=2 {
            let (_temp, sandbox) = box_fixture();
            let (notify, started) = mpsc::channel();
            BOX_TEST.set(BoxTest {
                silent: 2,
                notify: Some(notify),
                ..BoxTest::default()
            });
            let cancel = AtomicBool::new(false);
            let (why, stopped) = std::thread::scope(|scope| {
                let cancel = &cancel;
                let stop = scope.spawn(move || {
                    for _ in 0..attempt {
                        if started.recv_timeout(BOX_TEST_TIME).is_err() {
                            break;
                        }
                    }
                    std::thread::sleep(POLL);
                    let now = Instant::now();
                    cancel.store(true, Ordering::Relaxed);
                    now
                });
                let why = Shell::order(sandbox, Instant::now() + BOX_TEST_TIME, cancel).err();
                BOX_TEST.with_borrow_mut(|test| test.notify = None);
                (why.unwrap(), stop.join().unwrap())
            });
            assert_eq!(
                why,
                "Cannot start the order sandbox: bash did not start in it."
            );
            assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), attempt);
            assert!(stopped.elapsed() < BOX_FIRST_TEST);
            let boxes = silent_boxes();
            assert_eq!(boxes.len(), attempt - 1);
            if let Some(entry) = boxes.first() {
                assert_eq!(entry["replaced"], true);
            }
        }
    }

    #[test]
    fn box_starts_once_when_ready() {
        let (_temp, sandbox) = box_fixture();
        let mut shell = Shell::order(
            sandbox,
            Instant::now() + BOX_TEST_TIME,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(run(&mut shell, "echo ready").text, "ready");
        assert_eq!(BOX_TEST.with_borrow(|test| test.starts.len()), 1);
        assert!(silent_boxes().is_empty());
    }

    fn still_read(input: &impl std::os::fd::AsFd) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        let mut fds = [PollFd::new(input, PollFlags::OUT)];
        let now = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        poll(&mut fds, Some(&now)).unwrap();
        !fds[0].revents().intersects(PollFlags::ERR | PollFlags::HUP)
    }

    #[test]
    fn box_with_closed_input_reports_the_write_error() {
        let mut command = Command::new("/bin/bash");
        command.args(["-c", "exec 0<&-; echo ready; exec sleep 40"]);
        let mut shell = Running::spawn(command, true).unwrap();
        assert_eq!(
            shell.output.recv_timeout(BOX_TEST_TIME).unwrap(),
            b"ready\n"
        );
        // A program that another test starts can hold the reading end for a moment.
        let now = Instant::now();
        while still_read(&shell.input) && now.elapsed() < BOX_TEST_TIME {
            std::thread::sleep(Duration::from_millis(1));
        }
        let now = Instant::now();
        let (_, _, end, _) = shell.answer(
            Vec::new(),
            ":",
            Wait::Bash(now + BOX_SECOND_TEST),
            &AtomicBool::new(false),
            true,
            None,
        );
        assert!(matches!(end, End::NoInput(error) if error.kind() == io::ErrorKind::BrokenPipe));
        assert!(now.elapsed() < BOX_FIRST_TEST);
    }

    #[test]
    fn box_that_exits_reports_its_diagnostic() {
        let mut command = Command::new("/bin/bash");
        command.args(["-c", "echo 'Cannot start here.' >&2; exit 7"]);
        let mut shell = Running::spawn(command, true).unwrap();
        assert_eq!(shell.child.wait().unwrap().code(), Some(7));
        let now = Instant::now();
        let (said, _, end, _) = shell.answer(
            Vec::new(),
            ":",
            Wait::Bash(now + BOX_SECOND_TEST),
            &AtomicBool::new(false),
            true,
            None,
        );
        assert_eq!(said.trim(), "Cannot start here.");
        assert!(matches!(end, End::Lost(_, _, Some(7))));
        assert!(now.elapsed() < BOX_FIRST_TEST);
    }

    #[test]
    fn box_probe_preserves_the_first_command_status_and_output() {
        let mut command = Command::new("/bin/bash");
        command
            .args(["--noprofile", "--norc"])
            .env_remove("BASH_ENV");
        let mut shell = Running::spawn(command, true).unwrap();
        let cancel = AtomicBool::new(false);
        let (said, _, ready, elapsed) = shell.answer(
            Vec::new(),
            ":",
            Wait::Bash(Instant::now() + BOX_SECOND_TEST),
            &cancel,
            true,
            None,
        );
        assert_eq!((said.as_str(), elapsed), ("", None));
        assert!(matches!(ready, End::At(0, Some(_), false)));
        let (said, _, end, _) = shell.answer(
            Vec::new(),
            "printf '%s\\n' \"$?\"; false",
            Wait::Command(BOX_SECOND_TEST, None, &|_| false),
            &cancel,
            true,
            None,
        );
        assert_eq!(said, "0");
        assert!(matches!(end, End::At(1, Some(_), false)));
    }

    #[test]
    fn box_retries_after_a_reset_and_beside() {
        let (_temp, sandbox) = box_fixture();
        let cancel = AtomicBool::new(false);
        let mut shell = Shell::order(sandbox, Instant::now() + BOX_TEST_TIME, &cancel).unwrap();
        let late = time_out(&mut shell, "trap - URG; while :; do :; done");
        assert!(late.text.contains("The shell was reset."), "{}", late.text);
        assert!(!shell.used());
        for shell in [
            &mut shell.beside().unwrap(),
            &mut shell.fresh_order(),
            &mut shell,
        ] {
            BOX_TEST.set(BoxTest {
                silent: 1,
                ..BoxTest::default()
            });
            test_slow_command(BOX_FIRST_TEST);
            let done = shell
                .run(
                    "printf '%s\\n' \"$?\"; echo ready",
                    BOX_FIRST_TEST / 2,
                    &cancel,
                )
                .unwrap();
            assert_eq!(
                (done.text.as_str(), done.exit, done.elapsed),
                ("0\nready", Some(0), None)
            );
            assert_box_retry(shell);
        }
    }

    fn read_with_inherited_stdout(bytes: &[u8], exit: &str, success: bool) {
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("input");
        std::fs::write(&input, bytes).unwrap();
        let mut command = Command::new("sh");
        let sleep = (GIT_LIMIT * 4).as_secs().to_string();
        // Ending stops the whole group, including sleep, before the assertions run.
        command
            .args([
                "-c",
                "sleep \"$1\" & cat && exit \"$2\"",
                "sh",
                &sleep,
                exit,
            ])
            .stdin(std::fs::File::open(input).unwrap())
            .stdout(Stdio::piped())
            .process_group(0);

        let start = Instant::now();
        let mut output = Vec::new();
        let status = read_git(
            command,
            start + GIT_LIMIT,
            &AtomicBool::new(false),
            |part| {
                output.extend_from_slice(part);
                true
            },
        );
        assert!(
            output == bytes,
            "read {} of {} bytes correctly",
            output.len(),
            bytes.len()
        );
        assert_eq!(status, Some(success));
        assert!(start.elapsed() < GIT_LIMIT / 2);
    }

    #[test]
    fn read_git_returns_status_when_sleep_holds_stdout_open() {
        read_with_inherited_stdout(b"word", "7", false);
    }

    #[test]
    fn read_git_keeps_large_output_when_sleep_holds_stdout_open() {
        let bytes: Vec<_> = (0..=u8::MAX).cycle().take(3 * 1024 * 1024).collect();
        read_with_inherited_stdout(&bytes, "0", true);
    }

    #[test]
    fn read_git_keeps_the_exited_child_until_its_last_bytes_are_read() {
        let (input, mut start) = io::pipe().unwrap();
        let (mut helper, stderr) = io::pipe().unwrap();
        nonblocking(&helper).unwrap();
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                "printf '%s\\n' \"$$\"; read -r go; exec 3<&0; read -r done <&3 & printf last",
            ])
            .stdin(input)
            .stdout(Stdio::piped())
            .stderr(stderr)
            .process_group(0);

        let end = Instant::now() + GIT_LIMIT;
        let exited = |pid| {
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            )
        };
        let mut pid = None;
        let mut held = false;
        let mut output = Vec::new();
        let status = read_git(command, end, &AtomicBool::new(false), |bytes| {
            if let Some(pid) = pid {
                held = matches!(exited(pid), Ok(Some(_)));
                assert!(matches!(helper.read(&mut [0]), Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock));
                output.extend_from_slice(bytes);
            } else {
                let number = std::str::from_utf8(bytes).unwrap().trim().parse().unwrap();
                let child = Pid::from_raw(number).unwrap();
                pid = Some(child);
                writeln!(start, "go").unwrap();
                // Give the leader time to exit before asking for the last bytes.
                while matches!(exited(child), Ok(None)) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            true
        });

        // The helper holds stderr open until it exits. Closing stdin also lets it exit on failure.
        let gone = loop {
            match helper.read(&mut [0]) {
                Ok(0) => break true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                _ => break false,
            }
        };
        drop(start);
        assert_eq!(status, Some(true));
        assert_eq!(output, b"last");
        assert!(
            held,
            "the leader was collected before the last bytes were read"
        );
        assert!(gone, "the helper still held its pipe open");
    }

    fn run(shell: &mut Shell, command: &str) -> Outcome {
        shell
            .run(command, Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap()
    }

    #[test]
    fn job_control_changes_what_a_background_command_inherits() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let command = r#"exec 0<<<fixture; cat & job=$!; wait "$job"; echo "wait=$?""#;
        let ordinary = run(&mut shell, command);
        let monitored = run(&mut shell, &format!("set -m; {command}"));
        assert_eq!(ordinary.exit, Some(0));
        assert_eq!(monitored.exit, Some(0));
        assert_eq!(ordinary.text, "wait=0");
        assert!(monitored.text.lines().any(|line| line == "fixture"));
        assert!(monitored.text.ends_with("wait=0"), "{}", monitored.text);
    }

    #[test]
    fn a_background_pipeline_obeys_the_models_monitor_setting() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let command = r#"printf x | (exec sleep 30) & job=$!
            printf '%s %s\n' "$$" "$job"
            ps -o pid=,pgid= -p "$$,$job"
            jobs -l
            kill "$job"
            wait "$job"
            echo "wait=$?""#;
        for (setting, own_group) in [("-m", true), ("+m", false)] {
            let out = run(&mut shell, &format!("set {setting}; {command}"));
            let mut lines = out.text.lines();
            let ids: Vec<_> = lines.next().unwrap().split_whitespace().collect();
            let groups: BTreeMap<_, _> = lines
                .by_ref()
                .take(2)
                .map(|line| line.trim().split_once(char::is_whitespace).unwrap())
                .map(|(pid, group)| (pid, group.trim()))
                .collect();
            assert_eq!(groups[ids[0]] != groups[ids[1]], own_group, "{}", out.text);
            assert!(lines.any(|line| line.contains("sleep 30")), "{}", out.text);
            assert!(out.text.contains("wait=143"), "{}", out.text);
        }
    }

    #[test]
    fn ending_shell_stops_recorded_jobs_in_other_groups() {
        for (explicit_end, restart) in [(false, false), (true, false), (false, true)] {
            let project = tempfile::tempdir().unwrap();
            let mut outside = Command::new("sleep").arg("60").spawn().unwrap();
            let mut shell = Shell::new(project.path());
            assert_eq!(run(&mut shell, "set -m; sleep 60 &").exit, Some(0));
            let running = shell.running.as_ref().unwrap();
            let mut left = processes::left(Pid::from_child(&running.child), false, &running.jobs);
            assert_eq!(left.len(), 1);
            if restart {
                assert_eq!(run(&mut shell, "exec true").exit, Some(0));
                assert!(Left::run(&[&left[0]])[0]);
            }
            if explicit_end {
                shell.end();
            }
            drop(shell);
            let alive = Left::run(&[&left[0]])[0];
            let outside_alive = outside.try_wait().unwrap().is_none();
            if alive {
                let _ = left[0].stop();
            }
            outside.kill().unwrap();
            outside.wait().unwrap();
            assert!(!alive, "recorded job survived shell end");
            assert!(outside_alive, "unrelated process was stopped");
        }
    }

    #[test]
    fn ending_shell_ends_a_child_that_lost_its_parent_in_its_group() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let command = "sh -c 'sleep 600 >/dev/null 2>&1 & echo $!' & wait";
        let id: i32 = run(&mut shell, command).text.trim().parse().unwrap();
        let id = Pid::from_raw(id).unwrap();
        let shell_id = Pid::from_child(&shell.running.as_ref().unwrap().child);
        assert_eq!(rustix::process::getpgid(Some(id)).unwrap(), shell_id);
        let mut child = Left::at(id, "sleep");
        assert!(Left::run(&[&child])[0]);
        drop(shell);
        let end = Instant::now() + Duration::from_secs(5);
        while Left::run(&[&child])[0] {
            if Instant::now() > end {
                let _ = child.stop();
                panic!("the child goes on");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn shell_timeout_keeps_a_disowned_job() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        assert_eq!(
            run(&mut shell, "sleep 60 & earlier=$!; disown; : & wait $!").exit,
            Some(0)
        );
        let late = time_out(&mut shell, "sleep 60; echo too-late");
        assert!(late.text.contains("kept"), "{}", late.text);
        assert_eq!(run(&mut shell, "kill -0 \"$earlier\"").exit, Some(0));
    }

    #[test]
    fn shell_traces_only_the_users_commands() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        for (command, trace, verbose) in [
            ("set -x; echo first", "+ echo first", None),
            ("echo second", "+ echo second", None),
            ("set -v\necho third", "+ echo third", Some("echo third")),
            ("echo fourth", "+ echo fourth", Some("echo fourth")),
        ] {
            let done = shell
                .tool(
                    command,
                    Duration::from_secs(5),
                    &AtomicBool::new(false),
                    false,
                    &[],
                )
                .unwrap();
            assert_eq!(done.exit, Some(0));
            assert!(
                done.text.lines().any(|line| {
                    line.starts_with('+') && line.trim_start_matches('+') == &trace[1..]
                }),
                "{}",
                done.text
            );
            if let Some(raw) = verbose {
                assert!(done.text.lines().any(|line| line == raw), "{}", done.text);
            }
            assert!(!done.text.contains("__nuvo"), "{}", done.text);
            assert!(!done.text.contains("builtin jobs"), "{}", done.text);
        }
        let ended = run(&mut shell, "exit 7");
        assert_eq!(ended.exit, Some(7));
        assert!(!ended.text.contains("__nuvo"), "{}", ended.text);
    }

    #[test]
    fn shell_timeout_keeps_user_tracing_without_tracing_the_recovery() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        run(&mut shell, "set -xv");
        let done = time_out(&mut shell, "sleep 60");
        assert!(done.text.contains("sleep 60"));
        assert!(!done.text.contains("__nuvo"), "{}", done.text);
        let next = run(&mut shell, "echo next");
        assert!(
            next.text
                .lines()
                .any(|line| line.trim_start_matches('+') == " echo next")
        );
    }

    #[test]
    fn shell_notices_exec_with_continuous_background_output() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        // The start of the first bash does not count.
        run(&mut shell, ":");
        let start = Instant::now();
        // Seeing the end takes a busy computer some seconds; the time of the command is far longer.
        let done = shell
            .tool(
                "yes & exec false",
                Duration::from_secs(30),
                &AtomicBool::new(false),
                false,
                &[],
            )
            .unwrap();
        assert_eq!(done.exit, Some(1));
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn variable_lookup_keeps_last_status_for_copy() {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("input"), "data").unwrap();
        let mut shell = Shell::new(project.path());
        assert_eq!(run(&mut shell, "F=input; false").exit, Some(1));
        let command = "test $? -eq 1 && cp \"$F\" saved";
        assert_eq!(
            shell.variables(command, &AtomicBool::new(false)).unwrap()["F"],
            "input"
        );
        assert_eq!(run(&mut shell, command).exit, Some(0));
        assert_eq!(
            std::fs::read(project.path().join("saved")).unwrap(),
            b"data"
        );
    }

    #[test]
    fn variable_lookup_keeps_last_argument() {
        let project = tempfile::tempdir().unwrap();
        for (tracing, before) in [
            (false, "F=input; printf '%s' marker"),
            (true, "F=input; printf '%s' marker"),
            (false, "F=input; printf '%s' marker; false"),
            (true, "F=input; printf '%s' marker; false"),
        ] {
            let mut plain = Shell::new(project.path());
            let mut asked = Shell::new(project.path());
            for shell in [&mut plain, &mut asked] {
                if tracing {
                    run(shell, "set -x");
                }
                run(shell, before);
            }
            let command = "printf 'last=<%s>\\n' \"$_\"; : \"$F\"";
            asked.variables(command, &AtomicBool::new(false)).unwrap();
            assert_eq!(run(&mut asked, command).text, run(&mut plain, command).text);
        }
    }

    #[test]
    fn variables_are_told_while_the_person_traces() {
        let project = tempfile::tempdir().unwrap();
        let go = AtomicBool::new(false);
        for (letters, shown) in [
            ("x", [" echo a b"].as_slice()),
            ("v", &["echo $F"]),
            ("xv", &["echo $F", " echo a b"]),
        ] {
            let mut shell = Shell::new(project.path());
            run(&mut shell, &format!("F='a b'; set -{letters}"));
            for _ in 0..2 {
                let told = shell.variables("echo $F", &go).unwrap();
                assert_eq!(told["F"], "a b", "{letters}");
                let next = run(&mut shell, "echo $F").text;
                let lines = next.lines().map(|line| line.trim_start_matches('+'));
                let lines: Vec<_> = lines.collect();
                assert_eq!(lines, [shown, &["a b"]].concat(), "{letters}: {next}");
            }
            run(&mut shell, &format!("set +{letters}"));
            assert_eq!(run(&mut shell, "echo $F").text, "a b", "{letters}");
        }
    }

    #[test]
    fn a_command_can_ask_how_the_one_before_ended() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        for (before, code) in [("(exit 3)", 3), ("true", 0), ("grep x /nowhere", 2)] {
            assert_eq!(run(&mut shell, before).exit, Some(code));
            assert_eq!(run(&mut shell, "echo $?").text, code.to_string());
            assert_eq!(run(&mut shell, "echo $?").text, "0");
        }
        // It calls no trap for an error of its own.
        assert_eq!(
            run(&mut shell, "trap 'echo ERR' ERR; (exit 4)").exit,
            Some(4)
        );
        assert_eq!(run(&mut shell, "echo $?").text, "4");
        run(&mut shell, "trap - ERR; false");
        assert!(
            time_out(&mut shell, "sleep 60; echo too-late")
                .text
                .contains("time limit")
        );
        assert_eq!(run(&mut shell, "echo here").text, "here");
    }

    #[test]
    fn line_numbers_in_errors_do_not_move_while_tracing_is_off() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        for before in [":", "set -x", "set +x"] {
            run(&mut shell, before);
            // With the person's tracing one line comes before the command.
            let more = usize::from(before == "set -x");
            for (command, line) in [
                ("nosuchcmd", 1),
                ("true\nnosuchcmd", 2),
                ("echo )", 1),
                ("true\necho )", 2),
                ("echo \"line $LINENO:\"", 1),
                ("true\necho \"line $LINENO:\"", 2),
            ] {
                let text = run(&mut shell, command).text;
                let line = format!("line {}:", line + more);
                assert!(text.contains(&line), "{before}, {command}: {text}");
            }
        }
        for (command, line) in [("nosuchcmd", 4), ("true\nnosuchcmd", 5)] {
            let looked = shell
                .look(command, Duration::from_secs(5), &AtomicBool::new(false))
                .unwrap();
            let line = format!("line {line}:");
            assert!(looked.text.contains(&line), "{command}: {}", looked.text);
        }
    }

    #[test]
    fn a_program_in_the_place_of_bash_is_heard_to_its_last_byte() {
        let project = tempfile::tempdir().unwrap();
        let big = "x".repeat(15_000_000) + "LAST";
        std::fs::write(project.path().join("big"), &big).unwrap();
        // Many keys to look for make NUVO slower than the program, so most still waits at its end.
        let keys: Vec<_> = (0..100).map(|key| format!("key-{key}")).collect();
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        let mut shell = Shell::new(project.path());
        let done = shell
            .tool(
                "exec cat big",
                Duration::from_secs(60),
                &AtomicBool::new(false),
                false,
                &keys,
            )
            .unwrap();
        assert_eq!(done.exit, Some(0));
        let path = shell.output.as_ref().unwrap().path().join("output-1.txt");
        let file = std::fs::read_to_string(path).unwrap();
        assert_eq!(file.len(), big.len());
        assert!(file.ends_with("LAST"));
    }

    #[test]
    fn a_blank_line_is_not_empty_output() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        for (command, expected) in [(":", ""), (r"printf '\n'", "\n")] {
            let done = shell
                .tool(
                    command,
                    Duration::from_secs(5),
                    &AtomicBool::new(false),
                    false,
                    &[],
                )
                .unwrap();
            assert_eq!(done.exit, Some(0));
            assert_eq!(done.text, expected, "{command}");
        }
    }

    #[test]
    fn a_quick_command_starts_no_other_program() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let calls = processes::PS_CALLS.get();
        for _ in 0..100 {
            let done = shell
                .tool(
                    "true",
                    Duration::from_secs(5),
                    &AtomicBool::new(false),
                    false,
                    &[],
                )
                .unwrap();
            assert_eq!(done.exit, Some(0), "{}", done.text);
        }
        assert_eq!(processes::PS_CALLS.get(), calls);
    }

    #[test]
    fn a_timeout_appends_its_status_to_long_output_even_after_a_reset() {
        for spin in ["while :; do :; done", "trap - URG; while :; do :; done"] {
            let project = tempfile::tempdir().unwrap();
            let mut shell = Shell::new(project.path());
            let sample = "draft".repeat(20);
            assert_eq!(
                run(&mut shell, &format!("sh -c 'exec sleep 60' {sample} &")).exit,
                Some(0)
            );
            let done = shell
                .tool(
                    &format!("printf 'FIRST\\n'; for ((i=0; i<3000; i++)); do printf '%040d\\n' \"$i\"; done; printf LAST; {spin}"),
                    Duration::from_secs(1),
                    &AtomicBool::new(false),
                    false,
                    &[&sample],
                )
                .unwrap();
            assert_eq!(done.exit, None);
            assert!(done.text.starts_with("FIRST\n"));
            assert!(done.text.contains("LAST\n[Stopped after 1 s"));
            let path = shell.output.as_ref().unwrap().path().join("output-1.txt");
            assert!(done.text.contains(path.to_str().unwrap()));
            let file = std::fs::read_to_string(path).unwrap();
            assert!(file.starts_with("FIRST\n"));
            assert!(file.contains("LAST\n[Stopped after 1 s"));
            let reset = spin.starts_with("trap");
            assert_eq!(done.text.contains("The shell was reset."), reset);
            assert_eq!(
                done.text.contains("- sh -c 'exec sleep 60' [key removed]"),
                reset
            );
            assert!(!done.text.contains("draft"));
            assert!(!file.contains("draft"));
        }
    }

    #[test]
    fn a_timeout_keeps_earlier_pipeline_members_even_after_bash_restarts() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        assert_eq!(
            run(
                &mut shell,
                "sh -c 'echo $$ > left.pid;\n exec sleep 60' | sh -c 'echo $$ > right.pid; exec sleep 60' &",
            )
            .exit,
            Some(0)
        );
        assert_eq!(run(&mut shell, "exit 0").exit, Some(0));
        assert_eq!(run(&mut shell, ":").exit, Some(0));
        let late = time_out(&mut shell, "sleep 60");
        assert!(late.text.contains("kept"), "{}", late.text);
        assert_eq!(
            run(
                &mut shell,
                "kill -0 \"$(cat left.pid)\" \"$(cat right.pid)\""
            )
            .exit,
            Some(0)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lists_only_the_shells_running_background_programs() {
        let mut outside = Command::new("sleep").arg("98").spawn().unwrap();
        let mut shell = Shell::new(Path::new("/"));
        assert!(shell.background().is_empty());
        run(&mut shell, "sleep 97 & sleep 0.1");
        assert_eq!(shell.background(), vec!["sleep 97"]);
        shell.end();
        assert!(shell.background().is_empty());
        assert!(outside.try_wait().unwrap().is_none());
        outside.kill().unwrap();
        outside.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_shell_below_a_launcher() {
        let child = Command::new("/bin/sh")
            .args(["-c", "/bin/bash --noprofile --norc; :"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut child = Ending(child);
        child
            .0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"sleep 97 & sleep 0.1; echo ready\n")
            .unwrap();
        let mut ready = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        assert_eq!(
            processes::background(Pid::from_child(&child.0), true, &Jobs::default()),
            vec!["sleep 97"]
        );
    }

    fn time_out(shell: &mut Shell, command: &str) -> Outcome {
        shell
            .run(command, Duration::from_secs(1), &AtomicBool::new(false))
            .unwrap()
    }

    #[test]
    fn a_command_inside_the_file_of_a_box_ends_like_any_other() {
        let project = tempfile::tempdir().unwrap();
        let frame = project.path().join("a frame's file");
        std::fs::write(&frame, FRAME).unwrap();
        let mut shell = Shell::new(project.path());
        let mut running = Running::start(project.path(), project.path(), None).unwrap();
        running.frame = Some(frame);
        shell.running = Some(running);
        let started = run(&mut shell, "declare kept=yes; f() { sleep 60; }; echo $$").text;
        let late = time_out(&mut shell, "f");
        assert!(late.text.contains("were kept"), "{}", late.text);
        let after = run(&mut shell, "echo $$ $kept ${__nuvo_command-none}; false");
        assert_eq!(after.text, format!("{started} yes none"));
        assert_eq!(after.exit, Some(1));
    }

    #[test]
    fn a_loop_that_never_ends_is_stopped_and_the_shell_is_kept() {
        let mut shell = Shell::new(Path::new("/"));
        let original = run(
            &mut shell,
            "set -eu; exec 7< <(sleep 60); export KEPT=yes; cd /usr; echo $$",
        )
        .text;
        for (command, expected) in [
            ("while :; do :; done", "/usr\nyes"),
            (
                "spin() { while :; do :; done; }; spin; echo too-late",
                "/usr\nyes",
            ),
            (
                "cd /usr/bin; KEPT=changed; read -r -u 7 line; echo too-late",
                "/usr/bin\nchanged",
            ),
        ] {
            let late = time_out(&mut shell, command);
            assert!(
                late.text.contains("1 s") && late.text.contains("kept"),
                "{}",
                late.text
            );
            assert!(!late.text.contains("too-late"), "{}", late.text);
            assert_eq!(late.exit, None);
            let after = run(
                &mut shell,
                "[[ $- == *e* && $- == *u* ]]; echo $$; pwd; echo \"$KEPT\"",
            );
            assert_eq!(after.text, format!("{original}\n{expected}"));
        }
    }

    #[test]
    fn a_program_that_ignores_the_first_signal_is_ended() {
        let mut shell = Shell::new(Path::new("/"));
        let late = time_out(
            &mut shell,
            "sh -c 'trap \"\" TERM; echo $$; exec sleep 60'; echo too-late",
        );
        assert!(late.text.contains("kept"), "{}", late.text);
        assert!(!late.text.contains("too-late"), "{}", late.text);
        let pid = late.text.lines().next().unwrap().parse::<u32>().unwrap();
        assert_eq!(
            run(&mut shell, &format!("kill -0 {pid} 2>/dev/null")).exit,
            Some(1)
        );
    }

    #[test]
    fn a_pipe_is_ended_whole() {
        let mut shell = Shell::new(Path::new("/"));
        let late = time_out(
            &mut shell,
            "sh -c 'echo left:$$ >&2; exec sleep 60' | sh -c 'echo right:$$; exec sleep 60'",
        );
        assert!(late.text.contains("kept"), "{}", late.text);
        for side in ["left:", "right:"] {
            let pid = late
                .text
                .lines()
                .find_map(|line| line.strip_prefix(side))
                .unwrap();
            assert_eq!(
                run(&mut shell, &format!("kill -0 {pid} 2>/dev/null")).exit,
                Some(1)
            );
        }
    }

    #[test]
    fn what_an_earlier_command_left_running_is_not_ended() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        run(
            &mut shell,
            "(sleep 0.2; sleep 60 & echo $! > earlier.pid; wait) & earlier=$!",
        );
        let late = time_out(&mut shell, "wait; echo too-late");
        assert!(late.text.contains("kept"), "{}", late.text);
        assert!(!late.text.contains("too-late"), "{}", late.text);
        assert_eq!(
            run(&mut shell, "kill -0 \"$earlier\" \"$(cat earlier.pid)\"").exit,
            Some(0)
        );
    }

    #[test]
    fn a_timeout_that_cannot_be_recovered_names_the_jobs_lost_in_the_reset() {
        let mut shell = Shell::new(Path::new("/"));
        let label = "draft".repeat(JOB_NAME_LIMIT);
        let command = format!("sh -c 'exec sleep 60' {label}");
        let ready = run(&mut shell, &format!("{command} & export KEPT=yes; cd /usr"));
        assert_eq!(ready.exit, Some(0), "{}", ready.text);
        let late = shell
            .run_redacting(
                "trap - URG; while :; do :; done",
                Duration::from_secs(1),
                &AtomicBool::new(false),
                Some(&|text| text.replace("draft", "sample")),
            )
            .unwrap();
        assert!(late.text.contains("The shell was reset."), "{}", late.text);
        assert!(late.text.contains("variables and folder"), "{}", late.text);
        let name = late
            .text
            .lines()
            .find_map(|line| line.strip_prefix("- "))
            .unwrap();
        assert_eq!(name, &command.replace("draft", "sample")[..JOB_NAME_LIMIT]);
        assert_eq!(
            run(&mut shell, "pwd; echo \"KEPT=${KEPT-}\"").text,
            "/\nKEPT="
        );
    }

    #[test]
    fn a_reset_warns_when_the_process_list_cannot_be_read() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        assert_eq!(run(&mut shell, "sleep 60 &").exit, Some(0));
        processes::PS_FAIL.set(true);
        let late = time_out(&mut shell, "trap - URG; while :; do :; done");
        processes::PS_FAIL.set(false);
        assert!(
            late.text.contains("background programs may have stopped"),
            "{}",
            late.text
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_timeout_inside_bubblewrap_keeps_the_same_box() {
        let project = tempfile::tempdir().unwrap();
        let sandbox = Sandbox::new(project.path(), &[], Vec::new(), &|| false).unwrap();
        let mut shell = Shell::order(
            sandbox,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
        )
        .unwrap();
        let started = run(
            &mut shell,
            "sleep 60 & earlier=$!; export KEPT=yes; echo $$",
        );
        assert_eq!(started.exit, Some(0), "{}", started.text);
        let late = time_out(&mut shell, "sleep 60");
        assert!(late.text.contains("kept"), "{}", late.text);
        let after = run(
            &mut shell,
            "kill -0 \"$earlier\" && echo $$ && echo \"$KEPT\"",
        );
        assert_eq!(after.text, format!("{}\nyes", started.text));
    }

    #[test]
    fn a_bash_that_starts_clean_is_told_its_shell() {
        // The bash of a Mac asks the system who the person is when nobody names SHELL, and it reads
        // its first line only after the answer.
        const NAMED: &str = "env | grep '^SHELL='";
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let mut boxed = Shell::order(sandbox, end, &AtomicBool::new(false)).unwrap();
        assert_eq!(run(&mut boxed, NAMED).text, "SHELL=/bin/bash");
        let mut shell = Shell::new(&project);
        let looked = shell
            .look(NAMED, Duration::from_secs(5), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(looked.text, "SHELL=/bin/bash");
    }

    #[test]
    fn the_box_has_a_session_of_its_own() {
        let shell = Running::spawn(Command::new("/bin/bash"), true).unwrap();
        let own = Pid::from_child(&shell.child);
        assert_eq!(rustix::process::getsid(Some(own)).unwrap(), own);
    }

    #[test]
    fn the_guard_of_an_order_gets_no_home_that_the_model_writes_to() {
        const PROJECT: &str = "NUVO_TEST_PROJECT";
        let Some(project) = std::env::var_os(PROJECT) else {
            let temp = tempfile::tempdir().unwrap();
            let own = temp.path().canonicalize().unwrap();
            let project = own.join("project");
            std::fs::create_dir_all(project.join("home")).unwrap();
            std::os::unix::fs::symlink(project.join("home"), own.join("link")).unwrap();
            for (home, expected) in [
                (own.clone(), own.clone()),
                (project.join("home"), "/".into()),
                (own.join("link"), "/".into()),
                (own.join("nowhere"), "/".into()),
            ] {
                let name =
                    "shell::tests::the_guard_of_an_order_gets_no_home_that_the_model_writes_to";
                let output = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", name, "--nocapture"])
                    .env(PROJECT, &project)
                    .env("HOME", home)
                    .env("TMPDIR", project.join("home"))
                    .env("NUVO_TEST_EXPECTED", expected)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{said}");
            }
            return;
        };
        let mut shell = Shell::new(Path::new(&project));
        let sandbox = Sandbox::new(&shell.folder, &[], Vec::new(), &|| false).unwrap();
        shell.sandbox = Some(Arc::new(sandbox));
        let command = shell.guard_command(Path::new("/bin/true"));
        let set = |name: &str| {
            let mut set = command.get_envs().filter(|(known, _)| *known == name);
            set.next().and_then(|(_, value)| value).unwrap().to_owned()
        };
        assert_eq!(set("HOME"), std::env::var_os("NUVO_TEST_EXPECTED").unwrap());
        assert_eq!(set("TMPDIR"), "/tmp");
        assert_eq!(set("PATH"), SYSTEM_PATH);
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
    fn orders_begin_while_others_end() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    for _ in 0..12 {
                        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
                        let end = Instant::now() + Duration::from_secs(30);
                        let shell = Shell::order(sandbox, end, &AtomicBool::new(false));
                        assert!(shell.is_ok(), "{:?}", shell.err());
                    }
                });
            }
        });
    }

    #[test]
    fn the_end_of_a_second_shell_does_not_end_the_first() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().canonicalize().unwrap();
        let sandbox = Sandbox::new(&project, &[], Vec::new(), &|| false).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let mut first = Shell::order(sandbox, end, &AtomicBool::new(false)).unwrap();
        run(&mut first, "KEPT=yes; echo of-first > \"$TMPDIR/file\"");
        let mut second = first.beside().unwrap();
        let other = "test ! -e \"$TMPDIR/file\" && echo ran";
        assert_eq!(run(&mut second, other).text, "ran");
        second.end();
        let after = run(&mut first, "echo $KEPT; cat \"$TMPDIR/file\"");
        assert_eq!(after.text, "yes\nof-first");
    }

    #[test]
    fn a_command_that_ends_the_shell_keeps_its_exit_code_folder_and_exports() {
        let mut shell = Shell::new(Path::new("/"));
        run(&mut shell, "export KEPT=yes; cd /usr/bin; cd /usr");
        for (command, text, exit) in [
            ("echo green; code=0; exit $code", "green\n", 0),
            ("echo red; exit 3", "red\n", 3),
            ("exit", "", 0),
            ("set -e; false; echo no", "", 1),
            ("{ cd /usr/bin; cd /usr; exit 5; } >/dev/null 2>&1", "", 5),
            ("while read x; do exit 6; done <<<x", "", 6),
            ("exec >/dev/null; echo no; exit 7", "", 7),
            ("printf half; exit 8", "half\n", 8),
        ] {
            let done = run(&mut shell, command);
            assert_eq!(done.text, format!("{text}{AGAIN}"), "{command}");
            assert_eq!(done.exit, Some(exit), "{command}");
            let after = run(&mut shell, "echo $KEPT; pwd; cd - >/dev/null; pwd; cd -");
            assert_eq!(after.text, "yes\n/usr\n/usr/bin\n/usr", "{command}");
            assert_eq!(after.exit, Some(0), "{command}");
        }
        // The program itself takes the place of bash, or the last word is another's.
        for (command, text, exit) in [
            ("exec sh -c 'echo last; exit 4'", "last", Some(4)),
            ("sleep 9 & exec true", "", Some(0)),
            ("trap 'echo own' EXIT; exit 9", "own", Some(9)),
            ("kill -9 $$", "", None),
        ] {
            let done = run(&mut shell, command);
            let why = "[bash ended. It starts again with the next command.]";
            assert_eq!(done.text, format!("{text}\n{why}"), "{command}");
            assert_eq!(done.exit, exit, "{command}");
            assert_eq!(run(&mut shell, "pwd").text, "/", "{command}");
        }
        // Bash 5 does not give everything back when a function ends it, the one of a Mac does.
        assert_eq!(
            run(&mut shell, "f() { exit 2; }; f >/dev/null").exit,
            Some(2)
        );
        // A program in the background ends it before the next command. It waits for a file, so
        // that bash has answered first, however busy the computer is.
        let waiting = tempfile::tempdir().unwrap();
        let go = waiting.path().join("go");
        let bash = run(&mut shell, "echo $$")
            .text
            .trim()
            .parse::<i32>()
            .unwrap();
        let killed = run(
            &mut shell,
            &format!(
                "sleep 8 & (while [ ! -e '{}' ]; do sleep 0.01; done; kill -9 $$) &",
                go.display()
            ),
        );
        assert_eq!(killed.exit, Some(0));
        std::fs::write(&go, "").unwrap();
        let bash = Left::at(Pid::from_raw(bash).unwrap(), "bash");
        let end = Instant::now() + Duration::from_secs(10);
        while Left::run(&[&bash])[0] {
            if Instant::now() > end {
                panic!("bash goes on");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let never = run(&mut shell, "echo ran; exit 0");
        assert_eq!(never.exit, None);
        assert!(never.text.contains("bash had stopped"), "{}", never.text);
        // A descriptor of its own, and a place that is gone, do not disturb what NUVO writes.
        let own = "cd \"$(mktemp -d)\"; exec 20>log; echo first >&20; exit 0";
        assert_eq!(run(&mut shell, own).exit, Some(0));
        assert_eq!(
            run(&mut shell, "echo second >&20; cat log").text,
            "first\nsecond"
        );
        let gone = "export SHELLOPTS; set -e; mkdir a b; cd a; cd ../b; rmdir ../a; exit 3";
        assert_eq!(run(&mut shell, gone).exit, Some(3));
        assert_eq!(run(&mut shell, "set +e; echo next").text, "next");
        run(&mut shell, "exec true");
        let seen = "set -a; true";
        assert_eq!(run(&mut shell, seen).exit, Some(0));
        assert_eq!(run(&mut shell, "env | grep -c __nuvo; set +a").text, "0");
        // Its own last word stays its own, also with a later command.
        let before = run(
            &mut shell,
            "export KEPT=no; cd /usr; trap 'pwd' EXIT; set -e",
        );
        assert_eq!((before.text.as_str(), before.exit), ("", Some(0)));
        let after = run(&mut shell, "false");
        assert!(
            after.text.starts_with("/usr\n[bash ended."),
            "{}",
            after.text
        );
        assert_eq!(after.exit, Some(1));
        // What came last is not lost, and a program without output runs on until its time is up.
        let half = run(&mut shell, "printf half; sleep 9 & exec true");
        assert!(half.text.starts_with("half\n[bash ended."), "{}", half.text);
        // One that has a group of its own and speaks all the time does not hold NUVO up.
        let started = Instant::now();
        let busy = "set -m; (for i in {1..300}; do echo tick; sleep 0.01; done) & exec true";
        assert_eq!(run(&mut shell, busy).exit, Some(0));
        assert!(started.elapsed() < Duration::from_secs(2));
        let started = Instant::now();
        let quiet = run(
            &mut shell,
            "exec sh -c 'exec >/dev/null 2>&1 83<&- 84>&-; sleep 1.5; exit 7'",
        );
        assert!(started.elapsed() > Duration::from_secs(1));
        assert_eq!(quiet.exit, Some(7));
        let (short, go) = (Duration::from_millis(200), AtomicBool::new(false));
        let slow = "exec sh -c 'exec >/dev/null 2>&1; sleep 4; exit 7'";
        assert_eq!(shell.run(slow, short, &go).unwrap().exit, None);
        // Only a part of a command ends.
        let done = run(&mut shell, "(exit 3) || echo a; true | exit 4; echo $?");
        assert_eq!((done.text.as_str(), done.exit), ("a\n4", Some(0)));
    }

    #[test]
    fn a_program_in_the_background_lives_on_after_exit_and_sees_no_pipe_of_the_shell() {
        let mut shell = Shell::new(Path::new("/"));
        let started = Instant::now();
        let first = run(&mut shell, "sleep 60 & echo $!; exit 0");
        assert!(started.elapsed() < Duration::from_secs(4));
        let sleep = first.text.lines().next().unwrap();
        let after = run(&mut shell, &format!("kill -0 {sleep}; sleep 0.01 &"));
        assert_eq!(after.exit, Some(0), "{}", after.text);
        for word in ["one", "two", "three"] {
            let done = run(&mut shell, &format!("echo {word}; sleep 0.01 &"));
            assert_eq!(done.text, word);
        }
        let open = run(&mut shell, "bash -c '[ -e /dev/fd/84 ]; echo $?'");
        assert_eq!(open.text, "1");
        if cfg!(target_os = "linux") {
            // Its three streams and the folder that `ls` reads.
            assert_eq!(run(&mut shell, "ls /proc/self/fd | wc -l").text, "4");
        }
        // The new bash runs no file that a command named for its start.
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        run(
            &mut shell,
            "echo 'echo ran' > auto; export BASH_ENV=$PWD/auto; exit 0",
        );
        assert_eq!(run(&mut shell, "echo $BASH_ENV").text, "");
    }

    #[test]
    fn tells_what_the_variables_of_a_command_hold() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        let go = AtomicBool::new(false);
        assert_eq!(
            named("a $F ${G[1]} ${#H} ${!I} \\$J $1 $$ $(x) $((K)) ${L:-$M}"),
            BTreeSet::from(["F", "G", "H", "I", "J", "L", "M"])
        );
        assert!(shell.variables("ls -l", &go).unwrap().is_empty() && !shell.used());
        run(
            &mut shell,
            "set -eu; F=.env; G=(a 'b c'); H=$'two\\nlines\\n'; I=; printf() { echo no; }; (sleep 0.3; echo late) &",
        );
        let mut told = shell
            .variables("cat $F ${G[1]} \"$H\" $I $NOT_SET $HOME", &go)
            .unwrap();
        assert_eq!(told.remove("HOME"), std::env::var("HOME").ok());
        let told: Vec<_> = told
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        assert_eq!(
            told,
            [
                ("F", ".env"),
                ("G", "a b c"),
                ("H", "two\nlines\n"),
                ("I", "")
            ]
        );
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
        let done = run(
            &mut shell,
            "mkdir -p 'a b'; cd 'a b'; PWD=/elsewhere; false",
        );
        assert_eq!((done.exit, done.text.as_str()), (Some(1), ""));
        assert_eq!(shell.place(), project.join("a b"));
        let done = run(&mut shell, "rmdir \"$OLDPWD/a b\"");
        assert!(done.text.contains("starts again"), "{}", done.text);
        assert_eq!(shell.place(), project);
        assert_eq!(run(&mut shell, "pwd -P").text, project.to_str().unwrap());
        // A name can be more than one line, and end with one.
        assert_eq!(
            run(&mut shell, "mkdir $'x\\ny\\n'; cd $'x\\ny\\n'").text,
            ""
        );
        assert_eq!(shell.place(), project.join("x\ny\n"));
        assert_eq!(run(&mut shell, "cd ..").text, "");
        assert_eq!(
            run(&mut shell, "printf '%q' \"${OLDPWD##*/}\"").text,
            "$'x\\ny\\n'"
        );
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
        assert_eq!(run(&mut shell, "exit 3").exit, Some(3));
        assert_eq!(run(&mut shell, "echo back").text, "back");
        assert_eq!(run(&mut shell, "cat").exit, Some(0));
    }

    #[test]
    fn an_editor_never_holds_a_command_up() {
        let folder = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(folder.path());
        let git = "git -c user.name=a -c user.email=a@b -c core.editor='sleep 60'";
        let first = run(
            &mut shell,
            &format!("git init -q && {git} commit --allow-empty"),
        );
        assert!(
            first.text.contains("empty commit message"),
            "{}",
            first.text
        );
        assert_eq!(first.exit, Some(1));
        // What git wrote as the message is taken as it is.
        let amend = format!(
            "{git} commit -q --allow-empty -m Kept && {git} commit -q --allow-empty --amend && git log --format=%s"
        );
        assert_eq!(run(&mut shell, &amend).text.trim(), "Kept");
        // What a command asks for itself still holds.
        let own = run(
            &mut shell,
            "GIT_EDITOR='echo own' git var GIT_EDITOR; git var GIT_EDITOR",
        );
        assert_eq!(own.text.trim(), "echo own\ntrue");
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
        // Signal 0 asks on both systems whether the process is still there. On Linux it also
        // reaches a zombie, which counts as gone; a missing /proc file means gone too.
        let lives = if cfg!(target_os = "linux") {
            format!("! grep -q ') Z' /proc/{pid}/stat 2>/dev/null && kill -0 {pid} 2>/dev/null")
        } else {
            format!("kill -0 {pid} 2>/dev/null")
        };
        // No answer in time is no proof either.
        let answer = run(&mut shell, &lives).exit;
        assert!(
            answer.is_some_and(|exit| exit != 0),
            "the slow command left its child {pid} running: {answer:?}"
        );
    }

    #[test]
    fn git_is_asked_about_when_the_project_can_start_a_program() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("project");
        let git = |words: &[&str]| {
            let done = Command::new("git")
                .args(words)
                .current_dir(home.path())
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{words:?}: {}",
                String::from_utf8_lossy(&done.stderr)
            );
        };
        let soon = || Instant::now() + GIT_LIMIT;
        let looks =
            |folder: &Path| git_only_looks(&project, folder, soon(), &AtomicBool::new(false));
        git(&["init", "-q", "project"]);
        assert!(!looks(home.path()), "no project of git");
        let inside = |words: &[&str]| git(&[&["-C", "project"], words].concat());
        inside(&["remote", "add", "origin", "https://example.com/x.git"]);
        inside(&["config", "branch.main.remote", "origin"]);
        std::fs::create_dir(project.join("src")).unwrap();
        assert!(looks(&project) && looks(&project.join("src")));
        assert!(
            !git_only_looks(&project, &project, soon(), &AtomicBool::new(true)),
            "stopped"
        );
        assert!(
            !git_only_looks(&project, &project, Instant::now(), &AtomicBool::new(false)),
            "too late"
        );
        for name in [
            "diff.external",
            "diff.x.textconv",
            "filter.x.clean",
            "gpg.program",
            "include.path",
            "remote.origin.uploadpack",
            "remote.origin.promisor",
            "core.pager",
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
        use std::{fs, os::unix::fs::PermissionsExt};

        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("ls"), "").unwrap();
        std::os::unix::fs::symlink(bin.join("ls"), home.path().join("link")).unwrap();
        assert!(of_project(&bin, home.path()) && of_project(&home.path().join("link"), &bin));
        assert!(!of_project(home.path(), &bin) && !of_project(Path::new("/nowhere"), home.path()));

        let disk = Path::new("/");
        let system = tempfile::tempdir().unwrap();
        let system_bin = system.path().join("bin");
        fs::create_dir(&system_bin).unwrap();
        let owner = fs::metadata(&system_bin).unwrap().uid();
        let hosted =
            |place, project| of_project_with_system(place, project, system_bin.as_os_str(), owner);
        fs::set_permissions(&system_bin, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(hosted(&bin, disk) && !hosted(&system_bin, disk));
        assert!(!hosted(&system_bin, system.path()));
        assert!(of_project_with_system(
            &system_bin,
            disk,
            system_bin.as_os_str(),
            owner ^ 1
        ));
        // One that lies in a folder of the system, but was chosen as the project.
        assert!(hosted(&system_bin, &system_bin));
        // A folder of programs that a person may change belongs to the project around it.
        fs::set_permissions(&system_bin, fs::Permissions::from_mode(0o775)).unwrap();
        assert!(hosted(&system_bin, system.path()));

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
        let [inside, linked] = [tool, link.path().join("tool")]
            .map(|tool| format!("diff.external\n{}", tool.display()));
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
            assert_eq!(
                harmless_for_a_person(setting, project.path()),
                harmless,
                "{setting}"
            );
        }
    }

    #[test]
    fn a_look_with_git_starts_no_hook_and_no_monitor_of_the_project() {
        let project = tempfile::tempdir().unwrap();
        let mut shell = Shell::new(project.path());
        run(
            &mut shell,
            "git init -q; echo a > a; git add a; mkdir hooks",
        );
        for (name, value) in [
            ("core.hooksPath", "hooks"),
            ("core.fsmonitor", "touch ran; false"),
        ] {
            run(&mut shell, &format!("git config {name} '{value}'"));
        }
        run(
            &mut shell,
            "printf '#!/bin/sh\ntouch ran' > hooks/post-index-change; chmod +x hooks/*",
        );
        let stop = AtomicBool::new(false);
        assert!(git_only_looks(
            project.path(),
            project.path(),
            Instant::now() + GIT_LIMIT,
            &stop
        ));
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
        run(
            &mut shell,
            "ls() { echo changed; }; export -f ls; cd() { echo changed; }; X=kept; CDPATH=/usr; mkdir -p \"it's a\"/b bin",
        );
        let look = |shell: &mut Shell, command: &str| {
            shell
                .look(command, Duration::from_secs(5), &AtomicBool::new(false))
                .unwrap()
        };
        assert_eq!(look(&mut shell, "ls").text, "bin\nit's a");
        assert_eq!(shell.place(), top);
        // The shell of the chat follows, and still has what was set up in it.
        let ends = look(&mut shell, "echo seen; exit 3");
        assert_eq!((ends.text.as_str(), ends.exit), ("seen", Some(3)));
        assert_eq!(look(&mut shell, "cd \"it's a\" && cd b").exit, Some(0));
        assert_eq!(shell.place(), top.join("it's a/b"));
        let done = run(&mut shell, "echo $X; \\builtin pwd -P");
        assert_eq!(
            done.text,
            format!("kept\n{}", top.join("it's a/b").display())
        );
        look(&mut shell, "cd -");
        assert_eq!(shell.place(), top.join("it's a"));
        look(&mut shell, "cd ..");
        assert_eq!(shell.place(), top);
        assert_eq!(
            run(&mut shell, "\\builtin pwd -P").text,
            top.to_str().unwrap()
        );
        // The place before is the one of bash, for both: also when a look ends where it began.
        look(&mut shell, "cd \"it's a\" && cd b");
        assert_eq!(
            run(&mut shell, "echo \"$OLDPWD\"").text,
            top.join("it's a").to_str().unwrap()
        );
        look(&mut shell, "cd /usr && cd - && cd ../..");
        assert_eq!(shell.place(), top);
        assert_eq!(
            run(&mut shell, "echo \"$OLDPWD\"").text,
            top.join("it's a/b").to_str().unwrap()
        );
        look(&mut shell, "cd bin && cd ..");
        assert_eq!(
            run(&mut shell, "echo \"$OLDPWD\"").text,
            top.join("bin").to_str().unwrap()
        );
        let mut second = Shell::new(&top);
        look(&mut second, "cd bin; cd ..");
        assert_eq!(
            run(&mut second, "echo \"$OLDPWD\"").text,
            top.join("bin").to_str().unwrap()
        );
        // A look that is stopped takes nothing away.
        let done = shell
            .look(
                "cat /dev/zero",
                Duration::from_millis(100),
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(
            done.exit.is_none()
                && done
                    .text
                    .ends_with("[Stopped: it ran past its time limit.]")
        );
        assert_eq!(run(&mut shell, "echo $X").text, "kept");
        // The place is deleted before the shell followed.
        look(&mut shell, "cd bin");
        std::fs::remove_dir(top.join("bin")).unwrap();
        assert_eq!(run(&mut shell, "echo never").text, GONE);
        assert_eq!(
            run(&mut shell, "\\builtin pwd -P").text,
            top.to_str().unwrap()
        );
    }
}
