// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The other end of the pipe: updates, and questions to the user.

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::Path,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant, SystemTime},
};

use serde_json::{Value, json};

use crate::{
    fault::Fault,
    host::Host,
    model::{Gate, RequestError, Usage, unique},
    pictures::Picture,
    tools::USER_DENIED,
};

pub const POLL: Duration = Duration::from_millis(50);

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn tool_content(text: &str, picture: Option<&Picture>) -> Vec<Value> {
    let mut content = vec![json!({"type": "content", "content": {"type": "text", "text": text}})];
    if let Some(picture) = picture {
        content.push(json!({"type": "content", "content": picture.acp()}));
    }
    content
}

pub(crate) fn chat_name(name: &str) -> String {
    name.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn tokens(usage: Usage) -> Value {
    json!({
        "input_tokens": usage.input,
        "cached_input_tokens": usage.cached_read,
        "output_tokens": usage.output,
        "cached_write_tokens": usage.cached_write,
    })
}

/// Something that takes a while.
#[derive(Debug, Eq, PartialEq)]
pub struct Doing {
    /// For a line that stands as long as it goes on.
    pub short: String,
    /// For a host without one. Empty: it reads nothing this time.
    pub said: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Answer {
    Once,
    Always,
    Project,
    No,
}

/// All calls of one model.
struct Spent {
    model: String,
    calls: u64,
    usage: Usage,
    /// None: one call at least came without a price.
    cost: Option<f64>,
}

pub struct Client {
    out: Mutex<Box<dyn Write + Send>>,
    next: AtomicU64,
    waiting: Mutex<HashMap<u64, Sender<Value>>>,
    order: bool,
    /// The chat of the KOS that started this program.
    host: Option<Host>,
    /// What each model of an order has used, in the order in which they came.
    spent: Mutex<Vec<Spent>>,
    /// The host has a line for what goes on just now.
    live: AtomicBool,
    /// The chats in which that line stands.
    busy: Mutex<HashSet<String>>,
    /// The host shows what a command printed only in a terminal, as Zed does.
    terminals: AtomicBool,
    /// The host can show two models on one message, or a council, and counts their money.
    partner: AtomicBool,
    council: AtomicBool,
    /// The host has a row for each program that a command left running, with a stop of its own.
    background: AtomicBool,
    /// The host stores messages to other workers.
    messages: AtomicBool,
    /// The commands that have such a terminal and no end yet, with their chat.
    open: Mutex<HashSet<(String, String)>>,
    /// What Fusion shows and does not put into the leading model's conversation.
    kept_updates: Mutex<HashMap<String, Vec<Value>>>,
    /// What failed at a provider in the turn that goes on in each chat.
    pub(crate) faults: Mutex<HashMap<String, Fault>>,
}

impl Client {
    pub fn name_chat(&self, session: &str, name: &str) -> bool {
        let name = chat_name(name);
        if name.is_empty() {
            return false;
        }
        self.update(
            session,
            json!({"sessionUpdate": "session_info_update", "title": name,
            "_meta": {"kaidera": {"rename": unique()}}}),
        );
        true
    }

    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self {
            out: Mutex::new(out),
            next: AtomicU64::new(1),
            waiting: Mutex::default(),
            order: false,
            host: None,
            spent: Mutex::default(),
            live: AtomicBool::new(false),
            busy: Mutex::default(),
            terminals: AtomicBool::new(false),
            partner: AtomicBool::new(false),
            council: AtomicBool::new(false),
            background: AtomicBool::new(false),
            messages: AtomicBool::new(false),
            open: Mutex::default(),
            kept_updates: Mutex::default(),
            faults: Mutex::default(),
        }
    }

    /// A chat was opened in this folder.
    pub(crate) fn opened(&self, folder: &Path) {
        if let Some(host) = &self.host {
            host.opened(folder);
        }
    }

    /// Under Full access of this chat no question goes out.
    pub(crate) fn in_host(mut self, host: Option<Host>) -> Self {
        self.host = host;
        self
    }

    /// None when no KOS serves this chat.
    pub(crate) fn full_access(&self) -> Option<bool> {
        self.host.as_ref().map(Host::full_access)
    }

    pub fn for_order(out: Box<dyn Write + Send>) -> Self {
        Self {
            order: true,
            ..Self::new(out)
        }
    }

    pub fn is_order(&self) -> bool {
        self.order
    }

    pub(crate) fn send(&self, message: &Value) {
        let mut out = lock(&self.out);
        // A closed pipe also ends the reader, which stops every turn.
        let _ = writeln!(out, "{message}").and_then(|()| out.flush());
    }

    pub fn reply(&self, id: &Value, result: Result<Value, String>) {
        self.send(&match result {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(message) => {
                json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": message}})
            }
        });
    }

    pub fn reply_prompt(&self, id: &Value, result: Result<Value, crate::model::RequestError>) {
        match result {
            Ok(result) => self.reply(id, Ok(result)),
            Err(why) => {
                let mut error = json!({"code": -32603, "message": why.message});
                if let Some(data) = why.data {
                    error["data"] = json!({"kaidera": data});
                }
                self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
            }
        }
    }

    pub fn unknown_method(&self, id: &Value) {
        let error = json!({"code": -32601, "message": "Method not found"});
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
    }

    /// What the host can do, as it said itself.
    pub fn meet(&self, params: &Value) {
        let can = &params["clientCapabilities"]["_meta"];
        let live = can["kaidera/activity"] == json!(true);
        self.live.store(live, Ordering::Relaxed);
        let terminals = can["terminal_output"] == json!(true);
        self.terminals.store(terminals, Ordering::Relaxed);
        let together = |name: &str| can[name] == json!(true);
        self.partner
            .store(together("kaidera/partner"), Ordering::Relaxed);
        self.council
            .store(together("kaidera/council"), Ordering::Relaxed);
        self.background
            .store(together("kaidera/background"), Ordering::Relaxed);
        self.messages
            .store(can["kaidera/messages"] == json!(1), Ordering::Relaxed);
    }

    /// The form of a message is version 1.
    pub(crate) fn takes_messages(&self) -> bool {
        self.messages.load(Ordering::Relaxed)
    }

    pub(crate) fn shows_background(&self) -> bool {
        self.background.load(Ordering::Relaxed)
    }

    /// A program in the background that is new here, or has ended. The words are those of Grok,
    /// because apps read them already.
    pub(crate) fn background(&self, session: &str, update: &Value) {
        if self.shows_background() {
            let what = update["sessionUpdate"].as_str().unwrap_or_default();
            self.send(&json!({
                "jsonrpc": "2.0",
                "method": format!("_kaidera/{what}"),
                "params": {"sessionId": session, "update": update},
            }));
        }
    }

    #[allow(dead_code)] // Until Fusion is joined.
    /// The host can show two models at work on one message.
    pub(crate) fn shows_partner(&self) -> bool {
        self.partner.load(Ordering::Relaxed)
    }

    /// The host can show a council.
    pub(crate) fn shows_council(&self) -> bool {
        self.council.load(Ordering::Relaxed)
    }

    #[allow(dead_code)] // Until Fusion is joined.
    /// Who shows several models at work also counts what they cost, and is asked before each call.
    fn counts_money(&self) -> bool {
        self.shows_partner() || self.shows_council()
    }

    /// Gives a command its terminal, and at its end what it printed, in the way that Zed and the
    /// agents made for it use.
    fn in_terminal(&self, session: &str, update: &mut Value) {
        let Some(id) = update["toolCallId"].as_str().map(str::to_owned) else {
            return;
        };
        let key = (session.to_owned(), id.clone());
        let ended = matches!(update["status"].as_str(), Some("completed" | "failed"));
        if update["sessionUpdate"] == "tool_call" && update["name"] == "bash" {
            update["_meta"] = json!({"terminal_info": {"terminal_id": id}});
            lock(&self.open).insert(key);
        } else if ended && lock(&self.open).remove(&key) {
            // A failed one says its number at the end of the text.
            let code = (update["status"] == "completed").then_some(0);
            let printed = &update["content"][0]["content"]["text"];
            // That sentence is for the model. The person has just said no.
            let refused = |text: &str| code.is_none() && text == USER_DENIED;
            let printed = printed.as_str().filter(|text| !refused(text));
            update["_meta"] = json!({
                "terminal_output": {"terminal_id": id, "data": printed.unwrap_or_default()},
                "terminal_exit": {"terminal_id": id, "exit_code": code, "signal": null},
            });
        } else {
            return;
        }
        update["content"] = json!([{"type": "terminal", "terminalId": id}]);
    }

    /// What goes on just now: in the host's own line for it, otherwise as a thought.
    pub fn busy(&self, session: &str, doing: &Doing) {
        if !self.live.load(Ordering::Relaxed) {
            if !doing.said.is_empty() {
                self.text(session, "agent_thought_chunk", &doing.said);
            }
            return;
        }
        self.activity(session, &json!(doing.short));
        lock(&self.busy).insert(session.into());
    }

    /// Nothing goes on any more, also after a stop that brought no word.
    pub fn idle(&self, session: &str) {
        if lock(&self.busy).remove(session) {
            self.activity(session, &Value::Null);
        }
    }

    fn activity(&self, session: &str, now: &Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": {
                "sessionUpdate": "session_info_update", "_meta": {"kaidera/activity": now},
            }},
        }));
    }

    /// The chat gets shorter for the model, or is so now. A host with a row of its own for it shows
    /// that; for the others there are words.
    pub fn compaction(&self, session: &str, id: &str, status: &str, words: Option<(&str, &str)>) {
        if self.live.load(Ordering::Relaxed) {
            self.update(
                session,
                json!({"sessionUpdate": "compaction_update", "compactionId": id, "status": status}),
            );
        } else if let Some((kind, words)) = words
            && !self.order
        {
            self.text(session, kind, words);
        }
    }

    /// The person asked for it, so they read why it did not work.
    pub(crate) fn compaction_failed(&self, session: &str, id: &str, why: &str) {
        if self.live.load(Ordering::Relaxed) {
            self.update(
                session,
                json!({"sessionUpdate": "compaction_update", "compactionId": id, "status": "failed", "error": why}),
            );
        } else {
            self.notice(session, why);
        }
    }

    pub fn update(&self, session: &str, mut update: Value) {
        // What another account brings to all chats says nothing about this one.
        if update["sessionUpdate"] != "config_option_update" {
            self.idle(session);
        }
        if self.order {
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") => self.send(&json!({
                    "type": "text", "text": update["content"]["text"],
                })),
                Some("tool_call") => self.send(&json!({
                    "type": "tool_call", "id": update["toolCallId"],
                    "name": update.get("name").unwrap_or(&update["title"]), "arguments": update["rawInput"],
                })),
                _ => {}
            }
            return;
        }
        if self.shows_partner()
            && let Some(kept) = lock(&self.kept_updates).get_mut(session)
        {
            keep(kept, &update);
        }
        if self.terminals.load(Ordering::Relaxed) {
            self.in_terminal(session, &mut update);
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session, "update": update},
        }));
    }

    /// Keep what the person sees meanwhile, so that a reopened chat shows it in the same place.
    pub(crate) fn keep_updates<T>(
        &self,
        session: &str,
        work: impl FnOnce() -> T,
    ) -> (T, Vec<Value>) {
        if self.order || !self.shows_partner() {
            return (work(), Vec::new());
        }
        lock(&self.kept_updates).insert(session.to_owned(), Vec::new());
        let done = work();
        let kept = lock(&self.kept_updates).remove(session).unwrap_or_default();
        (done, kept)
    }

    pub fn tool_result(
        &self,
        session: &str,
        id: &str,
        ok: bool,
        refused: bool,
        text: &str,
        content: Vec<Value>,
    ) {
        if self.order {
            let mut event = json!({"type": "tool_result", "id": id, "ok": ok, "result": text});
            if refused {
                event["refused"] = json!(true);
            }
            self.send(&event);
        } else {
            self.update(
                session,
                json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": if ok { "completed" } else { "failed" },
                    "content": content,
                }),
            );
        }
    }

    /// One model call, for whoever counts what it cost: a notice in a chat, a line in an order.
    pub fn call_usage(
        &self,
        session: &str,
        purpose: &str,
        model: &str,
        provider_model: Option<String>,
        usage: (Usage, bool),
        cost: Option<f64>,
    ) {
        let (usage, estimated) = usage;
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let at = utc(now.map_or(0, |time| time.as_secs()));
        let mut call = json!({"id": unique(), "at": at, "model": model, "purpose": purpose});
        if estimated {
            call["estimated"] = json!(true);
        }
        if let Some(cost) = cost {
            call["cost"] = json!({"amount": cost, "currency": "USD"});
        }
        if self.order {
            let mut all = lock(&self.spent);
            if let Some(spent) = all.iter_mut().find(|spent| spent.model == model) {
                spent.calls += 1;
                spent.usage.add(usage);
                spent.cost = spent.cost.zip(cost).map(|(all, more)| all + more);
            } else {
                all.push(Spent {
                    model: model.to_owned(),
                    calls: 1,
                    usage,
                    cost,
                });
            }
            drop(all);
            call["type"] = json!("usage");
            call["usage"] = tokens(usage);
            self.send(&call);
            return;
        }
        call["providerModel"] = json!(provider_model);
        call["inputTokens"] = json!(usage.input);
        call["cachedReadTokens"] = json!(usage.cached_read);
        call["cachedWriteTokens"] = json!(usage.cached_write);
        call["outputTokens"] = json!(usage.output);
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "_kaidera/usage",
            "params": {"sessionId": session, "call": call},
        }));
    }

    /// What each model of this order has used, for its last line.
    pub(crate) fn spent(&self) -> Vec<Value> {
        let all = lock(&self.spent);
        let one = |spent: &Spent| {
            let mut line = tokens(spent.usage);
            line["model"] = json!(spent.model);
            line["calls"] = json!(spent.calls);
            if let Some(cost) = spent.cost {
                line["cost"] = json!({"amount": cost, "currency": "USD"});
            }
            line
        };
        all.iter().map(one).collect()
    }

    pub fn text(&self, session: &str, kind: &str, text: &str) {
        self.update(
            session,
            json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}),
        );
    }

    /// Something the person has to know: in the chat, or for an order in the host's log.
    pub fn tell(&self, session: &str, text: &str) {
        if self.order {
            log(text);
        } else {
            self.notice(session, text);
        }
    }

    pub fn notice(&self, session: &str, text: &str) {
        if !self.order {
            self.text(session, "agent_message_chunk", text);
        }
    }

    pub fn answered(&self, id: u64, message: Value) {
        if let Some(waiting) = lock(&self.waiting).remove(&id) {
            let _ = waiting.send(message);
        }
    }

    /// Ask the user. Anything but a clear yes is a no. `private` says that it is about something
    /// that may hold secrets.
    pub fn ask(
        &self,
        session: &str,
        call: Value,
        always: Option<&str>,
        project: bool,
        private: bool,
        cancel: &AtomicBool,
    ) -> Answer {
        // Full access asks a person nothing. A rule that the person wrote for a guard is the one
        // thing that still does: it is a decision they took for every mode.
        let ruled = call[PERSONS_RULE] == true;
        if !ruled && self.host.as_ref().is_some_and(Host::full_access) {
            return if cancel.load(Ordering::Relaxed) {
                Answer::No
            } else {
                Answer::Once
            };
        }
        let mut options = vec![json!({"optionId": "once", "name": "Allow", "kind": "allow_once"})];
        if let Some(what) = always {
            let name = format!("Always in this chat: {what}");
            options.push(json!({"optionId": "always", "name": name, "kind": "allow_always"}));
        }
        if project {
            options.push(json!({
                "optionId": "project",
                "name": "Always in this project: this exact command, even after files change",
                "kind": "allow_always",
            }));
        }
        options.push(json!({"optionId": "no", "name": "Do not allow", "kind": "reject_once"}));
        let mut params = json!({"sessionId": session, "toolCall": call, "options": options});
        if private {
            params["_meta"] = json!({PRIVATE: true});
        }
        let answer = self.request("session/request_permission", params, None, cancel);
        // Stop came with or before the answer.
        if cancel.load(Ordering::Relaxed) {
            return Answer::No;
        }
        let outcome = &answer["result"]["outcome"];
        match (outcome["outcome"].as_str(), outcome["optionId"].as_str()) {
            (Some("selected"), Some("once")) => Answer::Once,
            (Some("selected"), Some("always")) if always.is_some() => Answer::Always,
            (Some("selected"), Some("project")) if project => Answer::Project,
            _ => Answer::No,
        }
    }

    /// Ask the host and wait for its whole answer. Null: none came in time, or the person stopped.
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        end: Option<Instant>,
        cancel: &AtomicBool,
    ) -> Value {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel();
        lock(&self.waiting).insert(id, sender);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let answer = loop {
            match receiver.recv_timeout(POLL) {
                Ok(message) => break message,
                Err(RecvTimeoutError::Timeout)
                    if !cancel.load(Ordering::Relaxed)
                        && end.is_none_or(|end| Instant::now() < end) => {}
                Err(_) => break Value::Null,
            }
        };
        lock(&self.waiting).remove(&id);
        answer
    }
}

