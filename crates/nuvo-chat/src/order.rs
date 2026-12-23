// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env, fs,
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{Mode, OFlags},
    io::{Errno, read},
};
use serde_json::{Value, json};

use crate::{
    agent::Chat,
    client::{Client, POLL, log},
    config::{Config, protect_provider_key},
    files,
    model::Access,
    options::{Accounts, Selection},
    sandbox::Sandbox,
    shell::Shell,
    tools::Tools,
};

const MAX_ACCOUNT: usize = 1024 * 1024;
const BAD_ACCOUNT: &str = "Invalid account on standard input.";
const QUESTION: &str = "QUESTION FOR THE LEAD:";

pub struct Order {
    pub order: PathBuf,
    pub result: PathBuf,
    pub limit: Duration,
    pub read: Vec<PathBuf>,
    pub env: Vec<OsString>,
    pub account_stdin: bool,
}

pub fn not_started(message: &str) -> u8 {
    let message = message.replace(['\r', '\n'], " ");
    log(&message);
    let client = Client::for_order(Box::new(io::stdout()));
    Ending::new(3, "not_started", message).report(&client)
}

impl Order {
    pub fn run(&self, signal: &AtomicBool) -> u8 {
        if !cfg!(target_os = "linux") {
            return not_started("NUVO runs an order only on Linux for now: its closed box is not built for this system yet. Chats work here.");
        }
        let Some(deadline) = Instant::now()
            .checked_add(self.limit)
            .filter(|_| !self.limit.is_zero())
        else {
            return not_started("Invalid time limit.");
        };
        let client = Client::for_order(Box::new(io::stdout()));
        let cancel = AtomicBool::new(false);
        let limits = Limits { deadline, signal };
        let ended = std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            let cancel = &cancel;
            std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    while !limits.expired() {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if wait.recv_timeout(remaining.min(POLL))
                            != Err(mpsc::RecvTimeoutError::Timeout)
                        {
                            return;
                        }
                    }
                    cancel.store(true, Ordering::Relaxed);
                })
                .map_err(|_| "The time limit could not be started.".to_owned())?;
            let ended = self.start(&client, limits, cancel);
            drop(done);
            ended
        });
        match ended {
            Ok(ending) => ending.report(&client),
            Err(message) => match limits.ending() {
                Some(ending) => ending
                    .persist(open_result(&self.result), None)
                    .report(&client),
                None => not_started(&message),
            },
        }
    }

    fn start(
        &self,
        client: &Client,
        limits: Limits<'_>,
        cancel: &AtomicBool,
    ) -> Result<Ending, String> {
        let env = self.environment()?;
        let (config, selection) = self.configuration(limits)?;
        let secrets = config.accounts.read().redactions();
        for (name, value) in &env {
            if secrets.secret_values().any(|secret| value.contains(secret)) {
                return Err(not_handed_on(name, "it holds a key of the provider account"));
            }
        }
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            order: Some(client),
        };
        let provider = access
            .provider()
            .map_err(|_| "No usable provider model is configured.")?;
        let redact = |text| config.accounts.redact(text);

        let folder = env::current_dir().map_err(|_| "The working folder is unavailable.")?;
        if !self.order.is_file() {
            return Err("The order must be a text file.".into());
        }
        let text = fs::read_to_string(&self.order)
            .map_err(|_| "The order could not be read as text.")?;
        let stop = || limits.expired();
        let sandbox = Sandbox::new(&folder, &self.read, env, &stop).map_err(redact)?;
        let folder = sandbox.folder.clone();
        let shell = Shell::order(sandbox, limits.deadline, cancel).map_err(redact)?;
        let result = open_result(&self.result)?;
        let mut chat = Chat::order(&config, Tools::new(folder, shell));
        if limits.expired() {
            return Err("The order was interrupted during startup.".into());
        }

        client.send(&json!({
            "type": "start",
            "nuvo": env!("CARGO_PKG_VERSION"),
            "model": redact(provider.selection_id),
            "effort": provider.effort.map(redact),
        }));
        let steering = chat.steering();
        let stopped = chat
            .take(redact(text), &steering)
            .map_err(Into::into)
            .and_then(|()| chat.answer(&config, client, cancel, &steering, &access));
        let answer = chat.last_text().map(|text| redact(text.to_owned()));
        drop(chat);

        let mut ending = limits.ending().unwrap_or_else(|| match stopped {
            Ok(ended) if ended.reason == "end_turn" => {
                let question = answer.as_deref().and_then(|answer| {
                    answer
                        .trim_end()
                        .lines()
                        .last()?
                        .strip_prefix(QUESTION)
                });
                match question {
                    Some(question) => Ending::new(0, "question", question.trim()),
                    None => Ending::new(0, "finished", "The order ended."),
                }
            }
            Ok(ended) => Ending::new(1, "failed", format!("The order ended: {}.", ended.reason)),
            Err(error) => {
                let mut ending = Ending::new(1, "failed", error.message);
                ending.kind = error.data.and_then(|data| data.get("kind").cloned());
                ending
            }
        });
        ending.message = redact(ending.message);
        Ok(ending.persist(Ok(result), answer.as_deref()))
    }

    /// The variables that were named with `--env`, or the reason why one is not handed on.
    fn environment(&self) -> Result<Vec<(String, String)>, String> {
        let one = |name: &OsString| {
            let shown = name.to_string_lossy();
            if let Some(why) = refused_env(&shown) {
                return Err(not_handed_on(&shown, why));
            }
            match env::var(name) {
                Ok(value) => Ok((shown.into_owned(), value)),
                Err(env::VarError::NotPresent) => Err(not_handed_on(&shown, "it is not set")),
                Err(_) => Err(not_handed_on(&shown, "its value is not text")),
            }
        };
        self.env.iter().map(one).collect()
    }

    fn configuration(&self, limits: Limits<'_>) -> Result<(Config, Option<Selection>), String> {
        if self.account_stdin {
            protect_provider_key()?;
            let input = read_account(limits)?;
            let accounts = Accounts::for_host();
            let choice = {
                let mut registry = accounts.read();
                let input = input.as_object().ok_or(BAD_ACCOUNT)?;
                let account = input
                    .get("account")
                    .filter(|value| value.is_object())
                    .ok_or(BAD_ACCOUNT)?;
                registry.set(account).map_err(|_| BAD_ACCOUNT)?;
                let model = input.get("model").and_then(Value::as_str).ok_or(BAD_ACCOUNT)?;
                let mut choice = registry.select(None, "model", model).map_err(|_| BAD_ACCOUNT)?;
                if let Some(effort) = input.get("effort") {
                    let effort = effort.as_str().ok_or(BAD_ACCOUNT)?;
                    choice = registry
                        .select(Some(&choice), "thought_level", effort)
                        .map_err(|_| BAD_ACCOUNT)?;
                }
                choice
            };
            return Ok((
                Config {
                    accounts,
                    home: PathBuf::new(),
                    emx_file: None,
                    cortex: None,
                },
                Some(choice),
            ));
        }

        let mut config = Config::from_env()?;
        config.cortex = None;
        config.emx_file = None;
        let selection = config.accounts.read().initial();
        Ok((config, selection))
    }
}

