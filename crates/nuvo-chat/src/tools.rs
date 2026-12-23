// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the model can do, and what the user is asked first.

use std::{
    collections::HashSet, fs, io::Read, os::unix::fs::MetadataExt, path::PathBuf,
    sync::atomic::AtomicBool, time::{Duration, Instant},
};

use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};

use crate::{
    client::{Answer, Client},
    config::Config,
    cortex, emx, files, guard,
    lanes::{GIT_LOOKS, Lane, git_folders, lane, private_path, programs},
    shell::{GIT_LIMIT, Shell, from_project, git_only_looks},
    store::Call,
};

const DEFAULT_LIMIT: u64 = 600;
/// Cortex accepts a note of 1 to 512 bytes.
const MAX_NOTE: usize = 512;

pub struct Tools {
    pub folder: PathBuf,
    shell: Shell,
    #[cfg(test)]
    pub(crate) guard_settings: Option<(PathBuf, u32)>,
    allowed: HashSet<String>,
    /// The person said "Always in this chat" to changes of the project's files.
    changes_allowed: bool,
    /// Who this chat is in Cortex.
    worker: Option<String>,
    /// Files changed since a command last checked anything.
    pub unproven: Vec<String>,
}

pub struct Done {
    pub text: String,
    pub ok: bool,
}

type Outcome = Result<String, ToolError>;

#[derive(Debug)]
pub(crate) enum ToolError {
    Failed(String),
    Refused,
    GuardRefused(String),
}

impl From<String> for ToolError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for ToolError {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

pub fn definitions(config: &Config) -> Value {
    let tool = |name: &str, what: &str, properties: Value, required: &[&str]| {
        json!({"type": "function", "function": {
            "name": name,
            "description": what,
            "parameters": {"type": "object", "properties": properties, "required": required},
        }})
    };
    let path = json!({"type": "string", "description": "Path to the file (relative or absolute)"});
    let mut tools = vec![
        tool(
            "read",
            "Read a text file, up to 2000 lines or 50 KB. Use offset and limit for the rest.",
            json!({"path": path,
                "offset": {"type": "number", "description": "Line to start from (1-indexed)"},
                "limit": {"type": "number", "description": "Most lines to read"}}),
            &["path"],
        ),
        tool(
            "bash",
            "Run a bash command. The shell stays open, so cd and variables stay. It has no keyboard.",
            json!({"command": {"type": "string", "description": "Bash command to execute"},
                "timeout": {"type": "number", "description": "Timeout in seconds (default 600)"}}),
            &["command"],
        ),
        tool(
            "edit",
            "Replace exact text in the file named by path. Each oldText must be in it exactly once.",
            json!({"path": path, "edits": {"type": "array", "items": {
                "type": "object",
                "properties": {"oldText": {"type": "string"}, "newText": {"type": "string"}},
                "required": ["oldText", "newText"]}}}),
            &["path", "edits"],
        ),
        tool(
            "write",
            "Create a file or replace all of it. Makes missing folders.",
            json!({"path": path, "content": {"type": "string"}}),
            &["path", "content"],
        ),
    ];
    if emx::available(config) {
        tools.push(tool(
            "emx",
            "Ask how this team works (EMX): its rules for planning, review, testing, release, roles and handoffs. \
             Ask before you guess a process. Shows up to three rules; you judge if one fits.",
            json!({"question": {"type": "string"}}),
            &["question"],
        ));
    }
    if config.cortex.is_some() {
        tools.push(tool(
            "recall",
            "This project's memory in Cortex: decisions, facts, lessons and past work. \
             Give `query` to search: you get titles. Then give the `id` of a hit to read all of it.",
            json!({"query": {"type": "string"}, "id": {"type": "string"}}),
            &[],
        ));
        tools.push(tool(
            "remember",
            "Save what a later worker of this project needs to know: a decision, a fact or a \
             lesson. One or two sentences that stand on their own. Never a key, a password or \
             a person's private data.",
            json!({"text": {"type": "string"}}),
            &["text"],
        ));
    }
    Value::Array(tools)
}

impl Tools {
    pub fn new(folder: PathBuf, shell: Shell) -> Self {
        Self {
            shell,
            #[cfg(test)]
            guard_settings: None,
            folder,
            allowed: HashSet::new(),
            changes_allowed: false,
            worker: None,
            unproven: Vec::new(),
        }
    }