/// Marks a question about something that may hold secrets, so that an app that says yes by itself can
/// say no to this one.
const PRIVATE: &str = "kaidera/private";
/// Marks a question of a guard rule that neither KOS nor NUVO brought: it is asked in every mode.
const PERSONS_RULE: &str = "kaidera/rule";

/// The person has said yes to their rule: what else the same action would ask is not asked twice
/// under Full access.
pub(crate) fn rule_answered(call: &mut Value) {
    if let Some(fields) = call.as_object_mut() {
        fields.remove(PERSONS_RULE);
    }
}

/// The name of the rule, when the words are those of a rule that comes with KOS.
pub(crate) fn default_rule(reason: &str) -> Option<&str> {
    reason
        .strip_prefix("The rule \"")
        .and_then(|rest| rest.split_once('"'))
        .filter(|(_, after)| after.starts_with(" of the Default needs a person's yes"))
        .map(|(name, _)| name)
}

/// Put the words of a guard into a question.
pub(crate) fn guarded(call: &mut Value, reason: &str) {
    let title = call["title"].as_str().unwrap_or_default();
    call["title"] = json!(format!("{title} — Guard: {reason}"));
    // The guard of KOS names the rules that come with it "of the Default", a rule of a project
    // by the project's name. Words of another guard are the computer owner's own.
    if default_rule(reason).is_none() {
        call[PERSONS_RULE] = json!(true);
    }
}
/// How long the host may take to say whether one more request may go out.
const ALLOW: Duration = Duration::from_secs(10);

