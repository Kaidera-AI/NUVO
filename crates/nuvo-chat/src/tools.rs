// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What the model can do, and what the user is asked first.

use std::{
    cell::Cell,
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};

mod missing;
mod send;

use crate::{
    client::{Answer, Client, chat_name, tool_content},
    config::Config,
    cortex, emx, files,
    fusion::twice::with_its_own_end,
    guard,
    lanes::{
        GIT_LOOKS, Lane, Unsaid, git_folders, lane, look_end, names_private, order_risk,
        order_risk_with, private_path, programs, risk, risk_with, unsaid_with, unsent, unsure,
    },
    mcp,
    pictures::Picture,
    sandbox::OrderSecrets,
    shell::{
        GIT_LIMIT, Left, MAX_TIMEOUT, ORDINARY_PATTERNS, PATTERNS, Shell, from_project,
        git_only_looks,
    },
    skills::{self, Body, Skills},
    store::{Allowed, Call},
    twin::Twin,
};

pub(crate) const DEFAULT_LIMIT: u64 = 600;
const ORDER_REFUSED: &str = "Permission refused for this order. Do not try it another way. End with one line that starts with \"QUESTION FOR THE LEAD:\".";
/// Cortex accepts a note of 1 to 512 bytes.
const MAX_NOTE: usize = 512;
pub(crate) const USER_DENIED: &str =
    "The user did not allow this. Do not try it another way; ask what they want.";

fn refused_in_order(why: &str) -> String {
    ORDER_REFUSED.replacen("order.", &format!("order: {why}."), 1)
}

/// Nobody is asked while a model only looks or checks.
const STEP_REFUSED: &str =
    "Not allowed in this step, and nobody is asked now. Go on without it, and not another way.";

/// What the calls of a model may do in one step, when two models work on a message.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum May {
    /// The ordinary tools, with the ordinary questions.
    #[default]
    Work,
    Look,
    /// A check without a copy gets only the reading tool.
    Read,
    /// Everything by bash, in a closed box that holds a copy of the project.
    Copy,
}

impl May {
    fn refuses(self, name: &str) -> Option<&'static str> {
        match (self, name) {
            (Self::Look, "write" | "edit" | "mcp" | "remember" | "name_chat" | "send_message") => {
                Some("In this step you only look. Change nothing now, and not another way.")
            }
            (Self::Copy, "write" | "edit") => Some(
                "This tool would reach the real project. Write files with bash: that works in the copy.",
            ),
            (Self::Copy, "mcp" | "remember" | "name_chat" | "send_message") => Some(STEP_REFUSED),
            _ => None,
        }
    }
}

/// A command that ran: where, and how it ended. No code: it did not finish. 127: it did not start,
/// or it was a test that found nothing to test.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Ran {
    pub folder: PathBuf,
    pub code: Option<i32>,
}

const HAS_SECRETS: &str =
    "a file with an ordinary name has the content of one that usually holds secrets";

const SECOND_NAME: &str = "this is a file that usually holds secrets, under a second name";

const LATE: &str = "it could not see within two seconds whether this opens a file that usually holds secrets. There are very many files, or the disk answers slowly";

/// Any of these gives the patterns of bash another meaning; `GLOBIGNORE` turns `dotglob` on.
const PATTERN_WORDS: [&str; 4] = ["dotglob", "nocaseglob", "extglob", "GLOBIGNORE"];

const UNSEEN: &str = "NUVO cannot see which files this command reads";

const CHANGED: &str = "The file is another one, or changed, since you were asked. Try again.";

pub struct Tools {
    pub folder: PathBuf,
    pub(crate) chat_names: bool,
    /// The app stores messages to other workers.
    pub(crate) messages: bool,
    /// Messages without an answer, each with the number under which it was sent.
    unconfirmed: Vec<(Value, String)>,
    pub(crate) skills: Skills,
    pub(crate) mcp: mcp::Servers,
    /// The bytes of one part of a file. A small model takes less at once, and then asks for more.
    pub(crate) room: usize,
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
    /// What another model may not get without a question, where it works without a closed box.
    pub(crate) private: Option<Arc<OrderSecrets>>,
    /// Commands only look: nobody sees what a review in a chat does.
    pub(crate) only_looks: bool,
    /// What this step of two models allows.
    pub(crate) may: May,
    /// The person gets questions, but no rows of what goes on.
    pub(crate) quiet: bool,
    /// A test behind `| tail` ends with its own code, not with the one of `tail`.
    pub(crate) own_end: bool,
    /// Programs that ended between Fusion steps, for the order's report.
    pub(crate) ended_background: Vec<String>,
}

pub struct Done {
    pub text: String,
    pub ok: bool,
    pub picture: Option<Picture>,
    pub(crate) broken: bool,
    pub(crate) may_have_changed_files: bool,
    pub(crate) ran: Option<Ran>,
}

type Outcome = Result<String, ToolError>;

#[derive(Debug)]
pub(crate) enum ToolError {
    Failed(String),
    /// Why it is not done, without a full stop: every refusal names its reason.
    Refused(String),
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
    every_tool(emx::available(config), config.cortex.is_some())
}

/// What a model is told about each tool. The rules and the memory of a team are not everywhere.
pub(crate) fn every_tool(emx: bool, cortex: bool) -> Value {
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
            "Read a text file, up to 2000 lines or 50 KB (offset and limit give the rest), or look at a picture: PNG, JPEG, GIF or WebP.",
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
    if emx {
        tools.push(tool(
            "emx",
            "Ask how this team works (EMX): its rules for planning, review, testing, release, roles and handoffs. \
             Ask before you guess a process. Shows up to three rules; you judge if one fits.",
            json!({"question": {"type": "string"}}),
            &["question"],
        ));
    }
    if cortex {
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
            chat_names: false,
            messages: false,
            unconfirmed: Vec::new(),
            skills: Skills::default(),
            mcp: mcp::Servers::default(),
            room: files::MAX_BYTES,
            #[cfg(test)]
            guard_settings: None,
            folder,
            allowed: HashSet::new(),
            changes_allowed: false,
            worker: None,
            unproven: Vec::new(),
            private: None,
            only_looks: false,
            may: May::Work,
            quiet: false,
            own_end: false,
            ended_background: Vec::new(),
        }
    }

    /// For a second model: the same project, with its own shell and the same restrictions.
    pub(crate) fn beside(&self) -> Result<Self, String> {
        let mut tools = Self::new(self.folder.clone(), self.shell.beside()?);
        tools.own_end = true;
        Ok(tools)
    }

    pub(crate) fn definitions(&self, config: &Config) -> Value {
        let mut tools = definitions(config);
        if self.chat_names && !self.only_looks {
            tools.as_array_mut().unwrap().push(json!({"type":"function", "function": {
                "name":"name_chat", "description":"Give this chat another name. Only when the person asks for it.",
                "parameters":{"type":"object", "properties":{"name":{"type":"string"}}, "required":["name"]}
            }}));
            if self.messages {
                tools.as_array_mut().unwrap().push(send::definition());
            }
        }
        if self
            .sandbox()
            .and_then(crate::sandbox::Sandbox::bash_unavailable)
            .is_some()
            && let Some(tools) = tools.as_array_mut()
        {
            tools.retain(|tool| tool["function"]["name"] != "bash");
        }
        if self.may == May::Read {
            if let Some(tools) = tools.as_array_mut() {
                tools.retain(|tool| tool["function"]["name"] == "read");
            }
            return tools;
        }
        if let Some(mcp) = self.mcp.definition(&config.accounts)
            && let Some(tools) = tools.as_array_mut()
        {
            tools.push(mcp);
        }
        tools
    }

    /// Who this chat is from now on. Its commands get the same name for Cortex.
    pub fn sign_in(&mut self, worker: Option<String>, pane: Option<String>) {
        self.worker = worker;
        self.shell.pane = pane;
    }

    /// The commands go to another shell from now on. Gives back the one before.
    pub(crate) fn swap_shell(&mut self, shell: Shell) -> Shell {
        std::mem::replace(&mut self.shell, shell)
    }

    /// What the person allowed in this chat holds for whoever works in it.
    pub(crate) fn allow_as(&mut self, other: &Self) {
        self.allowed.extend(other.allowed.iter().cloned());
        self.changes_allowed |= other.changes_allowed;
    }

    /// Runs a command once more where it ran before, with the ordinary questions.
    pub(crate) fn again(
        &mut self,
        config: &Config,
        client: &Client,
        session: &str,
        (folder, command): (&Path, &str),
        cancel: &AtomicBool,
    ) -> Option<Ran> {
        if self.shell.place() != folder {
            let folder = folder.to_str()?.replace('\'', r"'\''");
            let go = format!("cd -- '{folder}'");
            if self.shell.look(&go, GIT_LIMIT, cancel).ok()?.exit != Some(0) {
                return None;
            }
        }
        let call = Call {
            id: crate::model::unique(),
            name: "bash".into(),
            arguments: json!({"command": command}).to_string(),
        };
        self.run(config, client, session, &call, cancel)
            .ran
            .filter(|ran| ran.folder == folder)
    }

    /// Look once more before another model gets to see the project.
    pub(crate) fn observe_secrets(&self) -> Result<usize, String> {
        self.shell.observe_secrets()
    }

    /// Whether a file usually holds secrets, or has the content of one that does.
    fn private(&self, path: &Path, real: &Path) -> bool {
        let listed = |list: &Arc<OrderSecrets>| list.hides_host_path(path);
        private_path(path) || private_path(real) || self.private.as_ref().is_some_and(listed)
    }

    pub fn sandbox(&self) -> Option<&crate::sandbox::Sandbox> {
        self.shell.sandbox()
    }

    pub(crate) fn find_skills(&self) -> Skills {
        let home = std::env::var_os("HOME");
        Skills::find(&self.folder, home.as_deref().map(Path::new), self.sandbox())
    }

    /// What the person reads once about skills that lie in the folder of another program.
    pub(crate) fn skills_not_read(&self, state: &Path) -> Vec<String> {
        let home = std::env::var_os("HOME");
        skills::not_read(&self.folder, home.as_deref().map(Path::new), state)
    }

    fn guard_settings(&self) -> (PathBuf, u32) {
        #[cfg(test)]
        if let Some(settings) = &self.guard_settings {
            return settings.clone();
        }
        (guard::PATH.into(), 0)
    }

    /// The guard decides before a skill is read. The body is the skill's own text.
    pub(crate) fn skill_body(
        &mut self,
        config: &Config,
        client: &Client,
        session: &str,
        cancel: &AtomicBool,
        path: &Path,
    ) -> Result<Body, String> {
        let input = json!({"path": path});
        let (settings, owner) = self.guard_settings();
        let decision = guard::check(
            &settings,
            owner,
            &mut self.shell,
            session,
            &self.folder,
            "read",
            &input,
            cancel,
        )
        .map_err(|why| config.accounts.redact(why))?;
        match decision {
            guard::Decision::Allow | guard::Decision::Unconfigured => {}
            guard::Decision::Ask(reason) if client.is_order() => {
                let reason = config.accounts.redact(reason);
                let reason = reason.trim_end_matches('.');
                return Err(format!(
                    "The guard asked for permission: {reason}. Permission refused for this order. Do not try it another way. End with one line that starts with \"QUESTION FOR THE LEAD:\"."
                ));
            }
            guard::Decision::Ask(reason) => {
                let (kind, title) = describe("read", &input);
                let mut call = json!({
                    "toolCallId": crate::model::unique(), "title": config.accounts.redact(title),
                    "kind": kind, "status": "pending", "rawInput": input,
                });
                crate::client::guarded(&mut call, &config.accounts.redact(reason));
                if client.ask(session, call, None, false, false, cancel) != Answer::Once {
                    return Err(USER_DENIED.into());
                }
            }
            guard::Decision::Deny(reason) => {
                let reason = config.accounts.redact(reason);
                return Err(format!(
                    "The guard denied this action: {}. Do not try it another way.",
                    reason.trim_end_matches('.')
                ));
            }
        }
        self.skills
            .for_read(path)
            .filter(|skill| skill.path() == path)
            .and_then(|skill| skill.body(self.sandbox(), |text| config.accounts.redact(text)))
            .ok_or_else(|| {
                "NUVO could not read this skill. Open the chat again to refresh the list.".into()
            })
    }

    /// The rules of this computer that hold for this chat.
    pub fn rules(
        &self,
        session: &str,
        source: &str,
        cancel: &AtomicBool,
    ) -> Result<Option<String>, String> {
        let (path, owner) = self.guard_settings();
        guard::rules(
            &path,
            owner,
            &self.shell,
            session,
            &self.folder,
            source,
            cancel,
        )
    }

    pub(crate) fn end_shell(&mut self) -> Vec<String> {
        self.shell.end()
    }

    pub(crate) fn left(&self, config: &Config) -> Vec<Left> {
        self.shell.left(config)
    }

    pub(crate) fn check_command(
        &self,
        session: &str,
        command: &str,
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let mut shell = self.shell.fresh_order();
        let (path, owner) = self.guard_settings();
        let input = json!({"command": command});
        match guard::check(
            &path,
            owner,
            &mut shell,
            session,
            &self.folder,
            "bash",
            &input,
            cancel,
        )? {
            guard::Decision::Allow | guard::Decision::Unconfigured => {}
            guard::Decision::Ask(reason) => return Err(order_guard_asked(&reason)),
            guard::Decision::Deny(reason) => return Err(guard_denied(&reason)),
        }
        Ok(())
    }

    /// The box for a check that may run. No program of the order runs beside it.
    pub(crate) fn check_box(&self, command: &str) -> crate::order::Made {
        let sandbox = self
            .shell
            .sandbox()
            .ok_or("The order sandbox is unavailable.")?;
        sandbox.observe_secrets(|| false)?;
        let (mut process, private_files, end) = sandbox
            .command_with_end(&sandbox.launcher()?)
            .map_err(|error| format!("The check could not start: {error}"))?;
        process.args(crate::order::gate(command));
        Ok((process, private_files, end))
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
        let original = parsed.unwrap_or(Value::Null);
        let input = own_form(&call.name, original.clone());
        let definitions = self.definitions(config);
        let unused = unused_arguments(&definitions, &call.name, &input, &original);
        let problem = broken_call(&definitions, call, &input);
        let broken = problem.is_some();
        let mut shown = step(call, &input);
        if !self.quiet {
            client.update(session, shown.clone());
        }
        if let Some(shown) = shown.as_object_mut() {
            shown.remove("sessionUpdate");
        }
        let full_access = client.full_access();
        let words = format!(
            "{} {}",
            input["command"].as_str().unwrap_or_default(),
            input["path"].as_str().unwrap_or_default()
        );
        let folder = self.folder.clone();
        let place = match call.name.as_str() {
            "bash" => self.shell.real_place(),
            _ => folder.clone(),
        };
        // Before the call, so that streamed output is clean; after it, for what the call made.
        let read_private = |walk: bool| {
            full_access.and_then(|full| {
                crate::hidden::refresh(&config.accounts, full, &folder, &place, &words, walk)
            })
        };
        let shell = call.name == "bash";
        let over = read_private(shell);
        crate::hidden::watch();
        let mut diff = None;
        let mut picture = None;
        let mut may_have_changed_files = false;
        let mut ran = None;
        let mut elapsed = None;
        let outcome = if call.name == "bash"
            && let Some(why) = self
                .sandbox()
                .and_then(crate::sandbox::Sandbox::bash_unavailable)
        {
            Err(why.into())
        } else if (call.name == "mcp" && (client.is_order() || !self.mcp.has_servers()))
            || (matches!(call.name.as_str(), "name_chat" | "send_message") && client.is_order())
        {
            Err(format!("There is no tool named {}.", call.name).into())
        } else if let Some(problem) = problem {
            Err(problem.into())
        } else if let Some(why) = self.may.refuses(&call.name) {
            Err(ToolError::GuardRefused(why.into()))
        } else {
            let (path, owner) = self.guard_settings();
            let decision = guard::check(
                &path,
                owner,
                &mut self.shell,
                session,
                &self.folder,
                &call.name,
                &input,
                cancel,
            );
            let mut turn = Turn {
                tools: self,
                config,
                client,
                session,
                shown,
                cancel,
                diff: &mut diff,
                picture: &mut picture,
                may_have_changed_files: &mut may_have_changed_files,
                ran: &mut ran,
                elapsed: &mut elapsed,
                agreed: false,
                private: false,
                unclear: false,
                guarded: false,
                guard_configured: matches!(
                    decision,
                    Ok(guard::Decision::Allow | guard::Decision::Ask(_))
                ),
            };
            match decision {
                Ok(guard::Decision::Allow | guard::Decision::Unconfigured) => {
                    turn.run(&call.name, &input)
                }
                Ok(guard::Decision::Ask(reason)) if call.name == "name_chat" => {
                    Err(ToolError::GuardRefused(format!(
                        "The guard asked for permission: {}. Ask the computer owner to allow this tool.",
                        config.accounts.redact(reason)
                    )))
                }
                Ok(guard::Decision::Ask(reason))
                    if call.name == "bash"
                        && client.full_access() == Some(true)
                        && crate::big_delete::refuses(
                            &reason,
                            input["command"].as_str().unwrap_or_default(),
                            &turn.tools.shell.real_place(),
                        ) =>
                {
                    Err(ToolError::GuardRefused(crate::big_delete::REFUSED.into()))
                }
                Ok(guard::Decision::Ask(reason)) => {
                    let reason = config.accounts.redact(reason);
                    if client.is_order() {
                        Err(ToolError::GuardRefused(if turn.tools.may == May::Work {
                            order_guard_asked(&reason)
                        } else {
                            format!("The guard asked for permission: {reason}. {STEP_REFUSED}")
                        }))
                    } else {
                        crate::client::guarded(&mut turn.shown, &reason);
                        // MCP asks with its own scope; a file change asks with the diff.
                        turn.guarded = call.name == "mcp"
                            || matches!(call.name.as_str(), "edit" | "write")
                                && turn.tools.sandbox().is_none();
                        let asked = if turn.guarded {
                            Ok(Answer::Once)
                        } else {
                            turn.ask(None, false)
                        };
                        asked.and_then(|_| {
                            turn.agreed = !turn.guarded;
                            if !turn.guarded {
                                crate::client::rule_answered(&mut turn.shown);
                            }
                            turn.run(&call.name, &input)
                        })
                    }
                }
                Ok(guard::Decision::Deny(reason)) => {
                    Err(ToolError::GuardRefused(guard_denied(&reason)))
                }
                Err(why) => Err(why.into()),
            }
        };
        let (ok, refused, text) = match outcome {
            Ok(text) => (true, false, text),
            Err(ToolError::Failed(text)) => (false, false, text),
            Err(ToolError::GuardRefused(text)) => (false, true, text),
            Err(ToolError::Refused(why)) => match self.may {
                May::Work => (false, true, refused_in_order(&why)),
                _ => (false, true, format!("{STEP_REFUSED} The reason: {why}.")),
            },
        };
        let over = read_private(shell && may_have_changed_files).or(over);
        let mut text = files::shorten(config.accounts.redact(text));
        if let Some(unused) = unused {
            text.push_str(&format!("\n\n{unused}"));
        }
        if self.sandbox().is_some() && git_is_closed(&text) {
            text.push_str(GIT_CLOSED);
        }
        if let Some(elapsed) = elapsed {
            text.push_str(&format!(
                "\n[It took {} s. A command as slow as this can run in the background with & and its output in a file, while you go on.]",
                elapsed.as_secs()
            ));
        }
        let mut text = config.accounts.redact(text);
        if crate::hidden::hid(&config.accounts, &text) {
            text.push_str(&format!("\n{}", crate::hidden::LINE));
        }
        if let Some(why) = over {
            let why = config.accounts.redact(why);
            text.push_str(&format!(
                "\nNUVO could not hide the values of every private file: {why}."
            ));
        }
        let shown_picture = picture.as_ref().filter(|_| !client.is_order());
        let content = diff.map_or_else(|| tool_content(&text, shown_picture), |diff| vec![diff]);
        if !self.quiet {
            client.tool_result(session, &call.id, ok, refused, &text, content);
        }
        Done {
            text,
            ok,
            picture,
            broken,
            may_have_changed_files,
            ran,
        }
    }
}

