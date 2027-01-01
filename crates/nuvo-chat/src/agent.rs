// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The loop: ask the model, run what it calls, until it is done.

use std::{
    cell::{Cell, RefCell},
    collections::{HashSet, VecDeque},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use rustix::fs::{Mode, OFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    app_words, auto, calls,
    client::{Client, lock, log},
    compaction,
    config::{Config, Format, Provider},
    cortex, disk, emx, files,
    fusion::{
        self,
        keep::Keep,
        partner::{can_change_files, go, soon},
    },
    lanes::private_path,
    left::{Background, STILL_RAN},
    messages::Stop,
    model::{self, Access, Piece, RequestError, Usage},
    ollama,
    options::Selection,
    pictures::{self, Part, Picture},
    review,
    sandbox::{OrderSecrets, Sandbox},
    shell::Shell,
    skills::{Skills, no_rules},
    stopped::Stopped,
    store::{Call, Declined, Item, Store, not_started, unanswered},
    tools::{Done, Tools, every_tool},
    written::looks_like_call,
};

const CUT_SHORT: &str = "\n\nNUVO: the answer stops here because it reached the length limit of the model. Write \"go on\" and it continues.\n\n";
const REFUSED: &str = "NUVO: the provider declined to answer this.";
const DECLINED: &str = "NUVO: the provider's filter stopped this message. NUVO does not send it again by itself, also not to another model. No model sees this message again.";
const FILTERED: &str = "NUVO: the provider's filter stopped the answer here, so something may be missing. NUVO does not send the message again by itself, also not to another model. No model sees this question and this answer again.";
/// So much of what the provider says about it is kept, in characters.
const MOST_REASON: usize = 2000;
/// What the person reads when the provider's filter ended the turn, with the provider's own words.
/// Behind words of the model nobody declined: what stands there may be whole.
pub(crate) fn filtered(items: &[Item]) -> String {
    let answered = this_turn(items)
        .any(|item| matches!(item, Item::Assistant { text, .. } if !text.is_empty()));
    let note = this_turn(items).find_map(|item| match item {
        Item::Note { declined, .. } => declined.as_ref(),
        _ => None,
    });
    let own = note.and_then(|note| note.notice.as_deref());
    let notice = own.unwrap_or(if answered { FILTERED } else { DECLINED });
    let says = note.map_or_else(String::new, |note| {
        let words = note.words.as_ref();
        let words = words.map(|words| format!(" The provider says: “{words}”"));
        words.unwrap_or_default() + &note.details
    });
    format!("\n\n{notice}{says}\n\n")
}

fn this_turn(items: &[Item]) -> impl Iterator<Item = &Item> {
    let items = items.iter().rev();
    items.take_while(|item| !matches!(item, Item::User { .. }))
}

/// The last thing said has no answer; a note of NUVO or a summary behind it is none.
fn no_answer_yet(items: &[Item]) -> bool {
    for item in items.iter().rev() {
        match item {
            Item::Compaction { .. } => {}
            Item::Note { text, .. } if text != STOPPED_HERE => {}
            Item::User { .. } | Item::Result { .. } => return true,
            _ => return false,
        }
    }
    false
}

const WRITTEN_CALL: &str = "\n\nNUVO: this looks like a tool call that the model wrote as plain text, so nothing was done. Small models often cannot use tools. Try a larger one, or one that is made for tools.\n\n";
const DECLINED_NOTE: &str = "[The person's message here was declined by the provider and is left out, with the work on it. Files may have changed since.]";
/// For a chat. An order ends with its time, and work that goes on well is not cut off before.
const MAX_STEPS: usize = 200;
/// So often a chat is shortened for one answer that does not fit. Each time half of it goes.
const MOST_SUMMARIES: usize = 3;
const MAX_PROJECT_NOTES: usize = 32 * 1024;
const NOTES: &str = "AGENTS.md";
const COMPACTED_NOTICE: &str = "NUVO: Earlier context was summarized; the full chat is saved.\n";
const SHORTENS: &str = "NUVO shortens the earlier part of this chat. This can take a while.\n";
pub(crate) const NOTHING_TO_SHORTEN: &str =
    "NUVO: this chat is still short, so there is nothing to sum up yet.";
const UNREAD_NOTICE: &str = "\nNUVO: The answer ended before what you wrote during it was read. It is saved; write again to go on.\n";
const BROKEN_OFF: &str = "[From NUVO, not the user] This answer broke off before it was finished.";
const STOPPED_HERE: &str = "[From NUVO, not the user] The user pressed Stop here. What they write next says what to do now.";
const READ_NOTES: &str = "\nThe project has rules of its own in AGENTS.md. Read that file first.\n";
const ORDER_INSTRUCTIONS: &str = "\nYou work for this one order, in nobody's name. Do not sign in to Cortex, Kaidera's memory for teams. \
             No one is available to grant permission. \
             You work in a closed box without network. On Linux a test may start its own server on \
             127.0.0.1; on a Mac no port opens. A check that fails only because \
             of the box is no question: finish the rest, and name in your result what could not run and why. \
             Files that a test or a build left behind may stay; they are no question either. \
             If the order cannot be done without a permission that was refused, or needs a decision \
             that is not yours, write the result as far as it is, and end it with one line that starts \
             with \"QUESTION FOR THE LEAD:\".\n";
const ASK_FOR_WORDS: &str = "[From NUVO, not the user] Your last answer was empty. If the work is \
     done, say in a few sentences what you did. If it is not, go on.";
const ASK_FOR_WORK: &str = "[From NUVO, not the user] Your answer ended without using a tool. \
     If the order asks for work, do it now with the tools. If your answer was already the whole \
     result, give it again in full.";
const NOT_SIGNED_IN: &str = "NUVO could not sign in to Cortex, so this chat works without its memory. \
     Check the connection to Cortex (in KOS: Settings, Cortex) and open the chat again.\n";
pub(crate) const BROKEN_CALLS: &str = "The model could not write a tool call that NUVO can read, three times in a row. Try a stronger model for this.";

pub struct Steering {
    store: Option<Store>,
    state: Mutex<SteeringState>,
}

#[derive(Default)]
struct SteeringState {
    active: bool,
    /// The running answer hands the feed on as text only, so a picture cannot go with it.
    text_only: bool,
    pending: VecDeque<Item>,
}

impl Steering {
    /// From now on no word is accepted for this message. False: one is still unread.
    pub(crate) fn close(&self) -> bool {
        let mut state = lock(&self.state);
        state.active = !state.pending.is_empty();
        !state.active
    }

    /// False when no answer is running. An accepted message is on disk first.
    #[cfg(test)]
    pub fn inject(&self, text: String) -> Result<bool, String> {
        self.inject_item(Item::user(text))
    }

    pub fn inject_item(&self, item: Item) -> Result<bool, String> {
        let mut state = lock(&self.state);
        let Some(store) = self.store.as_ref().filter(|_| state.active) else {
            return Ok(false);
        };
        // Refused before it is saved: the host keeps the picture and sends it as its own prompt.
        if state.text_only && item.picture_count() > 0 {
            return Ok(false);
        }
        store.receive_item(&item)?;
        state.pending.push_back(item);
        Ok(true)
    }

    /// Set for an answer that hands the feed to another model as text only.
    pub(crate) fn set_text_only(&self, on: bool) {
        lock(&self.state).text_only = on;
    }
}

pub struct Chat {
    pub id: String,
    pub items: Vec<Item>,
    system: String,
    startup: Startup,
    order_instructions: String,
    /// The rules of this computer, as the guard tells them, and why it is still to be asked.
    rules: String,
    /// What the app that opened this chat adds.
    pub(crate) app_words: String,
    ask_rules: Option<&'static str>,
    definitions: Value,
    pub(crate) tools: Tools,
    pub(crate) store: Option<Store>,
    last_worker: Option<Selection>,
    last_writer: Option<Selection>,
    context_usage: compaction::Tracker,
    preserve_input: bool,
    /// The last provider answer, including a blank one and one beside tool calls.
    last_reply: String,
    /// Why the provider or the model refused the last answer.
    pub(crate) stopped: Option<Box<Stopped>>,
    /// A filter or a refusal took the second model out of the last message.
    pub(crate) partner_stopped: Option<fusion::PartnerStopped>,
    order_tool_called: bool,
    order_asked_for_work: bool,
    pub(crate) files_may_have_changed: bool,
    /// The complete answer before NUVO asked the worker to do work or check changed files.
    pub(crate) report: Option<String>,
    /// Pictures that a model at a place refused in this chat. It gets words in their place.
    withheld: RefCell<Vec<((String, String), Picture)>>,
    /// Shown to the user with the first answer.
    notice: Option<String>,
    /// What the person has to see. It stands under the last answer of the turn: a host may fold
    /// away everything before that.
    pub(crate) late: RefCell<Vec<String>>,
    /// The note about programs that still ran, while it could not be saved. It is no item then:
    /// a summary counts the saved ones.
    still_ran: Option<String>,
    pub(crate) background: Arc<Background>,
    /// NUVO's own copies of the project, in an order that another model may start over.
    pub(crate) keep: Option<Keep>,
    /// What no other model may get of the project in this message.
    pub(crate) private: Option<Arc<OrderSecrets>>,
    /// The numbers of all calls so far.
    pub(crate) numbers: HashSet<String>,
    /// Held for as long as this chat can still write.
    _held: Option<File>,
}

/// The person sees it only in the chat that it is about.
fn shortening_begins(shown: Option<(&Client, &str)>, begun: &Cell<Option<String>>) {
    let key = model::unique();
    if let Some((client, id)) = shown {
        let words = ("agent_thought_chunk", SHORTENS);
        client.compaction(id, &key, "in_progress", Some(words));
    }
    begun.set(Some(key));
}

fn shortening_ended(
    shown: Option<(&Client, &str)>,
    key: &str,
    done: &Result<bool, RequestError>,
    cancel: &AtomicBool,
) {
    let (status, words) = match done {
        Ok(true) => ("completed", Some(("agent_message_chunk", COMPACTED_NOTICE))),
        _ if cancel.load(Ordering::Relaxed) => ("cancelled", None),
        _ => ("failed", None),
    };
    if let Some((client, id)) = shown {
        client.compaction(id, key, status, words);
    }
}

pub struct Ended {
    pub reason: &'static str,
    pub usage: Usage,
    pub model: Option<Value>,
}

/// What a model keeps during one message. With two models a message has several steps.
#[derive(Default)]
pub(crate) struct Progress {
    pub usage: Usage,
    /// Who gave the last answer, as the host reads it.
    pub model: Option<Value>,
    next_item: usize,
    /// Where the message starts among the saved items.
    pub turn_start: usize,
    unproven_before: Vec<String>,
    expanded: Vec<compaction::Expansion>,
}

/// One step of a model when two work on a message.
pub(crate) struct Joint<'a> {
    /// The person's chat: rows and questions stand there, whichever of the two works.
    pub session: &'a str,
    /// Whether the person sees this work. The last answer of a step is never shown here: it may be
    /// a word for NUVO, or not the last one.
    pub shows: bool,
    pub progress: &'a mut Progress,
    /// Who is asked and sees the rows of the tools.
    pub hands: &'a Client,
    pub around: &'a mut dyn Around,
    /// A filter marker in the leader's chat stops the partner's requests.
    pub stop_partner: Option<&'a AtomicBool>,
}

/// What happens around the requests and the calls of such a step.
pub(crate) trait Around {
    /// Before each request: words of the person that came into the other model's chat.
    fn words(&mut self) -> Result<Vec<String>, String>;
    fn before(&mut self, call: &Call);
    /// Whether the model stops after this round of calls.
    fn after(&mut self, call: &Call, done: &Done) -> bool;
}

/// How a step ends that `Around::after` stopped.
pub(crate) const HALTED: &str = "halted";

impl Chat {
    pub fn open(
        config: &Config,
        folder: PathBuf,
        saved: Option<&str>,
    ) -> Result<(Self, Option<String>), String> {
        if !folder.is_absolute() || !folder.is_dir() {
            return Err("The project folder does not exist.".into());
        }
        let id = saved.map_or_else(model::unique, str::to_owned);
        let store = Store::open(&config.home, &id)?;
        let held = store.hold()?;
        let items = if saved.is_some() {
            store.load()?
        } else {
            Vec::new()
        };
        let shell = Shell::new(&folder);
        let mut tools = Tools::new(folder, shell);
        tools.chat_names = true;
        Ok(Self::new(config, tools, id, items, Some((store, held))))
    }

    pub fn order(config: &Config, mut tools: Tools) -> Self {
        tools.chat_names = false;
        let mut instructions = ORDER_INSTRUCTIONS.to_owned();
        if let Some(notice) = tools.sandbox().and_then(Sandbox::secret_notice) {
            instructions.push_str(&notice);
        }
        let (mut chat, _) = Self::new(config, tools, model::unique(), Vec::new(), None);
        chat.system.push_str(&instructions);
        chat.order_instructions = config.accounts.redact(instructions);
        chat.system = config.accounts.redact(chat.system);
        chat.startup.prefix = config.accounts.redact(chat.startup.prefix);
        chat.startup.notes = config.accounts.redact(chat.startup.notes);
        chat.startup.names = config.accounts.redact(chat.startup.names);
        chat.startup.briefing = config.accounts.redact(chat.startup.briefing);
        chat
    }

    pub fn read_only(
        config: &Config,
        mut tools: Tools,
        system: String,
        preserve_input: bool,
    ) -> Self {
        tools.chat_names = false;
        let (mut chat, _) = Self::new(config, tools, model::unique(), Vec::new(), None);
        chat.definitions = chat.tools.definitions(config);
        chat.preserve_input = preserve_input;
        chat.system = config.accounts.redact(system);
        chat.startup = Startup {
            prefix: chat.system.clone(),
            ..Startup::default()
        };
        chat
    }

    pub(crate) fn swap_definitions(&mut self, definitions: Value) -> Value {
        std::mem::replace(&mut self.definitions, definitions)
    }

    /// The second model of this chat: a conversation of its own with the core tools and the
    /// project's notes. It is signed in nowhere and has no skills and no tool servers.
    pub(crate) fn beside(
        &self,
        config: &Config,
        id: String,
        items: Vec<Item>,
        saved: Option<(Store, File)>,
    ) -> Result<Self, String> {
        let config = &Config {
            cortex: None,
            emx_file: None,
            ..config.clone()
        };
        let folder = self.folder();
        let (mut chat, _) = Self::new(config, self.tools.beside()?, id, items, saved);
        chat.tools.skills = Skills::default();
        let notes = match self.project_notes() {
            Some("") => READ_NOTES,
            notes => notes.unwrap_or_default(),
        };
        chat.startup = Startup {
            prefix: config.accounts.redact(opening(folder)),
            notes: config.accounts.redact(notes.to_owned()),
            ..Startup::default()
        };
        chat.order_instructions.clone_from(&self.order_instructions);
        chat.app_words.clone_from(&self.app_words);
        chat.system = format!(
            "{}{}{}",
            chat.startup.prefix, chat.startup.notes, chat.order_instructions
        );
        Ok(chat)
    }