/// Asks the host before each request when several models work together: it knows the prices and
/// what is left. An open council always asks.
pub(crate) struct Allowance<'a> {
    pub client: &'a Client,
    pub session: &'a str,
    pub cancel: &'a AtomicBool,
}

impl Gate for Allowance<'_> {
    /// The error has `data["reason"]`: "budget" when the money for everybody is used up, else
    /// "refused" for this model alone.
    fn allow(&self, model: &str, purpose: &str) -> Result<Option<f64>, RequestError> {
        if purpose != "council" && !self.client.counts_money() {
            return Ok(None);
        }
        let answer = self.client.request(
            "_kaidera/allow",
            json!({"sessionId": self.session, "model": model, "purpose": purpose}),
            Some(Instant::now() + ALLOW),
            self.cancel,
        );
        let result = &answer["result"];
        if result["allow"] == json!(true)
            && (purpose != "council" || !self.cancel.load(Ordering::Relaxed))
        {
            let left = result["usdLeft"].as_f64().filter(|left| left.is_finite());
            return match left {
                Some(left) if left <= 0.0 => Err(RequestError::money_used()),
                _ => Ok(left),
            };
        }
        let said = result["message"].as_str().filter(|said| !said.is_empty());
        let budget = result["reason"] == json!("budget");
        if budget && said.is_none() {
            return Err(RequestError::money_used());
        }
        let mut error = RequestError::from(
            said.unwrap_or("The app did not answer whether this model may go on."),
        );
        error.data = Some(json!({"reason": if budget { "budget" } else { "refused" }}).into());
        Err(error)
    }
}