    /// Who this chat is from now on. Its commands get the same name for Cortex.
    pub fn sign_in(&mut self, worker: Option<String>, pane: Option<String>) {
        self.worker = worker;
        self.shell.pane = pane;
    }

    pub fn sandbox(&self) -> Option<&crate::sandbox::Sandbox> {
        self.shell.sandbox()
    }

    fn guard_settings(&self) -> (PathBuf, u32) {
        #[cfg(test)]
        if let Some(settings) = &self.guard_settings {
            return settings.clone();
        }
        (guard::PATH.into(), 0)
    }

    /// The rules of this computer that hold for this chat.
    pub fn rules(&self, session: &str, source: &str, cancel: &AtomicBool) -> Result<Option<String>, String> {
        let (path, owner) = self.guard_settings();
        guard::rules(&path, owner, &self.shell, session, &self.folder, source, cancel)
    }

    pub fn run(
        &mut self,
        config: &Config,
        client: &Client,
        session: &str,
        call: &Call,
        cancel: &AtomicBool,
    ) -> Done {
        let parsed = serde_json::from_str::<Value>(&call.arguments);
        let input = parsed.unwrap_or(Value::Null);
        let (kind, title) = describe(&call.name, &input);
        let mut shown = json!({
            "sessionUpdate": "tool_call",
            "toolCallId": call.id,
            "title": title,
            "name": call.name,
            "kind": kind,
            "status": "pending",
            "rawInput": input,
        });
        client.update(session, shown.clone());
        if let Some(shown) = shown.as_object_mut() {
            shown.remove("sessionUpdate");
        }
        let mut diff = None;
        let outcome = if input.is_object() {
            let mut turn = Turn {
                tools: self,
                config,
                client,
                session,
                shown,
                cancel,
                diff: &mut diff,
                agreed: false,
            };
            let (path, owner) = turn.tools.guard_settings();
            let decision = guard::check(&path, owner, &mut turn.tools.shell, session,
                &turn.tools.folder, &call.name, &input, cancel);
            match decision {
                Ok(guard::Decision::Allow) => turn.run(&call.name, &input),
                Ok(guard::Decision::Ask(reason)) => {
                    let reason = config.accounts.redact(reason);
                    if client.is_order() {
                        let reason = reason.trim_end_matches('.');
                        Err(ToolError::GuardRefused(format!("The guard asked for permission: {reason}. Permission refused for this order. Do not try it another way. End with one line that starts with \"QUESTION FOR THE LEAD:\".")))
                    } else {
                        turn.shown["title"] = json!(format!("{} — Guard: {}", title, reason));
                        turn.ask(None).and_then(|_| {
                            turn.agreed = true;
                            turn.run(&call.name, &input)
                        })
                    }
                }
                Ok(guard::Decision::Deny(reason)) => Err(ToolError::GuardRefused(format!(
                    "The guard denied this action: {}. Do not try it another way.", reason.trim_end_matches('.')))),
                Err(why) => Err(why.into()),
            }
        } else {
            Err("The arguments were not valid JSON. Send the call again.".into())
        };
        let (ok, refused, text) = match outcome {
            Ok(text) => (true, false, text),
            Err(ToolError::Failed(text)) => (false, false, text),
            Err(ToolError::GuardRefused(text)) => (false, true, text),
            Err(ToolError::Refused) => (false, true,
                "Permission refused for this order. Do not try it another way. End with one line that starts with \"QUESTION FOR THE LEAD:\".".into()),
        };
        let text = files::shorten(config.accounts.redact(text));
        let mut content = diff.unwrap_or_else(
            || json!({"type": "content", "content": {"type": "text", "text": text}}),
        );
        if content["type"] == "diff" {
            let registry = config.accounts.read().redactions();
            for field in ["path", "oldText", "newText"] {
                if let Some(value) = content.get_mut(field) {
                    registry.scrub_value(value);
                }
            }
        }
        client.tool_result(session, &call.id, ok, refused, &text, content);
        Done { text, ok }
    }
}

pub fn describe(name: &str, input: &Value) -> (&'static str, String) {
    let text = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
    match name {
        "read" => ("read", format!("Read {}", text("path"))),
        "edit" => ("edit", format!("Edit {}", text("path"))),
        "write" => ("edit", format!("Write {}", text("path"))),
        "bash" => ("execute", text("command")),
        "emx" => ("search", format!("Ask EMX: {}", text("question"))),
        "recall" => match input["id"].as_str() {
            Some(id) => ("read", format!("Read from project memory: {id}")),
            None => ("search", format!("Search project memory: {}", text("query"))),
        },
        "remember" => ("other", format!("Save to project memory: {}", text("text"))),
        other => ("other", other.to_owned()),
    }
}

struct Turn<'a> {
    tools: &'a mut Tools,
    config: &'a Config,
    client: &'a Client,
    session: &'a str,
    shown: Value,
    cancel: &'a AtomicBool,
    diff: &'a mut Option<Value>,
    /// The person already said yes to this very action, because the guard asked.
    agreed: bool,
}