fn unused_arguments(tools: &Value, name: &str, input: &Value, original: &Value) -> Option<String> {
    if name == "mcp" {
        return None;
    }
    let properties = tools.as_array()?.iter().find_map(|tool| {
        (tool["function"]["name"] == name)
            .then(|| tool["function"]["parameters"]["properties"].as_object())
            .flatten()
    })?;
    let mut unused = Vec::new();
    for key in input.as_object()?.keys() {
        let alias = match key.replace('_', "").to_lowercase().as_str() {
            "filepath" if matches!(name, "read" | "write" | "edit") => Some("path"),
            "cmd" if name == "bash" => Some("command"),
            _ => None,
        };
        if !properties.contains_key(key) && alias.is_none_or(|key| !properties.contains_key(key)) {
            unused.push(original_key(original, key));
        }
    }
    if name == "edit" {
        for edit in input["edits"].as_array().into_iter().flatten() {
            for key in edit.as_object().into_iter().flatten().map(|(key, _)| key) {
                let normalized = key.replace('_', "").to_lowercase();
                if !matches!(
                    normalized.as_str(),
                    "oldtext" | "oldstring" | "oldstr" | "newtext" | "newstring" | "newstr"
                ) && !unused.contains(&key.as_str())
                {
                    unused.push(key);
                }
            }
        }
    }
    nuvo_answers::unused_arguments(
        &unused,
        &properties.keys().map(String::as_str).collect::<Vec<_>>(),
    )
}

fn original_key<'a>(original: &'a Value, key: &'a str) -> &'a str {
    original
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name)
        .find_map(|name| {
            let mut field = json!({name: null});
            own_names(&mut field);
            field.get(key).map(|_| name.as_str())
        })
        .unwrap_or(key)
}

/// Give the model an example made from the same schema as its tool list.
fn broken_call(tools: &Value, call: &Call, input: &Value) -> Option<String> {
    let mut functions = tools
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| &tool["function"]);
    let names = functions.clone().filter_map(|tool| tool["name"].as_str());
    let Some(schema) = functions
        .find(|tool| tool["name"] == call.name)
        .map(|tool| &tool["parameters"])
    else {
        // Small models ask for tools of other programs, again and again.
        let names = names.collect::<Vec<_>>().join(", ");
        return Some(format!(
            "There is no tool named {}. The tools are: {names}.",
            call.name
        ));
    };
    let valid = match call.name.as_str() {
        "edit" => input["path"].is_string() && edits(input).is_ok(),
        "recall" => {
            (input["query"].is_string() || input["id"].is_string()) && matches_schema(schema, input)
        }
        _ => input.is_object() && matches_schema(schema, input),
    };
    if valid {
        return None;
    }
    let example = if call.name == "recall" {
        json!({"query":"text"})
    } else {
        example_input(schema)
    };
    let more = more_arguments(schema, &example);
    Some(format!(
        "The arguments could not be read. Send the call again in this form: {example}{more}"
    ))
}

/// The arguments that the example leaves out, because a call can do without them.
fn more_arguments(schema: &Value, example: &Value) -> String {
    let more: Vec<_> = schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| example.get(name).is_none())
        .map(|(name, kind)| match kind["type"].as_str() {
            Some(kind) => format!("{name} ({kind})"),
            None => name.clone(),
        })
        .take(20)
        .collect();
    if more.is_empty() {
        return String::new();
    }
    format!("\nIt can also have: {}.", more.join(", "))
}

fn matches_schema(schema: &Value, input: &Value) -> bool {
    match schema["type"].as_str() {
        Some("object") => input.as_object().is_some_and(|object| {
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .all(|key| object.contains_key(key))
                && object.iter().all(|(key, value)| {
                    let property = &schema["properties"][key];
                    property.is_null() || matches_schema(property, value)
                })
        }),
        Some("array") => input.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| matches_schema(&schema["items"], item))
        }),
        Some("string") => input.is_string(),
        Some("number") | Some("integer") => input.is_number(),
        Some("boolean") => input.is_boolean(),
        _ => true,
    }
}

fn example_input(schema: &Value) -> Value {
    match schema["type"].as_str() {
        Some("object") => {
            let mut object = serde_json::Map::new();
            for key in schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let value = if key == "path" {
                    json!("src/main.rs")
                } else {
                    example_input(&schema["properties"][key])
                };
                object.insert(key.to_owned(), value);
            }
            Value::Object(object)
        }
        Some("array") => json!([example_input(&schema["items"])]),
        // One of the words it can be, if only some are right.
        Some("string") => schema["enum"].get(0).cloned().unwrap_or(json!("text")),
        Some("number" | "integer") => json!(1),
        Some("boolean") => json!(true),
        _ => Value::Null,
    }
}

/// Models like to stash their work to see whether a test failed before it. In the closed box they
/// cannot, so they are told what does the same.
const GIT_CLOSED: &str = "\n[In this order Git's own data stays as it is: nothing can be stashed or committed, and nothing has to be. For the files as they were: before=$(mktemp -d \"$TMPDIR/before.XXXXXX\") && git archive HEAD | tar -x -C \"$before\"]";

/// Linux says that the file system is read-only, a Mac that the operation is not permitted.
fn git_is_closed(text: &str) -> bool {
    text.lines().any(|line| {
        line.contains("/.git/")
            && (line.ends_with("Read-only file system")
                || line.ends_with("Operation not permitted"))
    })
}

/// Some models give milliseconds, as other programs want them. Three to nine whole hours are seconds.
fn time_limit(asked: Option<u64>) -> Duration {
    let seconds = match asked {
        Some(asked) if asked >= 10_000 && (asked >= 36_000 || asked % 3600 != 0) => asked / 1000,
        asked => asked.unwrap_or(DEFAULT_LIMIT),
    };
    Duration::from_secs(seconds.clamp(1, MAX_TIMEOUT))
}

/// Most such steps only tidy up, so the model may go on without it.
fn order_refused(word: &str) -> String {
    // What to do comes first: a model reads the start of a refusal best.
    let first = match word {
        "chmod" => "start a script with `bash <file>`, then it needs no `chmod`. ",
        "rm" | "rmdir" | "unlink" => {
            "leave files of your own tests and builds where they are and name them in one line of \
             your last answer. "
        }
        _ => "",
    };
    format!(
        "Permission refused for this order: {first}`{word}` needs a person's yes, and nobody can be asked. \
         Nothing of this command ran. If the word is no command here but only text, such as a \
         message or a name, put another word in its place and run the command again; text for a \
         file goes in with the `write` tool. Otherwise do not do the same in another way: if the \
         task can be done without this step, leave it out, go on, and name it in one line of your \
         last answer. \
         Do not ask about it; files that a test or a build left behind may stay. Only if the task \
         needs exactly this step, stop. End with one line that starts with \
         \"QUESTION FOR THE LEAD:\"."
    )
}

#[cfg(test)]
mod refusal_tests {
    use super::order_refused;

    #[test]
    fn a_refusal_in_an_order_says_first_what_to_do() {
        for (word, first) in [
            ("chmod", "start a script with `bash <file>`"),
            ("rm", "leave files of your own tests"),
            ("rmdir", "leave files of your own tests"),
            ("unlink", "leave files of your own tests"),
            ("kill", "`kill` needs a person's yes"),
        ] {
            let said = order_refused(word);
            let start = format!("Permission refused for this order: {first}");
            assert!(said.starts_with(&start), "{said}");
            assert!(
                said.contains(&format!("`{word}` needs a person's yes")),
                "{said}"
            );
        }
    }
}

/// The command with what its variables stand for. The shell leaves them alone in single quotes and
/// behind a backslash.
fn with_values(command: &str, values: &BTreeMap<String, String>) -> String {
    let mut filled = String::new();
    let (mut single, mut double) = (false, false);
    let mut rest = command;
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '\\' if !single => taken += rest[1..].chars().next().map_or(0, char::len_utf8),
            '$' if !single => {
                let inner = rest[1..].strip_prefix('{').unwrap_or(&rest[1..]);
                let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
                let end = inner.find(|c| !word(c)).unwrap_or(inner.len());
                let braces = rest.len() - 1 - inner.len();
                let closed = braces == 0 || inner[end..].starts_with('}');
                if let Some(value) = values.get(&inner[..end]).filter(|_| closed) {
                    filled.push_str(value);
                    rest = &rest[1 + braces + end + braces..];
                    continue;
                }
            }
            _ => {}
        }
        filled.push_str(&rest[..taken]);
        rest = &rest[taken..];
    }
    filled
}

/// Why NUVO does not start an order with this check, if it does not.
pub(crate) fn check_refused(command: &str, allowed: &[String]) -> Option<String> {
    let word = risk_with(command, allowed).filter(|_| lane(command) == Lane::Guarded)?;
    Some(format!(
        "NUVO does not run this check: `{word}` needs a person's yes, and an order has nobody to ask."
    ))
}

fn order_guard_asked(reason: &str) -> String {
    format!(
        "The guard asked for permission: {}. {ORDER_REFUSED}",
        reason.trim_end_matches('.')
    )
}

fn guard_denied(reason: &str) -> String {
    format!(
        "The guard denied this action: {}. Do not try it another way.",
        reason.trim_end_matches('.')
    )
}