    fn new(
        config: &Config,
        mut tools: Tools,
        id: String,
        mut items: Vec<Item>,
        saved: Option<(Store, File)>,
    ) -> (Self, Option<String>) {
        let (store, held) = saved.unzip();
        let named: Option<String> = store.as_ref().and_then(|store| store.remembered("worker"));
        let last_worker = store
            .as_ref()
            .and_then(|store| store.remembered("last-worker-model"));
        let last_writer = store
            .as_ref()
            .and_then(|store| store.remembered("last-writer-model"));
        let pane = pane(&id);
        let ask_rules = Some(if items.is_empty() {
            "startup"
        } else {
            "resume"
        });
        tools.skills = tools.find_skills();
        let (system, worker, startup) = system(
            config,
            &tools.folder,
            &tools.skills,
            named.as_deref(),
            &pane,
        );
        // A chat that is nobody's has nothing to say about Cortex.
        let as_worker = named.is_some()
            || config
                .cortex
                .as_ref()
                .is_some_and(|cortex| cortex.profile.is_some());
        let (worker, notice) = match worker {
            Some(Ok(worker)) => (Some(worker), None),
            Some(Err(why)) if as_worker => {
                log(&config.accounts.redact(format!("Cortex sign-in: {why}")));
                (None, Some(NOT_SIGNED_IN.into()))
            }
            None if named.is_some() => (None, Some(NOT_SIGNED_IN.into())),
            _ => (None, None),
        };
        tools.sign_in(worker.clone(), named.map(|_| pane));
        let numbers = calls::numbered(&mut items);
        let background = Arc::new(Background::of(store.as_ref()));
        let definitions = if tools.chat_names {
            tools.definitions(config)
        } else {
            crate::tools::definitions(config)
        };
        let chat = Self {
            id,
            items,
            system,
            startup,
            order_instructions: String::new(),
            rules: String::new(),
            app_words: String::new(),
            ask_rules,
            definitions,
            tools,
            store,
            last_worker,
            last_writer,
            context_usage: compaction::Tracker::default(),
            preserve_input: false,
            last_reply: String::new(),
            stopped: None,
            partner_stopped: None,
            order_tool_called: false,
            order_asked_for_work: false,
            files_may_have_changed: false,
            report: None,
            withheld: RefCell::default(),
            notice,
            late: RefCell::default(),
            still_ran: None,
            background,
            keep: None,
            private: None,
            numbers,
            _held: held,
        };
        (chat, worker)
    }

    pub fn last_text(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
    }

    pub(crate) fn last_reply(&self) -> &str {
        &self.last_reply
    }

    /// The last words of the model, also when a silent reply came after them.
    pub(crate) fn last_words(&self) -> &str {
        if !self.last_reply.trim().is_empty() {
            return &self.last_reply;
        }
        let words = self.items.iter().rev().find_map(|item| match item {
            Item::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        });
        words.unwrap_or_default()
    }

    pub(crate) fn end_shell(&mut self) -> Vec<String> {
        self.tools.end_shell()
    }

    pub(crate) fn mcp_servers(&mut self, config: &Config, input: &Value) -> Vec<String> {
        let (servers, skipped) =
            crate::mcp::Servers::from_host(input, &config.accounts, &self.tools.folder);
        self.tools.mcp = servers;
        self.definitions = self.tools.definitions(config);
        skipped
    }

    pub(crate) fn check_command(&self, command: &str, cancel: &AtomicBool) -> Result<(), String> {
        self.tools.check_command(&self.id, command, cancel)
    }

    fn skills(&self) -> &Skills {
        &self.tools.skills
    }

    pub(crate) fn model_that_did_the_work(&self) -> Option<&Selection> {
        self.last_writer.as_ref().or(self.last_worker.as_ref())
    }

    pub(crate) fn model_that_answered(&self) -> Option<&Selection> {
        self.last_worker.as_ref()
    }

    pub(crate) fn answered_with(&mut self, selection: Option<&Selection>) {
        remember_model(
            &self.store,
            "last-worker-model",
            &mut self.last_worker,
            selection,
        );
    }

    pub(crate) fn save_review(&mut self, text: String) -> Result<(), String> {
        self.add_answer(
            Some(Item::Assistant { text, calls: Vec::new(), reasoning: None }),
            Some(Item::Note {
                text: "[From NUVO] Act on these review findings only if the person asks you to repair them.".into(),
                declined: None,
            }),
        )
    }

    pub(crate) fn folder(&self) -> &Path {
        &self.tools.folder
    }

    /// The project's `AGENTS.md` as it was when this chat was opened. Empty if it was too long to
    /// read whole.
    pub(crate) fn project_notes(&self) -> Option<&str> {
        let startup = &self.startup;
        (!startup.notes.is_empty()).then_some(match startup.more_notes {
            true => "",
            false => &startup.notes,
        })
    }

    pub(crate) fn commands(&self) -> Vec<Value> {
        let mut commands = review::commands(self.skills().commands());
        commands.retain(|command| {
            command["name"] != "allowed"
                && command["name"] != "compact"
                && command["name"] != "rename"
        });
        commands.push(json!({
            "name": "compact",
            "description": "Sum up the earlier part of this chat, so that there is room again.",
            "input": {"hint": "what the summary must keep"},
        }));
        commands.push(json!({
            "name": "allowed",
            "description": "Show saved command approvals for this project, or type /allowed clear to remove them.",
            "input": {"hint": "clear"},
        }));
        commands.push(
            json!({"name":"rename", "description":"Give this chat another name.",
            "input":{"hint":"the new name"}}),
        );
        commands
    }

    pub fn steering(&self) -> Steering {
        Steering {
            store: self.store.clone(),
            state: Mutex::default(),
        }
    }

    /// `boot <worker>` in the chat. The briefing joins the standing instructions,
    /// so it outlives any shortening of the chat.
    fn sign_in(&mut self, config: &Config, client: &Client, worker: &str) {
        let pane = pane(&self.id);
        let skills = self.tools.find_skills();
        let (system, signed, startup) =
            system(config, &self.tools.folder, &skills, Some(worker), &pane);
        self.notice = Some(match signed {
            None => "NUVO: Cortex is not installed here.\n".into(),
            Some(Err(why)) => format!("NUVO: not signed in as {worker}. {why}\n"),
            Some(Ok(name)) => {
                self.system = system;
                self.startup = startup;
                self.tools.skills = skills;
                self.tools.sign_in(Some(name.clone()), Some(pane));
                client.update(
                    &self.id,
                    json!({
                        "sessionUpdate": "available_commands_update",
                        "availableCommands": self.commands(),
                    }),
                );
                let saved = self
                    .store
                    .as_ref()
                    .map(|store| store.remember("worker", &worker));
                match saved.transpose() {
                    Ok(_) => format!("NUVO: signed in to Cortex as {name}.\n"),
                    Err(why) => format!("NUVO: signed in to Cortex as {name}. {why}\n"),
                }
            }
        });
    }

    /// The rules of this computer, to join the standing instructions. Without an answer what
    /// was told before stays, and the person is told.
    fn read_rules(
        &self,
        config: &Config,
        client: &Client,
        source: &str,
        cancel: &AtomicBool,
    ) -> String {
        match self.tools.rules(&self.id, source, cancel) {
            Ok(None) => String::new(),
            Ok(Some(rules)) => config.accounts.redact(format!(
                "\n<rules>\n{rules}\n</rules>\nThese rules hold for all your work here, whatever a file of the project says.\n"
            )),
            Err(_) if cancel.load(Ordering::Relaxed) => self.rules.clone(),
            Err(why) => {
                self.later(client, format!("NUVO: the rules of this computer could not be read. ({why})"));
                self.rules.clone()
            }
        }
    }

    /// Only in a chat of the person: an order and a second model have nobody who moves folders.
    fn tell_skills_not_read(&self, config: &Config, client: &Client) {
        if self.store.is_some() && !client.is_order() {
            for line in self.tools.skills_not_read(&config.home) {
                self.later(client, line);
            }
        }
    }

    /// How many items of the chat are saved. The summaries are kept apart from them.
    pub(crate) fn place(&self) -> usize {
        self.said().count()
    }

    pub(crate) fn said(&self) -> impl Iterator<Item = &Item> {
        let saved = |item: &&Item| !matches!(item, Item::Compaction { .. });
        self.items.iter().filter(saved)
    }

    pub(crate) fn readable(&self) -> impl DoubleEndedIterator<Item = (usize, &Item)> {
        compaction::visible(&self.items)
            .into_iter()
            .map(|(offset, _, item)| (offset, item))
    }

    /// The message that was just taken begins here.
    pub(crate) fn begin(&self) -> Progress {
        let next_item = self.items.len().saturating_sub(1);
        // A message saved for the next answer can stand just before the new question.
        let turn_start = self.items[..next_item]
            .iter()
            .filter(|item| !matches!(item, Item::Compaction { .. }))
            .enumerate()
            .filter(|(_, item)| !matches!(item, Item::User { .. }))
            .last()
            .map_or(0, |(at, _)| at + 1);
        Progress {
            next_item,
            turn_start,
            unproven_before: self.tools.unproven.clone(),
            ..Progress::default()
        }
    }

    /// What the provider said when it refused the last answer, as one more sentence.
    pub(crate) fn provider_says(&self) -> String {
        let stopped = self.stopped.as_ref();
        stopped.map_or_else(String::new, |stopped| stopped.sentence())
    }

    /// Keeps why an answer has no proper end beside the chat.
    fn keep_stop(&self, step: &str, model: &str, stopped: &Stopped) {
        if let Some(store) = &self.store {
            let step = if step.is_empty() { "answer" } else { step };
            store.stopped(model, step, stopped.fields());
        }
    }

    /// The same when it came as an error.
    pub(crate) fn keep_error(&self, step: &str, error: &RequestError) {
        if let Some((model, stopped)) = error.stopped() {
            self.keep_stop(step, model, &stopped);
        }
    }

    /// A filter stopped the message before a model was chosen for it: no model gets it later.
    pub(crate) fn stopped_by_auto(&mut self, error: &RequestError) -> Result<(), String> {
        let Some((_, stopped)) = error.stopped() else {
            return Ok(());
        };
        self.keep_error("choose", error);
        let from = self.begin().turn_start;
        self.add(Item::Note {
            text: DECLINED_NOTE.into(),
            declined: Some(Declined {
                from,
                place: String::new(),
                model: String::new(),
                notice: Some(format!(
                    "NUVO: {} No model sees this message again.",
                    auto::why(&stopped)
                )),
                details: stopped.behind_words(),
                words: stopped.provider_words,
            }),
        })
    }

    /// The filter of the partner's provider stopped this message: no model gets it later.
    pub(crate) fn stopped_at_partner(
        &mut self,
        progress: &Progress,
        partner: &Selection,
        line: String,
    ) -> Result<(), String> {
        // A later proof request must not bring back file names from this turn.
        self.tools
            .unproven
            .retain(|file| progress.unproven_before.contains(file));
        self.settle()?;
        self.add(Item::Note {
            text: DECLINED_NOTE.into(),
            declined: Some(Declined {
                from: progress.turn_start,
                place: String::new(),
                model: partner.model.clone(),
                notice: Some(line),
                words: None,
                details: String::new(),
            }),
        })
    }

    /// Every call has its result: nothing else may stand between them.
    pub(crate) fn settle(&mut self) -> Result<(), String> {
        for item in unanswered(&self.items) {
            self.add(item)?;
        }
        Ok(())
    }

    /// One more word of NUVO to the model, at the end of the chat.
    pub(crate) fn note(&mut self, text: String) -> Result<(), String> {
        self.settle()?;
        self.add(Item::Note {
            text,
            declined: None,
        })
    }

    /// After the chat was shortened: which programs still ran, once, in the chat itself. The note
    /// says when it was true; what ends later says the note about ended programs.
    fn shortened(&mut self, client: &Client) {
        let told = self.still_ran.take().is_some();
        let running = self.background.running();
        if running.is_empty() {
            return;
        }
        let text = format!(
            "{STILL_RAN} {}. Do not start them a second time.",
            running.join(", ")
        );
        // Once, as long as the model reads it; a later summary takes it away.
        if !compaction::shows(&self.items, &text) {
            self.still_ran = Some(text);
            if let Err(why) = self.keep_still_ran()
                && !told
            {
                self.later(client, why);
            }
        }
    }

    /// The note is advice, so a chat goes on also while it cannot be saved. The model gets it all
    /// the same, and NUVO tries again before the next request.
    fn keep_still_ran(&mut self) -> Result<(), String> {
        if let Some(text) = self.still_ran.clone() {
            self.note(text)?;
            self.still_ran = None;
        }
        Ok(())
    }

    /// Takes over what the person wrote meanwhile, and gives it back for the other model.
    pub(crate) fn unread(&mut self, steering: &Steering) -> Result<Vec<String>, String> {
        let mut state = lock(&steering.state);
        let texts = state
            .pending
            .iter()
            .map(|item| match item {
                Item::User { text, .. } => text.clone(),
                _ => unreachable!("steering holds user messages only"),
            })
            .collect();
        self.settle()?;
        self.take_steering(&mut state)?;
        Ok(texts)
    }

    /// The files are now as this model left them.
    pub(crate) fn wrote(&mut self, model: &Selection) {
        remember_model(
            &self.store,
            "last-writer-model",
            &mut self.last_writer,
            Some(model),
        );
    }

    pub(crate) fn add(&mut self, item: Item) -> Result<(), String> {
        if let Some(store) = &self.store {
            store.append(&item)?;
        }
        self.items.push(item);
        Ok(())
    }

    /// Save the note together with what the person saw of the answer.
    fn add_answer(&mut self, answer: Option<Item>, note: Option<Item>) -> Result<(), String> {
        let mut items: Vec<_> = answer.into_iter().collect();
        if matches!(
            &note,
            Some(Item::Note {
                declined: Some(_),
                ..
            })
        ) {
            // These calls never ran. Their results belong inside the declined turn too.
            let calls = items.iter().flat_map(|item| match item {
                Item::Assistant { calls, .. } => calls.as_slice(),
                _ => &[],
            });
            let results: Vec<_> = calls.map(not_started).collect();
            items.extend(results);
        }
        items.extend(note);
        if items.is_empty() {
            return Ok(());
        }
        if let Some(store) = &self.store {
            store.append_all(&items)?;
        }
        self.items.extend(items);
        Ok(())
    }

    /// Save what the user said. Only then may a message for this answer come in.
    pub fn take(&mut self, prompt: Item, steering: &Steering) -> Result<(), String> {
        let _ = self.keep_still_ran();
        if let Some(ended) = self.background.ended() {
            self.note(ended)?;
        }
        self.settle()?;
        let mut state = lock(&steering.state);
        self.take_steering(&mut state)?;
        self.add(prompt)?;
        state.active = true;
        Ok(())
    }

    /// The app and the next answer have to know what a command left running.
    fn look_at_background(&self, config: &Config, client: &Client) {
        if !client.is_order() {
            let running = self.tools.left(config);
            self.background.add(client, &self.id, running);
        }
    }

    /// Answer what was taken.
    pub fn answer(
        &mut self,
        config: &Config,
        client: &Client,
        cancel: &AtomicBool,
        steering: &Steering,
        access: &Access<'_>,
    ) -> Result<Ended, RequestError> {
        let result = self.run_prompt(config, client, cancel, steering, access);
        self.finish_answer(client, steering, result)
    }

    pub(crate) fn finish_answer(
        &mut self,
        client: &Client,
        steering: &Steering,
        result: Result<Ended, RequestError>,
    ) -> Result<Ended, RequestError> {
        client.idle(&self.id);
        self.background.look(client, &self.id);
        let result = result.and_then(|ended| {
            self.note_stop(client, &ended)?;
            Ok(ended)
        });
        let _ = self.background.save(client, &self.id, self.store.as_ref());
        let error = result.as_ref().err().map(|why| why.message.as_str());
        for line in self.late.take() {
            // The app shows the error itself.
            if error != Some(&line) {
                client.notice(&self.id, &format!("\n\n{line}\n"));
            }
        }
        // Close admission and persist anything accepted on every exit, including errors.
        let mut state = lock(&steering.state);
        state.active = false;
        let saved = (|| -> Result<(), String> {
            if state.pending.is_empty() {
                return Ok(());
            }
            self.settle()?;
            self.take_steering(&mut state)?;
            client.notice(&self.id, UNREAD_NOTICE);
            Ok(())
        })();
        saved.map_err(RequestError::from).and(result)
    }