impl Turn<'_> {
    fn run(&mut self, name: &str, input: &Value) -> Outcome {
        let text = |key: &str| {
            let missing = || {
                let all = required(&definitions(self.config), name);
                format!("`{key}` is missing. Send the call again, with all of: {all}.")
            };
            input[key].as_str().ok_or_else(missing)
        };
        let number = |key: &str| {
            let value = &input[key];
            value.as_u64().or_else(|| value.as_f64().map(|n| n as u64))
        };
        match name {
            "read" => {
                let path = files::resolve(&self.tools.folder, text("path")?);
                if let Some(sandbox) = self.tools.sandbox() {
                    let file = sandbox.read(&path)?;
                    self.begin();
                    return files::read_file(file, number("offset"), number("limit"))
                        .map_err(Into::into);
                }
                let real = path.canonicalize().unwrap_or_else(|_| path.clone());
                if private_path(&path) || private_path(&real) {
                    self.ask(None)?;
                }
                self.begin();
                files::read(&path, number("offset"), number("limit")).map_err(Into::into)
            }
            "write" => {
                let content = text("content")?;
                self.change(text("path")?, |_| Ok(content.to_owned()))
            }
            "edit" => {
                let edits = edits(input)?;
                self.change(text("path")?, |old| {
                    files::edit(old.ok_or("The file does not exist.")?, &edits)
                })
            }
            "bash" => self.bash(text("command")?, number("timeout")),
            "emx" => {
                self.begin();
                emx::ask(
                    self.config,
                    &self.tools.folder,
                    self.tools.shell.pane.as_deref(),
                    text("question")?,
                )
                .map_err(Into::into)
            }
            "recall" => {
                let cortex = self
                    .config
                    .cortex
                    .as_ref()
                    .ok_or("Cortex is not installed.")?;
                let id = input["id"].as_str();
                if let Some(id) = id
                    && !id.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
                {
                    return Err("`id` is the long number at the start of a hit.".into());
                }
                let what = id
                    .or_else(|| input["query"].as_str())
                    .ok_or("Give `query` to search, or `id` to read a hit.")?;
                self.begin();
                let mut args = match id {
                    Some(_) => vec!["record show", "--format", "json"],
                    None => vec!["search", "--limit", "8"],
                };
                // Another chat may have signed the same terminal in as someone else.
                if let Some(worker) = &self.tools.worker {
                    args.extend(["--expect-agent", worker]);
                }
                args.extend(["--", what]);
                let answer = cortex::run(
                    cortex,
                    &self.tools.folder,
                    self.tools.shell.pane.as_deref(),
                    &args,
                )?;
                Ok(if id.is_some() { cortex::record(&answer) } else { answer })
            }
            "remember" => {
                let cortex = self
                    .config
                    .cortex
                    .as_ref()
                    .ok_or("Cortex is not installed.")?;
                let text = note(text("text")?)?;
                self.begin();
                // One argument, so a text that begins with `-` is not taken for an option.
                let summary = format!("--summary={text}");
                let mut args = vec!["log", "note", &summary];
                // Another chat may have signed the same terminal in as someone else.
                if let Some(worker) = &self.tools.worker {
                    args.extend(["--expect-agent", worker]);
                }
                cortex::run(
                    cortex,
                    &self.tools.folder,
                    self.tools.shell.pane.as_deref(),
                    &args,
                )
                .map_err(Into::into)
            }
            other => Err(format!("There is no tool named {other}.").into()),
        }
    }

    fn begin(&self) {
        self.client.update(
            self.session,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": self.shown["toolCallId"],
                "status": "in_progress",
            }),
        );
    }

    /// `always` is what the user may allow for the rest of the chat.
    fn ask(&mut self, always: Option<&str>) -> Result<bool, ToolError> {
        if self.client.is_order() {
            return Err(ToolError::Refused);
        }
        if self.agreed {
            return Ok(false);
        }
        let shown = self.shown.clone();
        match self.client.ask(self.session, shown, always, self.cancel) {
            Answer::Once => Ok(false),
            Answer::Always => Ok(true),
            Answer::No => Err(
                "The user did not allow this. Do not try it another way; ask what they want."
                    .into(),
            ),
        }
    }

    fn change(
        &mut self,
        name: &str,
        make: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Outcome {
        let path = files::resolve(&self.tools.folder, name);
        let (old, new) = if let Some(sandbox) = self.tools.sandbox() {
            sandbox.change(&path, make, || self.begin())?
        } else {
            self.change_acp(&path, make)?
        };
        *self.diff = Some(json!({
            "type": "diff", "path": path, "oldText": old, "newText": new,
        }));
        let document = path
            .extension()
            .is_some_and(|end| end == "md" || end == "txt");
        if !document && !self.tools.unproven.iter().any(|file| file == name) {
            self.tools.unproven.push(name.to_owned());
        }
        Ok(format!("Saved {name}."))
    }

    fn change_acp(
        &mut self,
        path: &std::path::Path,
        make: impl FnOnce(Option<&str>) -> Result<String, String>,
    ) -> Result<(Option<String>, String), ToolError> {
        // A harmless name may be a link to a file that is not, and a file with a second name
        // may be one outside the project.
        // The way to the project may change its aim: it is followed once, and the project held.
        let project = self.tools.folder.canonicalize().map_err(|error| error.to_string())?;
        let held = files::folder(&project).map_err(|error| error.to_string())?;
        let safe = files::inside(&project, path).filter(|real| {
            !private_path(path)
                && !private_path(real)
                && !fs::metadata(path).is_ok_and(|info| info.is_file() && info.nlink() > 1)
        });
        // Ask before reading: a refusal must not reveal what is there.
        match &safe {
            None => drop(self.ask(None)?),
            Some(_) if !self.client.is_order() && !self.tools.changes_allowed => {
                self.tools.changes_allowed = self.ask(Some("changes to files of the project"))?;
            }
            Some(_) => {}
        }
        // What was checked is what is opened, and what is read is what is written.
        let mode = Mode::from_bits_truncate(0o666);
        let open = |flags| match &safe {
            Some(real) => files::open_below(&held, real, flags, mode),
            // The person agreed to where a link leads, also when nothing is there yet.
            None => files::open_agreed(path, flags - OFlags::EXCL, mode),
        };
        let file = match open(OFlags::RDWR) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string().into()),
        };
        let mut old = None;
        if let Some(mut file) = file.as_ref() {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).map_err(|error| error.to_string())?;
            old = Some(String::from_utf8(bytes).map_err(|_| "Not a text file.")?);
        }
        let new = make(old.as_deref())?;
        self.begin();
        file.map_or_else(|| open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL), Ok)
            .and_then(|file| files::replace(file, &new))
            .map_err(|error| error.to_string())?;
        Ok((old, new))
    }

    fn bash(&mut self, command: &str, limit: Option<u64>) -> Outcome {
        let mut lane = lane(command);
        let mut limit = Duration::from_secs(limit.unwrap_or(DEFAULT_LIMIT).clamp(1, 3600));
        // It runs in a shell that starts clean.
        let mut looks = lane == Lane::Fast && self.tools.sandbox().is_none();
        if looks {
            let start = Instant::now();
            let end = start + GIT_LIMIT.min(limit);
            let project = &self.tools.folder;
            let names = programs(command);
            // Where a program lies depends on what earlier commands set up.
            let which = self.tools.shell.used() && names.iter().any(|name| name == "which");
            if which || from_project(project, &names) {
                lane = Lane::Build(vec![command.trim().to_owned()]);
                looks = false;
            } else if names.iter().any(|name| name == "git")
                && !git_folders(command, self.tools.shell.place()).is_some_and(|folders| {
                    folders.iter().all(|folder| git_only_looks(project, folder, end, self.cancel))
                })
            {
                lane = Lane::Build(vec![GIT_LOOKS.to_owned()]);
                self.shown["content"] = json!([{"type": "content", "content": {
                    "type": "text",
                    "text": "NUVO asks because git could start a program here that the settings of this project name.",
                }}]);
            }
            limit = limit.saturating_sub(start.elapsed());
            if limit.is_zero() {
                return Err("[Stopped: it ran past its time limit.]".into());
            }
        }
        match &lane {
            Lane::Fast => {}
            Lane::Guarded => {
                self.ask(None)?;
            }
            Lane::Build(keys) => {
                if !self.client.is_order()
                    && !keys.iter().all(|key| self.tools.allowed.contains(key))
                    && self.ask(Some(&keys.join(", ")))?
                {
                    self.tools.allowed.extend(keys.iter().cloned());
                }
            }
        }
        self.begin();
        let shell = &mut self.tools.shell;
        let done = if looks {
            shell.look(command, limit, self.cancel)?
        } else {
            shell.run(command, limit, self.cancel)?
        };
        match done.exit {
            Some(0) => {
                if lane != Lane::Fast && !looks {
                    self.tools.unproven.clear();
                }
                Ok(if done.text.is_empty() {
                    "[no output]".into()
                } else {
                    done.text
                })
            }
            Some(code) => Err(format!("{}\n[exit {code}]", done.text).into()),
            None => Err(done.text.into()),
        }
    }
}