fn change_diff(config: &Config, path: &Path, old: Option<&str>, new: &str) -> Value {
    let mut diff = json!({"type": "diff", "path": path, "oldText": old, "newText": new});
    let registry = config.accounts.read().redactions();
    for field in ["path", "oldText", "newText"] {
        registry.scrub_value(&mut diff[field]);
    }
    diff
}

/// A tool call as the host shows it.
pub fn step(call: &Call, input: &Value) -> Value {
    let (kind, title) = describe(&call.name, input);
    let mut shown = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": call.id,
        "title": title,
        "name": call.name,
        "kind": kind,
        "status": "pending",
        "rawInput": input,
    });
    // The person sees whose tool it is and what it gets, not NUVO's own way to it.
    if call.name == "mcp"
        && let Some(fields) = shown.as_object_mut()
    {
        let part = |key: &str| mcp::inline(input[key].as_str().unwrap_or_default());
        if let Some(arguments) = input.get("arguments") {
            fields["name"] = json!(format!("mcp__{}__{}", part("server"), part("tool")));
            fields["rawInput"] = arguments.clone();
        } else {
            // Without a name the host shows the title.
            fields.remove("name");
            fields.remove("rawInput");
        }
    }
    shown
}

fn describe(name: &str, input: &Value) -> (&'static str, String) {
    let text = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
    match name {
        "read" => ("read", format!("Read {}", text("path"))),
        "edit" => ("edit", format!("Edit {}", text("path"))),
        "write" => ("edit", format!("Write {}", text("path"))),
        "bash" => ("execute", text("command")),
        "mcp" => {
            let server = mcp::inline(&text("server"));
            let tool = mcp::inline(&text("tool"));
            let title = if tool.is_empty() {
                format!("List tools on MCP server {server}")
            } else if input.get("arguments").is_none() {
                format!("Look up {tool} on MCP server {server}")
            } else {
                format!("Call {tool} on MCP server {server}")
            };
            ("execute", title)
        }
        "emx" => ("search", format!("Ask EMX: {}", text("question"))),
        "recall" => match input["id"].as_str() {
            Some(id) => ("read", format!("Read from project memory: {id}")),
            None => (
                "search",
                format!("Search project memory: {}", text("query")),
            ),
        },
        "remember" => ("other", format!("Save to project memory: {}", text("text"))),
        "name_chat" => ("other", "Give this chat another name".into()),
        "send_message" => (
            "other",
            mcp::inline(&format!(
                "Send a message to {}: {}",
                text("to").trim(),
                text("subject")
            )),
        ),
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
    picture: &'a mut Option<Picture>,
    may_have_changed_files: &'a mut bool,
    ran: &'a mut Option<Ran>,
    elapsed: &'a mut Option<Duration>,
    /// The person already said yes to this very action, because the guard asked.
    agreed: bool,
    /// The next question is about something that may hold secrets.
    private: bool,
    /// The question is about something that perhaps holds secrets: it is asked, without the mark.
    unclear: bool,
    /// The guard wants a question even when the person has already allowed this action.
    guarded: bool,
    guard_configured: bool,
}

/// Why NUVO asks when the time for looking is over.
fn late(end: Instant) -> Option<(String, bool)> {
    (Instant::now() > end).then(|| (LATE.into(), false))
}

/// What to ask when the looks have ended. Out of time, only a question about a private file may stand
/// for itself: any other one, and none, would hide that NUVO did not see everything.
fn in_time(found: Option<(String, bool)>, end: Instant) -> Option<(String, bool)> {
    match found {
        Some((_, true)) => found,
        other => late(end).or(other),
    }
}

impl Turn<'_> {
    fn missing(&self, project: &Path, path: &Path, requested: &str) -> String {
        if self.guard_configured {
            format!("No file {requested} here.")
        } else {
            missing::answer(project, path, requested, self.tools.sandbox(), self.cancel)
        }
    }

    fn run(&mut self, name: &str, input: &Value) -> Outcome {
        if matches!(name, "read" | "write" | "edit") {
            self.tools.shell.observe_secrets()?;
        }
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
            "name_chat" => {
                let name = chat_name(text("name")?);
                if !self.client.name_chat(self.session, &name) {
                    return Err("Give a name for this chat.".into());
                }
                Ok(format!("This chat is now called \"{name}\"."))
            }
            "read" => {
                let requested = text("path")?;
                let project = self
                    .tools
                    .sandbox()
                    .filter(|sandbox| sandbox.is_copy())
                    .map_or(&self.tools.folder, |sandbox| &sandbox.folder)
                    .clone();
                let project = &project;
                let path = files::resolve(project, requested);
                let path = if project != &self.tools.folder
                    && let Ok(relative) = path.strip_prefix(&self.tools.folder)
                {
                    project.join(relative)
                } else {
                    path
                };
                let part = files::Part {
                    offset: number("offset"),
                    limit: number("limit"),
                    most: self.tools.room,
                };
                let (text, picture) = if let Some(skill) = self.tools.skills.for_read(&path) {
                    self.begin();
                    skill.read(&path, self.tools.sandbox(), part, |text| {
                        self.config.accounts.redact(text)
                    })?
                } else if let Some(sandbox) = self.tools.sandbox() {
                    let file = sandbox.read_or(&path, |error| {
                        if error.kind() == std::io::ErrorKind::NotFound {
                            self.missing(project, &path, requested).into()
                        } else {
                            error.to_string().into()
                        }
                    })?;
                    self.begin();
                    files::read_file(file, part)?
                } else {
                    let real = path.canonicalize().unwrap_or_else(|_| path.clone());
                    let end = look_end();
                    let twin = Twin::new(&self.tools.folder, end);
                    let second = twin.is_private(&real);
                    if second || self.tools.private(&path, &real) {
                        self.private = self.tools.private(&path, &real) || twin.knows(&real);
                        self.unclear = !self.private;
                        if !private_path(&path) && !private_path(&real) {
                            self.because(match second {
                                true if Instant::now() > end => LATE,
                                true => SECOND_NAME,
                                false => HAS_SECRETS,
                            });
                        }
                        self.ask(None, false)?;
                    }
                    self.begin();
                    files::read(&path, part).map_err(|error| {
                        if missing::is_missing(&path) {
                            self.missing(project, &path, requested)
                        } else {
                            error
                        }
                    })?
                };
                let text = if picture.is_some() {
                    format!("{requested}: {text}")
                } else {
                    text
                };
                *self.picture = picture;
                Ok(text)
            }
            "write" => {
                let content = text("content")?;
                let shown = [(None, content)];
                self.change(text("path")?, &shown, |old, _| {
                    Ok(files::with_line_ends_of(old, content))
                })
            }
            "edit" => {
                let edits = edits(input)?;
                let shown: Vec<_> = edits
                    .iter()
                    .map(|(old, new)| (Some(&**old), &**new))
                    .collect();
                let name = text("path")?;
                let mut preview = String::new();
                let saved = format!("Saved {name}.");
                let redactions = self.config.accounts.read().redactions();
                let show_closest = !self.guarded || self.agreed;
                let result = self.change(name, &shown, |old, readable| {
                    let (new, places) = files::edit_with_places(
                        old.ok_or("The file does not exist.")?,
                        &edits,
                        readable,
                        show_closest,
                    )?;
                    if readable {
                        let clean = redactions.redact(new.clone());
                        preview = files::edit_preview(&clean, &places, &saved);
                    }
                    Ok(new)
                })?;
                if preview.is_empty() {
                    Ok(result)
                } else {
                    Ok(format!("{result}\n{preview}"))
                }
            }
            "send_message" => self.send_message(input),
            "bash" => self.bash(text("command")?, number("timeout")),
            "mcp" if !self.client.is_order() && self.tools.mcp.has_servers() => self.mcp(input),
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
                    && !id
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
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
                Ok(if id.is_some() {
                    cortex::record(&answer)
                } else {
                    answer
                })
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

    fn mcp(&mut self, input: &Value) -> Outcome {
        let server = input["server"]
            .as_str()
            .ok_or("Give the MCP server name.")?;
        if !self.tools.mcp.contains(server) {
            return Err(self
                .tools
                .mcp
                .unknown_server(server, &self.config.accounts)
                .into());
        }
        let tool = input["tool"].as_str();
        if input.get("arguments").is_some() && tool.is_none_or(str::is_empty) {
            return Err("Give the MCP tool name when you give arguments.".into());
        }
        let call = tool.filter(|_| input.get("arguments").is_some());
        let mut asked_to_start = false;
        if let Some((mut title, command)) = self.tools.mcp.startup(server, &self.config.accounts) {
            let shown = self.shown.clone();
            if self.guarded
                && call.is_none()
                && let Some(request) = shown["title"].as_str()
            {
                title.push_str(" — ");
                title.push_str(request);
            }
            self.shown["title"] = json!(title);
            self.shown["content"] = json!([{"type":"content",
                "content":{"type":"text","text":command}}]);
            self.ask(None, false)?;
            self.shown = shown;
            self.tools.mcp.allow_start(server);
            asked_to_start = true;
        }
        if let Some(tool) = call {
            if self.guarded || !self.tools.mcp.allowed(server, tool) {
                self.shown["content"] = json!([{"type":"content",
                    "content":{"type":"text","text": input["arguments"].to_string()}}]);
                let label = format!("{} on {}", mcp::inline(tool), mcp::inline(server));
                if self.ask(Some(&label), false)? == Answer::Always {
                    self.tools.mcp.allow(server, tool);
                }
            }
        } else if self.guarded && !asked_to_start {
            self.ask(None, false)?;
        }
        self.begin();
        *self.may_have_changed_files = call.is_some();
        let reply = self.tools.mcp.run(
            &self.tools.folder,
            &self.config.accounts,
            input,
            self.cancel,
        )?;
        *self.picture = reply.picture;
        if reply.failed {
            Err(reply.text.into())
        } else {
            Ok(reply.text)
        }
    }

    fn begin(&self) {
        if self.tools.quiet {
            return;
        }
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
    fn ask(&self, always: Option<&str>, project: bool) -> Result<Answer, ToolError> {
        if self.client.is_order() {
            return Err(ToolError::Refused(
                "this needs a person's yes, and nobody can be asked".into(),
            ));
        }
        // A yes to the guard's question is none to this one: the app did not see what it is about.
        if self.agreed && !self.private && !self.unclear {
            return Ok(Answer::Once);
        }
        let shown = self.shown.clone();
        match self.client.ask(
            self.session,
            shown,
            always,
            project,
            self.private,
            self.cancel,
        ) {
            Answer::No => Err(USER_DENIED.into()),
            yes => Ok(yes),
        }
    }

    /// `pieces` are the old and new parts as the model named them. `make` also hears whether the
    /// model may read this file without a question: its error may show a part of it only then.
    fn change(
        &mut self,
        name: &str,
        pieces: &[(Option<&str>, &str)],
        make: impl FnOnce(Option<&str>, bool) -> Result<String, String>,
    ) -> Outcome {
        let path = files::resolve(&self.tools.folder, name);
        let order = self.client.is_order();
        let mut hide_diff = false;
        let accounts = &self.config.accounts;
        let make = |old: Option<&str>, readable: bool| {
            hide_diff = order && !readable;
            let new = make(old, readable)?;
            if crate::hidden::writes_marker(accounts, old.unwrap_or_default(), &new) {
                return Err(crate::hidden::REFUSED.into());
            }
            Ok(new)
        };
        let (old, new) = if let Some(sandbox) = self.tools.sandbox() {
            let mut began = false;
            let changed = sandbox.change_for_tool(
                &path,
                make,
                || {
                    self.begin();
                    began = true;
                },
                order,
            );
            *self.may_have_changed_files = began;
            let saved = changed?;
            if let Some(secrets) = sandbox.order_secrets() {
                secrets
                    .changed_by_order(&path)
                    .map_err(|error| format!("NUVO could not look at the file again: {error}."))?;
            }
            saved
        } else {
            self.change_acp(&path, pieces, make)?
        };
        *self.may_have_changed_files = hide_diff || old.as_deref() != Some(&new);
        // Its other name may be the one of a file with secrets.
        let named_twice = fs::metadata(&path).is_ok_and(|info| info.nlink() > 1);
        if !hide_diff && !self.tools.private(&path, &files::real(&path)) && !named_twice {
            *self.diff = Some(change_diff(self.config, &path, old.as_deref(), &new));
        }
        let document = path
            .extension()
            .is_some_and(|end| end == "md" || end == "txt");
        if !document && !self.tools.unproven.iter().any(|file| file == name) {
            self.tools.unproven.push(name.to_owned());
        }
        Ok(format!("Saved {name}."))
    }

    /// Asks about a file outside the project, one with secrets, or one that may be either. Gives
    /// back which one it is, because its name may be a link, and how it was before the question.
    fn ask_outside(
        &mut self,
        project: &Path,
        path: &Path,
        pieces: &[(Option<&str>, &str)],
    ) -> Result<(PathBuf, Option<files::State>), ToolError> {
        let real = files::real(path);
        let mut title = self.shown["title"].as_str().unwrap_or_default().to_owned();
        let named = path
            .strip_prefix(&self.tools.folder)
            .map_or_else(|_| path.to_owned(), |below| project.join(below));
        if real != named {
            title.push_str(&format!(" — {}", files::link_target(&real)));
        } else if fs::metadata(path).is_ok_and(|info| info.nlink() > 1) {
            title.push_str(&format!(" — {}", files::SECOND_NAME));
        }
        if pieces.iter().all(|(old, _)| old.is_none()) && real.exists() {
            title.push_str(" — all that is in it now is replaced");
        }
        let twin = Twin::new(&self.tools.folder, look_end());
        let named = self.tools.private(path, &real);
        if named || twin.is_private(&real) {
            self.private = named || twin.knows(&real);
            self.unclear = !self.private;
            title.push_str(&format!(" — {}", files::MAY_HOLD_SECRETS));
        } else {
            let diff = |(old, new): &(_, &str)| change_diff(self.config, &real, *old, new);
            self.shown["content"] = pieces.iter().map(diff).collect();
        }
        self.shown["title"] = json!(self.config.accounts.redact(title));
        // Nothing of the file is read before the yes.
        let before = fs::metadata(&real).ok().as_ref().map(files::state);
        self.ask(None, false)?;
        if files::real(path) != real {
            return Err(CHANGED.into());
        }
        Ok((real, before))
    }

    fn change_acp(
        &mut self,
        path: &Path,
        pieces: &[(Option<&str>, &str)],
        make: impl FnOnce(Option<&str>, bool) -> Result<String, String>,
    ) -> Result<(Option<String>, String), ToolError> {
        // A harmless name may be a link to a file that is not, and a file with a second name
        // may be one outside the project.
        // The way to the project may change its aim: it is followed once, and the project held.
        let project = self
            .tools
            .folder
            .canonicalize()
            .map_err(|error| error.to_string())?;
        let held = files::folder(&project).map_err(|error| error.to_string())?;
        let inside = files::inside(&project, path);
        let linked = files::has_second_name(path);
        let safe = inside
            .as_ref()
            .filter(|real| !self.tools.private(path, real) && !linked);
        if self.client.is_order() && safe.is_none() {
            let real = files::real(path);
            let named = path
                .strip_prefix(&self.tools.folder)
                .map_or_else(|_| path.to_owned(), |below| project.join(below));
            let why = if private_path(path) || private_path(&real) {
                files::MAY_HOLD_SECRETS.into()
            } else if real != named {
                format!(
                    "{}, through a link or a path that goes elsewhere",
                    files::link_target(&real)
                )
            } else if let Some(relative) = inside.as_deref()
                && linked
            {
                return files::linked::change(
                    &held,
                    relative,
                    |_| Ok(()),
                    |old| make(old, false),
                    || self.begin(),
                );
            } else {
                let why = if real.strip_prefix(&project).is_ok_and(files::git_path) {
                    "the file belongs to Git's own data"
                } else {
                    "the file is outside the project"
                };
                if linked {
                    format!("{why}, and {}", files::SECOND_NAME)
                } else {
                    why.into()
                }
            };
            return Err(ToolError::Refused(why));
        }
        let (outside, before) = match safe {
            Some(_) => (PathBuf::new(), None),
            None => self.ask_outside(&project, path, pieces)?,
        };
        // What was checked is what is opened, and what is read is what is written.
        let mode = Mode::from_bits_truncate(0o666);
        let open = |flags| match safe {
            Some(real) => files::open_below(&held, real, flags, mode),
            None => files::open_shown(&outside, flags, mode),
        };
        let read = || -> Result<_, String> {
            match open(OFlags::RDWR) {
                Ok(mut file) => {
                    let text = files::text(&mut file)?;
                    Ok((Some(file), Some(text)))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok((None, None)),
                Err(error) => Err(crate::disk::words(&error)),
            }
        };
        let (mut file, old) = read()?;
        if safe.is_none() {
            // The opened file counts, not its name: that can have changed its aim again.
            let opened = file.as_ref().map(File::metadata).transpose();
            if opened
                .map_err(|error| error.to_string())?
                .as_ref()
                .map(files::state)
                != before
            {
                return Err(CHANGED.into());
            }
        }
        let new = make(old.as_deref(), safe.is_some())?;
        if safe.is_some()
            && !self.client.is_order()
            && (self.guarded || !self.tools.changes_allowed)
        {
            self.shown["content"] = json!([change_diff(self.config, path, old.as_deref(), &new)]);
            let always = (!self.guarded).then_some("changes to files of the project");
            self.tools.changes_allowed |= self.ask(always, false)? == Answer::Always;
            let changed = || "Read the file again because it changed while you were asked.";
            if files::inside(&project, path).as_ref() != safe {
                return Err(changed().into());
            }
            // Reopen the path so replacement or creation during approval is visible.
            let (current, text) = read().map_err(|_| changed())?;
            if text != old {
                return Err(changed().into());
            }
            file = current;
        }
        self.begin();
        // Creating folders or writing the file can leave changes even if the write fails.
        *self.may_have_changed_files = true;
        file.map_or_else(|| open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL), Ok)
            .and_then(|file| files::replace(file, old.as_deref(), &new))
            .map_err(|error| crate::disk::words(&error))?;
        Ok((old, new))
    }

    /// Stands under the question.
    fn because(&mut self, why: &str) {
        let whole = why.starts_with(UNSEEN);
        let begin = if whole { "" } else { "NUVO asks because " };
        self.shown["content"] = json!([{"type": "content", "content": {
            "type": "text",
            "text": self.config.accounts.redact(format!("{begin}{why}.")),
        }}]);
    }

    /// Why a command asks every time although its words are harmless, and whether that is about
    /// something that may hold secrets.
    fn unsaid(&mut self, command: &str) -> Option<(String, bool)> {
        let list = self.tools.private.as_ref();
        if list.is_some_and(|list| list.has_plain_names()) {
            return Some((HAS_SECRETS.into(), true));
        }
        // All looks below share this time. What was not seen by then is asked about, without the
        // mark: that is only for what is known.
        let end = look_end();
        let unclear = Cell::new(false);
        let found = in_time(self.unsaid_by(command, end, &unclear), end);
        self.unclear = unclear.get() || Instant::now() > end;
        found
    }

    fn unsaid_by(
        &mut self,
        command: &str,
        end: Instant,
        unclear: &Cell<bool>,
    ) -> Option<(String, bool)> {
        let (shell, folder) = (&mut self.tools.shell, &self.tools.folder);
        let second = Twin::new(folder, end);
        let hides = |file: &Path| second.is_private(file);
        let knows = |file: &Path| second.knows(file);
        // A file with a second name that could not be compared is only perhaps a private one.
        let doubtful = |file: &Path| !private_path(file) && hides(file) && !knows(file);
        let unsaid = |command: &str, place: &Path| match unsaid_with(
            command,
            place,
            folder,
            &[],
            end,
            &hides,
        ) {
            // Behind such a file may stand one that is surely private.
            Some(Unsaid::Secret(file)) if doubtful(&file) => {
                match unsaid_with(command, place, folder, &[], end, &knows) {
                    sure @ Some(Unsaid::Secret(_)) => sure,
                    _ => Some(Unsaid::Secret(file)),
                }
            }
            found => found,
        };
        let doubt_about = |why: String| {
            unclear.set(true);
            Some((why, false))
        };
        // Only a sure file ends the look. A doubtful one is kept while the values are looked at.
        let kept = Cell::new(None);
        let leads = |file: PathBuf| {
            if !private_path(&file) && hides(&file) {
                let why = format!("{SECOND_NAME}: {}", file.display());
                if knows(&file) {
                    return Some((why, true));
                }
                unclear.set(true);
                kept.set(late(end).or(Some((why, false))));
                return None;
            }
            let file = file.display();
            let why = format!("this leads to {file}, which usually holds secrets");
            Some((why, true))
        };
        // What is not clear does not end the look: a variable may still lead to a private file.
        let mut not_clear = None;
        match unsaid(command, shell.place()) {
            Some(Unsaid::Secret(file)) => {
                if let Some(found) = leads(file) {
                    return Some(found);
                }
            }
            Some(Unsaid::Files) => {
                let why = "this can show what is in files that it does not name";
                not_clear = late(end).or_else(|| doubt_about(why.into()));
                unclear.set(true);
            }
            None => {}
        }
        // With `dotglob` a pattern stands for hidden files too. It can come out of a variable.
        let patterns = command.contains(['*', '?', '[', '(', '$']);
        // An earlier command may have set what this one names: `F=.env`, then `cat $F`.
        let used = shell.used();
        let values = if used {
            let ask = if patterns { PATTERNS } else { "" };
            shell.variables(&format!("{command} {ask}"), self.cancel)
        } else {
            Ok(BTreeMap::new())
        };
        let Ok(mut values) = values else {
            let why = "it is not known what the variables here stand for";
            return doubt_about(why.into());
        };
        let told = values.remove(&PATTERNS[1..]);
        let ordinary = if used {
            told.is_some_and(|told| told == ORDINARY_PATTERNS)
        } else {
            // What the person's own environment does to a new bash, only that bash knows.
            ["BASHOPTS", "BASH_ENV", "GLOBIGNORE"]
                .iter()
                .all(|name| std::env::var_os(name).is_none())
        };
        // Not ordinary, or not known: then nobody can say what a pattern stands for.
        let dots = patterns && !ordinary || PATTERN_WORDS.iter().any(|word| command.contains(word));
        let mut doubt = dots;
        // Such a word is a reason to ask, but a private file is the more important one.
        let mut risky = None;
        let one = values.iter().find_map(|(name, value)| {
            if let Some(word) = risk(value) {
                let why = format!("${name} stands for something with \"{word}\" here");
                if names_private(value) {
                    return Some((why, true));
                }
                risky.get_or_insert((why, false));
            }
            // The value can be the name of a link too.
            match unsaid(&format!("cat {value}"), shell.place()) {
                Some(Unsaid::Secret(file)) => leads(file),
                Some(Unsaid::Files) => {
                    doubt = true;
                    None
                }
                None => None,
            }
        });
        if one.is_some() {
            return one;
        }
        // Two of them can make the name together: `F=.en; G=v`, then `cat $F$G`.
        let filled = with_values(command, &values);
        if filled != command {
            if names_private(&filled) {
                let why = "the variables here name a file that usually holds secrets";
                return Some((why.into(), true));
            }
            match unsaid(&filled, shell.place()) {
                Some(Unsaid::Secret(file)) => {
                    if let Some(found) = leads(file) {
                        return Some(found);
                    }
                }
                Some(Unsaid::Files) => doubt = true,
                None => {}
            }
        }
        match unsure(
            command,
            &values,
            shell.place(),
            folder,
            &hides,
            (doubt, dots),
            end,
        ) {
            Some(Unsaid::Secret(mut file)) => {
                // A doubtful file may stand before one that is surely private.
                if doubtful(&file) {
                    let sure = unsure(
                        command,
                        &values,
                        shell.place(),
                        folder,
                        &knows,
                        (doubt, dots),
                        end,
                    );
                    if let Some(Unsaid::Secret(sure)) = sure {
                        file = sure;
                    }
                }
                let sure = !doubtful(&file);
                let top = folder.canonicalize().unwrap_or_else(|_| folder.clone());
                let file = file.strip_prefix(top).unwrap_or(&file).display();
                let why = format!("{UNSEEN}; the folder holds a private file, {file}");
                if sure {
                    Some((why, true))
                } else {
                    kept.take()
                        .or_else(|| late(end).or_else(|| doubt_about(why)))
                }
            }
            Some(Unsaid::Files) => {
                let why = format!("{UNSEEN}, and it could not look for private files everywhere");
                kept.take().or_else(|| doubt_about(why))
            }
            None => kept.take().or(not_clear).or(risky),
        }
    }

    fn bash(&mut self, command: &str, limit: Option<u64>) -> Outcome {
        let allowed = self
            .tools
            .sandbox()
            .map_or(&[][..], |sandbox| sandbox.command_names());
        let mut lane = lane(command);
        let refused_word = if lane == Lane::Guarded && self.client.is_order() {
            let word = order_risk_with(command, allowed);
            if word.is_none() {
                lane = Lane::Build(Vec::new());
            }
            (!allowed.is_empty()).then_some(word).flatten()
        } else {
            None
        };
        if !allowed.is_empty()
            && let Some(Unsaid::Secret(file)) = unsaid_with(
                command,
                self.tools.shell.place(),
                &self.tools.folder,
                allowed,
                look_end(),
                &|_| false,
            )
            && (lane != Lane::Guarded && order_risk(command).is_some()
                || file
                    .to_str()
                    .is_some_and(|file| allowed.iter().any(|name| name == file)))
        {
            return Err(ToolError::GuardRefused(order_refused(
                &file.display().to_string(),
            )));
        }
        let only_looks = match self.tools.may {
            _ if self.tools.only_looks => Some("A review only looks."),
            May::Look => Some("In this step you only look."),
            _ => None,
        };
        let refused = |who: &str| {
            ToolError::from(format!(
                "{who} Use simple commands such as ls, cat, grep and git diff, with names written out."
            ))
        };
        if lane != Lane::Fast
            && let Some(who) = only_looks
        {
            return Err(refused(who));
        }
        let mut limit = time_limit(limit);
        if self.tools.sandbox().is_none() {
            // A text that only goes out, as `notify` is given, names no private file: only what
            // the command itself says about one counts here.
            let sent = unsent(command);
            // Also when it asks anyway, for a word such as `rm`.
            self.private = names_private(&sent);
            if let Some((why, private)) = self.unsaid(&sent) {
                self.private |= private;
                if lane != Lane::Guarded {
                    lane = Lane::Guarded;
                    self.because(&why);
                }
            }
        }
        // It runs in a shell that starts clean.
        let mut looks = lane == Lane::Fast && self.tools.sandbox().is_none();
        if looks {
            let start = Instant::now();
            let end = start + GIT_LIMIT.min(limit);
            let project = &self.tools.folder;
            let names = programs(command);
            // Where a program lies depends on what earlier commands set up.
            let asks = |name: &String| name == "which" || name == "command";
            let which = self.tools.shell.used() && names.iter().any(asks);
            if which || from_project(project, &names) {
                lane = Lane::Build(vec![command.trim().to_owned()]);
                looks = false;
            } else if names.iter().any(|name| name == "git")
                && !git_folders(command, self.tools.shell.place()).is_some_and(|folders| {
                    folders
                        .iter()
                        .all(|folder| git_only_looks(project, folder, end, self.cancel))
                })
            {
                lane = Lane::Build(vec![GIT_LOOKS.to_owned()]);
                self.because(
                    "git could start a program here that the settings of this project name",
                );
            }
            limit = limit.saturating_sub(start.elapsed());
            if limit.is_zero() {
                return Err("[Stopped: it ran past its time limit.]".into());
            }
        }
        // Outside a box a harmless command can turn out to be none, and nobody is asked then.
        if lane != Lane::Fast
            && let Some(who) = only_looks
        {
            return Err(refused(who));
        }
        match &lane {
            Lane::Fast => {}
            // It reaches only the copy.
            Lane::Guarded if self.tools.may == May::Copy => {}
            Lane::Guarded if self.client.is_order() => {
                let word = refused_word
                    .or_else(|| risk(command))
                    .unwrap_or_else(|| command.to_owned());
                return Err(ToolError::GuardRefused(order_refused(&word)));
            }
            Lane::Guarded => {
                self.ask(None, false)?;
            }
            Lane::Build(keys) => self.approve_build(command, keys)?,
        }
        self.begin();
        let with_end = self
            .tools
            .own_end
            .then(|| with_its_own_end(command))
            .flatten();
        let command = with_end.as_deref().unwrap_or(command);
        let shell = &mut self.tools.shell;
        let folder = shell.real_place();
        let redactions = self.config.accounts.read().redactions();
        let secrets: Vec<_> = redactions.secret_values().collect();
        let mut done = shell.tool(command, limit, self.cancel, looks, &secrets);
        let code = match &mut done {
            Ok(done) => {
                // A command can leave changes even if it exits with an error.
                *self.may_have_changed_files = done.started && lane != Lane::Fast;
                if done.exit == Some(0) && done.ran_none() {
                    Some(127)
                } else {
                    done.exit
                }
            }
            Err(_) => Some(127),
        };
        *self.ran = Some(Ran { folder, code });
        let done = done?;
        *self.elapsed = done.elapsed;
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

    fn approve_build(&mut self, command: &str, keys: &[String]) -> Result<(), ToolError> {
        if self.client.is_order()
            || self.agreed
            || keys.iter().all(|key| self.tools.allowed.contains(key))
        {
            return Ok(());
        }
        let folder = || {
            let project = self.tools.folder.canonicalize().ok()?;
            self.tools
                .shell
                .place()
                .canonicalize()
                .ok()
                .filter(|place| *place == project)
        };
        let project = folder();
        let command = project.as_ref().map_or(command, |project| {
            without_cd(command, &[&self.tools.folder, project])
        });
        let saved = project.as_ref().and_then(|project| {
            // Where a leave cannot be kept, it is not offered. `/allowed` tells why.
            let store = Allowed::open(&self.config.home, project.clone()).ok()?;
            match store.commands() {
                Ok(commands) => Some((store, commands)),
                Err(why) => {
                    self.client.notice(self.session, why);
                    None
                }
            }
        });
        if saved
            .as_ref()
            .is_some_and(|(_, commands)| commands.iter().any(|entry| entry == command))
            && folder() == project
        {
            return Ok(());
        }
        match (self.ask(Some(&keys.join(", ")), saved.is_some())?, saved) {
            (Answer::Always, _) => self.tools.allowed.extend(keys.iter().cloned()),
            (Answer::Project, Some((store, _))) => {
                if folder() != project {
                    return Err(
                        "The command's folder changed while you were asked. Try again.".into(),
                    );
                }
                if let Err(why) = store.add(command) {
                    self.client.notice(self.session, &why);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Models often go to the project first, where the shell is already. That is the same command.
/// A folder with a space in its name stands in quotes.
fn without_cd<'a>(command: &'a str, project: &[&PathBuf]) -> &'a str {
    command
        .strip_prefix("cd ")
        .and_then(|rest| rest.split_once(" && "))
        .filter(|(folder, _)| {
            let inside = ['\'', '"']
                .iter()
                .find_map(|quote| folder.strip_prefix(*quote)?.strip_suffix(*quote));
            let plain = |c: char| {
                c.is_alphanumeric() || "/._-".contains(c) || (c == ' ' && inside.is_some())
            };
            let folder = inside.unwrap_or(folder);
            folder.chars().all(plain) && project.iter().any(|place| *place == Path::new(folder))
        })
        .map_or(command, |(_, command)| command)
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
    if ["-----BEGIN ", "PRIVATE KEY"]
        .iter()
        .all(|part| text.contains(part))
    {
        return Err("The text holds a private key. NUVO saves no keys in Cortex.".into());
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

/// A command that came as a list of words: the text after `bash -lc`, or all words, each as it is.
fn command_of(words: &[Value]) -> Option<String> {
    let words: Vec<_> = words.iter().map(Value::as_str).collect::<Option<_>>()?;
    if let [shell, flags, command] = words[..]
        && matches!(shell.rsplit('/').next(), Some("bash" | "sh" | "zsh"))
        && matches!(flags, "-c" | "-lc" | "-ic" | "-cl")
    {
        return Some(command.into());
    }
    let word = |word: &&str| format!("'{}'", word.replace('\'', r"'\''"));
    (!words.is_empty()).then(|| words.iter().map(word).collect::<Vec<_>>().join(" "))
}

/// The arguments in NUVO's own form, so that the person, the guard and the tool see the same.
/// Some models use the names of other programs, send one edit flat, or the list as text.
pub(crate) fn own_form(tool: &str, mut input: Value) -> Value {
    if tool == "bash" {
        if let Some(fields) = input.as_object_mut() {
            if !fields.contains_key("command")
                && let Some(cmd) = fields.remove("cmd")
            {
                fields.insert("command".into(), cmd);
            }
            if let Some(Value::Array(words)) = fields.get("command")
                && let Some(command) = command_of(words)
            {
                fields.insert("command".into(), json!(command));
            }
        }
        return input;
    }
    if !matches!(tool, "read" | "edit" | "write") {
        return input;
    }
    own_names(&mut input);
    let Some(fields) = input.as_object_mut().filter(|_| tool == "edit") else {
        return input;
    };
    let mut list = match fields.get("edits") {
        None | Some(Value::Null) => {
            let mut edit = json!({});
            for name in ["oldText", "newText"] {
                let Some(text) = fields.get(name) else {
                    return input;
                };
                edit[name] = text.clone();
            }
            fields.retain(|name, _| name != "oldText" && name != "newText");
            json!([edit])
        }
        Some(Value::String(text)) => match edits_in_text(text) {
            Some(mut read) => {
                own_names(&mut read);
                let list = read["edits"].take();
                for (name, value) in read.as_object().into_iter().flatten() {
                    fields.entry(name).or_insert_with(|| value.clone());
                }
                list
            }
            None => json!(text),
        },
        Some(list) => list.clone(),
    };
    if list.is_object() {
        list = json!([list]);
    }
    for edit in list.as_array_mut().into_iter().flatten() {
        own_names(edit);
    }
    fields.insert("edits".into(), list);
    input
}

/// The list of edits as a model wrote it into a text. Some go on in the same text with the
/// arguments that come after the list: `[...], "path": "a"}`.
fn edits_in_text(text: &str) -> Option<Value> {
    let list = format!("{{\"edits\":{text}");
    [format!("{list}}}"), list].iter().find_map(|whole| {
        let repaired = crate::model::with_escaped_controls(whole);
        serde_json::from_str(repaired.as_deref().unwrap_or(whole)).ok()
    })
}

fn own_names(input: &mut Value) {
    let Some(fields) = input.as_object_mut() else {
        return;
    };
    for name in fields.keys().cloned().collect::<Vec<_>>() {
        let own = match name.replace('_', "").to_lowercase().as_str() {
            "filepath" => "path",
            "oldtext" | "oldstring" | "oldstr" => "oldText",
            "newtext" | "newstring" | "newstr" => "newText",
            _ => continue,
        };
        if !fields.contains_key(own)
            && let Some(value) = fields.remove(&name)
        {
            fields.insert(own.into(), value);
        }
    }
}

fn edits(input: &Value) -> Result<Vec<(String, String)>, String> {
    if input["edits"].is_string() {
        return Err("`edits` came as a text, and that text is not valid JSON. Send the list itself: [{\"oldText\": \"...\", \"newText\": \"...\"}]. For one edit, oldText and newText may also stand beside path.".into());
    }
    let edits: Option<Vec<_>> = input["edits"]
        .as_array()
        .into_iter()
        .flatten()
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

    /// Where the look for second names cannot finish, a doubtful file must not stand for a private
    /// one that a variable reaches.
    #[test]
    fn a_doubtful_second_name_hides_no_private_file_behind_a_variable() {
        let test = ApprovalTest::new();
        let project = &test.project;
        fs::write(project.join(".env"), "WORD=rye\n").unwrap();
        std::os::unix::fs::symlink(".env", project.join("settings")).unwrap();
        fs::write(test.dir.path().join("outside"), "rye\n").unwrap();
        fs::hard_link(test.dir.path().join("outside"), project.join("twin.txt")).unwrap();
        fs::create_dir(project.join("more")).unwrap();
        fs::write(project.join("more/a"), "").unwrap();
        crate::twin::SMALL.lock().unwrap().push(project.clone());
        let mut tools = test.tools(project);
        test.bash(&mut tools, "F=settings; A=twin.txt", "once");
        for (command, marked) in [
            ("cat twin.txt", false),
            ("cat twin.txt $F", true),
            ("cat twin.txt; cat \"$F\"", true),
            ("cat $A $F", true),
        ] {
            let (_, messages) = test.bash(&mut tools, command, "reject");
            let marks: Vec<_> = questions(&messages)
                .map(|question| question["params"]["_meta"]["kaidera/private"] == json!(true))
                .collect();
            assert_eq!(marks, [marked], "{command}");
        }
    }

    #[test]
    fn a_look_that_ran_out_of_time_always_asks_and_marks_only_what_it_knows() {
        let over = Instant::now() - Duration::from_millis(1);
        let left = Instant::now() + Duration::from_secs(60);
        let asked = |why: &str, private| Some((why.to_owned(), private));
        assert_eq!(super::in_time(None, over), asked(super::LATE, false));
        assert_eq!(
            super::in_time(asked("rm", false), over),
            asked(super::LATE, false)
        );
        assert_eq!(
            super::in_time(asked(".env", true), over),
            asked(".env", true)
        );
        assert_eq!(super::in_time(None, left), None);
        assert_eq!(super::in_time(asked("rm", false), left), asked("rm", false));
    }

    #[test]
    fn name_chat_is_only_offered_to_the_chat_and_never_asks() {
        let test = ApprovalTest::new();
        let mut tools = test.tools(&test.project);
        tools.chat_names = true;
        assert!(
            tools
                .definitions(&test.config)
                .to_string()
                .contains("\"name\":\"name_chat\"")
        );
        let (done, messages) = test.run(
            &mut tools,
            "name_chat",
            json!({"name":" two  words "}),
            "no",
            false,
        );
        assert!(done.ok, "{}", done.text);
        assert_eq!(done.text, "This chat is now called \"two words\".");
        assert!(!done.may_have_changed_files);
        let call = Call {
            id: "name".into(),
            name: "name_chat".into(),
            arguments: json!({"name":"two words"}).to_string(),
        };
        assert!(!crate::fusion::partner::can_change_files(&call));
        assert!(questions(&messages).next().is_none());
        assert!(
            messages
                .iter()
                .any(|m| m["params"]["update"]["title"] == "two words")
        );
        let (empty, messages) =
            test.run(&mut tools, "name_chat", json!({"name":" \n"}), "no", false);
        assert!(!empty.ok && empty.text.contains("name"));
        assert!(
            !messages
                .iter()
                .any(
                    |m| m["params"]["update"]["sessionUpdate"] == "session_info_update"
                        && m["params"]["update"]["title"].is_string()
                )
        );
        // The list stays as it is in a step that only looks, so that the provider remembers it.
        for may in [May::Look, May::Read, May::Copy] {
            tools.may = may;
            assert_eq!(
                tools
                    .definitions(&test.config)
                    .to_string()
                    .contains("\"name\":\"name_chat\""),
                may != May::Read
            );
            let (refused, messages) =
                test.run(&mut tools, "name_chat", json!({"name":"Late"}), "no", false);
            assert!(!refused.ok);
            assert!(
                !messages
                    .iter()
                    .any(|m| m["params"]["update"]["title"] == "Late")
            );
        }
        tools.may = May::Work;
        tools.only_looks = true;
        assert!(
            !tools
                .definitions(&test.config)
                .to_string()
                .contains("\"name\":\"name_chat\"")
        );
        tools.only_looks = false;
        tools.chat_names = false;
        assert!(
            !tools
                .definitions(&test.config)
                .to_string()
                .contains("\"name\":\"name_chat\"")
        );
        let (order, _) = test.run(&mut tools, "name_chat", json!({"name":"name"}), "no", true);
        assert!(!order.ok && order.text.contains("no tool named name_chat"));
    }

    #[test]
    fn a_chat_review_offers_bash_and_only_runs_commands_that_look() {
        let test = ApprovalTest::new();
        let mut tools = test.tools(&test.project);
        tools.only_looks = true;
        assert!(
            tools
                .definitions(&test.config)
                .to_string()
                .contains("\"name\":\"bash\"")
        );
        let (done, _) = test.bash(&mut tools, "printf 'Found\\n'", "");
        assert!(done.ok, "{}", done.text);
        assert!(done.text.contains("Found"));
        let (done, _) = test.bash(&mut tools, "touch added", "");
        assert!(!done.ok);
        assert!(!test.project.join("added").exists());
    }

    #[test]
    fn review_bash_searches_the_project_without_reading_private_files() {
        use std::os::unix::fs::symlink;

        let test = ApprovalTest::new();
        for dir in [".private", "src/credentials"] {
            fs::create_dir_all(test.project.join(dir)).unwrap();
        }
        for (path, content) in [
            (".env", "finding hidden"),
            (".private/note", "finding hidden"),
            ("src/credentials/data.json", "finding hidden"),
            ("src/credentials/mod.rs", "finding visible"),
        ] {
            fs::write(test.project.join(path), content).unwrap();
        }
        symlink(".env", test.project.join("alias")).unwrap();
        for in_chat in [false, true] {
            let cancel = AtomicBool::new(false);
            let sandbox =
                crate::sandbox::Sandbox::review(&test.project, &[], Vec::new(), &|| false).unwrap();
            let shell =
                Shell::order(sandbox, Instant::now() + Duration::from_secs(30), &cancel).unwrap();
            let mut tools = Tools::new(test.project.clone(), shell);
            tools.guard_settings = test.tools(&test.project).guard_settings;
            tools.only_looks = in_chat;
            let (done, _) = test.run(
                &mut tools,
                "bash",
                json!({"command":"grep -rn finding ."}),
                "",
                true,
            );
            assert!(done.text.contains("finding visible"));
            assert!(!done.text.contains("finding hidden"));
            let (done, _) = test.run(
                &mut tools,
                "bash",
                json!({"command":"cat src/credentials/mod.rs"}),
                "",
                true,
            );
            assert!(done.ok, "{}", done.text);
            assert!(done.text.contains("finding visible"));
            assert!(!done.text.contains("finding hidden"));
            let (done, _) = test.run(&mut tools, "bash", json!({"command":"cat alias"}), "", true);
            assert!(!done.text.contains("finding hidden"));
            let (done, _) = test.run(
                &mut tools,
                "bash",
                json!({"command":"touch \"$TMPDIR/review-fixture\""}),
                "",
                true,
            );
            assert_eq!(done.ok, !in_chat, "{}", done.text);
            let (done, _) = test.run(
                &mut tools,
                "bash",
                json!({"command":"touch added"}),
                "",
                true,
            );
            assert!(!done.ok);
            assert!(!test.project.join("added").exists());
            let (done, _) = test.run(&mut tools, "read", json!({"path":".env"}), "", true);
            assert!(!done.ok);
        }
    }

    #[test]
    fn an_unfinished_private_file_scan_leaves_the_reviewer_only_the_file_tools() {
        let test = ApprovalTest::new();
        fs::write(test.project.join("public"), "review fixture").unwrap();
        for order in [false, true] {
            let cancel = AtomicBool::new(false);
            let sandbox =
                crate::sandbox::Sandbox::review(&test.project, &[], Vec::new(), &|| true).unwrap();
            assert!(sandbox.command(Path::new("launcher")).is_err());
            let shell =
                Shell::order(sandbox, Instant::now() + Duration::from_secs(30), &cancel).unwrap();
            let mut tools = Tools::new(test.project.clone(), shell);
            tools.guard_settings = test.tools(&test.project).guard_settings;
            tools.only_looks = !order;
            assert!(
                !tools
                    .definitions(&test.config)
                    .to_string()
                    .contains("\"name\":\"bash\"")
            );
            let (done, _) = test.run(
                &mut tools,
                "bash",
                json!({"command":"grep -rn DATABASE_URL ."}),
                "",
                order,
            );
            assert!(!done.ok);
            assert_eq!(done.text, crate::sandbox::REVIEW_WITHOUT_BASH);
            let (done, _) = test.run(&mut tools, "read", json!({"path":"public"}), "", order);
            assert!(done.ok, "{}", done.text);
            assert!(done.text.contains("review fixture"));
        }
    }

    struct ApprovalTest {
        dir: tempfile::TempDir,
        config: Config,
        project: PathBuf,
    }

    impl ApprovalTest {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("state");
            let project = dir.path().join("project");
            fs::create_dir(&home).unwrap();
            fs::create_dir(&project).unwrap();
            Self {
                dir,
                config: Config {
                    accounts: Accounts::for_host(),
                    home,
                    emx_file: None,
                    cortex: None,
                },
                project: project.canonicalize().unwrap(),
            }
        }

        fn seed(&self, home: &Path, commands: &[&str]) {
            use std::os::unix::fs::OpenOptionsExt;
            let file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(home.join("allowed.json"))
                .unwrap();
            serde_json::to_writer(
                file,
                &json!([{
                    "folder": self.project,
                    "made": crate::store::made(&self.project),
                    "commands": commands,
                }]),
            )
            .unwrap();
        }

        fn tools(&self, folder: &Path) -> Tools {
            let mut tools = Tools::new(folder.into(), Shell::new(folder));
            tools.guard_settings = Some((
                self.dir.path().join("guard.toml"),
                fs::metadata(self.dir.path()).unwrap().uid(),
            ));
            tools
        }

        fn bash(&self, tools: &mut Tools, command: &str, choice: &str) -> (Done, Vec<Value>) {
            self.run(
                tools,
                "bash",
                json!({"command": command, "timeout": 5}),
                choice,
                false,
            )
        }

        fn run(
            &self,
            tools: &mut Tools,
            name: &str,
            input: Value,
            choice: &str,
            order: bool,
        ) -> (Done, Vec<Value>) {
            use std::sync::mpsc;
            struct Output(Vec<u8>, mpsc::Sender<Value>);
            impl std::io::Write for Output {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    self.0.extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    let message = serde_json::from_slice(&std::mem::take(&mut self.0)).unwrap();
                    self.1.send(message).unwrap();
                    Ok(())
                }
            }
            let (send, receive) = mpsc::channel();
            let output = Box::new(Output(Vec::new(), send));
            let client = if order {
                Client::for_order(output)
            } else {
                Client::new(output)
            };
            let call = Call {
                id: "tool".into(),
                name: name.into(),
                arguments: input.to_string(),
            };
            let cancel = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let task = scope.spawn(|| tools.run(&self.config, &client, "chat", &call, &cancel));
                let mut messages = Vec::new();
                while !task.is_finished() {
                    if let Ok(message) = receive.recv_timeout(Duration::from_millis(10)) {
                        if message["method"] == "session/request_permission" {
                            client.answered(message["id"].as_u64().unwrap(), json!({
                                "result": {"outcome": {"outcome": "selected", "optionId": choice}},
                            }));
                        }
                        messages.push(message);
                    }
                }
                messages.extend(receive.try_iter());
                (task.join().unwrap(), messages)
            })
        }
    }

    fn questions(messages: &[Value]) -> impl Iterator<Item = &Value> {
        messages
            .iter()
            .filter(|message| message["method"] == "session/request_permission")
    }

    fn offers_project(message: &Value) -> bool {
        message["params"]["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|option| {
                option["optionId"] == "project"
                    && option["name"].as_str().is_some_and(|name| {
                        name.starts_with("Always in this project") && name.contains("files change")
                    })
            })
    }

    #[test]
    fn the_way_to_the_project_may_stand_in_quotes() {
        let project = PathBuf::from("/work/Client App");
        for (command, same) in [
            ("cd '/work/Client App' && mkdir -p build", true),
            ("cd \"/work/Client App\" && mkdir -p build", true),
            ("cd /work/Client App && mkdir -p build", false),
            ("cd '/work/Client App\" && mkdir -p build", false),
            ("cd '/work/Client App/..' && mkdir -p build", false),
            ("cd '/work/Client App'x && mkdir -p build", false),
            ("cd \"/work/$(id)Client App\" && mkdir -p build", false),
        ] {
            let left = without_cd(command, &[&project]);
            assert_eq!(left == "mkdir -p build", same, "{command}");
        }
        assert_eq!(
            without_cd("cd '/work/a' && x && y", &[&PathBuf::from("/work/a")]),
            "x && y"
        );
    }

    #[test]
    fn a_lasting_leave_holds_only_for_the_exact_command() {
        let test = ApprovalTest::new();
        let command = "env printf '%s' hello";
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "project");
        assert!(questions(&messages).any(offers_project));
        assert!(done.ok, "{}", done.text);
        fs::write(test.project.join("changed.txt"), "A change after approval").unwrap();
        let alias = test.dir.path().join("alias");
        std::os::unix::fs::symlink(&test.project, &alias).unwrap();
        let mut chat = test.tools(&alias);
        let (done, messages) = test.bash(&mut chat, command, "no");
        assert!(done.ok, "{}", done.text);
        assert_eq!(questions(&messages).count(), 0);
        let to_project = format!("cd {} && {command}", test.project.display());
        let (done, messages) = test.bash(&mut chat, &to_project, "no");
        assert!(done.ok, "{}", done.text);
        assert_eq!(questions(&messages).count(), 0);
        let elsewhere = format!("cd {} && {command}", test.dir.path().display());
        for variant in [
            "env printf '%s' hello again",
            "env  printf '%s' hello",
            &elsewhere,
        ] {
            let (done, messages) = test.bash(&mut chat, variant, "no");
            assert!(!done.ok);
            assert_eq!(questions(&messages).count(), 1);
        }
        let other = test.project.join("other");
        fs::create_dir(&other).unwrap();
        let (done, messages) = test.bash(&mut test.tools(&other), command, "no");
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        assert!(test.bash(&mut chat, "cd other", "no").0.ok);
        let (done, messages) = test.bash(&mut chat, command, "no");
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        assert!(!questions(&messages).any(offers_project));
    }

    #[test]
    fn a_lasting_leave_is_never_offered_for_what_always_asks() {
        let test = ApprovalTest::new();
        let mut chat = test.tools(&test.project);
        let command = "rm keep";
        fs::write(test.project.join("keep"), "keep").unwrap();
        test.seed(&test.config.home, &[command, "env printf '%s' hello"]);
        let (done, messages) = test.bash(&mut chat, "env printf '%s' hello", "no");
        assert!(done.ok);
        assert_eq!(questions(&messages).count(), 0);
        let (done, messages) = test.bash(&mut chat, command, "project");
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        assert!(!questions(&messages).any(offers_project));
        assert!(test.project.join("keep").exists());
        let (done, messages) = test.run(
            &mut chat,
            "write",
            json!({"path":"keep","content":"changed"}),
            "project",
            false,
        );
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        assert!(!questions(&messages).any(offers_project));
    }

    #[test]
    fn a_project_cannot_bring_its_own_leave() {
        let mut test = ApprovalTest::new();
        let command = "env printf '%s' hello";
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
        assert!(!done.ok);
        assert!(questions(&messages).any(offers_project));
        test.seed(&test.project, &[command]);
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        test.config.home = test.project.clone();
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
        assert!(!done.ok);
        assert_eq!(questions(&messages).count(), 1);
        assert!(!questions(&messages).any(offers_project));
        assert!(
            !messages
                .iter()
                .any(|message| message.to_string().contains("approvals"))
        );
    }

    #[test]
    fn the_guard_wins_over_a_lasting_leave() {
        use std::os::unix::fs::PermissionsExt;
        let test = ApprovalTest::new();
        let command = "env printf '%s' hello";
        test.seed(&test.config.home, &[command]);
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
        assert!(done.ok);
        assert_eq!(questions(&messages).count(), 0);

        let program = test.dir.path().join("guard.sh");
        let settings = test.dir.path().join("guard.toml");
        fs::write(
            settings,
            format!("program = {:?}\n", program.to_str().unwrap()),
        )
        .unwrap();
        for decision in ["deny", "ask"] {
            let output = json!({"hookSpecificOutput":{
                "hookEventName":"PreToolUse", "permissionDecision":decision,
            }});
            fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{}'\n", output)).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            for answer in ["no", "once"] {
                let (done, messages) = test.bash(&mut test.tools(&test.project), command, answer);
                assert_eq!(
                    done.ok,
                    decision == "ask" && answer == "once",
                    "{}",
                    done.text
                );
                assert_eq!(questions(&messages).count(), usize::from(decision == "ask"));
                assert!(!questions(&messages).any(offers_project));
            }
        }
    }

    #[test]
    fn guard_question_hides_the_closest_edit_until_approved() {
        use std::os::unix::fs::PermissionsExt;
        let test = ApprovalTest::new();
        let program = test.dir.path().join("guard.sh");
        fs::write(
            test.dir.path().join("guard.toml"),
            format!("program = {:?}\n", program.to_str().unwrap()),
        )
        .unwrap();
        fs::write(
            test.project.join("a"),
            "first line\nsecond line\nthird line\n",
        )
        .unwrap();
        let edit = json!({"path": "a", "edits": [{
            "oldText": "first line\nsecond wrong\nthird line\n",
            "newText": "new\n",
        }]});
        for decision in ["ask", "allow"] {
            let output = json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse", "permissionDecision": decision,
            }});
            fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{output}'\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let (done, messages) = test.run(
                &mut test.tools(&test.project),
                "edit",
                edit.clone(),
                "no",
                false,
            );
            assert!(!done.ok);
            assert_eq!(questions(&messages).count(), 0);
            if decision == "ask" {
                assert_eq!(
                    done.text,
                    "Edit 1: oldText is not in the file. Read it again."
                );
            } else {
                assert!(done.text.contains("second line"), "{}", done.text);
            }
        }
    }

    #[test]
    fn a_broken_list_allows_nothing() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let test = ApprovalTest::new();
        let command = "env printf '%s' hello";
        let path = test.config.home.join("allowed.json");
        let check = || {
            let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
            assert!(!done.ok);
            assert_eq!(questions(&messages).count(), 1);
            assert!(!questions(&messages).any(offers_project));
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| {
                        message["params"]["update"]["content"]["text"]
                            .as_str()
                            .is_some_and(|text| {
                                text.contains("No saved command approvals were used.")
                            })
                    })
                    .count(),
                1
            );
        };
        test.seed(&test.config.home, &[command]);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        check();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(&path, "[").unwrap();
        check();
        fs::remove_file(&path).unwrap();
        test.seed(&test.project, &[command]);
        symlink(test.project.join("allowed.json"), &path).unwrap();
        check();
        let (done, messages) = test.run(
            &mut test.tools(&test.project),
            "bash",
            json!({"command":command}),
            "project",
            true,
        );
        assert!(done.ok);
        assert!(messages.iter().all(|message| message["type"] != "text"));
        assert!(fs::symlink_metadata(path).unwrap().is_symlink());
    }

    #[test]
    fn broken_arguments_show_an_example_of_the_requested_tool() {
        let config = Config {
            accounts: Accounts::for_host(),
            home: PathBuf::from("/tmp/nuvo-test"),
            emx_file: None,
            cortex: None,
        };
        let definitions = definitions(&config);
        let call = Call {
            id: "one".into(),
            name: "read".into(),
            arguments: "{".into(),
        };
        for input in [Value::Null, json!({}), json!({"path":3})] {
            let error = broken_call(&definitions, &call, &input).unwrap();
            assert!(error.contains(r#"{"path":"src/main.rs"}"#), "{error}");
        }
        assert!(broken_call(&definitions, &call, &json!({"path":"src/main.rs"})).is_none());
        let unknown = Call {
            name: "list_files".into(),
            ..call
        };
        let error = broken_call(&definitions, &unknown, &json!({"path":"src"})).unwrap();
        assert!(
            error.starts_with("There is no tool named list_files. The tools are: read, "),
            "{error}"
        );
        let edit = Call {
            name: "edit".into(),
            ..unknown
        };
        let error = broken_call(&definitions, &edit, &json!({"path":"src/main.rs"})).unwrap();
        assert!(
            error.contains("oldText") && error.contains("newText"),
            "{error}"
        );
        let flat = json!({"file_path":"src/main.rs", "oldText":"old", "newText":"new"});
        assert!(broken_call(&definitions, &edit, &own_form("edit", flat)).is_none());
        assert!(
            broken_call(
                &definitions,
                &edit,
                &json!({"path":"src/main.rs", "edits":[]})
            )
            .is_some()
        );
    }

    #[test]
    fn a_time_limit_in_milliseconds_is_not_taken_for_hours() {
        for (asked, seconds) in [
            (None, 600),
            (Some(0), 1),
            (Some(90), 90),
            (Some(7200), 3600),
            (Some(10_800), 3600),
            (Some(20_000), 20),
            (Some(36_000), 36),
            (Some(180_000), 180),
            (Some(120_000), 120),
            (Some(600_000), 600),
            (Some(u64::MAX), 3600),
        ] {
            assert_eq!(time_limit(asked).as_secs(), seconds, "{asked:?}");
        }
    }

    #[test]
    fn a_bash_command_can_be_a_list_of_words() {
        for name in ["cmd", "command"] {
            assert_eq!(
                own_form("bash", json!({name: ["bash", "-lc", "echo hello"]})),
                json!({"command": "echo hello"})
            );
        }
        for (words, command) in [
            (json!(["ls", "-la", "it's"]), r"'ls' '-la' 'it'\''s'"),
            (json!(["/bin/sh", "-c", "a | b"]), "a | b"),
        ] {
            assert_eq!(
                own_form("bash", json!({"command": words})),
                json!({"command": command})
            );
        }
        for broken in [json!([]), json!(["ls", 1])] {
            let input = json!({"command": broken});
            assert_eq!(own_form("bash", input.clone()), input);
        }
        let config = Config {
            accounts: Accounts::for_host(),
            home: PathBuf::new(),
            emx_file: None,
            cortex: None,
        };
        let tools = definitions(&config);
        let input = own_form("bash", json!({"cmd": "echo hello", "timeoutSeconds": 5}));
        assert_eq!(
            unused_arguments(&tools, "bash", &input, &input).as_deref(),
            Some("[Not used: timeoutSeconds. This tool takes: command, timeout.]")
        );
        assert!(
            unused_arguments(
                &tools,
                "mcp",
                &json!({"unknown": 1}),
                &json!({"unknown": 1})
            )
            .is_none()
        );
        assert!(
            unused_arguments(
                &tools,
                "read",
                &own_form("read", json!({"file_path": "a"})),
                &json!({"file_path": "a"})
            )
            .is_none()
        );
        let original = json!({"path": "a", "old_text": "unused"});
        let input = own_form("read", original.clone());
        assert!(
            unused_arguments(&tools, "read", &input, &original)
                .unwrap()
                .contains("old_text")
        );
    }

    #[test]
    fn missing_file_does_not_suggest_names_when_the_guard_allows_the_read() {
        use std::os::unix::fs::PermissionsExt;

        let test = ApprovalTest::new();
        fs::write(test.project.join("reports.txt"), "").unwrap();
        let program = test.dir.path().join("guard.sh");
        fs::write(&program, "#!/bin/sh\ncat >/dev/null\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(
            test.dir.path().join("guard.toml"),
            format!("program = {:?}\n", program.to_str().unwrap()),
        )
        .unwrap();
        let (done, _) = test.run(
            &mut test.tools(&test.project),
            "read",
            json!({"path": "report.txt"}),
            "no",
            false,
        );
        assert!(!done.ok);
        assert_eq!(done.text, "No file report.txt here.");
    }

    #[test]
    fn a_missing_file_names_the_same_file_in_another_folder() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("src")).unwrap();
        fs::create_dir(dir.path().join("other")).unwrap();
        fs::write(dir.path().join("other/config.toml"), "a = 1\n").unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().into(),
            emx_file: None,
            cortex: None,
        };
        let client = Client::for_order(Box::new(std::io::sink()));
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((
            dir.path().join("no-guard"),
            fs::metadata(dir.path()).unwrap().uid(),
        ));
        let call = Call {
            id: "one".into(),
            name: "read".into(),
            arguments: json!({"path": "src/config.toml"}).to_string(),
        };
        let done = tools.run(&config, &client, "s", &call, &AtomicBool::new(false));
        assert!(
            !done.ok && done.text.contains("other/config.toml"),
            "{}",
            done.text
        );
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
        fs::create_dir(dir.path().join("ignored")).unwrap();
        fs::write(dir.path().join("ignored/config.toml"), "").unwrap();
        fs::create_dir(dir.path().join(".hidden")).unwrap();
        fs::write(dir.path().join(".hidden/config.toml"), "").unwrap();
        fs::write(dir.path().join("src/Config.toml"), "").unwrap();
        // To the disk of a Mac both names are the same file.
        if dir.path().join("src/config.toml").exists() {
            return;
        }
        fs::write(dir.path().join("src/config.tom"), "").unwrap();
        let done = tools.run(&config, &client, "s", &call, &AtomicBool::new(false));
        assert!(
            done.text
                .contains("src/Config.toml, other/config.toml, src/config.tom"),
            "{}",
            done.text
        );
        assert!(
            !done.text.contains("ignored/") && !done.text.contains(".hidden/"),
            "{}",
            done.text
        );
        let missing = Call {
            arguments: json!({"path": "src/missing.txt"}).to_string(),
            ..call
        };
        let done = tools.run(&config, &client, "s", &missing, &AtomicBool::new(false));
        assert!(
            done.text.contains("Here:") && done.text.contains("Config.toml"),
            "{}",
            done.text
        );
        std::os::unix::fs::symlink(dir.path().join("other"), dir.path().join("src/link")).unwrap();
        let linked = Call {
            arguments: json!({"path": "src/link/missing.txt"}).to_string(),
            ..missing
        };
        let done = tools.run(&config, &client, "s", &linked, &AtomicBool::new(false));
        assert!(
            !done.text.contains("Here:") && !done.text.contains("other/"),
            "{}",
            done.text
        );
    }

    #[test]
    fn a_model_reads_the_path_before_the_edits_and_the_old_text_before_the_new() {
        let tools = every_tool(false, false).to_string();
        let edit = &tools[tools.find("\"edit\"").unwrap()..];
        let at = |word: &str| edit.find(word).unwrap();
        assert!(at("\"path\":{") < at("\"edits\":{"));
        assert!(at("\"oldText\":{") < at("\"newText\":{"));
    }

    #[test]
    fn a_file_call_in_the_words_of_another_program_gets_nuvos_own_form() {
        let own = json!({"path": "a", "edits": [{"oldText": "x", "newText": "y"}]});
        for sent in [
            own.clone(),
            json!({"path": "a", "oldText": "x", "newText": "y"}),
            json!({"file_path": "a", "old_text": "x", "new_string": "y", "edits": null}),
            json!({"filePath": "a", "edits": r#"[{"old_str": "x", "new_str": "y"}]"#}),
        ] {
            assert_eq!(own_form("edit", sent), own);
        }
        assert_eq!(edits(&own), Ok(vec![("x".into(), "y".into())]));
        // The list as text, with line breaks that JSON wants escaped, or one edit without a list.
        let lines = json!({"path": "a", "edits": [{"oldText": "x\n\tx", "newText": "y\ny"}]});
        for list in [
            json!("[\n  {\"oldText\": \"x\n\tx\", \"newText\": \"y\ny\"}\n]"),
            json!("{\"oldText\": \"x\\n\\tx\", \"newText\": \"y\\ny\"}"),
            json!({"old_string": "x\n\tx", "new_string": "y\ny"}),
        ] {
            assert_eq!(own_form("edit", json!({"path": "a", "edits": list})), lines);
        }
        // Haiku writes the list as text and goes on with the other arguments inside it.
        let on = "[{\"oldText\": \"x\", \"newText\": \"y\"}], \"path\": \"a\"}";
        assert_eq!(own_form("edit", json!({"edits": on})), own);
        let both = "[{\"oldText\": \"x\n\tx\", \"newText\": \"y\ny\"}], \"file_path\": \"a\"}";
        assert_eq!(own_form("edit", json!({"edits": both})), lines);
        // A path that stands in its own place is the one that counts.
        let other = own_form(
            "edit",
            json!({"path": "a", "edits": on.replace("\"a\"", "\"b\"")}),
        );
        assert_eq!(other, own);
        // A list that cannot be read stays as it came, and the model hears what is wrong with it.
        let torn = json!({"path": "a", "edits": "[{\"oldText\": \"x\""});
        assert_eq!(own_form("edit", torn.clone()), torn);
        assert!(edits(&torn).unwrap_err().contains("came as a text"));
        assert_eq!(
            own_form("read", json!({"file_path": "a"})),
            json!({"path": "a"})
        );
        // Nothing is guessed: two paths stay two, half an edit stays half, other tools keep theirs.
        for (tool, sent) in [
            ("read", json!({"path": "a", "file_path": "b"})),
            ("edit", json!({"path": "a", "newText": "y"})),
            ("bash", json!({"command": "ls", "file_path": "b"})),
            ("edit", json!("text")),
        ] {
            assert_eq!(own_form(tool, sent.clone()), sent);
        }
        for wrong in [
            json!({"path": "a", "newText": "y"}),
            json!({"edits": []}),
            json!({"edits": "x"}),
        ] {
            assert!(edits(&own_form("edit", wrong)).is_err());
        }
    }

    #[test]
    fn reading_a_picture_reports_its_size_and_sends_it_with_the_tool_results() {
        use crate::{config::Provider, model, store::Item};

        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().into(),
            emx_file: None,
            cortex: None,
        };
        let path = dir.path().join("updates.jsonl");
        let client = Client::new(Box::new(fs::File::create(&path).unwrap()));
        let cancel = AtomicBool::new(false);
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((
            dir.path().join("no-guard"),
            fs::metadata(dir.path()).unwrap().uid(),
        ));
        let mut results = Vec::new();
        let mut calls = Vec::new();
        for (name, bytes, label) in [
            (
                "wide.png",
                &b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x09\0\0\0\x03"[..],
                "Picture, 9 x 3",
            ),
            ("short.gif", &b"GIF89a"[..], "Picture"),
        ] {
            fs::write(dir.path().join(name), bytes).unwrap();
            let call = Call {
                id: name.into(),
                name: "read".into(),
                arguments: json!({"path":name}).to_string(),
            };
            let done = tools.run(&config, &client, "session", &call, &cancel);
            assert!(done.ok);
            assert_eq!(done.text, format!("{name}: {label}"));
            results.push(Item::Result {
                id: name.into(),
                text: done.text,
                ok: done.ok,
                picture: done.picture,
            });
            calls.push(call);
        }
        for (name, bytes, label) in [
            (
                "small.jpg",
                &b"\xff\xd8\xff\xc0\0\x07\x08\0\x04\0\x07"[..],
                "Picture, 7 x 4",
            ),
            (
                "small.webp",
                &b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\x04\0\0\x07\0\0"[..],
                "Picture, 5 x 8",
            ),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            let part = files::Part {
                offset: Some(2),
                limit: Some(1),
                ..files::Part::WHOLE
            };
            let (text, picture) = files::read(&path, part).unwrap();
            assert_eq!(text, label);
            assert!(picture.is_some());
        }
        let oversized = dir.path().join("oversized.gif");
        fs::write(&oversized, b"GIF89a").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&oversized)
            .unwrap()
            .set_len(crate::pictures::MAX_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            files::read(&oversized, files::Part::WHOLE).unwrap_err(),
            "A picture can be at most 5 MB."
        );
        let shown = fs::read_to_string(path).unwrap();
        let updates: Vec<_> = shown
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["params"]["update"].clone())
            .filter(|update| update["status"] == "completed")
            .collect();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            updates[0]["content"][0],
            json!({"type":"content","content":{"type":"text","text":"wide.png: Picture, 9 x 3"}})
        );
        assert_eq!(updates[0]["content"][1]["content"]["mimeType"], "image/png");
        assert_eq!(
            updates[1]["content"][0]["content"]["text"],
            "short.gif: Picture"
        );
        assert_eq!(updates[1]["content"][1]["content"]["data"], "R0lGODlh");
        let mut items = vec![Item::Assistant {
            text: String::new(),
            calls,
            reasoning: None,
        }];
        items.extend(results);
        let body = |format: &str| {
            let provider = Provider::new(
                Some("https://example.com".into()),
                None,
                Some(format.into()),
                Some("test".into()),
                None,
            )
            .unwrap();
            model::request(&provider, "", &items, &json!([]), "chat", None)
        };
        let chat = body("chat_completions");
        assert_eq!(chat["messages"][2]["role"], "tool");
        assert_eq!(chat["messages"][3]["role"], "tool");
        assert_eq!(
            chat["messages"][4],
            json!({"role":"user","content":[
                {"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAkAAAAD"}},
                {"type":"image_url","image_url":{"url":"data:image/gif;base64,R0lGODlh"}},
            ]})
        );
        let responses = body("responses");
        assert_eq!(responses["input"][2]["type"], "function_call_output");
        assert_eq!(
            responses["input"][2]["output"][1],
            json!({
                "type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAkAAAAD","detail":"auto",
            })
        );
        let messages = body("messages");
        assert_eq!(messages["messages"][1]["content"][0]["type"], "tool_result");
        assert_eq!(
            messages["messages"][1]["content"][0]["content"][1],
            json!({
                "type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAkAAAAD"},
            })
        );
    }

    #[test]
    fn a_note_is_trimmed_and_must_fit_in_512_bytes() {
        assert_eq!(note("  Ship the fix.  ").unwrap(), "Ship the fix.");
        let key = format!("-----BEGIN OPENSSH {}-----\nb3Bl", "PRIVATE KEY");
        assert!(note(&key).is_err());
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
    fn guard_asks_and_denies_before_a_file_changes_or_a_skill_is_read() {
        use std::{
            io::{self, Write},
            os::unix::fs::{MetadataExt, PermissionsExt},
            sync::{Arc, Mutex},
        };
        #[derive(Clone)]
        struct Output(Arc<Mutex<Vec<u8>>>);
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        fn with_permission<T: Send>(
            output: &Mutex<Vec<u8>>,
            client: &Client,
            choice: &str,
            meanwhile: impl FnOnce(),
            run: impl FnOnce(&AtomicBool) -> T + Send,
        ) -> (T, Value) {
            output.lock().unwrap().clear();
            let cancel = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let task = scope.spawn(|| run(&cancel));
                let until = Instant::now() + Duration::from_secs(5);
                let request =
                    loop {
                        let bytes = output.lock().unwrap().clone();
                        let request = String::from_utf8_lossy(&bytes)
                            .lines()
                            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                            .find(|message| message["method"] == "session/request_permission");
                        if let Some(request) = request {
                            meanwhile();
                            client.answered(request["id"].as_u64().unwrap(), json!({
                            "result": {"outcome": {"outcome": "selected", "optionId": choice}},
                        }));
                            break request;
                        }
                        if task.is_finished() || Instant::now() >= until {
                            cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                            panic!("No permission request");
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    };
                (task.join().unwrap(), request)
            })
        }
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("guard.sh");
        let settings = dir.path().join("guard.toml");
        fs::write(
            &settings,
            format!("program = {:?}\n", program.to_str().unwrap()),
        )
        .unwrap();
        let owner = fs::metadata(&settings).unwrap().uid();
        let provider = crate::config::Provider::new(
            Some("https://example.com".into()),
            Some("private-provider-key".into()),
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: dir.path().into(),
            emx_file: None,
            cortex: None,
        };
        let call = Call {
            id: "1".into(),
            name: "write".into(),
            arguments: json!({"path":"held.txt", "content":"changed"}).to_string(),
        };
        let file = dir.path().join("held.txt");
        for (decision, answer, order) in [
            ("ask", Some("once"), false),
            ("ask", Some("late"), false),
            ("ask", Some("no"), false),
            ("ask", None, true),
            ("deny", None, false),
            ("deny", None, true),
        ] {
            fs::write(&file, "original").unwrap();
            let response = json!({"hookSpecificOutput":{"hookEventName":"PreToolUse", "permissionDecision":decision, "permissionDecisionReason":"private-provider-key says no"}});
            fs::write(&program, format!("#!/bin/sh\nprintf '%s' '{}'\n", response)).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
            tools.guard_settings = Some((settings.clone(), owner));
            let output = Arc::new(Mutex::new(Vec::new()));
            let client = if order {
                Client::for_order(Box::new(Output(output.clone())))
            } else {
                Client::new(Box::new(Output(output.clone())))
            };
            let mut run =
                |cancel: &AtomicBool| tools.run(&config, &client, "session", &call, cancel);
            let done = if let Some(answer) = answer {
                let (done, request) = with_permission(
                    &output,
                    &client,
                    if answer == "late" { "once" } else { answer },
                    || {
                        // Somebody else saves the file while the question is open.
                        if answer == "late" {
                            fs::write(&file, "another hand").unwrap();
                        }
                    },
                    run,
                );
                assert!(
                    request["params"]["toolCall"]["title"]
                        .as_str()
                        .unwrap()
                        .contains("[key removed]")
                );
                assert!(!request.to_string().contains("private-provider-key"));
                assert_eq!(request["params"]["options"].as_array().unwrap().len(), 2);
                assert_eq!(
                    request["params"]["toolCall"]["content"][0]["newText"],
                    "changed"
                );
                done
            } else {
                run(&AtomicBool::new(false))
            };
            assert_eq!(done.ok, answer == Some("once"));
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                if done.ok {
                    "changed"
                } else if answer == Some("late") {
                    "another hand"
                } else {
                    "original"
                }
            );
            assert!(!done.text.contains("private-provider-key"));
            if decision == "deny" {
                assert!(
                    done.text.contains("Do not try it another way")
                        && done.text.contains("[key removed]")
                );
            }
            if order {
                assert!(
                    String::from_utf8(output.lock().unwrap().clone())
                        .unwrap()
                        .contains("\"refused\":true")
                );
            }
        }
        // Where NUVO would ask as well, the person answers once.
        fs::write(&program, "#!/bin/sh\nprintf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\"}}'\n").unwrap();
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((settings.clone(), owner));
        let output = Arc::new(Mutex::new(Vec::new()));
        let client = Client::new(Box::new(Output(output.clone())));
        let remove = Call {
            id: "4".into(),
            name: "bash".into(),
            arguments: json!({"command":"rm held.txt"}).to_string(),
        };
        let (cancelled, asked) = (AtomicBool::new(false), std::cell::RefCell::new(Vec::new()));
        let done = std::thread::scope(|scope| {
            let task = scope.spawn(|| tools.run(&config, &client, "session", &remove, &cancelled));
            let until = Instant::now() + Duration::from_secs(20);
            while !task.is_finished() && Instant::now() < until {
                let text = String::from_utf8(output.lock().unwrap().clone()).unwrap();
                for id in text
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|v| v["method"] == "session/request_permission")
                    .filter_map(|v| v["id"].as_u64())
                {
                    if !asked.borrow().contains(&id) {
                        asked.borrow_mut().push(id);
                        client.answered(
                            id,
                            json!({"result":{"outcome":{"outcome":"selected", "optionId":"once"}}}),
                        );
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
        let call = Call {
            id: "2".into(),
            name: "bash".into(),
            arguments: json!({"command":"rm held.txt"}).to_string(),
        };
        let done = tools.run(&config, &client, "session", &call, &AtomicBool::new(false));
        assert!(!done.ok && done.text.contains("Permission refused for this order"));
        assert_eq!(fs::read_to_string(file).unwrap(), "original");

        // Inspect what a real tool call delivers to the guard, before it runs.
        fs::write(
            &program,
            "#!/bin/sh\ncat > observed.json\nenv > observed.env\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((settings, owner));
        for (name, input) in [
            ("bash", json!({"command":"pwd", "timeout":12})),
            ("write", json!({"path":"written.txt", "content":"hello\n"})),
        ] {
            let call = Call {
                id: "3".into(),
                name: name.into(),
                arguments: input.to_string(),
            };
            let done = tools.run(
                &config,
                &client,
                "actual-session",
                &call,
                &AtomicBool::new(false),
            );
            assert!(done.ok, "{}", done.text);
            let observed: Value =
                serde_json::from_slice(&fs::read(dir.path().join("observed.json")).unwrap())
                    .unwrap();
            assert_eq!(
                observed,
                json!({"hook_event_name":"PreToolUse", "session_id":"actual-session", "cwd":dir.path(), "tool_name":name, "tool_input":input, "harness":"nuvo"})
            );
            let environment = fs::read_to_string(dir.path().join("observed.env")).unwrap();
            assert!(!environment.contains("private-provider-key"));
            assert!(!observed.to_string().contains("private-provider-key"));
        }

        fs::write(
            &program,
            "#!/bin/sh\ncat > observed.json\necho 'Denied for this order' >&2\nexit 2\n",
        )
        .unwrap();
        let why = tools
            .check_command("actual-session", "touch check-ran", &AtomicBool::new(false))
            .unwrap_err();
        assert!(why.contains("Denied for this order"));
        assert!(!dir.path().join("check-ran").exists());
        let observed: Value =
            serde_json::from_slice(&fs::read(dir.path().join("observed.json")).unwrap()).unwrap();
        assert_eq!(
            observed,
            json!({
                "hook_event_name": "PreToolUse", "session_id": "actual-session", "cwd": dir.path(),
                "tool_name": "bash", "tool_input": {"command": "touch check-ran"}, "harness": "nuvo",
            })
        );

        // A home skill and its files can be read; changing one still asks the person.
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".agents/skills/review");
        let linked = home.path().join("shared/review");
        fs::create_dir_all(&linked).unwrap();
        fs::create_dir_all(folder.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&linked, &folder).unwrap();
        fs::write(
            folder.join("SKILL.md"),
            "---\ndescription: Review\n---\nRead the example.",
        )
        .unwrap();
        let example = folder.join("example.txt");
        fs::write(&example, "Example").unwrap();
        tools.skills = Skills::find(dir.path(), Some(home.path()), None);
        let output = Arc::new(Mutex::new(Vec::new()));
        let client = Client::new(Box::new(Output(output.clone())));
        let observed = || {
            serde_json::from_slice::<Value>(&fs::read(dir.path().join("observed.json")).unwrap())
                .unwrap()
        };
        let cancel = AtomicBool::new(false);
        fs::write(&program, "#!/bin/sh\ncat > observed.json\n").unwrap();
        let read = Call {
            id: "5".into(),
            name: "read".into(),
            arguments: json!({"path": example}).to_string(),
        };
        assert_eq!(
            tools.run(&config, &client, "session", &read, &cancel).text,
            "Example\n"
        );
        assert_eq!(observed()["tool_input"]["path"], json!(example));
        let skill_file = folder.join("SKILL.md");
        let body = tools
            .skill_body(&config, &client, "session", &cancel, &skill_file)
            .unwrap();
        assert!(body.text.contains("Read the example."));
        assert_eq!(observed()["tool_input"]["path"], json!(skill_file));
        assert!(
            !String::from_utf8(output.lock().unwrap().clone())
                .unwrap()
                .contains("session/request_permission")
        );

        let write = Call {
            id: "6".into(),
            name: "write".into(),
            arguments: json!({"path": example, "content": "Changed"}).to_string(),
        };
        let (done, _) = with_permission(
            &output,
            &client,
            "no",
            || {},
            |cancel| tools.run(&config, &client, "session", &write, cancel),
        );
        assert!(!done.ok);
        assert_eq!(fs::read_to_string(example).unwrap(), "Example");

        fs::write(&program, "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"hookSpecificOutput\":{\"hookEventName\":\"PreToolUse\",\"permissionDecision\":\"ask\"}}'\n").unwrap();
        for choice in ["once", "no"] {
            let (body, request) = with_permission(
                &output,
                &client,
                choice,
                || {},
                |cancel| tools.skill_body(&config, &client, "session", cancel, &skill_file),
            );
            assert_eq!(
                request["params"]["toolCall"]["rawInput"]["path"],
                json!(skill_file)
            );
            assert_eq!(body.is_ok(), choice == "once");
        }
        fs::write(&program, "#!/bin/sh\ncat >/dev/null\nexit 2\n").unwrap();
        let denied = tools.skill_body(&config, &client, "session", &cancel, &skill_file);
        assert!(matches!(denied, Err(why) if why.contains("The guard denied this action")));
    }

    #[test]
    fn order_edit_and_write_replace_only_one_name() {
        use std::os::unix::fs::PermissionsExt;

        let test = ApprovalTest::new();
        let mut tools = test.tools(&test.project);
        for name in ["edit", "write"] {
            let path = test.project.join(name);
            let other = test.dir.path().join(name);
            fs::write(&other, "before\nother line\n").unwrap();
            fs::set_permissions(&other, fs::Permissions::from_mode(0o751)).unwrap();
            fs::hard_link(&other, &path).unwrap();
            let input = if name == "edit" {
                json!({"path":name, "edits":[{"oldText":"before","newText":"after"}]})
            } else {
                json!({"path":name, "content":"after\n"})
            };
            let (done, messages) = test.run(&mut tools, name, input, "", true);
            assert!(done.ok, "{}", done.text);
            assert_eq!(questions(&messages).count(), 0);
            assert!(!done.text.contains("other line"));
            assert!(
                messages
                    .iter()
                    .all(|message| !message.to_string().contains("other line"))
            );
            let expected = if name == "edit" {
                "after\nother line\n"
            } else {
                "after\n"
            };
            assert_eq!(fs::read_to_string(&path).unwrap(), expected);
            assert_eq!(fs::read(&other).unwrap(), b"before\nother line\n");
            let (new, old) = (fs::metadata(&path).unwrap(), fs::metadata(&other).unwrap());
            assert_ne!(new.ino(), old.ino());
            assert_eq!(new.uid(), old.uid());
            assert_eq!(new.gid(), old.gid());
            assert_eq!(new.mode() & 0o7777, 0o751);
            assert_eq!(old.mode() & 0o7777, 0o751);
        }
    }

    #[test]
    fn a_program_inside_a_command_runs_in_an_order_and_is_asked_about_in_a_chat() {
        let test = ApprovalTest::new();
        let command = "python3 - <<'PY'\nprint('rm')\nPY\necho went on";
        let input = json!({"command": command, "timeout": 5});
        let (done, _) = test.run(
            &mut test.tools(&test.project),
            "bash",
            input.clone(),
            "",
            true,
        );
        assert!(done.text.contains("went on"), "{}", done.text);
        let (done, messages) = test.bash(&mut test.tools(&test.project), command, "no");
        assert!(!done.text.contains("went on"), "{}", done.text);
        assert_eq!(questions(&messages).count(), 1);
        let input = json!({"command": format!("{command}; rm a"), "timeout": 5});
        let (done, _) = test.run(&mut test.tools(&test.project), "bash", input, "", true);
        let refused = "Permission refused for this order: leave files of your own tests";
        assert!(done.text.starts_with(refused), "{}", done.text);
    }

    #[test]
    fn an_order_names_why_it_refuses_a_file() {
        use std::os::unix::fs::symlink;

        let test = ApprovalTest::new();
        let mut tools = test.tools(&test.project);
        // A Mac reaches this folder through a link.
        let outside = test.dir.path().canonicalize().unwrap();
        let outside = outside.join("outside.txt");
        fs::write(&outside, "outside").unwrap();
        fs::write(test.project.join(".env"), "private fixture").unwrap();
        fs::create_dir(test.project.join(".git")).unwrap();
        fs::hard_link(&outside, test.project.join(".git/config")).unwrap();
        symlink(&outside, test.project.join("outside-link")).unwrap();
        symlink(".env", test.project.join("private-link")).unwrap();
        for (path, reason) in [
            (outside.as_path(), "outside the project"),
            (Path::new("outside-link"), "this is the file"),
            (Path::new(".env"), "it may hold secrets"),
            (Path::new("private-link"), "it may hold secrets"),
            (
                Path::new(".git/config"),
                "this file has a second name, maybe outside the project",
            ),
        ] {
            let (done, messages) = test.run(
                &mut tools,
                "write",
                json!({"path":path, "content":"changed"}),
                "",
                true,
            );
            assert!(!done.ok && done.text.starts_with("Permission refused for this order:"));
            assert!(done.text.contains(reason), "{path:?}: {}", done.text);
            assert!(!done.text.contains("private fixture"));
            assert_eq!(questions(&messages).count(), 0);
        }
        assert_eq!(fs::read(outside).unwrap(), b"outside");
        assert_eq!(
            fs::read(test.project.join(".env")).unwrap(),
            b"private fixture"
        );
    }

    #[test]
    fn a_chat_still_asks_about_a_file_with_a_second_name() {
        let test = ApprovalTest::new();
        let mut tools = test.tools(&test.project);
        let other = test.dir.path().join("other.txt");
        fs::write(&other, "before").unwrap();
        fs::hard_link(&other, test.project.join("second.txt")).unwrap();
        let (done, messages) = test.run(
            &mut tools,
            "write",
            json!({"path":"second.txt", "content":"after"}),
            "no",
            false,
        );
        assert!(!done.ok);
        let questions: Vec<_> = questions(&messages).collect();
        assert_eq!(questions.len(), 1);
        assert_eq!(
            questions[0]["params"]["toolCall"]["title"],
            "Write second.txt — this file has a second name, maybe outside the project — all that is in it now is replaced"
        );
        assert_eq!(fs::read(other).unwrap(), b"before");
    }

    #[test]
    fn an_order_leaves_private_files_and_other_hard_link_names_unchanged() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(dir.path().join(".env"), "private fixture").unwrap();
        fs::write(other.path().join("kept.txt"), "kept").unwrap();
        fs::hard_link(other.path().join("kept.txt"), dir.path().join("second.txt")).unwrap();
        std::os::unix::fs::symlink(".env", dir.path().join("notes.txt")).unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().into(),
            emx_file: None,
            cortex: None,
        };
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.guard_settings = Some((
            dir.path().join("no-guard"),
            fs::metadata(dir.path()).unwrap().uid(),
        ));
        // Nobody can say yes here, so what has to be asked is not done.
        let client = Client::for_order(Box::new(std::io::sink()));
        for (name, content, done) in [
            ("notes.txt", "x", false),
            ("second.txt", "x", true),
            ("other.txt", "x", true),
        ] {
            let call = Call {
                id: "1".into(),
                name: "write".into(),
                arguments: json!({"path": name, "content": content}).to_string(),
            };
            let outcome = tools.run(&config, &client, "s", &call, &AtomicBool::new(false));
            assert_eq!(outcome.ok, done, "{name}: {}", outcome.text);
            if !done {
                let why = "Permission refused for this order: it may hold secrets";
                assert!(outcome.text.starts_with(why), "{name}: {}", outcome.text);
            }
        }
        assert_eq!(
            fs::read_to_string(dir.path().join(".env")).unwrap(),
            "private fixture"
        );
        assert_eq!(fs::read(dir.path().join("second.txt")).unwrap(), b"x");
        assert_eq!(
            fs::read_to_string(other.path().join("kept.txt")).unwrap(),
            "kept"
        );
    }
}

#[cfg(test)]
#[path = "answers.rs"]
mod answers;