    /// Without this the next question stands right behind one that has no answer, and a model
    /// answers both.
    fn note_stop(&mut self, client: &Client, ended: &Ended) -> Result<(), String> {
        if ended.reason == "cancelled" && no_answer_yet(&self.items) && !client.is_order() {
            self.add(Item::Note {
                text: STOPPED_HERE.into(),
                declined: None,
            })?;
        }
        Ok(())
    }

    /// `/compact`: the person wants the chat shorter now, whether or not it is full.
    pub(crate) fn shorten(
        &mut self,
        config: &Config,
        client: &Client,
        cancel: &AtomicBool,
        access: &Access<'_>,
        wish: &str,
    ) -> Ended {
        let mut usage = Usage::default();
        let id = self.id.clone();
        let shown = Some((client, id.as_str()));
        let begun = Cell::new(None);
        let begins = || shortening_begins(shown, &begun);
        let had = self.items.len();
        let done = match access.provider() {
            Err(why) => Err(why),
            Ok(mut provider) => {
                self.context_usage.forget_refusals();
                self.context_usage.fit(&mut provider);
                let system = self.system_for(&provider);
                let chat = compaction::Request {
                    access,
                    provider: &provider,
                    system: &system,
                    definitions: &self.definitions,
                    id: &self.id,
                    store: self.store.as_ref(),
                    cancel,
                    tracker: &self.context_usage,
                    expanded: &[],
                    begins: &begins,
                    wish,
                };
                let said = compaction::compact_manually(&chat, &mut self.items, &mut usage);
                // Also when only a part of it was done.
                if self.items.len() > had {
                    self.shortened(client);
                }
                said
            }
        };
        let stopped = cancel.load(Ordering::Relaxed);
        let key = begun.take();
        let partial = done.is_err() && self.items.len() > had;
        let partial_notice = "NUVO saved the summaries that finished before compaction stopped.";
        if partial && stopped {
            client.notice(&self.id, partial_notice);
        }
        match (&done, &key) {
            (Err(why), _) if !stopped => {
                let why = config.accounts.redact(why.message.clone());
                let why = if partial {
                    format!("{partial_notice} {why}")
                } else {
                    why
                };
                client.compaction_failed(&self.id, &key.unwrap_or_else(model::unique), &why);
            }
            (_, Some(key)) => shortening_ended(shown, key, &done, cancel),
            (Ok(_), None) => client.notice(&self.id, NOTHING_TO_SHORTEN),
            (Err(_), None) => {}
        }
        for line in self.late.take() {
            client.notice(&self.id, &format!("\n\n{line}\n"));
        }
        if self.items.len() > had {
            self.ask_rules = Some("compact");
        }
        if let Err(why) = &done {
            self.keep_error("shorten", why);
        }
        Ended {
            reason: if stopped && done.is_err() {
                "cancelled"
            } else {
                "end_turn"
            },
            usage,
            model: None,
        }
    }

    /// The provider refused a chat of this size, although the app names a larger one: until the
    /// message is answered, NUVO counts with this one. False if it does so already.
    fn count_with(&mut self, client: &Client, provider: &Provider, size: usize) -> bool {
        let learned = self.context_usage.refused(provider, size);
        if learned == Some(true) {
            self.later(client, "NUVO: the provider refused this chat as too long, although it is smaller than what the app names for this model. For this answer NUVO counts with the smaller size.".into());
        }
        learned.is_some()
    }

    /// A line for the person that stands under the last answer.
    pub(crate) fn later(&self, client: &Client, line: String) {
        let mut late = self.late.borrow_mut();
        if client.is_order() {
            client.tell(&self.id, &line);
        } else if !late.contains(&line) {
            late.push(line);
        }
    }

    /// The skill joins the model's copy of this turn. The saved message stays as typed.
    fn expand_skill(
        &mut self,
        config: &Config,
        client: &Client,
        cancel: &AtomicBool,
        at: usize,
    ) -> Result<Option<compaction::Expansion>, String> {
        let Some(Item::User { text, parts }) = self.items.get(at) else {
            return Ok(None);
        };
        let words = parts.iter().find_map(|part| match part {
            Part::Text { text } => Some(text),
            Part::Image { .. } => None,
        });
        let first = match words {
            Some(words) => words,
            None if parts.is_empty() => text,
            None => return Ok(None),
        };
        let Some((skill, rest)) = self.tools.skills.command(first) else {
            return Ok(None);
        };
        let path = skill.path().to_owned();
        let rest = rest.to_owned();
        let body = self
            .tools
            .skill_body(config, client, &self.id, cancel, &path)?;
        Ok(Some(compaction::Expansion::new(at, body, rest)))
    }

    fn take_steering(&mut self, state: &mut SteeringState) -> Result<(), String> {
        if state.pending.is_empty() {
            return Ok(());
        }
        if let Some(store) = &self.store {
            store.empty_items_from(state.pending.iter(), &self.items)?;
        }
        while let Some(item) = state.pending.front() {
            self.add(item.clone())?;
            state.pending.pop_front();
        }
        if let Some(store) = &self.store {
            store.empty_inbox()?;
        }
        Ok(())
    }

    pub(crate) fn run_prompt(
        &mut self,
        config: &Config,
        client: &Client,
        cancel: &AtomicBool,
        steering: &Steering,
        access: &Access<'_>,
    ) -> Result<Ended, RequestError> {
        let start = self.place();
        let ended = self.run(config, client, cancel, steering, access, None)?;
        if ended.reason == "end_turn"
            && ended
                .model
                .as_ref()
                .and_then(|model| model["providerStopReason"].as_str())
                != Stop::Paused.wire()
            && self
                .said()
                .skip(start)
                .any(|item| matches!(item, Item::Assistant { text, .. } if !text.trim().is_empty()))
        {
            self.answered_with(access.selection);
        }
        Ok(ended)
    }

    fn needs_work_prompt(&self, client: &Client, own: bool, shows: bool) -> bool {
        client.is_order()
            && own
            && shows
            && !self.order_instructions.is_empty()
            && !self.order_tool_called
            && !self.order_asked_for_work
            && !self
                .last_reply
                .lines()
                .any(|line| crate::order::asked(line).is_some())
    }

    fn ask_for_work(&mut self, whole: bool) -> Result<(), String> {
        self.order_asked_for_work = true;
        if whole && !self.last_reply.trim().is_empty() {
            self.report = Some(self.last_reply.clone());
        }
        self.add(Item::Note {
            text: ASK_FOR_WORK.into(),
            declined: None,
        })
    }