/// What a tool cannot do without, as the model was told.
fn required(tools: &Value, name: &str) -> String {
    let tool = tools
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["function"]["name"] == name);
    let list = tool.and_then(|tool| tool["function"]["parameters"]["required"].as_array());
    let names: Vec<_> = list
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    names.join(", ")
}

/// Cortex takes a note of 1 to 512 bytes, trimmed first. Anything else is
/// refused here, before Cortex is called.
fn note(text: &str) -> Result<&str, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(format!(
            "The text is 0 bytes after trimming, and Cortex accepts 1 to {MAX_NOTE} bytes; \
             write one or two sentences."
        ));
    }
    if text.len() > MAX_NOTE {
        return Err(format!(
            "The text is {} bytes after trimming, and Cortex accepts 1 to {MAX_NOTE} bytes; \
             shorten it.",
            text.len()
        ));
    }
    Ok(text)
}

fn edits(input: &Value) -> Result<Vec<(String, String)>, String> {
    // Models sometimes send one edit flat, or the list as text.
    let list = match &input["edits"] {
        Value::Array(list) => list.clone(),
        Value::String(text) => serde_json::from_str(text).unwrap_or_default(),
        _ => vec![input.clone()],
    };
    let edits: Option<Vec<_>> = list
        .iter()
        .map(|edit| {
            let text = |key: &str| edit[key].as_str().map(str::to_owned);
            Some((text("oldText")?, text("newText")?))
        })
        .collect();
    edits
        .filter(|edits| !edits.is_empty())
        .ok_or_else(|| "`edits` needs a list of {oldText, newText}.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Cortex;
    use crate::options::Accounts;

    #[test]
    fn a_note_is_trimmed_and_must_fit_in_512_bytes() {
        assert_eq!(note("  Ship the fix.  ").unwrap(), "Ship the fix.");
        assert_eq!(note(&"x".repeat(MAX_NOTE)).unwrap().len(), MAX_NOTE);
        for empty in ["", "   ", "\n\t "] {
            let why = note(empty).unwrap_err();
            assert!(why.contains("0 bytes") && why.contains("512"), "{why}");
        }
        // Bytes, not characters, are what Cortex counts.
        for long in ["y".repeat(MAX_NOTE + 1), "ä".repeat(257)] {
            let why = note(&long).unwrap_err();
            assert!(
                why.contains(&format!("{} bytes", long.len())) && why.contains("512"),
                "{why}"
            );
        }
    }

    #[test]
    fn remember_is_offered_exactly_when_recall_is() {
        let config = |cortex: Option<Cortex>| Config {
            accounts: Accounts::from_start(Err("none".into()), ""),
            home: PathBuf::from("/tmp/nuvo-test"),
            emx_file: None,
            cortex,
        };
        let names = |config: &Config| {
            let tools = definitions(config);
            tools
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let cortex = || {
            Some(Cortex {
                program: PathBuf::from("cortex"),
                profile: None,
            })
        };
        let with = names(&config(cortex()));
        assert!(
            with.iter().any(|name| name == "recall") && with.iter().any(|name| name == "remember"),
            "{with:?}"
        );
        assert_eq!(required(&definitions(&config(None)), "edit"), "path, edits");
        let without = names(&config(None));
        assert!(
            without
                .iter()
                .all(|name| name != "recall" && name != "remember"),
            "{without:?}"
        );
    }

    #[test]
    fn remember_is_shown_as_a_save_with_its_text() {
        let (kind, title) = describe("remember", &json!({"text": "-not an option"}));
        assert_eq!(kind, "other");
        assert_eq!(title, "Save to project memory: -not an option");
    }

    #[test]
    fn guard_asks_and_denies_before_a_file_changes() {
        use std::{io::{self, Write}, os::unix::fs::{MetadataExt, PermissionsExt}, sync::{Arc, Mutex}};
        #[derive(Clone)]
        struct Output(Arc<Mutex<Vec<u8>>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> { Ok(()) }
        }
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("guard.sh");
        let settings = dir.path().join("guard.toml");
        fs::write(&settings, format!("program = {:?}\n", program.to_str().unwrap())).unwrap();
        let owner = fs::metadata(&settings).unwrap().uid();
        let provider = crate::config::Provider::new(Some("https://example.com".into()), Some("private-provider-key".into()), None, Some("model".into()), None).unwrap();
        let config = Config { accounts: Accounts::from_start(Ok(provider), ""), home: dir.path().into(), emx_file: None, cortex: None };
        let call = Call { id: "1".into(), name: "write".into(), arguments: json!({"path":"held.txt", "content":"changed"}).to_string() };
        let file = dir.path().join("held.txt");
        for (decision, answer, order) in [("ask", Some("once"), false), ("ask", Some("no"), false), ("ask", None, true), ("deny", None, false), ("deny", None, true)] {
            fs::write(&file, "original").unwrap();
            let response = json!({"hookSpecificOutput":{"hookEventName":"PreToolUse", "permissionDecision":decision, "permissionDecisionReason":"private-provider-key says no"}});
            fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{}'\n", response)).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
            tools.guard_settings = Some((settings.clone(), owner));
            let output = Arc::new(Mutex::new(Vec::new()));
            let client = if order { Client::for_order(Box::new(Output(output.clone()))) } else { Client::new(Box::new(Output(output.clone()))) };
            let cancelled = AtomicBool::new(false);
            let done = std::thread::scope(|scope| {
                let task = scope.spawn(|| tools.run(&config, &client, "session", &call, &cancelled));
                if let Some(answer) = answer {
                    let until = Instant::now() + Duration::from_secs(5);
                    let request = loop {
                        let bytes = output.lock().unwrap().clone();
                        let text = String::from_utf8(bytes).unwrap();
                        if let Some(value) = text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).find(|v| v["method"] == "session/request_permission") { break value; }
                        assert!(Instant::now() < until, "no permission request: {text}");
                        std::thread::sleep(Duration::from_millis(10));
                    };
                    assert!(request["params"]["toolCall"]["title"].as_str().unwrap().contains("[key removed]"));
                    assert!(!request.to_string().contains("private-provider-key"));
                    assert_eq!(request["params"]["options"].as_array().unwrap().len(), 2);
                    client.answered(request["id"].as_u64().unwrap(), json!({"result":{"outcome":{"outcome":"selected", "optionId":answer}}}));
                }
                task.join().unwrap()
            });
            assert_eq!(done.ok, answer == Some("once"));
            assert_eq!(fs::read_to_string(&file).unwrap(), if done.ok { "changed" } else { "original" });
            assert!(!done.text.contains("private-provider-key"));
            if decision == "deny" { assert!(done.text.contains("Do not try it another way") && done.text.contains("[key removed]")); }
            if order { assert!(String::from_utf8(output.lock().unwrap().clone()).unwrap().contains("\"refused\":true")); }
        }
        // Where NUVO would ask as well, the person answers once.
        fs::write(&program, "#!/bin/sh\nprintf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\"}}'\n").unwrap();
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((settings.clone(), owner));
        let output = Arc::new(Mutex::new(Vec::new()));
        let client = Client::new(Box::new(Output(output.clone())));
        let remove = Call { id: "4".into(), name: "bash".into(), arguments: json!({"command":"rm held.txt"}).to_string() };
        let (cancelled, asked) = (AtomicBool::new(false), std::cell::RefCell::new(Vec::new()));
        let done = std::thread::scope(|scope| {
            let task = scope.spawn(|| tools.run(&config, &client, "session", &remove, &cancelled));
            let until = Instant::now() + Duration::from_secs(20);
            while !task.is_finished() && Instant::now() < until {
                let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
                for id in text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|v| v["method"] == "session/request_permission").filter_map(|v| v["id"].as_u64()) {
                    if !asked.borrow().contains(&id) {
                        asked.borrow_mut().push(id);
                        client.answered(id, json!({"result":{"outcome":{"outcome":"selected", "optionId":"once"}}}));
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            task.join().unwrap()
        });
        assert!(done.ok && !file.exists(), "{}", done.text);
        assert_eq!(asked.borrow().len(), 1);
        fs::write(&file, "original").unwrap();
        // The guard's allow never bypasses the order's own guarded-command rule.
        let response = json!({"hookSpecificOutput":{"hookEventName":"PreToolUse", "permissionDecision":"allow"}});
        fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{}'\n", response)).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((settings.clone(), owner));
        let client = Client::for_order(Box::new(io::sink()));
        let call = Call { id: "2".into(), name: "bash".into(), arguments: json!({"command":"rm held.txt"}).to_string() };
        let done = tools.run(&config, &client, "session", &call, &AtomicBool::new(false));
        assert!(!done.ok && done.text.contains("Permission refused for this order"));
        assert_eq!(fs::read_to_string(file).unwrap(), "original");

        // Inspect what a real tool call delivers to the guard, before it runs.
        fs::write(&program, "#!/bin/sh\ncat > observed.json\nenv > observed.env\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((settings, owner));
        for (name, input) in [
            ("bash", json!({"command":"pwd", "timeout":12})),
            ("write", json!({"path":"written.txt", "content":"hello\n"})),
        ] {
            let call = Call { id: "3".into(), name: name.into(), arguments: input.to_string() };
            let done = tools.run(&config, &client, "actual-session", &call, &AtomicBool::new(false));
            assert!(done.ok, "{}", done.text);
            let observed: Value = serde_json::from_slice(&fs::read(dir.path().join("observed.json")).unwrap()).unwrap();
            assert_eq!(observed, json!({"hook_event_name":"PreToolUse", "session_id":"actual-session", "cwd":dir.path(), "tool_name":name, "tool_input":input, "harness":"nuvo"}));
            let environment = fs::read_to_string(dir.path().join("observed.env")).unwrap();
            assert!(!environment.contains("private-provider-key"));
            assert!(!observed.to_string().contains("private-provider-key"));
        }
    }


    #[test]
    fn a_link_to_a_file_with_secrets_or_to_one_elsewhere_is_asked_about() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(dir.path().join(".env"), "TOKEN=1").unwrap();
        fs::write(other.path().join("kept.txt"), "kept").unwrap();
        fs::hard_link(other.path().join("kept.txt"), dir.path().join("second.txt")).unwrap();
        std::os::unix::fs::symlink(".env", dir.path().join("notes.txt")).unwrap();
        let config = Config { accounts: Accounts::for_host(), home: dir.path().into(), emx_file: None, cortex: None };
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        // Nobody can say yes here, so what has to be asked is not done.
        let client = Client::for_order(Box::new(std::io::sink()));
        for (name, content, done) in [("notes.txt", "x", false), ("second.txt", "x", false), ("other.txt", "x", true)] {
            let call = Call { id: "1".into(), name: "write".into(), arguments: json!({"path": name, "content": content}).to_string() };
            assert_eq!(tools.run(&config, &client, "s", &call, &AtomicBool::new(false)).ok, done, "{name}");
        }
        assert_eq!(fs::read_to_string(dir.path().join(".env")).unwrap(), "TOKEN=1");
        assert_eq!(fs::read_to_string(other.path().join("kept.txt")).unwrap(), "kept");
    }
}