/// A line for the log of the host. Nobody may be reading there, and that holds nothing up.
pub(crate) fn log(text: &str) {
    let line = format!("{}\n", text.trim_end());
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = std::io::stderr().write_all(line.as_bytes());
        let _ = done.send(());
    });
    let _ = wait.recv_timeout(std::time::Duration::from_millis(200));
}

/// Seconds since 1970 as RFC 3339 in UTC. The calendar part is Howard Hinnant's civil_from_days.
pub(crate) fn utc(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Counted from 1 March of the year 0, so that a leap day is the last day of a year.
    let days = days + 719_468;
    let (era, of_era) = (days / 146_097, days % 146_097);
    let year_of_era = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let march = (5 * of_year + 2) / 153;
    let day = of_year - (153 * march + 2) / 5 + 1;
    let month = if march < 10 { march + 3 } else { march - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    let (hour, minute, second) = (rest / 3600, rest % 3600 / 60, rest % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// The commands and the words of the model, its pieces as one text.
fn keep(kept: &mut Vec<Value>, update: &Value) {
    match update["sessionUpdate"].as_str() {
        Some("tool_call" | "tool_call_update") => {}
        Some("agent_message_chunk") => {
            if let Some(last) = kept.last_mut()
                && last["sessionUpdate"] == update["sessionUpdate"]
                && let Value::String(text) = &mut last["content"]["text"]
            {
                text.push_str(update["content"]["text"].as_str().unwrap_or_default());
                return;
            }
        }
        _ => return,
    }
    kept.push(update.clone());
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[derive(Clone, Default)]
    struct Wire(Arc<Mutex<Vec<u8>>>);

    impl Write for Wire {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn name_chat_cleans_limits_and_marks_each_update() {
        let wire = Wire::default();
        let client = Client::new(Box::new(wire.clone()));
        assert!(!client.name_chat("s", " \n\u{0}\t"));
        assert!(client.name_chat("s", "  two\t\u{0} words \n"));
        assert!(client.name_chat("s", &"é".repeat(201)));
        let bytes = lock(&wire.0);
        let messages: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(messages.len(), 2);
        let first = &messages[0]["params"]["update"];
        let second = &messages[1]["params"]["update"];
        assert_eq!(first["sessionUpdate"], "session_info_update");
        assert_eq!(first["title"], "two words");
        assert_eq!(second["title"], "é".repeat(200));
        assert!(
            !first["_meta"]["kaidera"]["rename"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        assert_ne!(
            first["_meta"]["kaidera"]["rename"],
            second["_meta"]["kaidera"]["rename"]
        );
    }

    /// A sum that leaves out a call without a price would look like the whole cost.
    #[test]
    fn an_order_adds_up_what_each_model_used() {
        let client = Client::for_order(Box::new(std::io::sink()));
        let call = |model: &str, input, cached_read, cost| {
            let usage = Usage {
                input,
                output: 1,
                cached_read,
                cached_write: 2,
            };
            client.call_usage("order", "answer", model, None, (usage, false), cost);
        };
        call("a/one", 100, 40, Some(0.25));
        call("b/two", 7, 0, Some(1.0));
        call("a/one", 200, 60, Some(0.5));
        call("b/two", 8, 0, None);
        call("b/two", 9, 0, Some(1.0));
        assert_eq!(
            client.spent(),
            [
                json!({"model": "a/one", "calls": 2, "input_tokens": 300, "cached_input_tokens": 100,
                    "output_tokens": 2, "cached_write_tokens": 4, "cost": {"amount": 0.75, "currency": "USD"}}),
                json!({"model": "b/two", "calls": 3, "input_tokens": 24, "cached_input_tokens": 0,
                    "output_tokens": 3, "cached_write_tokens": 6}),
            ]
        );
    }

    #[test]
    fn what_a_partner_said_and_did_is_kept_in_its_order() {
        let client = Client::new(Box::new(std::io::sink()));
        client.meet(&json!({"clientCapabilities": {"_meta": {"kaidera/partner": true}}}));
        let say = |text| client.text("chat", "agent_message_chunk", text);
        say("before");
        let ((), kept) = client.keep_updates("chat", || {
            say("Now ");
            say("the fix.");
            client.text("chat", "agent_thought_chunk", "a thought");
            client.text("another", "agent_message_chunk", "of another chat");
            client.update(
                "chat",
                json!({"sessionUpdate": "tool_call", "toolCallId": "1"}),
            );
            say("Done.");
        });
        say("after");
        let kept: Vec<_> = kept
            .iter()
            .map(|update| update["content"]["text"].as_str().unwrap_or("a call"))
            .collect();
        assert_eq!(kept, ["Now the fix.", "a call", "Done."]);
    }

    #[test]
    fn nothing_left_is_a_no() {
        for amount in [json!(0), json!(-0.1)] {
            let stop = AtomicBool::new(false);
            let wire = Wire::default();
            let client = Client::new(Box::new(wire.clone()));
            client.meet(&json!({"clientCapabilities": {"_meta": {"kaidera/partner": true}}}));
            let gate = Allowance {
                client: &client,
                session: "s",
                cancel: &stop,
            };
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    for _ in 0..100 {
                        if !lock(&wire.0).is_empty() {
                            client
                                .answered(1, json!({"result": {"allow": true, "usdLeft": amount}}));
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                gate.allow("a/one", "answer")
            });
            let error = result.unwrap_err();
            assert_eq!(error.message, "The money for this message is used up.");
            assert_eq!(error.data.unwrap()["reason"], "budget");
        }
    }

    #[test]
    fn the_limit_is_optional_and_must_be_a_number() {
        for (value, expected) in [
            (json!(0.42), Some(0.42)),
            (json!("0.42"), None),
            (Value::Null, None),
        ] {
            let stop = AtomicBool::new(false);
            let wire = Wire::default();
            let client = Client::new(Box::new(wire.clone()));
            client.meet(&json!({"clientCapabilities": {"_meta": {"kaidera/partner": true}}}));
            let gate = Allowance {
                client: &client,
                session: "s",
                cancel: &stop,
            };
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    for _ in 0..100 {
                        if !lock(&wire.0).is_empty() {
                            client
                                .answered(1, json!({"result": {"allow": true, "usdLeft": value}}));
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                gate.allow("a/one", "answer")
            });
            assert_eq!(result.unwrap(), expected);
        }
    }

    #[test]
    fn a_request_goes_out_only_after_a_clear_yes() {
        let stop = AtomicBool::new(false);
        let asked = |can: Value, answer: Value| {
            let wire = Wire::default();
            let client = Client::new(Box::new(wire.clone()));
            client.meet(&json!({"clientCapabilities": {"_meta": can}}));
            let gate = Allowance {
                client: &client,
                session: "s",
                cancel: &stop,
            };
            let said = std::thread::scope(|scope| {
                scope.spawn(|| {
                    // The question is there before its answer.
                    for _ in 0..100 {
                        if !lock(&wire.0).is_empty() {
                            client.answered(1, answer.clone());
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                gate.allow("a/one", "check")
            });
            let sent = String::from_utf8(lock(&wire.0).clone()).unwrap();
            (said, sent)
        };
        let fusion = || json!({"kaidera/partner": true});
        let (said, sent) = asked(fusion(), json!({"result": {"allow": true}}));
        assert!(said.is_ok());
        let sent: Value = serde_json::from_str(&sent).unwrap();
        assert_eq!(sent["method"], "_kaidera/allow");
        let asks = json!({"sessionId": "s", "model": "a/one", "purpose": "check"});
        assert_eq!(sent["params"], asks);
        let used_up = json!({"allow": false, "reason": "budget", "message": "All used."});
        for (answer, message, reason) in [
            (json!({"result": used_up}), "All used.", "budget"),
            (
                json!({"result": {"allow": "true"}}),
                "The app did not",
                "refused",
            ),
            (
                json!({"error": {"message": "no"}}),
                "The app did not",
                "refused",
            ),
        ] {
            let said = asked(fusion(), answer).0.unwrap_err();
            assert!(said.message.starts_with(message), "{}", said.message);
            assert_eq!(said.data.unwrap()["reason"], reason);
        }
        // A host that cannot count is not asked.
        let (said, sent) = asked(json!({}), Value::Null);
        assert!(said.is_ok() && sent.is_empty());
    }

    #[test]
    fn what_goes_on_stands_in_the_hosts_line_only_while_it_lasts() {
        let shown = |can: Value, said: &str| {
            let doing = Doing {
                short: "Waiting".into(),
                said: said.into(),
            };
            let wire = Wire::default();
            let client = Client::new(Box::new(wire.clone()));
            client.meet(&json!({"clientCapabilities": can}));
            client.busy("a", &doing);
            client.text("b", "agent_message_chunk", "other chat");
            client.text("a", "agent_message_chunk", "one");
            client.text("a", "agent_message_chunk", "two");
            let sent = String::from_utf8(lock(&wire.0).clone()).unwrap();
            sent.lines()
                .map(|line| {
                    let params = serde_json::from_str::<Value>(line).unwrap()["params"].take();
                    let update = &params["update"];
                    let what = match &update["content"]["text"] {
                        Value::Null => update["_meta"]["kaidera/activity"].to_string(),
                        text => format!("{}:{text}", update["sessionUpdate"]),
                    };
                    format!("{}:{what}", params["sessionId"].as_str().unwrap())
                })
                .collect::<Vec<_>>()
                .join(" ")
                .replace('"', "")
        };
        // A stop before the first word clears it too, once.
        let wire = Wire::default();
        let client = Client::new(Box::new(wire.clone()));
        client.meet(&json!({"clientCapabilities": {"_meta": {"kaidera/activity": true}}}));
        client.busy(
            "a",
            &Doing {
                short: "Waiting".into(),
                said: String::new(),
            },
        );
        let ends = || {
            let sent = String::from_utf8(lock(&wire.0).clone()).unwrap();
            sent.matches("\"kaidera/activity\":null").count()
        };
        // Another account came: the menu of every chat is new, and this one still waits.
        client.update("a", json!({"sessionUpdate": "config_option_update"}));
        assert_eq!(ends(), 0);
        client.idle("a");
        client.idle("a");
        assert_eq!(ends(), 1);
        let words =
            "b:agent_message_chunk:other chat a:agent_message_chunk:one a:agent_message_chunk:two";
        let (first, rest) = words.split_once(" a:").unwrap();
        assert_eq!(
            shown(json!({"_meta": {"kaidera/activity": true}}), ""),
            format!("a:Waiting {first} a:null a:{rest}")
        );
        for can in [Value::Null, json!({"_meta": {"kaidera/activity": 1}})] {
            assert_eq!(
                shown(can, "NUVO waits.\n"),
                format!("a:agent_thought_chunk:NUVO waits.\\n {words}")
            );
        }
        assert_eq!(shown(Value::Null, ""), words);
    }

    /// Orders have no chat title; a rename is dropped without a word.
    #[test]
    fn an_order_never_hears_a_new_chat_name() {
        let wire = Wire::default();
        let client = Client::for_order(Box::new(wire.clone()));
        assert!(
            client.name_chat("s", "a good name"),
            "the name itself is fine and accepted"
        );
        assert!(
            lock(&wire.0).is_empty(),
            "today orders drop renames; if this changes, decide what the order log should show"
        );
        // The wire works: ordinary text does reach the order.
        client.text("s", "agent_message_chunk", "hello");
        let sent = String::from_utf8(lock(&wire.0).clone()).unwrap();
        let sent: Value = serde_json::from_str(sent.trim()).unwrap();
        assert_eq!(
            sent,
            json!({"type": "text", "text": "hello"}),
            "only the rename was dropped, not everything"
        );
    }

    #[test]
    fn a_time_is_written_in_utc() {
        for (seconds, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_827_696, "2000-02-29T12:34:56Z"),
            (1_798_761_599, "2026-12-31T23:59:59Z"),
            (1_798_761_600, "2027-01-01T00:00:00Z"),
            (4_107_542_400, "2100-03-01T00:00:00Z"),
        ] {
            assert_eq!(utc(seconds), text);
        }
    }
}

#[cfg(test)]
mod guard_words {
    use super::*;

    #[test]
    fn under_full_access_only_a_persons_own_rule_asks() {
        let ruled = |reason: &str| {
            let mut call = json!({"title": "git push"});
            guarded(&mut call, reason);
            assert_eq!(call["title"], format!("git push — Guard: {reason}"));
            call[PERSONS_RULE] == true
        };
        // The words of native/kaidera-guard in KOS.
        assert!(!ruled(
            "The rule \"main\" of the Default needs a person's yes: Nobody pushes main."
        ));
        assert!(ruled(
            "The rule \"send\" of orchard needs a person's yes: Nothing goes out."
        ));
        assert!(ruled("because"));
        assert!(ruled(
            "The rule \"x\" of orchard needs a person's yes: unlike \"y\" of the Default needs a person's yes."
        ));
        // What the command says is not what the guard says.
        let call = json!({"title": "echo ' — Guard: x'"});
        assert!(call[PERSONS_RULE] != true);
    }
}