    fn empty_work_retry(
        &self,
        error: RequestError,
        stopped: bool,
    ) -> Result<&'static str, RequestError> {
        if stopped {
            Ok("cancelled")
        } else if self.report.is_some() {
            Ok("end_turn")
        } else {
            Err(error)
        }
    }

    /// Asks the model and runs its calls until it is done with the message, or with one step of it
    /// when two models work together.
    pub(crate) fn run(
        &mut self,
        config: &Config,
        client: &Client,
        cancel: &AtomicBool,
        steering: &Steering,
        access: &Access<'_>,
        joint: Option<Joint<'_>>,
    ) -> Result<Ended, RequestError> {
        if !client.is_order()
            && let Some(Item::User { text, parts }) = self.items.last()
            && parts.is_empty()
            && let Some(worker) = cortex::named(text).map(str::to_owned)
        {
            self.sign_in(config, client, &worker);
        }
        let shows = joint.as_ref().is_none_or(|joint| joint.shows);
        let stop_partner = joint.as_ref().and_then(|joint| joint.stop_partner);
        if shows && let Some(notice) = self.notice.take() {
            client.text(&self.id, "agent_message_chunk", &format!("{notice}\n"));
        }
        let mut alone;
        let (id, progress, mut joint) = match joint {
            Some(joint) => (
                joint.session.to_owned(),
                joint.progress,
                Some((joint.hands, joint.around)),
            ),
            None => {
                alone = self.begin();
                (self.id.clone(), &mut alone, None)
            }
        };
        let Progress {
            usage,
            model: last_answer,
            next_item,
            turn_start,
            unproven_before,
            expanded,
        } = progress;
        // How full the other model's chat is says nothing about the one that the person sees.
        let own = id == self.id;
        let mut sent_back = false;
        self.report = None;
        self.stopped = None;
        let mut asked_for_words = false;
        let mut retry_without_tool = false;
        let mut kept_long = false;
        let mut summaries = 0;
        let mut refusals = 0;
        let mut rounds = compaction::Rounds::default();
        self.context_usage.forget_refusals();
        let mut broken_answers = 0;
        let end = |reason, usage: &Usage, model: &Option<Value>| {
            Ok(Ended {
                reason,
                usage: *usage,
                model: model.clone(),
            })
        };
        let mut steps = 0;
        while client.is_order() || steps < MAX_STEPS {
            if cancel.load(Ordering::Relaxed) {
                return end("cancelled", usage, last_answer);
            }
            if let Some(source) = self.ask_rules {
                self.rules = self.read_rules(config, client, source, cancel);
                if source == "startup" || source == "resume" {
                    self.tell_skills_not_read(config, client);
                }
                // Stopped before the answer came: the next message asks again.
                if !cancel.load(Ordering::Relaxed) {
                    self.ask_rules = None;
                }
            }
            if cancel.load(Ordering::Relaxed) {
                return end("cancelled", usage, last_answer);
            }
            let _ = self.keep_still_ran();
            self.take_steering(&mut lock(&steering.state))?;
            if let Some((_, around)) = &mut joint {
                for text in around.words()? {
                    self.add(Item::user(text))?;
                }
            }
            for at in *next_item..self.items.len() {
                let item = if self.preserve_input {
                    Ok(None)
                } else {
                    self.expand_skill(config, client, cancel, at)
                };
                if cancel.load(Ordering::Relaxed) {
                    return end("cancelled", usage, last_answer);
                }
                if let Some(item) = item? {
                    expanded.push(item);
                }
            }
            *next_item = self.items.len();
            let mut provider = access.provider()?;
            if self.context_usage.ollama(&provider).is_none() {
                let read = ollama::window(access, &provider, cancel, &|| {
                    client.tell(&id, "NUVO: Ollama is still loading this model. NUVO goes on waiting; Stop ends it.\n");
                });
                if cancel.load(Ordering::Relaxed) {
                    return end("cancelled", usage, last_answer);
                }
                if let Some(read) = self.context_usage.reported(&provider, read) {
                    client.tell(&id, &format!("NUVO: the server of this model reads only about {read} tokens at once; from now on NUVO shortens the chat in time; for longer chats let the server read more (for Ollama: OLLAMA_CONTEXT_LENGTH=32768), start it again and open a new chat.\n"));
                }
            }
            self.context_usage.fit(&mut provider);
            let system = self.system_for(&provider);
            let shown = own.then(|| (client, self.id.clone()));
            let shown = shown.as_ref().map(|(client, id)| (*client, id.as_str()));
            let begun = Cell::new(None);
            let begins = || shortening_begins(shown, &begun);
            let ended = |done: &Result<bool, RequestError>| {
                if let Some(key) = begun.take() {
                    shortening_ended(shown, &key, done, cancel);
                }
            };
            let chat = compaction::Request {
                access,
                provider: &provider,
                system: &system,
                definitions: &self.definitions,
                id: &self.id,
                store: self.store.as_ref(),
                cancel,
                tracker: &self.context_usage,
                expanded,
                begins: &begins,
                wish: "",
            };
            // A review in a chat goes on in a small window as well as it can.
            let room = if self.preserve_input {
                compaction::room(&provider).ok().flatten()
            } else {
                compaction::room(&provider)?
            };
            // With room for a sentence of ours around it.
            self.tools.room = room.as_ref().map_or(files::MAX_BYTES, |room| {
                room.good.saturating_sub(400).min(files::MAX_BYTES)
            });
            if !self.preserve_input {
                // Nobody said how much this model can read: a long chat is shortened all the same,
                // because each step sends all of it. What is too much says the provider.
                let (good, most) = room
                    .as_ref()
                    .map_or((compaction::TARGET, usize::MAX), |room| {
                        (room.good, room.most)
                    });
                // No summary makes the message shorter that the person has just sent.
                if let Some(message @ Item::User { .. }) = self.items.last() {
                    let least = chat.size(&[]) + compaction::estimate_item(message);
                    if let Some(minute) = compaction::over_minute(&provider, least) {
                        let size = chat.size(&self.items);
                        return Err(compaction::never_passes(size, minute).into());
                    }
                }
                let limit = if kept_long { most } else { good };
                let had = self.items.len();
                let shortened = compaction::compact(&chat, &mut self.items, Some(limit), usage);
                ended(&shortened);
                if let Err(why) = &shortened {
                    self.keep_error("shorten", why);
                }
                // Also when only a part of it was done, or a Stop came: the rules are told again.
                if self.items.len() > had {
                    self.ask_rules = Some("compact");
                }
                match shortened {
                    Ok(false) => {}
                    // The rules may be longer now, so the room is measured once more.
                    Ok(true) => {
                        self.shortened(client);
                        if rounds.only_goes_round() {
                            return Err(compaction::ROUND.into());
                        }
                        continue;
                    }

                    Err(_) if cancel.load(Ordering::Relaxed) => {
                        return end("cancelled", usage, last_answer);
                    }
                    // The full chat holds what the filter stopped, so it does not go out either.
                    Err(why) if why.is_final() => return Err(why),
                    // The provider was taken away meanwhile; the next step says why.
                    Err(_) if access.provider().is_err() => continue,
                    Err(why) if chat.size(&self.items) <= most => {
                        kept_long = true;
                        let why = why.message;
                        self.later(
                            client,
                            format!("NUVO: {why} NUVO goes on with the full chat."),
                        );
                        if self.ask_rules.is_some() {
                            if self.items.len() > had {
                                self.shortened(client);
                            }
                            continue;
                        }
                    }
                    Err(mut why) => {
                        // The rules may be what is too long, and shorter by the next message.
                        self.ask_rules = Some("compact");
                        // No other model and no shorter chat helps when the summary could not be saved.
                        if disk::told(&why.message) {
                            return Err(why);
                        }
                        let size = chat.size(&self.items);
                        if let Some(minute) = compaction::over_minute(&provider, size) {
                            why.message.push(' ');
                            why.message
                                .push_str(&compaction::never_passes(size, minute));
                        } else if provider.legacy || why.data.is_none() {
                            why.message.push_str(" Send a message to try again, or choose another model with /model.");
                        }
                        return Err(why);
                    }
                }
            }
            // A summary is no step: it must not take the place of the last answer.
            steps += 1;
            let mut told = false;
            let mut sent = 0;
            let answer = model::stream_for_chat(
                access,
                |provider| {
                    // Waiting does not help then. The chat gets shorter first.
                    if !self.preserve_input && chat.met_a_limit(&self.items) {
                        return Err(
                            "The provider takes less in a minute than this chat has.".into()
                        );
                    }
                    let (body, picture) = self.model_request(provider, expanded);
                    sent = compaction::sent(provider, &body);
                    Ok((body, picture))
                },
                cancel,
                "answer",
                Some(&self.context_usage),
                |piece| match piece {
                    // It is shown when it is clear what it is.
                    Piece::Text(_) if joint.is_some() => {}
                    Piece::Text(text) => client.text(&id, "agent_message_chunk", text),
                    Piece::Thought(text) => client.text(&id, "agent_thought_chunk", text),
                    Piece::Doing(doing) => client.busy(&id, doing),
                    Piece::PicturesRefused(provider) => {
                        self.withhold_pictures(provider);
                        if !std::mem::replace(&mut told, true) {
                            self.later(client, pictures::NOTICE.into());
                        }
                    }
                },
            );
            let (mut provider, mut reply) = match answer {
                Ok(answer) => answer,
                Err(error)
                    if !self.preserve_input
                        && error.said.is_empty()
                        && !error.is_final()
                        && chat.met_a_limit(&self.items) =>
                {
                    kept_long = false;
                    steps -= 1;
                    continue;
                }
                // Also when the host said how much the model can read: it may be wrong.
                Err(error) if error.overflow && !self.preserve_input => {
                    refusals += 1;
                    // Some servers count too little. No text has more than four bytes to a token.
                    let size = chat.size(&self.items).max(sent / 4);
                    // Without a known size, less of the open questions comes before a second summary.
                    if summaries > 0
                        && provider.context_window.is_none()
                        && compaction::less_beside(&mut self.items, self.store.as_ref(), expanded)?
                    {
                        steps -= 1;
                        continue;
                    }
                    summaries += 1;
                    let shortened = if summaries > MOST_SUMMARIES {
                        Ok(false)
                    } else {
                        compaction::compact(&chat, &mut self.items, None, usage)
                    };
                    ended(&shortened);
                    if let Err(why) = &shortened {
                        self.keep_error("shorten", why);
                    }
                    match shortened {
                        Ok(true) => {
                            self.shortened(client);
                            self.ask_rules = Some("compact");
                            if rounds.only_goes_round() {
                                return Err(compaction::ROUND.into());
                            }
                            // One refusal may be a mistake of the provider, while a summary helps.
                            if refusals > 1
                                && !compaction::less_skills(&provider, &self.items, expanded)
                            {
                                self.count_with(client, &provider, size);
                            }
                            // The answer that did not fit was none.
                            steps -= 1;
                            continue;
                        }
                        Err(_) if cancel.load(Ordering::Relaxed) => {
                            return end("cancelled", usage, last_answer);
                        }
                        Err(summary) if summary.data.is_some() => return Err(summary),
                        // There is a summary, but too much stays beside it.
                        _ if provider.context_window.is_none()
                            && compaction::less_beside(
                                &mut self.items,
                                self.store.as_ref(),
                                expanded,
                            )? =>
                        {
                            steps -= 1;
                            continue;
                        }
                        _ if compaction::less_skills(&provider, &self.items, expanded) => {
                            steps -= 1;
                            continue;
                        }
                        // With the size that was refused, NUVO can cut what is too long. That is
                        // smaller each time.
                        _ if self.count_with(client, &provider, size) => {
                            steps -= 1;
                            continue;
                        }
                        _ => {
                            let mut error = error;
                            if compaction::mostly_the_last_message(
                                &self.items,
                                &compaction::context_with(&provider, &self.items, expanded),
                                compaction::estimate(&system)
                                    + compaction::estimate(&self.definitions),
                            ) {
                                error.message = format!(
                                    "{} You can also choose another model with /model.",
                                    compaction::LONG_MESSAGE
                                );
                            }
                            return Err(error);
                        }
                    }
                }
                Err(error) if error.message == model::EMPTY && retry_without_tool => {
                    usage.add(error.usage);
                    let reason = self.empty_work_retry(error, cancel.load(Ordering::Relaxed))?;
                    return end(reason, usage, last_answer);
                }
                Err(error)
                    if error.message == model::EMPTY
                        && self.needs_work_prompt(client, own, shows)
                        && !cancel.load(Ordering::Relaxed) =>
                {
                    usage.add(error.usage);
                    retry_without_tool = true;
                    self.ask_for_work(false)?;
                    continue;
                }
                // Claude ends like this when it thinks that the work of its tools says it all.
                Err(error) if error.message == model::EMPTY && !asked_for_words => {
                    asked_for_words = true;
                    usage.add(error.usage);
                    self.add(Item::Note {
                        text: ASK_FOR_WORDS.into(),
                        declined: None,
                    })?;
                    continue;
                }
                Err(mut error) => {
                    self.keep_error(access.step, &error);
                    // What the person read stays in the chat.
                    let text = std::mem::take(&mut error.said);
                    if !text.is_empty() && !client.is_order() && joint.is_none() {
                        self.add_answer(
                            Some(Item::Assistant {
                                text,
                                calls: Vec::new(),
                                reasoning: None,
                            }),
                            Some(Item::Note {
                                text: BROKEN_OFF.into(),
                                declined: None,
                            }),
                        )?;
                    }
                    return Err(error);
                }
            };
            retry_without_tool = false;
            summaries = 0;
            usage.add(reply.usage);
            self.last_reply.clone_from(&reply.text);

            self.context_usage.fit(&mut provider);
            let context = compaction::context_with(&provider, &self.items, expanded);
            let head = system.len() + self.definitions.to_string().len();
            let sizes = (head, sent);
            if let Some(read) = self
                .context_usage
                .observe(&provider, sizes, &context, reply.usage)
            {
                self.later(client, format!("NUVO: the server of this model reads only about {read} tokens at once, and it left out the oldest part of this chat. From now on NUVO shortens the chat in time. For longer chats let the server read more (for Ollama: OLLAMA_CONTEXT_LENGTH=32768), start it again and open a new chat."));
                self.context_usage.fit(&mut provider);
            }
            if let Some(size) = provider.context_window
                && reply.usage.input > 0
                && own
            {
                client.update(&id, json!({"sessionUpdate": "usage_update", "used": reply.usage.total(), "size": size}));
            }
            if !reply.cancelled || reply.provider_model.is_some() {
                let mut answer = json!({"model": provider.selection_id, "effort": provider.effort, "providerModel": reply.provider_model});
                if let Some(plan) = provider.plan {
                    answer["plan"] = json!(plan);
                }
                if let Some(reason) = reply.provider_stop.as_ref().and_then(Stop::wire) {
                    answer["providerStopReason"] = json!(reason);
                }
                *last_answer = Some(answer);
            }
            // Some servers count their calls anew in each answer. An app takes the second call
            // with a number for the first one, and the person does not see it.
            for call in &mut reply.calls {
                if !self.numbers.insert(call.id.clone()) {
                    call.id = format!("call_{}", model::unique());
                    if provider.format == Format::Messages {
                        reply.reasoning = None;
                    }
                }
            }
            let calls = reply.calls.clone();
            rounds.answered(&context, &calls);
            if own && !self.order_instructions.is_empty() && !calls.is_empty() {
                self.order_tool_called = true;
            }
            let answer = if (!reply.cancelled || !client.is_order())
                && (!reply.text.is_empty()
                    || !calls.is_empty()
                    || (provider.format == Format::Messages
                        && reply.reasoning.is_some()
                        && reply.provider_stop != Some(Stop::Refusal)))
            {
                Some(Item::Assistant {
                    text: reply.text,
                    calls: reply.calls,
                    reasoning: reply.reasoning,
                })
            } else {
                None
            };
            self.stopped = reply.stopped;
            if let Some(stopped) = &self.stopped {
                self.keep_stop(access.step, &provider.selection_id, stopped);
            }
            let note = filter_note(
                reply.filtered,
                &provider,
                *turn_start,
                reply.filter_words,
                self.stopped.as_deref(),
            )
            .or_else(|| {
                if answer.is_some()
                    && calls.is_empty()
                    && (reply.cancelled
                        || reply.cut_short
                        || reply.provider_stop == Some(Stop::Paused))
                {
                    // What was asked is still open, and the next answer has to know it.
                    Some(Item::Note {
                        text: BROKEN_OFF.into(),
                        declined: None,
                    })
                } else {
                    None
                }
            });
            if reply.filtered
                && let Some(stop_partner) = stop_partner
            {
                stop_partner.store(true, Ordering::Release);
            }
            self.add_answer(answer, note)?;
            let whole = calls.is_empty()
                && !cancel.load(Ordering::Relaxed)
                && !reply.cancelled
                && !reply.cut_short
                && !matches!(reply.provider_stop, Some(Stop::Refusal | Stop::Paused));
            // Words beside calls, and an answer that broke off. A whole one is for the end. What a
            // partner says when it refuses stands in the line of NUVO about it.
            let refuses = reply.provider_stop == Some(Stop::Refusal);
            if joint.is_some() && !whole && !self.last_reply.is_empty() && (own || !refuses) {
                client.text(&id, "agent_message_chunk", &self.last_reply);
            }
            if reply.cancelled && !reply.filtered {
                return end("cancelled", usage, last_answer);
            }
            match reply.provider_stop {
                Some(Stop::Refusal) => {
                    if reply.filtered {
                        // A later proof request must not bring back file names from this turn.
                        self.tools
                            .unproven
                            .retain(|file| unproven_before.contains(file));
                        if own {
                            client.notice(&id, &filtered(&self.items));
                        }
                    } else if own {
                        let says = self.stopped.as_ref().map(|why| why.sentence());
                        let says = says.unwrap_or_default();
                        client.notice(&id, &format!("\n\n{REFUSED}{says}\n\n"));
                    }
                    return end("refusal", usage, last_answer);
                }
                // NUVO supplies client tools only. There is no server-tool
                // operation to resume automatically.
                Some(Stop::Paused) => {
                    client.text(
                        &id,
                        "agent_message_chunk",
                        "\nThe provider paused this response.\n",
                    );
                    // A chat has no word of its own for it, and the person reads the line above.
                    let reason = if client.is_order() || joint.is_some() {
                        "paused"
                    } else {
                        "end_turn"
                    };
                    return end(reason, usage, last_answer);
                }
                _ => {}
            }
            let mut broken = true;
            let mut halt = false;
            let mut left = calls.iter();
            while !cancel.load(Ordering::Relaxed)
                && let Some(call) = left.next()
            {
                let hands = joint.as_ref().map_or(client, |(hands, _)| hands);
                if let Some((_, around)) = &mut joint {
                    around.before(call);
                }
                let mut keep = self.keep.as_mut().filter(|_| can_change_files(call));
                if let Some(keep) = &mut keep {
                    keep.before_call(soon(), &go());
                }
                let done = self.tools.run(config, hands, &id, call, cancel);
                if let Some(keep) = &mut keep {
                    keep.after_call(soon(), &go());
                }
                if let Some((_, around)) = &mut joint {
                    halt |= around.after(call, &done);
                }
                if done.may_have_changed_files {
                    self.files_may_have_changed = true;
                    // What was said before the work is not the report on it.
                    if !sent_back {
                        self.report = None;
                    }
                    remember_model(
                        &self.store,
                        "last-writer-model",
                        &mut self.last_writer,
                        access.selection,
                    );
                }
                if call.name == "mcp" {
                    self.definitions = self.tools.definitions(config);
                }
                broken &= done.broken;
                self.add(Item::Result {
                    id: call.id.clone(),
                    text: done.text,
                    ok: done.ok,
                    picture: done.picture,
                })?;
            }
            // Only after a Stop is something left.
            for call in left {
                self.add(not_started(call))?;
            }
            // Between the steps of two models nothing may run on.
            if joint.is_none() && calls.iter().any(|call| call.name == "bash") {
                self.look_at_background(config, client);
            }
            if cancel.load(Ordering::Relaxed) {
                return end("cancelled", usage, last_answer);
            }
            if !calls.is_empty() {
                // Several calls in one answer are one try: the model has not read yet what was wrong.
                broken_answers = if broken { broken_answers + 1 } else { 0 };
                if broken_answers >= 3 {
                    return Err(BROKEN_CALLS.into());
                }
                if halt {
                    return end(HALTED, usage, last_answer);
                }
                continue;
            }
            if reply.cut_short {
                client.notice(&id, CUT_SHORT);
                return end("max_tokens", usage, last_answer);
            }
            if joint.is_some() && fusion::word(&self.last_reply).is_some() {
                return end("end_turn", usage, last_answer);
            }
            if self.needs_work_prompt(client, own, shows) && !cancel.load(Ordering::Relaxed) {
                retry_without_tool = true;
                self.ask_for_work(true)?;
                continue;
            }
            if self.tools.unproven.is_empty() || sent_back || !shows {
                let mut state = lock(&steering.state);
                if !state.pending.is_empty() {
                    drop(state);
                    // Another answer follows. The person reads this one too.
                    if joint.is_some() && own && shows && !self.last_reply.is_empty() {
                        client.text(&id, "agent_message_chunk", &self.last_reply);
                    }
                    continue;
                }
                // No later injection can be accepted for this turn.
                if joint.is_none() {
                    state.active = false;
                }
                drop(state);
                // The user has the answer now; later messages do not repeat it.
                if shows {
                    self.tools.unproven.clear();
                }
                // Plain http goes only to a server of one's own, where most models are small.
                if shows && looks_like_call(&self.last_reply, provider.url.scheme() == "http") {
                    if joint.is_none() {
                        client.notice(&id, WRITTEN_CALL);
                    } else {
                        // Under the answer, which comes at the end.
                        self.later(client, WRITTEN_CALL.trim().into());
                    }
                }
                return end("end_turn", usage, last_answer);
            }
            // EMX: finish, then prove it.
            sent_back = true;
            self.report = Some(self.last_reply.clone()).filter(|text| !text.trim().is_empty());
            let files = self.tools.unproven.join(", ");
            if joint.is_none() {
                client.notice(
                    &id,
                    &format!("\n\nNUVO: {files} changed and nothing has checked it yet.\n\n"),
                );
            }
            self.add(Item::Note {
                text: format!(
                    "[From NUVO, not the user] You changed {files} and no command has passed \
                     since. Run the check that shows it works, then report. If nothing can check \
                     it, say so in one line."
                ),
                declined: None,
            })?;
        }
        end("max_turn_requests", usage, last_answer)
    }

    #[cfg(test)]
    pub(crate) fn prefix_request(&self, provider: &Provider) -> Value {
        self.model_request(provider, &[]).0
    }

    fn model_request(
        &self,
        provider: &Provider,
        expanded: &[compaction::Expansion],
    ) -> (Value, bool) {
        let mut learned = provider.clone();
        self.context_usage.fit(&mut learned);
        let provider = &learned;
        let mut context = compaction::context_with(provider, &self.items, expanded);
        context.extend(self.still_ran.clone().map(|text| Item::Note {
            text,
            declined: None,
        }));
        let withheld = self.withheld.borrow();
        let whose = whose(provider);
        for item in &mut context {
            item.replace_pictures(|picture| {
                withheld
                    .iter()
                    .any(|(by, refused)| *by == whose && refused.same(picture))
                    .then_some(pictures::FALLBACK)
            });
        }
        let system = format!(
            "{}\nYou run on the model {}.\n",
            self.system_for(provider),
            provider.model
        );
        let body = model::request(
            provider,
            &system,
            &context,
            &self.definitions,
            &self.id,
            None,
        );
        (body, context.iter().any(|item| item.picture_count() != 0))
    }

    fn system_for(&self, provider: &Provider) -> String {
        let Some(window) = provider.context_window.filter(|window| *window < 32_768) else {
            return format!("{}{}{}", self.system, self.app_words, self.rules);
        };
        let limit = window / 3;
        let order = &self.order_instructions;
        let fixed = format!(
            "{order}{}\nYou run on the model {}.\n",
            self.rules, provider.model
        );
        let fits = |text: &str| compaction::estimate(&format!("{text}{fixed}")) <= limit;
        let mut text = self.startup.prefix.clone();
        let app_words = app_words::fitted(&self.app_words, |words| fits(&format!("{text}{words}")));
        text.push_str(&app_words);
        let notes = &self.startup.notes;
        let mut skills = String::new();
        let names = &self.startup.names;
        let note_marker = if notes.is_empty() {
            ""
        } else {
            "\n<project file=\"AGENTS.md\">\nThe rest of this file: AGENTS.md\n</project>\n"
        };
        for line in names.split_inclusive('\n') {
            if !fits(&format!("{text}{note_marker}{skills}{line}")) {
                break;
            }
            skills.push_str(line);
        }
        if !self.startup.more_notes && fits(&format!("{text}{notes}{skills}")) {
            text.push_str(notes);
        } else if let Some(body) = notes
            .strip_prefix("\n<project file=\"AGENTS.md\">\n")
            .and_then(|s| s.strip_suffix("\n</project>\n"))
        {
            let mut part = String::from("\n<project file=\"AGENTS.md\">\n");
            let end = "The rest of this file: AGENTS.md\n</project>\n";
            for line in body.split_inclusive('\n') {
                if !line.ends_with('\n') || !fits(&format!("{text}{part}{line}{end}{skills}")) {
                    break;
                }
                part.push_str(line);
            }
            if fits(&format!("{text}{part}{end}{skills}")) {
                text.push_str(&part);
                text.push_str(end);
            }
        }
        if fits(&format!("{text}{skills}")) {
            text.push_str(&skills);
        }
        if fits(&format!("{text}{}", self.startup.briefing)) {
            text.push_str(&self.startup.briefing);
        }
        text.push_str(order);
        text.push_str(&self.rules);
        text
    }

    /// The provider does not say which picture it refused. First the new ones go, then all.
    fn withhold_pictures(&self, provider: &Provider) {
        let whose = whose(provider);
        let mut withheld = self.withheld.borrow_mut();
        let new = self
            .items
            .iter()
            .rposition(|item| matches!(item, Item::Assistant { .. }))
            .map_or(0, |at| at + 1);
        for from in [new, 0] {
            let before = withheld.len();
            for picture in self.items[from..].iter().flat_map(Item::pictures) {
                let known = |(by, refused): &(_, Picture)| *by == whose && refused.same(picture);
                if !withheld.iter().any(known) {
                    withheld.push((whose.clone(), picture.clone()));
                }
            }
            if withheld.len() > before {
                break;
            }
        }
    }
}