fn not_handed_on(name: &str, why: &str) -> String {
    format!("NUVO does not hand on the variable {name}: {why}.")
}

/// Why a variable of this name never goes into the closed box. A harmless name may be refused too.
fn refused_env(name: &str) -> Option<&'static str> {
    let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    if name.is_empty() || name.as_bytes()[0].is_ascii_digit() || !name.bytes().all(word) {
        return Some("it is not a name for a variable");
    }
    let name = name.to_ascii_uppercase();
    let secret = ["KEY", "TOKEN", "SECRET", "PASS", "PWD", "CREDENTIAL", "AUTH", "COOKIE"];
    if secret.iter().any(|part| name.contains(part)) {
        return Some("its name looks like a key, a token or a password");
    }
    let own = ["PATH", "HOME", "TMPDIR", "TERM", "PAGER", "ENV", "SHELLOPTS", "BASHOPTS"];
    let own_start = ["LD_", "BASH_", "GIT_", "NUVO_"];
    (own.contains(&name.as_str()) || own_start.iter().any(|start| name.starts_with(start)))
        .then_some("it could change the closed box")
}

#[derive(Clone, Copy)]
struct Limits<'a> {
    deadline: Instant,
    signal: &'a AtomicBool,
}

impl Limits<'_> {
    fn expired(self) -> bool {
        self.signal.load(Ordering::Relaxed) || Instant::now() >= self.deadline
    }

    fn ending(self) -> Option<Ending> {
        if self.signal.load(Ordering::Relaxed) {
            Some(Ending::new(5, "stopped", "The order was stopped."))
        } else if Instant::now() >= self.deadline {
            Some(Ending::new(4, "time_limit", "The order reached its time limit."))
        } else {
            None
        }
    }
}

struct Ending {
    code: u8,
    reason: &'static str,
    message: String,
    kind: Option<Value>,
}