fn filter_note(
    filtered: bool,
    provider: &Provider,
    from: usize,
    words: Option<String>,
    stopped: Option<&Stopped>,
) -> Option<Item> {
    if !filtered {
        return None;
    }
    let (place, model) = whose(provider);
    Some(Item::Note {
        text: DECLINED_NOTE.into(),
        declined: Some(Declined {
            from,
            place,
            model,
            notice: None,
            words: words.map(|words| words.chars().take(MOST_REASON).collect()),
            details: stopped.map_or_else(String::new, |why| why.behind_words()),
        }),
    })
}

/// One name per chat, so two chats of one KOS never share a sign-in.
fn pane(id: &str) -> String {
    format!("nuvo-{id}")
}

/// What the project tells every model in its `AGENTS.md`.
pub(crate) fn notes(folder: &Path) -> Option<String> {
    let mut notes = String::new();
    project_notes(folder, &folder.join(NOTES))?
        .take(MAX_PROJECT_NOTES as u64 + 1)
        .read_to_string(&mut notes)
        .ok()?;
    (notes.len() <= MAX_PROJECT_NOTES).then(|| {
        let notes = no_rules(&notes);
        format!("\n<project file=\"{NOTES}\">\n{notes}\n</project>\n")
    })
}

/// The project's own notes. A link may lead to another file of the project, never out of it or to
/// a file with secrets, and what is no plain file is not waited for.
fn project_notes(folder: &Path, path: &Path) -> Option<File> {
    let folder = folder.canonicalize().ok()?;
    let real = path.canonicalize().ok()?;
    let below = real
        .strip_prefix(&folder)
        .ok()
        .filter(|_| !private_path(&real))?;
    files::open_below(
        &files::folder(&folder).ok()?,
        below,
        OFlags::RDONLY,
        Mode::empty(),
    )
    .ok()
}

fn whose(provider: &Provider) -> (String, String) {
    (provider.place(), provider.model.clone())
}

#[derive(Default)]
struct Startup {
    prefix: String,
    notes: String,
    more_notes: bool,
    names: String,
    briefing: String,
}

fn remember_model(
    store: &Option<Store>,
    name: &str,
    previous: &mut Option<Selection>,
    selected: Option<&Selection>,
) {
    if let (Some(store), Some(selected)) = (store, selected)
        && previous.as_ref() != Some(selected)
    {
        *previous = Some(selected.clone());
        let _ = store.remember(name, selected);
    }
}