impl Ending {
    fn new(code: u8, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
            kind: None,
        }
    }

    fn persist(self, file: Result<fs::File, String>, answer: Option<&str>) -> Self {
        let fallback;
        let text = match answer {
            Some(answer) => answer,
            None => {
                fallback = format!("{}\n", self.message.replace(['\r', '\n'], " "));
                &fallback
            }
        };
        let written = file.and_then(|mut file| {
            file.set_len(0)
                .and_then(|()| file.write_all(text.as_bytes()))
                .map_err(|_| "The result file could not be written.".into())
        });
        if let Err(message) = written {
            log(&message);
            if self.code == 0 {
                return Ending::new(1, "failed", message);
            }
        }
        self
    }

    fn report(self, client: &Client) -> u8 {
        let mut event = json!({"type": "end", "reason": self.reason, "message": self.message});
        if let Some(kind) = self.kind {
            event["kind"] = kind;
        }
        client.send(&event);
        self.code
    }
}

fn read_account(limits: Limits<'_>) -> Result<Value, &'static str> {
    let stdin = io::stdin();
    let mut fds = [PollFd::new(&stdin, PollFlags::IN)];
    let mut data = Vec::new();
    let mut buf = [0; 8192];
    while !limits.expired() {
        let timeout = limits
            .deadline
            .saturating_duration_since(Instant::now())
            .min(POLL);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: timeout.subsec_nanos().into(),
        };
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) | Err(Errno::INTR) => continue,
            Ok(_) => {}
            Err(_) => return Err(BAD_ACCOUNT),
        }
        let size = buf.len().min(MAX_ACCOUNT + 1 - data.len());
        match read(&stdin, &mut buf[..size]) {
            Ok(0) => return serde_json::from_slice(&data).map_err(|_| BAD_ACCOUNT),
            Ok(count) if data.len() + count <= MAX_ACCOUNT => data.extend_from_slice(&buf[..count]),
            Err(Errno::INTR) => continue,
            _ => return Err(BAD_ACCOUNT),
        }
    }
    Err(BAD_ACCOUNT)
}

/// The caller may name any file, also by a link of its own. But a project must not lead the
/// result out of itself: from the place where the path enters the project, no link counts and
/// there is no way back.
fn open_result(path: &Path) -> Result<fs::File, String> {
    const NOT_OPEN: &str = "The result file could not be opened.";
    let project = env::current_dir().and_then(|folder| folder.canonicalize()).map_err(|_| NOT_OPEN)?;
    let names = |path: &Path| -> Vec<OsString> {
        path.components().rev().map(|part| part.as_os_str().to_owned()).collect()
    };
    let mut left = names(&project.join(path));
    let mut real = PathBuf::new();
    let mut links = 0;
    while let Some(name) = left.pop() {
        let within = real.starts_with(&project);
        if name == ".." {
            if within && real != project {
                return Err("The path of the result file must not go back with .. in the project.".into());
            }
            real.pop();
            continue;
        }
        let next = real.join(&name); // For the name `/` that is `/`.
        // An open file of the caller has no name that its link could tell.
        let open = real.starts_with("/proc") && real.ends_with("fd");
        if !within && !open && let Ok(to) = next.read_link() {
            links += 1;
            if links > 40 {
                return Err(NOT_OPEN.into());
            }
            left.extend(names(&to));
            continue;
        }
        if !within && !left.is_empty() && !next.is_dir() {
            return Err(NOT_OPEN.into());
        }
        real = if open && !left.is_empty() { next.canonicalize().map_err(|_| NOT_OPEN)? } else { next };
    }
    let flags = OFlags::WRONLY | OFlags::CREATE;
    let mode = Mode::RUSR | Mode::WUSR;
    match real.strip_prefix(&project) {
        Ok(below) => files::folder(&project)
            .and_then(|project| files::open_below(&project, below, flags, mode))
            .map_err(|error| match Errno::from_io_error(&error) {
                Some(Errno::LOOP | Errno::NOTDIR) => "The result file must not be a link of the project.".into(),
                Some(_) => NOT_OPEN.into(),
                None => format!("The result file could not be opened. {error}"),
            }),
        Err(_) => files::open_agreed(&real, flags, mode).map_err(|_| NOT_OPEN.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::refused_env;

    #[test]
    fn environment_names_must_be_safe() {
        for name in ["A", "_", "_1", "CV2_ADMITTED", "build_mode", "LD", "GITHUB", "BASH", "NUVO"] {
            assert!(refused_env(name).is_none(), "{name}");
        }
        for name in [
            "", "1ST", "A-B", "A=B", "A B", "é", "A\nB", "my_key", "tokenize",
            "SECRET", "Password", "pWd", "credentials", "oauth", "CookieJar",
            "PATH", "home", "TMPDIR", "term", "PAGER", "env", "SHELLOPTS", "bashopts",
            "LD_PRELOAD", "ld_any", "BASH_ENV", "bash_any", "GIT_DIR", "git_any",
            "NUVO_MODEL", "nuvo_any",
        ] {
            assert!(refused_env(name).is_some(), "{name}");
        }
    }
}