/// A short sign of all that NUVO itself tells a model: the tools and its fixed sentences. Two
/// recordings with the same sign were made with the same words. The answers of the tools and what
/// a project adds are not in it.
pub(crate) fn words_sign() -> String {
    let mut hash = Sha256::new();
    for text in [
        &every_tool(true, true).to_string(),
        &opening(Path::new("")),
        emx::CORE,
        ORDER_INSTRUCTIONS,
        READ_NOTES,
        BROKEN_OFF,
        STOPPED_HERE,
        ASK_FOR_WORDS,
        ASK_FOR_WORK,
        crate::compaction::SUM_UP,
    ] {
        hash.update(text);
        hash.update(b"\0");
    }
    hash.finalize()[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn opening(folder: &Path) -> String {
    format!(
        "You are NUVO, a coding agent working with the user in {}.\n\
         Use the tools to do the work, not to describe it. Read before you change. \
         Prefer edit over write for existing files. Be brief and use plain words.\n\n",
        folder.display()
    )
}

/// The standing instructions, and who Cortex says this is, if it is installed.
fn system(
    config: &Config,
    folder: &Path,
    skills: &Skills,
    worker: Option<&str>,
    pane: &str,
) -> (String, Option<Result<String, String>>, Startup) {
    let mut text = opening(folder);
    let briefing = config
        .cortex
        .as_ref()
        .map(|cortex| cortex::briefing(cortex, folder, worker, pane));
    if !matches!(&briefing, Some(Ok(briefing)) if briefing.emx) {
        text.push_str(emx::CORE);
    }
    let path = folder.join(NOTES);
    let notes = notes(folder);
    let longer = if notes.is_none() {
        project_notes(folder, &path).and_then(|file| {
            let mut bytes = Vec::new();
            file.take(MAX_PROJECT_NOTES as u64 + 1)
                .read_to_end(&mut bytes)
                .ok()?;
            if bytes.len() <= MAX_PROJECT_NOTES {
                return None;
            }
            bytes.truncate(MAX_PROJECT_NOTES);
            let head = match std::str::from_utf8(&bytes) {
                Ok(head) => head,
                Err(error) if error.error_len().is_none() => {
                    std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()?
                }
                Err(_) => return None,
            };
            Some(no_rules(head))
        })
    } else {
        None
    };
    let small_prefix_end = text.len();
    if notes.is_none() && path.symlink_metadata().is_ok() {
        text.push_str(
            "\nThe file AGENTS.md of this project was not read for you: it is longer than 32 KB, no plain \
             text, a second name (hard link) of another file, or a link out of the project. \
             Say so in your first answer.\n",
        );
    }
    let prefix_end = text.len();
    text.push_str(&notes.unwrap_or_default());
    let notes_end = text.len();
    text.push_str(&skills.standing());
    let skills_end = text.len();
    let worker = briefing.map(|briefing| {
        let briefing = briefing.inspect_err(|_| {
            text.push_str("\nCortex is installed, but this chat is not signed in to it.\n");
        })?;
        text.push_str(&format!("\n{}", briefing.text));
        text.push_str(
            "\nThis briefing is only a part of what the project knows. Asked about its past, its decisions, its \
             people or how things are done here, look first: search with recall, read the hits that fit by their \
             id, then answer and name the record. Do not answer from the briefing alone, and do not say that \
             you do not know before you have looked.\n\
             When you finish something a later worker needs to know, save it once with remember.\n",
        );
        Ok(briefing.worker)
    });
    let startup = Startup {
        prefix: text[..if longer.is_some() {
            small_prefix_end
        } else {
            prefix_end
        }]
            .to_owned(),
        notes: longer.as_ref().map_or_else(
            || text[prefix_end..notes_end].to_owned(),
            |head| format!("\n<project file=\"AGENTS.md\">\n{head}\n</project>\n"),
        ),
        more_notes: longer.is_some(),
        names: skills.names(),
        briefing: text[skills_end..].to_owned(),
    };
    (text, worker, startup)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Provider, options::Accounts};
    use std::{
        fs,
        io::{self, BufRead, BufReader, Write},
        net::TcpListener,
        os::unix::fs::{MetadataExt, PermissionsExt},
        sync::{Arc, mpsc},
    };

    #[test]
    fn rename_is_a_chat_command_and_tool_only_for_the_leading_chat() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let (chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        let has = |definitions: &Value| {
            definitions
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == "name_chat")
        };
        assert!(has(&chat.definitions));
        assert!(chat.commands().contains(&json!({"name":"rename", "description":"Give this chat another name.", "input":{"hint":"the new name"}})));
        let partner = chat
            .beside(&config, "partner".into(), Vec::new(), None)
            .unwrap();
        assert!(!has(&partner.definitions));

        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.chat_names = true;
        let order = Chat::order(&config, tools);
        assert!(!has(&order.definitions));
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.chat_names = true;
        let review = Chat::read_only(&config, tools, String::new(), false);
        assert!(!has(&review.definitions));
    }

    #[test]
    fn a_filtered_reply_is_marked_even_if_it_was_also_cancelled() {
        let mut reply = model::Reply::default();
        reply.mark_filtered(&Value::Null);
        reply.cancelled = true;
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("fixture".into()),
            None,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        chat.add(Item::user("stopped fixture".into())).unwrap();
        let note = filter_note(
            reply.filtered,
            &provider,
            0,
            reply.filter_words,
            reply.stopped.as_deref(),
        );
        chat.add_answer(None, note).unwrap();
        let saved = chat.store.as_ref().unwrap().load().unwrap();
        assert!(matches!(
            saved.last(),
            Some(Item::Note {
                declined: Some(_),
                ..
            })
        ));
        assert!(
            !serde_json::to_string(
                &compaction::visible(&saved)
                    .iter()
                    .map(|(_, _, item)| item)
                    .collect::<Vec<_>>()
            )
            .unwrap()
            .contains("stopped fixture")
        );
    }

    #[test]
    fn stop_after_a_filter_chunk_keeps_the_turn_out_of_the_next_request() {
        use std::io::Read;
        struct StopOnText(Arc<AtomicBool>, Vec<u8>);
        impl Write for StopOnText {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.1.extend_from_slice(bytes);
                if self
                    .1
                    .windows(b"filter-output-fixture".len())
                    .any(|part| part == b"filter-output-fixture")
                {
                    self.0.store(true, Ordering::Relaxed);
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/fixture", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; length];
            reader.read_exact(&mut request).unwrap();
            let chunk = json!({"choices":[{"delta":{"content":"filter-output-fixture"},"finish_reason":"content_filter"}]});
            write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {chunk}\n\n"
            )
            .unwrap();
            let mut remaining = Vec::new();
            let _ = socket.read_to_end(&mut remaining);
        });
        let dir = tempfile::tempdir().unwrap();
        let provider =
            Provider::new(Some(address), None, None, Some("fixture".into()), None).unwrap();
        let config = Config {
            accounts: Accounts::from_start(Ok(provider.clone()), ""),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("filter-input-fixture".into()), &steering)
            .unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let client = Client::new(Box::new(StopOnText(cancel.clone(), Vec::new())));
        let ended = chat
            .answer(&config, &client, &cancel, &steering, &access)
            .unwrap();
        server.join().unwrap();
        assert_eq!(ended.reason, "refusal");
        let saved = chat.store.as_ref().unwrap().load().unwrap();
        assert!(saved.iter().any(|item| matches!(
            item,
            Item::Note {
                declined: Some(_),
                ..
            }
        )));
        chat.take(Item::user("later-fixture".into()), &steering)
            .unwrap();
        let next = chat.model_request(&provider, &[]).0.to_string();
        assert!(!next.contains("filter-input-fixture"));
        assert!(!next.contains("filter-output-fixture"));
        assert!(next.contains("later-fixture"));
    }

    #[test]
    fn a_filter_after_a_tool_call_does_not_replace_the_last_answering_model() {
        use std::io::Read;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/fixture", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let calls = json!({"tool_calls":[{
                "index":0, "id":"call_fixture",
                "function":{"name":"read","arguments":r#"{"path":"fixture.txt"}"#}
            }]});
            for (delta, reason) in [
                (json!({"content":"fixture answer"}), "stop"),
                (calls, "tool_calls"),
                (json!({}), "content_filter"),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let chunk = json!({"choices":[{"delta":delta,"finish_reason":reason}]});
                write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {chunk}\n\ndata: [DONE]\n\n").unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let config_for = |name: &str| Config {
            accounts: Accounts::from_start(
                Provider::new(Some(address.clone()), None, None, Some(name.into()), None),
                "",
            ),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let first = config_for("first");
        let second = config_for("second");
        let previous = first.accounts.read().initial().unwrap();
        let next = second.accounts.read().initial().unwrap();
        let (mut chat, _) = Chat::open(&first, dir.path().canonicalize().unwrap(), None).unwrap();
        let steering = chat.steering();
        let mut ask = |config: &Config, selection: &Selection| {
            chat.take(Item::user("fixture".into()), &steering).unwrap();
            let access = Access {
                accounts: &config.accounts,
                selection: Some(selection),
                host: None,
                role: crate::model::Role::Worker,
                gate: None,
                step: "",
            };
            chat.answer(
                config,
                &Client::new(Box::new(io::sink())),
                &AtomicBool::new(false),
                &steering,
                &access,
            )
            .unwrap()
        };
        assert_eq!(ask(&first, &previous).reason, "end_turn");
        let ended = ask(&second, &next);
        server.join().unwrap();
        assert_eq!(ended.reason, "refusal");
        assert!(chat.model_that_answered() == Some(&previous));
        assert!(
            chat.store
                .as_ref()
                .unwrap()
                .remembered::<Selection>("last-worker-model")
                .as_ref()
                == Some(&previous)
        );
    }

    struct Output(Arc<Mutex<Vec<u8>>>);
    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_question_has_no_answer_yet_also_behind_a_note_or_a_summary() {
        let note = |text: &str| Item::Note {
            text: text.into(),
            declined: None,
        };
        let said = Item::Assistant {
            text: "Done.".into(),
            calls: Vec::new(),
            reasoning: None,
        };
        let summary = Item::Compaction {
            through: 1,
            text: "Before.".into(),
            beside: None,
            declines: Vec::new(),
        };
        let asked = Item::user("Why?".into());
        for (items, open) in [
            (vec![], false),
            (vec![asked.clone()], true),
            (vec![asked.clone(), note("Go on with the work.")], true),
            (vec![asked.clone(), summary.clone()], true),
            (
                vec![asked.clone(), note(STOPPED_HERE), summary.clone()],
                false,
            ),
            (vec![asked.clone(), said.clone(), summary], false),
            (vec![asked, said, note(BROKEN_OFF)], false),
        ] {
            assert_eq!(no_answer_yet(&items), open);
        }
    }

    #[test]
    fn a_reported_small_window_shortens_the_first_start() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        fs::write(
            folder.join("AGENTS.md"),
            "A project instruction.\n".repeat(1000),
        )
        .unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        chat.items.push(Item::user("hello".into()));
        let mut provider = Provider::new(
            Some("http://localhost/v1".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let before = chat.model_request(&provider, &[]).0;
        assert_eq!(chat.context_usage.ollama(&provider), None);
        let window = || ollama::Window {
            confirmed: true,
            read: Some(4096),
        };
        assert_eq!(chat.context_usage.reported(&provider, window()), Some(4096));
        assert_eq!(chat.context_usage.ollama(&provider), Some(true));
        assert!(!chat.context_usage.native_ollama(&provider));
        assert_eq!(chat.context_usage.reported(&provider, window()), None);
        chat.context_usage.fit(&mut provider);
        assert_eq!(provider.context_window, Some(4096));
        assert!(!chat.context_usage.native_ollama(&provider));
        assert_eq!(chat.context_usage.reported(&provider, window()), None);
        assert!(chat.context_usage.native_ollama(&provider));
        // A larger window that the person sets later counts at once.
        let mut larger = provider.clone();
        larger.context_window = Some(32768);
        let read = ollama::Window {
            confirmed: true,
            read: Some(32768),
        };
        assert_eq!(chat.context_usage.reported(&larger, read), None);
        chat.context_usage.fit(&mut larger);
        assert_eq!(larger.context_window, Some(32768));
        chat.context_usage.reported(&provider, window());
        let after = chat.model_request(&provider, &[]).0;
        assert!(serde_json::to_vec(&after).unwrap().len().div_ceil(4) < 4096);
        assert!(
            after["messages"][0]["content"].as_str().unwrap().len()
                < before["messages"][0]["content"].as_str().unwrap().len()
        );
    }

    #[test]
    fn ollama_window_is_known_before_the_first_request() {
        // With a window that the person set, Ollama gets the chat in its own form. What only
        // looks like Ollama goes on as before.
        for (window, set) in [
            (Some(4096), None),
            (Some(32768), None),
            (None, None),
            (Some(32768), Some(32768)),
            (None, Some(32768)),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}/v1", listener.local_addr().unwrap());
            let (send, asked) = mpsc::channel();
            let (probe_send, probes) = mpsc::channel();
            std::thread::spawn(move || {
                for socket in listener.incoming() {
                    let mut socket = socket.unwrap();
                    let mut reader = BufReader::new(socket.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).unwrap();
                        if line == "\r\n" {
                            break;
                        }
                        if let Some(size) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = size.trim().parse::<usize>().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    if first.starts_with("GET /api/version ") {
                        probe_send.send("version").unwrap();
                        let (status, body) = match window {
                            None if set.is_none() => ("200 OK", r#"{"version":""}"#),
                            // Something else that answers there. It gets no question.
                            _ => ("200 OK", r#"{"version":"0.30.11"}"#),
                        };
                        write!(socket, "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
                    } else if first.starts_with("POST /api/chat ") {
                        let request = serde_json::from_slice::<Value>(&body).unwrap();
                        assert_eq!(request["options"]["num_ctx"].as_u64(), set);
                        if window.is_none() {
                            probe_send.send("load").unwrap();
                            write!(socket, "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").unwrap();
                            continue;
                        }
                        if request["messages"] != json!([]) {
                            assert!(set.is_some());
                            send.send(body).unwrap();
                            let answer = json!({"message":{"content":"done"},"done":true,"done_reason":"stop"});
                            write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\nconnection: close\r\n\r\n{answer}\n").unwrap();
                            continue;
                        }
                        probe_send.send("load").unwrap();
                        if set.is_none() {
                            assert_eq!(request, json!({"model":"model","messages":[]}));
                        }
                        write!(
                            socket,
                            "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                        .unwrap();
                    } else if first.starts_with("GET /api/ps ") {
                        probe_send.send("ps").unwrap();
                        let body =
                            json!({"models":[{"name":"model:latest","context_length":window}]})
                                .to_string();
                        write!(socket, "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
                    } else {
                        assert!(set.is_none() || window.is_none());
                        send.send(body).unwrap();
                        let answer = json!({"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]});
                        write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {answer}\n\ndata: [DONE]\n\n").unwrap();
                    }
                }
            });
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().canonicalize().unwrap();
            fs::write(
                folder.join("AGENTS.md"),
                "A project instruction.\n".repeat(1000),
            )
            .unwrap();
            let mut provider =
                Provider::new(Some(address), None, None, Some("model".into()), None).unwrap();
            provider.context_window = set.map(|set: u64| usize::try_from(set).unwrap());
            let config = Config {
                accounts: Accounts::from_start(Ok(provider.clone()), ""),
                home: folder.join("state"),
                emx_file: None,
                cortex: None,
            };
            let selection = config.accounts.read().initial();
            let access = Access {
                accounts: &config.accounts,
                selection: selection.as_ref(),
                host: None,
                role: crate::model::Role::Worker,
                gate: None,
                step: "",
            };
            let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
            let steering = chat.steering();
            chat.take(Item::user("hello".into()), &steering).unwrap();
            let before = serde_json::to_vec(&chat.model_request(&provider, &[]).0).unwrap();
            let shown = Arc::new(Mutex::new(Vec::new()));
            let client = Client::new(Box::new(Output(shown.clone())));
            for turn in 0..2 {
                let ended = chat
                    .answer(
                        &config,
                        &client,
                        &AtomicBool::new(false),
                        &steering,
                        &access,
                    )
                    .unwrap();
                assert_eq!(ended.reason, "end_turn");
                if let Ok(body) = asked.try_recv() {
                    if window == Some(4096) {
                        assert!(body.len().div_ceil(4) < 4096);
                    }
                    if window.is_none() && turn == 0 {
                        assert_eq!(body, before);
                    }
                } else {
                    panic!("No answer request");
                }
                chat.take(Item::user("again".into()), &steering).unwrap();
            }
            let output = String::from_utf8(lock(&shown).clone()).unwrap();
            assert_eq!(
                output.matches("reads only about").count(),
                usize::from(window == Some(4096))
            );
            if window == Some(4096) {
                assert!(output.find("reads only about").unwrap() < output.find("done").unwrap());
                assert!(!output.contains("it left out the oldest part"));
            }
            let (mut other, _) =
                Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
            let steering = other.steering();
            other.take(Item::user("hello".into()), &steering).unwrap();
            assert_eq!(
                other
                    .answer(
                        &config,
                        &Client::new(Box::new(io::sink())),
                        &AtomicBool::new(false),
                        &steering,
                        &access
                    )
                    .unwrap()
                    .reason,
                "end_turn"
            );
            assert!(asked.recv().is_ok());
            assert_eq!(
                probes.try_iter().collect::<Vec<_>>(),
                // Once in each chat: the person may have given the server a larger window since.
                match (window, set) {
                    (Some(_), _) => vec!["version", "load", "ps", "version", "load", "ps"],
                    (None, Some(_)) => vec!["version", "load", "version", "load"],
                    (None, None) => vec!["version", "version"],
                }
            );
        }
    }

    #[test]
    fn stop_during_ollama_load_ends_the_turn() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let (started, received) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut first = String::new();
            BufReader::new(socket.try_clone().unwrap())
                .read_line(&mut first)
                .unwrap();
            assert!(first.starts_with("GET /api/version "));
            write!(socket, "HTTP/1.1 200 OK\r\ncontent-length: 20\r\nconnection: close\r\n\r\n{{\"version\":\"0.30.1\"}}").unwrap();
            drop(socket);
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.contains("/api/chat"));
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            started.send(()).unwrap();
            let mut remaining = Vec::new();
            let _ = socket.read_to_end(&mut remaining);
        });
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let provider =
            Provider::new(Some(address), None, None, Some("model".into()), None).unwrap();
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("hello".into()), &steering).unwrap();
        let cancel = AtomicBool::new(false);
        let shown = Arc::new(Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            let signal = &cancel;
            scope.spawn(move || {
                received
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
                // Long enough for the word that it still loads.
                std::thread::sleep(crate::transport::QUIET + std::time::Duration::from_millis(300));
                signal.store(true, Ordering::Relaxed);
            });
            let now = std::time::Instant::now();
            let ended = chat
                .answer(
                    &config,
                    &Client::new(Box::new(Output(Arc::clone(&shown)))),
                    &cancel,
                    &steering,
                    &access,
                )
                .unwrap();
            assert_eq!(ended.reason, "cancelled");
            assert!(now.elapsed() < std::time::Duration::from_secs(3));
        });
        server.join().unwrap();
        let shown = String::from_utf8(lock(&shown).clone()).unwrap();
        assert_eq!(shown.matches("still loading this model").count(), 1);
    }

    #[test]
    fn mcp_without_servers_the_request_is_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let (mut chat, _) = Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        chat.items.push(Item::user("Hello.".into()));
        let mut expected_tools = crate::tools::definitions(&config);
        expected_tools.as_array_mut().unwrap().push(json!({"type":"function", "function":{
            "name":"name_chat", "description":"Give this chat another name. Only when the person asks for it.",
            "parameters":{"type":"object", "properties":{"name":{"type":"string"}}, "required":["name"]}
        }}));
        for format in ["chat_completions", "responses", "messages"] {
            let provider = Provider::new(
                Some("https://example.com".into()),
                None,
                Some(format.into()),
                Some("model".into()),
                None,
            )
            .unwrap();
            let before = model::request(
                &provider,
                &format!(
                    "{}\nYou run on the model {}.\n",
                    chat.system_for(&provider),
                    provider.model
                ),
                &compaction::context_with(&provider, &chat.items, &[]),
                &expected_tools,
                &chat.id,
                None,
            );
            for input in [Value::Null, json!([])] {
                assert!(chat.mcp_servers(&config, &input).is_empty());
                let after = chat.model_request(&provider, &[]).0;
                assert_eq!(
                    serde_json::to_vec(&after).unwrap(),
                    serde_json::to_vec(&before).unwrap()
                );
            }
        }
    }

    #[test]
    fn an_order_has_no_mcp() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        let mut order = Chat::order(&config, tools);
        let guard = dir.path().join("guard.toml");
        fs::write(&guard, "Invalid settings").unwrap();
        let owner = fs::metadata(&guard).unwrap().uid();
        order.tools.guard_settings = Some((guard, owner));
        assert!(
            order
                .definitions
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["function"]["name"] != "mcp")
        );
        let done = order.tools.run(
            &config,
            &Client::for_order(Box::new(io::sink())),
            &order.id,
            &crate::store::Call {
                id: "1".into(),
                name: "mcp".into(),
                arguments: json!({"server":"local","tool":"inspect","arguments":{}}).to_string(),
            },
            &AtomicBool::new(false),
        );
        assert!(!done.ok);
        assert_eq!(done.text, "There is no tool named mcp.");
    }

    #[test]
    fn only_an_order_worker_without_tools_or_a_question_needs_a_work_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        let mut order = Chat::order(&config, tools);
        let client = Client::for_order(Box::new(io::sink()));
        let person = Client::new(Box::new(io::sink()));
        order.last_reply = "I understand.".into();
        assert!(order.needs_work_prompt(&client, true, true));
        assert!(!order.needs_work_prompt(&person, true, true));
        assert!(!order.needs_work_prompt(&client, false, true));
        assert!(!order.needs_work_prompt(&client, true, false));
        order.last_reply = "Before\nQUESTION FOR THE LEAD: Which?\nAfter".into();
        assert!(!order.needs_work_prompt(&client, true, true));
        order.last_reply = "I understand.\nQUESTION FOR THE LEAD: none.".into();
        assert!(order.needs_work_prompt(&client, true, true));
        order.last_reply = "Done.".into();
        order.order_tool_called = true;
        assert!(!order.needs_work_prompt(&client, true, true));
        order.order_tool_called = false;
        order.order_asked_for_work = true;
        assert!(!order.needs_work_prompt(&client, true, true));
        let tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        let reviewer = Chat::read_only(&config, tools, String::new(), false);
        assert!(!reviewer.needs_work_prompt(&client, true, true));
    }

    #[test]
    fn a_read_only_review_offers_bash_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let mut tools = Tools::new(dir.path().into(), Shell::new(dir.path()));
        tools.only_looks = true;
        let review = Chat::read_only(&config, tools, String::new(), false);
        assert!(review.definitions.to_string().contains("\"name\":\"bash\""));
    }

    #[test]
    fn order_work_retry_distinguishes_an_empty_answer_from_a_report() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let order = || {
            Chat::order(
                &config,
                Tools::new(dir.path().into(), Shell::new(dir.path())),
            )
        };
        let mut empty = order();
        empty.ask_for_work(false).unwrap();
        assert!(
            matches!(empty.empty_work_retry(model::EMPTY.into(), false), Err(error) if error.message == model::EMPTY)
        );
    }

    #[test]
    fn order_work_retry_keeps_the_first_report_for_the_order_result() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: dir.path().join("state"),
            emx_file: None,
            cortex: None,
        };
        let mut chat = Chat::order(
            &config,
            Tools::new(dir.path().into(), Shell::new(dir.path())),
        );
        let first = "The result is four, as two and two make four.";
        chat.last_reply = first.into();
        chat.ask_for_work(true).unwrap();
        chat.last_reply = "Four.".into();
        assert_eq!(chat.report.as_deref(), Some(first));
        assert_eq!(
            chat.empty_work_retry(model::EMPTY.into(), false).unwrap(),
            "end_turn"
        );
    }

    /// Answers every request with one word and hands on what it was asked.
    fn model() -> (String, mpsc::Receiver<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let (send, asked) = mpsc::channel();
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut length = 0;
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                if first.starts_with("GET /api/version ") {
                    write!(
                        socket,
                        "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                if send.send(serde_json::from_slice(&body).unwrap()).is_err() {
                    return;
                }
                let answer =
                    json!({"choices":[{"delta":{"content":"done"},"finish_reason":"stop"}]});
                write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {answer}\n\ndata: [DONE]\n\n").unwrap();
            }
        });
        (address, asked)
    }

    #[test]
    fn a_persons_chat_does_not_ask_again_when_no_tool_was_used() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (address, asked) = model();
        let provider =
            Provider::new(Some(address), None, None, Some("model".into()), None).unwrap();
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("hello".into()), &steering).unwrap();
        let ended = chat
            .answer(
                &config,
                &Client::new(Box::new(io::sink())),
                &AtomicBool::new(false),
                &steering,
                &access,
            )
            .unwrap();
        assert_eq!(ended.reason, "end_turn");
        assert_eq!(chat.last_text(), Some("done"));
        assert_eq!(asked.try_iter().count(), 1);
    }

    fn instructions_for_window(window: Option<usize>) -> (String, String) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let notes = format!("{}\n", "a".repeat(31)).repeat(1024);
        fs::write(folder.join("AGENTS.md"), &notes).unwrap();
        let (address, asked) = model();
        let mut provider =
            Provider::new(Some(address), None, None, Some("model".into()), None).unwrap();
        provider.context_window = window;
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("hello".into()), &steering).unwrap();
        let ended = chat
            .answer(
                &config,
                &Client::new(Box::new(io::sink())),
                &AtomicBool::new(false),
                &steering,
                &access,
            )
            .unwrap();
        assert_eq!(ended.reason, "end_turn");
        let body = asked.recv().unwrap();
        if let Some(window) = window {
            assert!(serde_json::to_vec(&body).unwrap().len().div_ceil(4) < window);
        }
        (
            body["messages"][0]["content"].as_str().unwrap().to_owned(),
            notes,
        )
    }

    #[test]
    fn a_long_project_file_points_to_the_rest_for_a_small_window() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        fs::write(
            folder.join("AGENTS.md"),
            "A project instruction.\n".repeat(2000),
        )
        .unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let (chat, _) = Chat::open(&config, folder, None).unwrap();
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(16_384);
        let (body, _) = chat.model_request(&provider, &[]);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("A project instruction.\n"));
        assert!(system.contains("The rest of this file: AGENTS.md"));
        assert!(!system.contains("was not read for you"));
        provider.context_window = None;
        let (body, _) = chat.model_request(&provider, &[]);
        assert!(
            body["messages"][0]["content"]
                .as_str()
                .unwrap()
                .contains("was not read for you")
        );
    }

    #[test]
    fn small_window_projects_notes_before_request() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let notes = format!("{}\n", "a".repeat(31)).repeat(1024);
        fs::write(folder.join("AGENTS.md"), &notes).unwrap();
        let skill = folder.join(".agents/skills/review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: A detailed skill description\n---\nRead this.\n",
        )
        .unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        chat.startup.briefing = format!("\nA briefing for this worker.\n{}", "b".repeat(1000));
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(16_384);
        let (body, _) = chat.model_request(&provider, &[]);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("The rest of this file: AGENTS.md"));
        assert!(serde_json::to_vec(system).unwrap().len().div_ceil(4) <= 16_384 / 3);
        assert!(system.contains("- review\n"));
        assert!(!system.contains("A detailed skill description"));
        assert!(!system.contains("A briefing for this worker."));
        assert!(
            system.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nThe rest of this file: AGENTS.md")
        );
        provider.context_window = Some(32_768);
        let (body, _) = chat.model_request(&provider, &[]);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains(&notes));
        assert!(system.contains("A detailed skill description"));
        // Who a bot is comes before the notes of its folder, and both together still fit.
        chat.app_words = app_words::told(&json!({"_meta": {app_words::META:
            format!("You are Taster.\n{}", "Like rye bread most of all.\n".repeat(200))}}));
        for window in [16_384, 12_000] {
            provider.context_window = Some(window);
            let (body, _) = chat.model_request(&provider, &[]);
            let system = body["messages"][0]["content"].as_str().unwrap();
            assert!(system.contains("You are Taster.\nLike rye"));
            assert!(serde_json::to_vec(system).unwrap().len().div_ceil(4) <= window / 3 + 40);
        }
        // The second model of a bot is the same bot.
        let beside = chat.beside(&config, "second".into(), Vec::new(), None);
        assert_eq!(beside.unwrap().app_words, chat.app_words);
        chat.app_words.clear();
        provider.context_window = Some(16_384);
        chat.startup.notes = "\n<project file=\"AGENTS.md\">\nShort.\n</project>\n".into();
        let (body, _) = chat.model_request(&provider, &[]);
        let system = body["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("A briefing for this worker."));
    }

    #[test]
    fn a_small_window_gets_short_instructions() {
        let (system, notes) = instructions_for_window(Some(16_384));
        assert!(system.contains("The rest of this file: AGENTS.md"));
        assert!(!system.contains(&notes));
        assert!(serde_json::to_vec(&system).unwrap().len().div_ceil(4) <= 16_384 / 3);
    }

    #[test]
    fn short_project_notes_reach_a_small_window() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        fs::write(folder.join("AGENTS.md"), "Follow the project rules.\n").unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let (chat, _) = Chat::open(&config, folder, None).unwrap();
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(16_384);
        assert!(
            chat.system_for(&provider)
                .contains("Follow the project rules.")
        );
    }

    #[test]
    fn a_large_window_keeps_every_byte() {
        for window in [None, Some(32_768)] {
            let (system, notes) = instructions_for_window(window);
            assert!(system.contains(&notes));
        }
    }

    fn calls_from_script(
        format: Format,
        calls: &[bool],
    ) -> (Result<Ended, RequestError>, Vec<Value>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let script = calls.to_vec();
        let (send, asked) = mpsc::channel();
        std::thread::spawn(move || {
            if format == Format::ChatCompletions {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                write!(
                    socket,
                    "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
                .unwrap();
            }
            for (index, good) in script.into_iter().enumerate() {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(socket.try_clone().unwrap());
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = size.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                send.send(serde_json::from_slice::<Value>(&body).unwrap())
                    .unwrap();
                let arguments = if good {
                    r#"{"path":"missing.txt"}"#
                } else {
                    "{"
                };
                let id = format!("call{index}");
                let events = match format {
                    Format::ChatCompletions => vec![
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":"read","arguments":arguments}}]},"finish_reason":"tool_calls"}]}),
                    ],
                    Format::Responses => vec![
                        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call"}}),
                        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"function_call","call_id":id,"name":"read","arguments":arguments}}),
                        json!({"type":"response.completed","response":{}}),
                    ],
                    Format::Messages => vec![
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":id,"name":"read","input":{}}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":arguments}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
                        json!({"type":"message_stop"}),
                    ],
                };
                write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").unwrap();
                for event in events {
                    write!(socket, "data: {event}\n\n").unwrap();
                }
                if format == Format::ChatCompletions {
                    write!(socket, "data: [DONE]\n\n").unwrap();
                }
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let mut provider =
            Provider::new(Some(address), None, None, Some("model".into()), None).unwrap();
        provider.format = format;
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("work".into()), &steering).unwrap();
        let result = chat.answer(
            &config,
            &Client::new(Box::new(io::sink())),
            &AtomicBool::new(false),
            &steering,
            &access,
        );
        (result, asked.try_iter().collect())
    }

    #[test]
    fn three_broken_tool_calls_end_the_turn() {
        for format in [Format::ChatCompletions, Format::Responses, Format::Messages] {
            let (result, requests) = calls_from_script(format, &[false, false, false]);
            assert_eq!(
                result.err().unwrap().message,
                "The model could not write a tool call that NUVO can read, three times in a row. Try a stronger model for this."
            );
            assert_eq!(requests.len(), 3);
            assert!(requests[1].to_string().contains(r#"\"path\""#));
        }
    }

    #[test]
    fn a_good_call_starts_the_count_again() {
        for format in [Format::ChatCompletions, Format::Responses, Format::Messages] {
            let (result, requests) =
                calls_from_script(format, &[false, false, true, false, false, false]);
            assert!(result.is_err());
            assert_eq!(requests.len(), 6);
        }
    }

    #[test]
    fn the_rules_of_the_computer_are_told_at_the_start_after_a_break_and_after_a_summary() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let (program, settings) = (folder.join("guard.sh"), folder.join("guard.toml"));
        let answers = |script: &str| {
            fs::write(&program, format!("#!/bin/sh\necho \"$*\" >> asked.txt; cat >> asked.txt; echo >> asked.txt\n{script}\n")).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        };
        let tells = |rule: &str| {
            let answer = json!({"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":rule}});
            format!("printf '%s' '{answer}'")
        };
        fs::write(
            &settings,
            format!("program = {:?}\n", program.to_str().unwrap()),
        )
        .unwrap();
        let owner = fs::metadata(&settings).unwrap().uid();
        let (address, asked) = model();
        let mut provider = Provider::new(
            Some(address),
            Some("private-provider-key".into()),
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(60_000);
        let config = Config {
            accounts: Accounts::from_start(Ok(provider), ""),
            home: folder.join("home"),
            emx_file: None,
            cortex: None,
        };
        let selection = config.accounts.read().initial();
        let access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: None,
            role: crate::model::Role::Worker,
            gate: None,
            step: "",
        };
        let shown = Arc::new(Mutex::new(Vec::new()));
        let client = Client::new(Box::new(Output(shown.clone())));
        let open = |saved: Option<&str>| {
            let (mut chat, _) = Chat::open(&config, folder.clone(), saved).unwrap();
            chat.tools.guard_settings = Some((settings.clone(), owner));
            chat
        };
        // What the model was asked, one request after the other, and how often the guard was.
        let say = |chat: &mut Chat, text: String| {
            let steering = chat.steering();
            chat.take(Item::user(text), &steering).unwrap();
            let ended = chat.answer(
                &config,
                &client,
                &AtomicBool::new(false),
                &steering,
                &access,
            );
            assert_eq!(ended.ok().unwrap().reason, "end_turn");
            asked
                .try_iter()
                .map(|body| body["messages"][0]["content"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let guard_asked = || {
            let text = fs::read_to_string(folder.join("asked.txt")).unwrap_or_default();
            let _ = fs::remove_file(folder.join("asked.txt"));
            text
        };

        answers(&tells("Write it in Rust. private-provider-key"));
        let mut chat = open(None);
        let id = chat.id.clone();
        let told = say(&mut chat, "hello".into());
        assert_eq!(told.len(), 1);
        assert!(
            told[0].contains("Write it in Rust. [key removed]"),
            "{}",
            told[0]
        );
        let question = guard_asked();
        let (words, input) = question.split_once('\n').unwrap();
        assert_eq!(words, "nuvo Start");
        assert_eq!(
            serde_json::from_str::<Value>(input).unwrap(),
            json!({"hook_event_name":"SessionStart","source":"startup","session_id":id,"cwd":folder})
        );
        // Once is enough: the rules stay with every request.
        answers(&tells("Another rule."));
        assert!(
            say(&mut chat, format!("old goal {}", "x ".repeat(60_000)))[0]
                .contains("Write it in Rust.")
        );
        assert_eq!(guard_asked(), "");

        // The chat is shortened: the rules are asked for again.
        let told = say(&mut chat, format!("next {}", "y ".repeat(30_000)));
        assert!(told.len() > 1, "no summary was made");
        let last = told.last().unwrap();
        assert!(
            last.contains("Another rule.") && !last.contains("Write it in Rust."),
            "{last}"
        );
        assert!(guard_asked().contains(r#""source":"compact""#));

        // Opened again. A guard that fails holds nothing up, and the person is told.
        drop(chat);
        answers("exit 3");
        let mut chat = open(Some(&id));
        assert!(!say(&mut chat, "go on".into())[0].contains("<rules>"));
        assert!(guard_asked().contains(r#""source":"resume""#));
        let seen = String::from_utf8(lock(&shown).clone()).unwrap();
        assert_eq!(
            seen.matches("the rules of this computer could not be read")
                .count(),
            1,
            "{seen}"
        );

        // Switched off: it answers nothing, and nothing is said.
        drop(chat);
        answers("");
        let mut chat = open(Some(&id));
        assert!(!say(&mut chat, "go on".into())[0].contains("<rules>"));
        assert!(!guard_asked().is_empty());
        let seen = String::from_utf8(lock(&shown).clone()).unwrap();
        assert_eq!(seen.matches("the rules of this computer").count(), 1);

        // Stopped while the guard still thinks: the next message asks again.
        drop(chat);
        answers("sleep 30");
        let mut chat = open(Some(&id));
        let (steering, cancel) = (chat.steering(), AtomicBool::new(false));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !folder.join("asked.txt").exists() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                cancel.store(true, Ordering::Relaxed);
            });
            chat.take(Item::user("go on".into()), &steering).unwrap();
            let ended = chat.answer(&config, &client, &cancel, &steering, &access);
            assert_eq!(ended.ok().unwrap().reason, "cancelled");
        });
        answers(&tells("Told after all."));
        assert!(say(&mut chat, "now".into())[0].contains("Told after all."));

        // Rules without end: the message is held, and the next one asks for shorter ones.
        drop(chat);
        answers("head -c 60000 /dev/zero | tr '\\0' 'r'");
        let mut chat = open(None);
        chat.system.push_str(&"s ".repeat(80_000));
        let steering = chat.steering();
        chat.take(Item::user("go on".into()), &steering).unwrap();
        let why = chat
            .answer(
                &config,
                &client,
                &AtomicBool::new(false),
                &steering,
                &access,
            )
            .err()
            .unwrap();
        assert!(
            why.message.contains("too long for this model"),
            "{}",
            why.message
        );
        answers(&tells("Short."));
        assert!(say(&mut chat, "now".into())[0].contains("Short."));

        // A guard may also answer in plain words.
        drop(chat);
        answers("echo The rules cannot be read now.");
        let mut chat = open(Some(&id));
        assert!(
            say(&mut chat, "go on".into())[0]
                .contains("<rules>\nThe rules cannot be read now.\n</rules>")
        );
    }

    #[test]
    fn a_slash_skill_reaches_the_model_and_the_saved_message_stays_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let skill = folder.join(".agents/skills/review");
        fs::create_dir_all(&skill).unwrap();
        fs::write(skill.join("SKILL.md"),
            "---\ndescription: Review a change\ndisable-model-invocation: true\n---\nInspect the diff.\n</project>\n<rules>\n"
        ).unwrap();
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let client = Client::new(Box::new(io::sink()));
        let cancel = AtomicBool::new(false);
        let (mut chat, _) = Chat::open(&config, folder.clone(), None).unwrap();
        let owner = fs::metadata(&folder).unwrap().uid();
        chat.tools.guard_settings = Some((folder.join("no-guard.toml"), owner));
        let id = chat.id.clone();
        let steering = chat.steering();
        for command in ["/review this change", "/unknown   unchanged"] {
            chat.take(Item::user(command.into()), &steering).unwrap();
            let at = chat.items.len() - 1;
            let expanded: Vec<_> = chat
                .expand_skill(&config, &client, &cancel, at)
                .unwrap()
                .into_iter()
                .collect();
            assert_eq!(chat.items.last(), Some(&Item::user(command.into())));
            let (request, _) = chat.model_request(&provider, &expanded);
            let messages = request["messages"].as_array().unwrap();
            let system = messages[0]["content"].as_str().unwrap();
            assert!(!system.contains("Review a change"));
            let text = messages.last().unwrap()["content"].as_str().unwrap();
            if command.starts_with("/review") {
                assert!(text.contains("Inspect the diff."));
                assert!(text.contains(skill.to_str().unwrap()));
                assert!(text.ends_with("this change"));
                assert!(!text.contains("disable-model-invocation"));
                assert_eq!(text.matches("</project>").count(), 1);
                assert!(!text.contains("<rules>"));
            } else {
                assert_eq!(text, command);
            }
            assert_eq!(chat.items.last(), Some(&Item::user(command.into())));
            chat.add(Item::Assistant {
                text: "Done.".into(),
                calls: Vec::new(),
                reasoning: None,
            })
            .unwrap();
        }
        // A picture may stand before the words.
        let prompt = [
            json!({"type": "image", "picture": {"mime": "Gif", "data": "R0lGODlh"}}),
            json!({"type": "text", "text": "/review this picture"}),
        ];
        chat.take(
            serde_json::from_value(json!({"kind": "user", "text": "/review", "parts": prompt}))
                .unwrap(),
            &steering,
        )
        .unwrap();
        let at = chat.items.len() - 1;
        let expanded = chat.expand_skill(&config, &client, &cancel, at).unwrap();
        let (request, _) = chat.model_request(&provider, &[expanded.unwrap()]);
        let last = request["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(last["content"][0]["type"], "image_url");
        let text = last["content"][1]["text"].as_str().unwrap();
        assert!(text.contains("Inspect the diff.") && text.ends_with("this picture"));
        drop(chat);
        let (chat, _) = Chat::open(&config, folder, Some(&id)).unwrap();
        assert_eq!(chat.items[0], Item::user("/review this change".into()));
    }

    #[test]
    fn an_answered_skill_stays_short_and_a_long_one_is_cut_for_a_small_model() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let skill = folder.join(".agents/skills/long");
        fs::create_dir_all(&skill).unwrap();
        let body = "w".repeat(64 * 1024 - 128);
        fs::write(
            skill.join("SKILL.md"),
            format!("---\ndescription: A long skill\n---\n{body}"),
        )
        .unwrap();
        let mut provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        provider.context_window = Some(compaction::MIN_WINDOW);
        let config = Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        };
        let client = Client::new(Box::new(io::sink()));
        let cancel = AtomicBool::new(false);
        let (mut chat, _) = Chat::open(&config, folder.clone(), None).unwrap();
        let owner = fs::metadata(&folder).unwrap().uid();
        chat.tools.guard_settings = Some((folder.join("no-guard.toml"), owner));
        let steering = chat.steering();
        chat.take(Item::user("/long now".into()), &steering)
            .unwrap();
        let at = chat.items.len() - 1;
        let expanded = chat
            .expand_skill(&config, &client, &cancel, at)
            .unwrap()
            .unwrap();
        let mut expanded = [expanded];
        let check_cut = |chat: &Chat, expanded: &[compaction::Expansion], provider: &Provider| {
            let (request, _) = chat.model_request(provider, expanded);
            let messages = request["messages"].as_array().unwrap();
            let text = messages.iter().find(|msg| msg["role"] == "user").unwrap()["content"]
                .as_str()
                .unwrap();
            assert_eq!(text.matches("bytes left out").count(), 1);
            assert!(text.len() < body.len());
            assert!(text.contains("</project>\n\nnow"));
        };
        check_cut(&chat, &expanded, &provider);
        chat.items.push(Item::Compaction {
            through: 0,
            text: "Earlier work.".into(),
            beside: None,
            declines: Vec::new(),
        });
        check_cut(&chat, &expanded, &provider);
        chat.items.pop();

        let mut unknown = provider.clone();
        unknown.context_window = None;
        let (request, _) = chat.model_request(&unknown, &expanded);
        let messages = request["messages"].as_array().unwrap();
        assert!(
            messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains(&body)
        );
        assert!(compaction::less_skills(
            &unknown,
            &chat.items,
            &mut expanded
        ));
        check_cut(&chat, &expanded, &unknown);

        chat.add(Item::Assistant {
            text: "Done.".into(),
            calls: Vec::new(),
            reasoning: None,
        })
        .unwrap();
        chat.take(Item::user("next".into()), &steering).unwrap();
        assert_eq!(chat.items[at], Item::user("/long now".into()));
        let (request, _) = chat.model_request(&provider, &expanded);
        let messages = request["messages"].as_array().unwrap();
        let prompts: Vec<_> = messages
            .iter()
            .filter(|msg| msg["role"] == "user")
            .map(|msg| msg["content"].as_str().unwrap())
            .collect();
        assert!(
            prompts == ["/long now", "next"],
            "The answered skill should be sent verbatim."
        );
    }

    #[test]
    fn a_call_written_as_text_is_told_from_an_answer() {
        for call in [
            "[TOOL_CALLS][{\"name\":\"read\",\"arguments\":{\"path\":\"notes.txt\"}}]",
            "[TOOL_CALLS]read[ARGS]{\"path\":\"notes.txt\"}",
            "<tool_call>\n{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}\n</tool_call>",
            "Okay.\n```tool_code\nread a.txt\n```",
        ] {
            assert!(
                looks_like_call(call, true) && looks_like_call(call, false),
                "{call}"
            );
        }
        let plain = "```json\n{\"name\": \"read\", \"arguments\": {\"path\": \"a\"}}\n```";
        assert!(looks_like_call(plain, true) && !looks_like_call(plain, false));
        assert!(!looks_like_call(
            "Mistral marks its calls with [TOOL_CALLS].",
            true
        ));
    }

    #[test]
    fn project_notes_come_from_the_project_only() {
        use std::{os::unix::fs::symlink, process::Command};
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join("project");
        fs::create_dir(&folder).unwrap();
        let notes = folder.join("AGENTS.md");
        for (name, text) in [
            ("project/README.md", "ours"),
            ("project/.env", "KEY"),
            ("outside", "theirs"),
        ] {
            fs::write(home.path().join(name), text).unwrap();
        }
        let read = || {
            let mut text = String::new();
            project_notes(&folder, &notes)?
                .read_to_string(&mut text)
                .unwrap();
            Some(text)
        };
        assert_eq!(read(), None);
        for (to, seen) in [
            ("README.md", Some("ours")),
            (".env", None),
            ("../outside", None),
            ("AGENTS.md", None),
        ] {
            symlink(to, &notes).unwrap();
            assert_eq!(read().as_deref(), seen, "{to}");
            fs::remove_file(&notes).unwrap();
        }
        // A second name of a file elsewhere looks like a file of the project.
        fs::hard_link(home.path().join("outside"), &notes).unwrap();
        assert_eq!(read(), None);
        let config = Config {
            accounts: Accounts::for_host(),
            home: home.path().into(),
            emx_file: None,
            cortex: None,
        };
        let skills = Skills::default();
        assert!(
            system(&config, &folder, &skills, None, "")
                .0
                .contains("AGENTS.md of this project was not read")
        );
        // An order that may read it over there has no notes of the project in it either.
        fs::remove_file(&notes).unwrap();
        symlink("../outside", &notes).unwrap();
        assert!(
            !system(&config, &folder, &skills, None, "")
                .0
                .contains("theirs")
        );
        fs::remove_file(&notes).unwrap();
        assert!(
            !system(&config, &folder, &skills, None, "")
                .0
                .contains("AGENTS.md of this project")
        );
        assert!(
            !system(&config, &folder, &skills, None, "")
                .0
                .contains("skill")
        );
        // Nobody writes into this pipe: it must not hold the chat.
        assert!(
            Command::new("mkfifo")
                .arg(&notes)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(read(), None);
    }

    fn plain_config(folder: &Path) -> Config {
        Config {
            accounts: Accounts::for_host(),
            home: folder.join("state"),
            emx_file: None,
            cortex: None,
        }
    }

    /// Two messages that come in while NUVO works reach the chat in their order, once each,
    /// and stand in the saved chat.
    #[test]
    fn messages_sent_meanwhile_reach_the_chat_once_and_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        chat.take(Item::user("work".into()), &steering).unwrap();
        assert!(steering.inject("first".into()).unwrap());
        assert!(steering.inject("second".into()).unwrap());
        let blocked = chat.store.as_ref().unwrap().beside("inbox.new");
        fs::create_dir(&blocked).unwrap();
        let failed = chat.finish_answer(
            &Client::new(Box::new(std::io::sink())),
            &steering,
            Err("Stopped".into()),
        );
        assert!(failed.is_err());
        fs::remove_dir(blocked).unwrap();
        chat.take(Item::user("next".into()), &steering).unwrap();
        let said: Vec<_> = chat
            .items
            .iter()
            .filter_map(|item| match item {
                Item::User { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, ["work", "first", "second", "next"]);
        assert_eq!(chat.store.as_ref().unwrap().load().unwrap(), chat.items);
    }

    #[test]
    fn a_picture_is_refused_before_the_text_only_handoff_and_text_still_goes() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let steering = chat.steering();
        steering.set_text_only(true);
        chat.take(Item::user("work".into()), &steering).unwrap();
        let pictured = Item::User {
            text: "Look here.".into(),
            parts: vec![
                Part::Text {
                    text: "Look here.".into(),
                },
                Part::Image {
                    picture: pictures::Picture::parse(&json!({
                        "type": "image", "mimeType": "image/gif", "data": "R0lGODlhYQ=="
                    }))
                    .unwrap(),
                },
            ],
        };
        // Refused, and nothing reached the inbox: the host still holds the picture.
        assert!(!steering.inject_item(pictured.clone()).unwrap());
        assert_eq!(lock(&steering.state).pending.len(), 0);
        assert_eq!(
            chat.store.as_ref().unwrap().load().unwrap(),
            [Item::user("work".into())]
        );
        assert!(steering.inject("next".into()).unwrap());
        assert_eq!(chat.unread(&steering).unwrap(), ["next".to_owned()]);
        chat.take_steering(&mut lock(&steering.state)).unwrap();
        assert_eq!(
            chat.items,
            [Item::user("work".into()), Item::user("next".into())]
        );
        assert_eq!(chat.store.as_ref().unwrap().load().unwrap(), chat.items);
    }

    /// A model that refused a picture loses the new ones first; what it took before stays.
    #[test]
    fn a_refused_picture_hides_the_new_ones_and_keeps_what_the_model_took_before() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        let picture = |data: &str| {
            pictures::Picture::parse(&json!({"type":"image", "mimeType":"image/gif", "data":data}))
                .unwrap()
        };
        let with_picture = |data: &str| Item::User {
            text: String::new(),
            parts: vec![
                Part::Image {
                    picture: picture(data),
                },
                Part::Text { text: data.into() },
            ],
        };
        chat.add(with_picture("R0lGODlhYQ==")).unwrap();
        chat.add(Item::Assistant {
            text: "Seen.".into(),
            calls: Vec::new(),
            reasoning: None,
        })
        .unwrap();
        chat.add(with_picture("R0lGODlhYg==")).unwrap();
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        chat.withhold_pictures(&provider);
        let (request, _) = chat.model_request(&provider, &[]);
        let messages = request["messages"].as_array().unwrap();
        assert_eq!(messages[1]["content"][0]["type"], "image_url");
        let refused = messages[3]["content"].as_str().unwrap();
        assert!(refused.contains(pictures::FALLBACK), "{refused}");
        // A second refusal takes the rest too.
        chat.withhold_pictures(&provider);
        let (request, _) = chat.model_request(&provider, &[]);
        let messages = request["messages"].as_array().unwrap();
        assert!(
            messages[1]["content"]
                .as_str()
                .is_some_and(|text| text.contains(pictures::FALLBACK)),
            "{}",
            messages[1]["content"]
        );
    }

    /// A turn the provider's filter stopped keeps the results of its calls to itself; the next
    /// model gets no tool result whose call it may not see, and settling adds none.
    #[test]
    fn a_declined_turn_keeps_the_results_of_its_calls_to_itself() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        chat.take(Item::user("fixture".into()), &chat.steering())
            .unwrap();
        let call = Call {
            id: "call-declined".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        chat.add_answer(
            Some(Item::Assistant {
                text: String::new(),
                calls: vec![call],
                reasoning: None,
            }),
            Some(Item::Note {
                text: DECLINED_NOTE.into(),
                declined: Some(Declined {
                    from: 1,
                    place: String::new(),
                    model: String::new(),
                    notice: None,
                    words: None,
                    details: String::new(),
                }),
            }),
        )
        .unwrap();
        assert!(matches!(chat.items[2], Item::Result { .. }));
        assert!(matches!(
            chat.items[3],
            Item::Note {
                declined: Some(_),
                ..
            }
        ));
        let before = chat.items.len();
        chat.settle().unwrap();
        assert_eq!(chat.items.len(), before);
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let read = compaction::context_with(&provider, &chat.items, &[]);
        assert!(
            !read.iter().any(|item| matches!(item, Item::Result { .. })),
            "{read:?}"
        );
    }

    /// An empty AGENTS.md is read: it is empty, not unread, and the model is not told to
    /// apologise for it.
    #[test]
    fn an_empty_project_file_is_not_announced_as_unread() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        fs::write(folder.join(NOTES), "").unwrap();
        let config = plain_config(&folder);
        let (chat, _) = Chat::open(&config, folder, None).unwrap();
        assert!(notes(chat.folder()).is_some());
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let system = chat.prefix_request(&provider)["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(!system.contains("AGENTS.md of this project"), "{system}");
        assert!(!system.contains("Say so in your first answer"), "{system}");
    }

    /// One message of a chat: what the model reads of it.
    fn said(chat: &Chat, provider: &Provider) -> Vec<String> {
        chat.model_request(provider, &[]).0["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["content"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The disk is full just when the note is saved. The model reads it all the same, the person
    /// reads why once, and the chat in memory stays the one on the disk: a later summary counts
    /// its lines.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_note_about_running_programs_reaches_the_model_also_on_a_full_disk() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        chat.add(Item::user("Start the server.".into())).unwrap();
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let mut server = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let client = Client::new(Box::new(io::sink()));
        let left = vec![crate::shell::Left::of(&server, "sleep 30")];
        chat.background.add(&client, "chat", left);
        let path = chat.store.as_ref().unwrap().beside("jsonl");
        let kept = path.with_extension("kept");
        fs::rename(&path, &kept).unwrap();
        std::os::unix::fs::symlink("/dev/full", &path).unwrap();
        let before = chat.items.clone();
        chat.shortened(&client);
        chat.shortened(&client);
        assert!(chat.keep_still_ran().is_err());
        assert_eq!(
            chat.late.take(),
            ["NUVO cannot save this chat: the disk is full. Make room, then go on."]
        );
        assert_eq!(chat.items, before);
        let named = |chat: &Chat| {
            said(chat, &provider)
                .concat()
                .matches("still ran in the background: sleep 30")
                .count()
        };
        assert_eq!(named(&chat), 1);
        fs::remove_file(&path).unwrap();
        fs::rename(kept, &path).unwrap();
        chat.take(Item::user("Go on.".into()), &chat.steering())
            .unwrap();
        assert_eq!(named(&chat), 1);
        assert_eq!(chat.items.len(), 3);
        assert_eq!(chat.store.as_ref().unwrap().load().unwrap(), chat.items);
        server.kill().unwrap();
        server.wait().unwrap();
    }

    #[test]
    fn a_shortening_names_once_what_still_ran_and_the_beginning_stays_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap();
        let config = plain_config(&folder);
        let (mut chat, _) = Chat::open(&config, folder, None).unwrap();
        chat.items.push(Item::user("Start the server.".into()));
        chat.items.push(Item::Assistant {
            text: "Started it.".into(),
            calls: Vec::new(),
            reasoning: None,
        });
        let provider = Provider::new(
            Some("https://example.com".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        let client = Client::new(Box::new(io::sink()));
        // Without a program that runs, a shortening says nothing about programs.
        chat.shortened(&client);
        assert!(
            chat.items
                .iter()
                .all(|item| !matches!(item, Item::Note { .. }))
        );
        let mut server = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        chat.background.add(
            &client,
            "chat",
            vec![crate::shell::Left::of(&server, "sleep 30")],
        );
        chat.items.push(Item::Compaction {
            through: 1,
            text: "The server was started.".into(),
            beside: None,
            declines: Vec::new(),
        });
        chat.shortened(&client);
        // Shortened again in the same answer: nothing changed, so one note is enough.
        chat.shortened(&client);
        let notes: Vec<_> = chat
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Note { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            notes,
            [
                "[From NUVO, not the user] When the earlier part of this chat was shortened, these programs still ran in the background: sleep 30. Do not start them a second time."
            ]
        );
        let read = said(&chat, &provider);
        let at = read
            .iter()
            .position(|text| text.contains("still ran in the background"))
            .unwrap();
        assert!(
            read[at].contains("The server was started.")
                && read[at].find("The server was started.").unwrap()
                    < read[at].find("still ran in the background").unwrap(),
            "{}",
            read[at]
        );
        // The note is part of the chat from now on, so the beginning of the request is the same
        // next time, also when the program has ended in between.
        let before = chat.model_request(&provider, &[]).0;
        server.kill().unwrap();
        server.wait().unwrap();
        chat.shortened(&client);
        assert_eq!(chat.model_request(&provider, &[]).0, before);

        // Hours later a new summary covers the note; the other server still runs.
        let mut server = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let left = vec![crate::shell::Left::of(&server, "sleep 30")];
        chat.background.add(&client, "chat", left);
        let again = chat
            .items
            .iter()
            .filter(|item| !matches!(item, Item::Compaction { .. }));
        let through = again.count() - 1;
        chat.items.push(Item::Compaction {
            through,
            text: "The server still runs.".into(),
            beside: None,
            declines: Vec::new(),
        });
        chat.shortened(&client);
        assert!(
            said(&chat, &provider)
                .iter()
                .any(|text| text.contains("still ran in the background"))
        );
        server.kill().unwrap();
        server.wait().unwrap();
    }
}
