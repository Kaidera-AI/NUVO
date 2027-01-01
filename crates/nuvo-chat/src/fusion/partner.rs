// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The second model of a chat. It has a conversation of its own, as long as the chat. And how the
//! two models are asked, step by step.

use std::{
    fs::File,
    io::sink,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Answered, Job, NOT_NEEDED, Pair, PartnerStopped, Said, Who, World, clip,
    copy::Copy,
    keep::{self, Change, Keep, Mark, NO_OFFER, Refused},
    note,
    steps::{Step, Steps, Unchecked},
    twice::{Seen, Tests},
};
use crate::{
    agent::{Around, Chat, Ended, HALTED, Joint, Progress, Steering, filtered},
    client::{Allowance, Client, Doing, POLL, lock, log},
    config::Config,
    lanes::{Lane, lane},
    model::{Access, Gate, RequestError, Role, unique},
    options::Selection,
    sandbox::{OrderSecrets, Sandbox},
    shell::collect_background,
    store::{Call, Item, Store},
    tools::{Done, May, own_form},
};

/// The partner may take so long for one answer of its own. Its commands have their own limits.
pub(super) const LIMIT: Duration = Duration::from_secs(5 * 60);
const TOO_LONG: &str = "It needed more than five minutes for one answer.";

#[cfg(test)]
mod history_tests {
    use super::*;

    #[test]
    fn partner_sends_no_request_after_the_leader_is_filtered_during_a_read() {
        filtered_while_the_other_reads(Who::Leader);
    }

    #[test]
    fn leader_sends_no_request_after_the_partner_is_filtered_during_a_read() {
        filtered_while_the_other_reads(Who::Partner);
    }

    fn filtered_while_the_other_reads(who: Who) {
        use std::io::{self, Write};

        struct OnWrite<F>(F, Vec<u8>);
        impl<F: FnMut(Value)> Write for OnWrite<F> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.1.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                (self.0)(serde_json::from_slice(&self.1).unwrap());
                self.1.clear();
                Ok(())
            }
        }

        let (reading, read) = mpsc::channel();
        let (filtered, saved) = mpsc::channel();
        let (stopped, _) = super::super::tests::stand_in_with(
            vec![json!({"finish_reason": "content_filter"})],
            move |answer| {
                read.recv_timeout(Duration::from_secs(5)).unwrap();
                answer
            },
        );
        let (reads, requests) = super::super::tests::stand_in_with(
            vec![
                json!({"name": "read", "arguments": {"path": "fixture.txt"}}),
                json!("second response"),
            ],
            |answer| answer,
        );
        let (first, second) = match who {
            Who::Leader => (stopped, reads),
            Who::Partner => (reads, stopped),
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("fixture.txt"), "fixture").unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let selection = |account, url| {
            let mut registry = config.accounts.read();
            registry
                .set(&json!({
                    "providerId": account, "label": account, "baseUrl": url, "headers": {},
                    "models": [{"id": "fixture", "label": "Fixture", "format": "openai-chat-completions"}],
                }))
                .unwrap();
            registry.partner(&format!("{account}/fixture")).unwrap()
        };
        let pair = Pair {
            leader: selection("first", first),
            partner: selection("second", second),
            way: super::super::Way::Full,
        };
        let client = Client::new(Box::new(sink()));
        let (mut leader, _) =
            Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        let steering = leader.steering();
        leader
            .take(Item::user("fixture".into()), &steering)
            .unwrap();
        let cancel = AtomicBool::new(false);
        let mut scene = Scene::new(
            &config, &client, &pair, &leader.id, &cancel, &steering, LIMIT,
        );
        let mut reading = Some(reading);
        scene.nobody = Client::for_order(Box::new(OnWrite(
            move |message: Value| {
                if message["type"] == "tool_call"
                    && let Some(reading) = reading.take()
                {
                    assert_eq!(message["name"], "read");
                    reading.send(()).unwrap();
                    saved.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            },
            Vec::new(),
        )));
        let mut partner = None;
        let mut both = Both::new(&scene, &mut leader, &mut partner);
        let stop = match who {
            Who::Leader => &scene.partner_stop,
            Who::Partner => &scene.leader_stop,
        };
        let ended = std::thread::scope(|scope| {
            scope.spawn(|| {
                let end = Instant::now() + Duration::from_secs(4);
                while !stop.load(Ordering::Acquire) && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(1));
                }
                filtered.send(()).unwrap();
            });
            super::super::message(&mut both, pair.way, true).unwrap()
        });
        assert_eq!(ended.reason, "refusal");
        assert_eq!(lock(&requests).len(), 1);
        let row = &both.steps.list[1 - who as usize];
        assert!(row.text.contains("no longer needed"), "{}", row.text);
    }

    #[test]
    fn partner_forgets_a_turn_filtered_after_hearing_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let (mut leader, _) =
            Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        leader.add(Item::user("earlier-fixture".into())).unwrap();
        leader
            .add(Item::Assistant {
                text: "answer-fixture".into(),
                calls: Vec::new(),
                reasoning: None,
            })
            .unwrap();
        leader
            .add(Item::user("filter-input-fixture".into()))
            .unwrap();
        let selection = Selection {
            model: "fixture".into(),
            effort: None,
            auto: None,
        };
        let pair = Pair {
            leader: selection.clone(),
            partner: selection,
            way: super::super::Way::Check,
        };
        let client = Client::new(Box::new(sink()));
        let cancel = AtomicBool::new(false);
        let steering = leader.steering();
        let scene = Scene::new(
            &config, &client, &pair, &leader.id, &cancel, &steering, LIMIT,
        );
        let mut partner = None;
        let mut both = Both::new(&scene, &mut leader, &mut partner);
        both.wake().unwrap();
        both.chat
            .add(Item::Note {
                text: "filter-marker-fixture".into(),
                declined: Some(crate::store::Declined {
                    from: 2,
                    place: String::new(),
                    model: String::new(),
                    notice: None,
                    words: None,
                    details: String::new(),
                }),
            })
            .unwrap();
        both.finish(Ok(("refusal", Who::Leader))).unwrap();
        let mut partner = partner.unwrap();
        let saved = partner.chat.store.as_ref().unwrap().load().unwrap();
        let visible = crate::compaction::visible(&saved);
        let before =
            serde_json::to_string(&visible.iter().map(|(_, _, item)| item).collect::<Vec<_>>())
                .unwrap();
        assert!(before.contains("earlier-fixture"));
        assert!(!before.contains("filter-input-fixture"));
        leader.add(Item::user("later-fixture".into())).unwrap();
        partner.hear(&leader, 4, &str::to_owned).unwrap();
        let next = serde_json::to_string(
            &partner
                .chat
                .readable()
                .map(|(_, item)| item)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert!(next.contains("earlier-fixture"));
        assert!(next.contains("filter-marker-fixture"));
        assert!(next.contains("later-fixture"));
        assert!(!next.contains("filter-input-fixture"));
    }

    #[test]
    fn partner_does_not_hear_a_stopped_turn() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            home: dir.path().join("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let (mut leader, _) =
            Chat::open(&config, dir.path().canonicalize().unwrap(), None).unwrap();
        leader.items = vec![
            Item::user("earlier fixture".into()),
            Item::user("stopped fixture".into()),
            Item::Note {
                text: String::new(),
                declined: Some(crate::store::Declined {
                    from: 1,
                    place: String::new(),
                    model: String::new(),
                    notice: None,
                    words: None,
                    details: String::new(),
                }),
            },
            Item::user("later fixture".into()),
        ];
        let chat = leader
            .beside(&config, "partner".into(), vec![], None)
            .unwrap();
        let mut partner = Partner { chat, heard: 0 };
        partner.hear(&leader, 3, &str::to_owned).unwrap();
        let heard = serde_json::to_string(&partner.chat.items).unwrap();
        assert!(heard.contains("earlier fixture"));
        assert!(heard.contains("later fixture"));
        assert!(!heard.contains("stopped fixture"));
        assert_eq!(partner.heard, leader.place());
    }

    #[test]
    fn a_stopped_diff_is_saved_before_the_chat_can_be_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&folder).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&folder)
                .status()
                .unwrap()
                .success()
        );
        let config = Config {
            home: folder.with_file_name("state"),
            accounts: crate::options::Accounts::for_host(),
            emx_file: None,
            cortex: None,
        };
        let selection = Selection {
            model: "fixture".into(),
            effort: None,
            auto: None,
        };
        let pair = Pair {
            leader: selection.clone(),
            partner: selection,
            way: super::super::Way::Check,
        };
        let client = Client::new(Box::new(sink()));
        let cancel = go();
        let (mut chat, _) = Chat::open(&config, folder.clone(), None).unwrap();
        let id = chat.id.clone();
        let steering = chat.steering();
        chat.take(Item::user("fixture".into()), &steering).unwrap();
        {
            let scene = Scene::new(&config, &client, &pair, &id, &cancel, &steering, LIMIT);
            let mut partner = None;
            let mut both = Both::new(&scene, &mut chat, &mut partner);
            let keep = both.keep.as_mut().unwrap();
            keep.before_call(soon(), &cancel);
            std::fs::write(folder.join("one.txt"), "first change\n").unwrap();
            std::fs::write(folder.join("two.txt"), "second change\n").unwrap();
            keep.after_call(soon(), &cancel);
            both.facts[0].touched = true;
            cancel.store(true, Ordering::Relaxed);
            both.keep_unchecked(None);
        }
        drop(chat);
        let (mut chat, _) = Chat::open(&config, folder, Some(&id)).unwrap();
        let mut partner = None;
        let cancel = go();
        let steering = chat.steering();
        let scene = Scene::new(&config, &client, &pair, &id, &cancel, &steering, LIMIT);
        let mut both = Both::new(&scene, &mut chat, &mut partner);
        assert!(both.change().is_none());
        let saved = serde_json::to_string(both.earlier()).unwrap();
        for text in ["one.txt", "two.txt", "+first change", "+second change"] {
            assert!(saved.contains(text), "{text}");
        }
        both.clear_unchecked();
        assert!(Unchecked::open(both.chat.store.as_ref()).is_empty());
    }
}
/// How long NUVO works on the files of the project at a time.
const FILES: Duration = Duration::from_secs(30);
const NO_LIST: &str = "NUVO could not look for private files in this project.";
/// How long it may take to keep the change of a message that ends without a check.
const AT_THE_END: Duration = Duration::from_secs(2);
/// The most of a change that the other model reads at once, in bytes.
const DIFF: usize = 48 * 1024;
/// So much of what was said before the partner came along.
const BEFORE: usize = 8_000;

const IN_COPY: &str = "Write and run tests for what the task asks. You work in a copy that is thrown away: write files with bash, not with write or edit.";
const LOOKS: &str =
    "You can only read here. Say what could not be tested, and judge by what you read.";
const NO_DIFF: &str = "NUVO could not make a list of the changes. Look with git status and git diff, and read the files.";
const NO_COPIES: &str = "NUVO has no copy of the files as they were at the start.";
/// Said to the person once when the copies failed because NUVO's disk is full.
const NO_COPIES_ON_A_FULL_DISK: &str = "NUVO keeps no copy of the files as they were at the start, so the other result cannot be taken over this time. The work goes on.";
/// For the model whose work it is, and for the other one.
const TOOK: [&str; 2] = [
    "The person took the other result of the last message. The files are now as you left them.",
    "The person took the other result of the last message. The files are now as the other model left them.",
];

/// The second model of a chat.
pub(crate) struct Partner {
    pub chat: Chat,
    /// It knows so many items of the person's chat.
    heard: usize,
}

impl Partner {
    /// Its conversation is saved beside the chat and goes on where it was.
    fn open(config: &Config, leader: &Chat, model: &Selection) -> Result<Self, String> {
        let id = format!("{}-partner", leader.id);
        let (mut items, mut heard, mut saved) = (Vec::new(), 0, None);
        if leader.store.is_some() {
            let store = Store::open(&config.home, &id)?;
            let held: File = store.hold()?;
            if store.remembered::<Selection>("model").is_some() {
                items = store.load()?;
                heard = store.remembered("heard").unwrap_or_default();
            }
            store.remember("model", model)?;
            saved = Some((store, held));
        }
        Ok(Self {
            chat: leader.beside(config, id, items, saved)?,
            heard,
        })
    }

    /// Every message of the person reaches it once. What was said before this message, while it
    /// was not there, stands in one note.
    fn hear(
        &mut self,
        leader: &Chat,
        began: usize,
        clean: &dyn Fn(&str) -> String,
    ) -> Result<(), String> {
        let (mut before, mut answer, mut now) = (Vec::new(), None, Vec::new());
        for (at, item) in leader.readable().filter(|(at, _)| *at >= self.heard) {
            match item {
                Item::User { .. } if at >= began => now.push(item.clone()),
                Item::User { text, .. } => {
                    before.extend(answer.take().map(|text| json!({"answer": text})));
                    before.push(json!({"person": clip(&clean(text), super::PAGE)}));
                }
                Item::Assistant { text, calls, .. } if at < began && calls.is_empty() => {
                    answer = Some(clip(&clean(text), super::PAGE));
                }
                Item::Note { text, .. }
                    if let Some(at) = TOOK
                        .iter()
                        .position(|words| *text == note(words, Value::Null)) =>
                {
                    before.push(json!({"nuvo": TOOK[1 - at]}));
                }
                _ => {}
            }
        }
        before.extend(answer.map(|text| json!({"answer": text})));
        let mut room = BEFORE;
        let fit = before.iter().rev().take_while(|said| {
            let size = said.to_string().len();
            let fits = size <= room;
            room = room.saturating_sub(size);
            fits
        });
        let before = before[before.len() - fit.count()..].to_vec();
        if !before.is_empty() {
            let words = "This was said last in the chat with the person, oldest first. It is only for you to know.";
            self.chat.note(note(words, json!({"said": before})))?;
        }
        self.chat.settle()?;
        for item in now {
            self.chat.add(item)?;
        }
        self.knows(leader.place())
    }

    fn knows(&mut self, heard: usize) -> Result<(), String> {
        if self.heard != heard {
            self.heard = heard;
            if let Some(store) = &self.chat.store {
                store.remember("heard", &heard)?;
            }
        }
        Ok(())
    }
}

/// What stays the same during one message.
pub(super) struct Scene<'a> {
    config: &'a Config,
    /// Without Cortex and the team's rules, for the partner.
    plain: Config,
    client: &'a Client,
    /// Nobody reads here what a model says, and nobody is asked: the answer is always no.
    unread: Client,
    nobody: Client,
    pair: &'a Pair,
    /// As the person knows the two.
    names: [String; 2],
    session: String,
    cancel: &'a AtomicBool,
    partner_stop: AtomicBool,
    leader_stop: AtomicBool,
    steering: &'a Steering,
    limit: Duration,
}

impl<'a> Scene<'a> {
    pub(super) fn new(
        config: &'a Config,
        client: &'a Client,
        pair: &'a Pair,
        session: &str,
        cancel: &'a AtomicBool,
        steering: &'a Steering,
        limit: Duration,
    ) -> Self {
        let registry = config.accounts.read();
        let name = |model: &Selection| {
            let options = registry.options(Some(model));
            let mut offered = options[0]["options"].as_array().into_iter().flatten();
            let named = offered.find(|one| one["value"] == model.model);
            let name = named.and_then(|one| one["name"].as_str());
            registry.redact(name.unwrap_or(&model.model).to_owned())
        };
        Self {
            config,
            plain: Config {
                cortex: None,
                emx_file: None,
                ..config.clone()
            },
            client,
            unread: Client::new(Box::new(sink())),
            nobody: Client::for_order(Box::new(sink())),
            pair,
            names: [name(&pair.leader), name(&pair.partner)],
            session: session.to_owned(),
            cancel,
            partner_stop: AtomicBool::new(false),
            leader_stop: AtomicBool::new(false),
            steering,
            limit,
        }
    }

    fn model(&self, who: Who) -> &Selection {
        match who {
            Who::Leader => &self.pair.leader,
            Who::Partner => &self.pair.partner,
        }
    }

    fn clean(&self, text: &str) -> String {
        self.config.accounts.redact(text.to_owned())
    }

    /// Hands that only look: no row, no question, no file.
    fn looking(&self) -> Hands<'_> {
        Hands {
            client: &self.nobody,
            shows: false,
            page: true,
            keep: None,
            facts: None,
            leader: None,
            stops: false,
            twice: None,
            inside: false,
        }
    }

    fn shell_ended(&self, who: Who, chat: &mut Chat, commands: Vec<String>, copy: bool) {
        let mut names = Vec::new();
        collect_background(&mut names, commands, self.config);
        if names.is_empty() {
            return;
        }
        let reason = if copy {
            "NUVO discarded the check's copy and stopped these background programs."
        } else {
            "NUVO ended your shell and stopped these background programs."
        };
        let _ = chat.note(note(reason, json!({ "commands": names })));
        if self.client.is_order() {
            collect_background(&mut chat.tools.ended_background, names, self.config);
        } else {
            chat.later(
                self.client,
                format!(
                    "NUVO stopped background programs started by {}.\n- {}",
                    self.names[who as usize],
                    names.join("\n- ")
                ),
            );
        }
    }

    /// One step of one model: its answer without the keys of the accounts.
    fn step(
        &self,
        who: Who,
        step: &'static str,
        chat: &mut Chat,
        progress: &mut Progress,
        hands: &mut Hands<'_>,
        note: Option<&str>,
    ) -> Answered {
        if let Some(note) = note {
            chat.note(note.to_owned())?;
        }
        let stop = match who {
            Who::Leader => &self.leader_stop,
            Who::Partner => &self.partner_stop,
        };
        let time = (who == Who::Partner).then_some(self.limit);
        let page = hands.page;
        let (client, shows) = (hands.client, hands.shows);
        let until = Mutex::new(time.filter(|_| page).map(|time| Instant::now() + time));
        let gate = Clock {
            host: Allowance {
                client: self.client,
                session: &self.session,
                cancel: stop,
            },
            time,
            until: &until,
        };
        let mut hands = Timed {
            hands,
            until: &until,
            page,
        };
        let access = Access {
            accounts: &self.config.accounts,
            selection: Some(self.model(who)),
            host: Some((self.client, &self.session)),
            role: Role::Worker,
            gate: Some(&gate),
            step,
        };
        let own = chat.steering();
        let (config, steering) = match who {
            Who::Leader => (self.config, self.steering),
            // What the person writes goes to the leading model's chat first.
            Who::Partner => (&self.plain, &own),
        };
        let (ended, timed_out) = std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            let until = &until;
            let watcher = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    while wait.recv_timeout(POLL) == Err(RecvTimeoutError::Timeout) {
                        let over = lock(until).is_some_and(|until| Instant::now() >= until);
                        if over || self.cancel.load(Ordering::Relaxed) {
                            return !stop.swap(true, Ordering::AcqRel) && over;
                        }
                    }
                    false
                })
                .map_err(|_| "NUVO could not watch the time of this step.".to_owned())?;
            let ended = chat.run(
                config,
                if shows { self.client } else { &self.unread },
                stop,
                steering,
                &access,
                Some(Joint {
                    session: &self.session,
                    shows,
                    progress,
                    hands: client,
                    around: &mut hands,
                    stop_partner: (who == Who::Leader).then_some(&self.partner_stop),
                }),
            );
            drop(done);
            Ok::<_, RequestError>((ended, watcher.join().unwrap_or(false)))
        })?;
        if timed_out && !self.cancel.load(Ordering::Relaxed) {
            return Err(TOO_LONG.into());
        }
        if stop.load(Ordering::Acquire)
            && !self.cancel.load(Ordering::Relaxed)
            && match &ended {
                Ok(ended) => ended.reason != "refusal",
                Err(why) => !why.is_final(),
            }
        {
            return Ok(Said {
                text: String::new(),
                reason: NOT_NEEDED,
                test: None,
            });
        }
        let ended = ended.map_err(|mut why| {
            // A half answer, or a half summary of what was said: nobody reads it here.
            why.said.clear();
            why
        });
        let reason = ended?.reason;
        let said = Said {
            text: self.clean(chat.last_reply()),
            reason,
            test: hands.hands.twice.take().filter(|_| reason == HALTED),
        };
        match reason {
            "cancelled" | "end_turn" | HALTED => Ok(said),
            // A page that was cut off still helps.
            "max_tokens" if !shows && !said.text.trim().is_empty() => Ok(said),
            _ if who == Who::Leader && shows => Ok(said),
            "refusal" if who == Who::Leader => {
                self.client.notice(&self.session, &filtered(&chat.items));
                Ok(said)
            }
            "refusal" => {
                let mut stopped = chat.stopped.as_deref().cloned().unwrap_or_default();
                stopped.refused |= !stopped.is_final();
                let refused = if stopped.refused {
                    // What the model itself says stands in its answer, not in a field.
                    super::words_of_refusal(&said.text)
                } else {
                    String::new()
                };
                let why = format!(
                    "The provider declined to answer.{refused}{}",
                    stopped.sentence()
                );
                let model = &self.model(who).model;
                let mut why = RequestError::halted(self.clean(&why), model, &stopped);
                why.said = refused;
                Err(why)
            }
            reason => Err(format!("It could not finish its answer: {reason}.").into()),
        }
    }
}

/// Asks the app before each request, and gives the partner so long for one answer.
struct Clock<'a> {
    host: Allowance<'a>,
    time: Option<Duration>,
    until: &'a Mutex<Option<Instant>>,
}

impl Gate for Clock<'_> {
    fn allow(&self, model: &str, purpose: &str) -> Result<Option<f64>, RequestError> {
        if let Some(time) = self.time {
            lock(self.until).get_or_insert_with(|| Instant::now() + time);
        }
        let allowed = self.host.allow(model, purpose);
        if self.host.cancel.load(Ordering::Acquire) {
            return Err("Stopped.".into());
        }
        allowed
    }
}

/// What NUVO knows of the work of one model in this message.
#[derive(Default)]
struct Facts {
    tests: Tests,
    /// The last test that failed, and what it printed.
    failed: Option<(String, String)>,
    /// A call may have changed files.
    touched: bool,
}

/// What goes on around the calls of one step.
struct Hands<'a> {
    /// Who sees the rows of the tools and is asked.
    client: &'a Client,
    /// Whether the person sees this work.
    shows: bool,
    /// One page is the whole step, so the time runs also while it reads for it.
    page: bool,
    keep: Option<&'a mut Keep>,
    facts: Option<&'a mut Facts>,
    /// The chat of the person, while the partner works in the place of the leading model.
    leader: Option<(&'a mut Chat, &'a Steering)>,
    stops: bool,
    twice: Option<String>,
    /// A call is under way that can change files.
    inside: bool,
}

struct Timed<'a, 'b> {
    hands: &'a mut Hands<'b>,
    until: &'a Mutex<Option<Instant>>,
    page: bool,
}

impl Timed<'_, '_> {
    fn stop_clock(&self) {
        if !self.page {
            *lock(self.until) = None;
        }
    }
}

pub(crate) fn soon() -> Instant {
    Instant::now() + FILES
}

/// NUVO's own work with the files is finished also after a Stop: a gap in what it knows would keep
/// it from putting anything back.
pub(crate) fn go() -> AtomicBool {
    AtomicBool::new(false)
}

impl Around for Timed<'_, '_> {
    fn words(&mut self) -> Result<Vec<String>, String> {
        self.stop_clock();
        match &mut self.hands.leader {
            Some((chat, steering)) => chat.unread(steering),
            None => Ok(Vec::new()),
        }
    }

    fn before(&mut self, call: &Call) {
        self.stop_clock();
        self.hands.inside = can_change_files(call);
        if self.hands.inside
            && let Some(keep) = &mut self.hands.keep
        {
            keep.before_call(soon(), &go());
        }
    }

    fn after(&mut self, call: &Call, done: &Done) -> bool {
        let hands = &mut *self.hands;
        if std::mem::take(&mut hands.inside)
            && let Some(keep) = &mut hands.keep
        {
            keep.after_call(soon(), &go());
        }
        let Some(facts) = &mut hands.facts else {
            return false;
        };
        facts.touched |= done.may_have_changed_files;
        if let Some(ran) = &done.ran
            && let Some(code) = ran.code
        {
            let command = command(call);
            // How many tests stand there as red tells whether this one is a test and failed.
            let twice = facts.tests.ran(&ran.folder, &command, code);
            let red = |test: &Seen| !test.passed && command.contains(&test.command);
            if code != 0 && (twice.is_some() || facts.tests.seen().iter().any(red)) {
                let test = twice.clone().unwrap_or(command);
                facts.failed = Some((test, done.text.clone()));
            }
            hands.twice = hands.twice.take().or(twice);
        }
        hands.stops && hands.twice.is_some()
    }
}

/// Whether NUVO looks at the files before and after this call.
pub(crate) fn can_change_files(call: &Call) -> bool {
    match call.name.as_str() {
        "write" | "edit" | "mcp" => true,
        "bash" => lane(&command(call)) != Lane::Fast,
        _ => false,
    }
}

fn command(call: &Call) -> String {
    let input = serde_json::from_str::<Value>(&call.arguments).unwrap_or_default();
    own_form(&call.name, input)["command"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// Where a check works.
enum Bench {
    Copy(Box<Copy>),
    Look,
}

/// Both models of a chat at work on one message.
pub(super) struct Both<'a> {
    scene: &'a Scene<'a>,
    chat: &'a mut Chat,
    partner: &'a mut Option<Partner>,
    /// The partner has heard of this message.
    woken: bool,
    /// Of the leading model, then of the partner.
    progress: [Progress; 2],
    facts: [Facts; 2],
    steps: Steps,
    earlier: Unchecked,
    found_change: bool,
    keep: Option<Keep>,
    private: Option<Arc<OrderSecrets>>,
    bench: Bench,
    /// The leader's result while the files are the partner's.
    first: Option<Mark>,
    /// The partner's result when the leader's was put back.
    second: Option<Mark>,
    takeover_started: bool,
    takeover_commands: Vec<Value>,
    /// The next answer has a line at its head.
    headed: bool,
}

impl<'a> Both<'a> {
    pub(super) fn new(
        scene: &'a Scene<'a>,
        chat: &'a mut Chat,
        partner: &'a mut Option<Partner>,
    ) -> Self {
        let boxed = || chat.tools.sandbox().and_then(Sandbox::order_secrets);
        let private = chat.private.clone().or_else(boxed).or_else(|| {
            let stop = || scene.cancel.load(Ordering::Relaxed);
            OrderSecrets::of_now(chat.folder(), &stop)
                .inspect_err(|why| log(why))
                .ok()
        });
        let keep = Keep::begin_with_private(
            chat.folder(),
            &scene.config.home,
            soon(),
            scene.cancel,
            private.clone(),
        );
        let keep = match keep {
            Ok(keep) => Some(keep),
            Err(why) => {
                log(&format!("NUVO keeps no copies of the files: {why}"));
                let said = crate::disk::or_full(
                    &scene.config.home,
                    NO_COPIES_ON_A_FULL_DISK,
                    String::new(),
                );
                if !said.is_empty() {
                    scene.client.notice(&scene.session, &format!("{said}\n\n"));
                }
                None
            }
        };
        chat.tools.own_end = true;
        let mut facts = <[Facts; 2]>::default();
        for facts in &mut facts {
            facts.tests.boxed = chat.tools.sandbox().is_some();
        }
        Self {
            scene,
            woken: false,
            progress: [chat.begin(), Progress::default()],
            facts,
            steps: Steps::open(chat.store.as_ref()),
            earlier: Unchecked::open(chat.store.as_ref()),
            found_change: false,
            keep,
            private,
            bench: Bench::Look,
            first: None,
            second: None,
            takeover_started: false,
            takeover_commands: Vec::new(),
            headed: false,
            chat,
            partner,
        }
    }

    /// The words of the person that this message is about.
    pub(super) fn task(&self) -> String {
        let of_message = self.chat.said().skip(self.progress[0].turn_start);
        let texts = of_message.filter_map(|item| match item {
            Item::User { text, .. } => Some(text.as_str()),
            _ => None,
        });
        texts.collect::<Vec<_>>().join("\n")
    }

    /// The partner is there and knows what the person said.
    fn wake(&mut self) -> Result<(), String> {
        let private = self.private.clone().ok_or(NO_LIST)?;
        if self.partner.is_none() {
            let model = &self.scene.pair.partner;
            *self.partner = Some(Partner::open(self.scene.config, self.chat, model)?);
        }
        let Some(partner) = self.partner.as_mut() else {
            return Ok(());
        };
        partner.chat.tools.private = Some(private);
        let began = self.progress[0].turn_start;
        partner.hear(self.chat, began, &|text| self.scene.clean(text))?;
        if !std::mem::replace(&mut self.woken, true) {
            self.progress[1] = partner.chat.begin();
        }
        Ok(())
    }

    /// Where the next check works: in this copy, or with only the reading tool.
    pub(super) fn bench_in(&mut self, copy: Option<Copy>) -> String {
        let (bench, words) = if let Some(copy) = copy {
            let words = copy.elsewhere().map_or(IN_COPY.into(), |place| {
                let place = place.display();
                format!("{IN_COPY} Your commands start in it, at {place}. The project's own path cannot be used in a command.")
            });
            (Bench::Copy(Box::new(copy)), words)
        } else {
            self.tell(
                "NUVO: The check ran no tests because NUVO could not make a copy of the project.",
            );
            (Bench::Look, LOOKS.into())
        };
        self.bench = bench;
        words
    }

    /// The leading model may have copied a private file since the last look.
    fn look_for_private_files(&self, most: Duration, stop: &AtomicBool) -> Result<(), String> {
        let list = self.private.as_ref().ok_or(NO_LIST)?;
        let stop = || stop.load(Ordering::Relaxed);
        list.look(self.chat.store.as_ref(), most, &stop)
    }

    fn put_back(&mut self, to: &Mark) -> Result<(), String> {
        let keep = self.keep.as_mut().ok_or(NO_COPIES)?;
        keep.put_back(to, soon(), &go())
            .map_err(|refused| self.scene.clean(&reason(&refused)))
    }

    fn change_limit(&self) -> usize {
        // About a quarter of what the partner can read.
        let provider = self
            .scene
            .config
            .accounts
            .read()
            .provider(Some(&self.scene.pair.partner));
        provider
            .ok()
            .and_then(|provider| provider.context_window)
            .unwrap_or(DIFF)
            .min(DIFF)
    }
}

fn unavailable_change() -> Change {
    Change {
        text: NO_DIFF.into(),
        ..Change::default()
    }
}

/// Why files were not exchanged, with the first of them.
pub(crate) fn reason(Refused { why, files }: &Refused) -> String {
    if files.is_empty() {
        return why.clone();
    }
    let names: Vec<_> = files.iter().take(5).map(|file| file.display()).collect();
    let more = match files.len() - names.len() {
        0 => String::new(),
        more => format!(" and {more} more"),
    };
    let names: Vec<_> = names.iter().map(ToString::to_string).collect();
    format!("{why} ({}{more})", names.join(", "))
}

/// The two results of a takeover: the person can take the other one until the next message.
#[derive(Deserialize, Serialize)]
struct Choice {
    message: String,
    /// The chat had so many items then.
    at: usize,
    leader: Selection,
    partner: Selection,
}

/// Puts the other result of the last message into the project, and says whose stands there now.
pub(crate) fn exchange(chat: &mut Chat, config: &Config) -> Result<Value, String> {
    let store = chat.store.as_ref().ok_or(NO_OFFER)?;
    let choice: Choice = store.remembered("exchange").ok_or(NO_OFFER)?;
    let later = |item: &Item| matches!(item, Item::User { .. });
    if chat.said().skip(choice.at).any(later) {
        return Err(NO_OFFER.into());
    }
    let stays = keep::swap(chat.folder(), &config.home, &choice.message, soon(), &go())
        .map_err(|refused| config.accounts.redact(reason(&refused)))?;
    Unchecked::default().save(store);
    let partner = stays == choice.partner.model;
    chat.note(note(TOOK[usize::from(partner)], Value::Null))?;
    chat.wrote(if partner {
        &choice.partner
    } else {
        &choice.leader
    });
    Ok(json!({"stays": stays}))
}

impl World for Both<'_> {
    fn who(&self, who: Who) -> (&str, &str) {
        (
            &self.scene.model(who).model,
            &self.scene.names[who as usize],
        )
    }

    fn clean(&self, text: &str) -> String {
        self.scene.clean(text)
    }

    fn stopped(&self) -> bool {
        self.scene.cancel.load(Ordering::Relaxed)
    }

    fn look(&mut self, note: &str) -> [Answered; 2] {
        let scene = self.scene;
        let woken = self.wake();
        let [first, second] = &mut self.progress;
        let partner = self.partner.as_mut();
        self.chat.tools.may = May::Look;
        let chat = &mut *self.chat;
        let said = std::thread::scope(|scope| {
            let there = woken.map(|()| {
                scope.spawn(move || -> Answered {
                    let chat = &mut partner.ok_or("The partner did not start.")?.chat;
                    chat.tools.may = May::Look;
                    let hands = &mut scene.looking();
                    let said = scene.step(Who::Partner, "look", chat, second, hands, Some(note));
                    // The message ends, so the leading model sends no further request.
                    if said.as_ref().is_err_and(RequestError::is_final) {
                        scene.leader_stop.store(true, Ordering::Release);
                    }
                    said
                })
            });
            let hands = &mut scene.looking();
            let own = scene.step(Who::Leader, "look", chat, first, hands, Some(note));
            let other = match there {
                Ok(there) => there
                    .join()
                    .unwrap_or_else(|_| Err("The partner broke off.".into())),
                Err(why) => Err(why.into()),
            };
            [own, other]
        });
        self.chat.tools.may = May::Work;
        said
    }

    fn ask(&mut self, who: Who, job: Job, note: Option<&str>) -> Answered {
        if job == Job::Takeover {
            self.takeover_started = false;
        }
        if who == Who::Partner {
            self.wake()?;
        }
        let scene = self.scene;
        let mut bench = match job {
            Job::Check => std::mem::replace(&mut self.bench, Bench::Look),
            _ => Bench::Look,
        };
        let (step, may) = match (job, &bench) {
            (Job::Look(step), _) => (step, May::Look),
            (Job::Check, Bench::Copy(_)) => ("check", May::Copy),
            (Job::Check, Bench::Look) => ("check", May::Read),
            (Job::Work { .. }, _) => ("", May::Work),
            (Job::Takeover, _) => ("takeover", May::Work),
        };
        let [first, second] = &mut self.progress;
        let (chat, progress, mut leader) = match (who, self.partner.as_mut()) {
            (Who::Leader, _) => (&mut *self.chat, first, None),
            (Who::Partner, Some(partner)) => (&mut partner.chat, second, Some(&mut *self.chat)),
            (Who::Partner, None) => return Err("The partner did not start.".into()),
        };
        if let Some(leader) = &leader {
            // For the person it is one chat: what is allowed in it holds for both, and no two
            // calls have the same number.
            chat.tools.allow_as(&leader.tools);
            chat.numbers.extend(leader.numbers.iter().cloned());
        }
        chat.tools.may = may;
        let ordinary_tools = (may == May::Read).then(|| {
            let reading = chat.tools.definitions(&scene.plain);
            chat.swap_definitions(reading)
        });
        chat.tools.quiet = job == Job::Check;
        let own_shell = match &mut bench {
            Bench::Copy(copy) => copy.shell.take().map(|shell| chat.tools.swap_shell(shell)),
            _ => None,
        };
        let mut hands = scene.looking();
        hands.page = matches!(job, Job::Look(_));
        if may == May::Work {
            hands.client = scene.client;
            hands.keep = self.keep.as_mut();
        }
        match job {
            Job::Work { stops } => {
                hands.shows = true;
                hands.stops = stops;
                hands.facts = Some(&mut self.facts[0]);
            }
            Job::Takeover => {
                hands.shows = true;
                hands.facts = Some(&mut self.facts[1]);
                hands.leader = leader.take().map(|chat| (chat, scene.steering));
            }
            _ => {}
        }
        let previous = if job == Job::Takeover {
            // Only replies to the task update this, including replies with tool calls.
            progress.model.take()
        } else {
            None
        };
        let mut run = || scene.step(who, step, chat, progress, &mut hands, note);
        let mut said = if job == Job::Takeover {
            let (said, commands) = scene.client.keep_updates(&scene.session, run);
            self.takeover_commands = commands;
            self.takeover_started = progress.model.is_some();
            if !self.takeover_started {
                progress.model = previous;
            }
            said
        } else {
            run()
        };
        drop(hands);
        if let Some(definitions) = ordinary_tools {
            chat.swap_definitions(definitions);
        }
        chat.tools.may = May::Work;
        chat.tools.quiet = false;
        if let Some(own) = own_shell {
            let mut copy_shell = chat.tools.swap_shell(own);
            let commands = copy_shell.end();
            drop(copy_shell);
            scene.shell_ended(who, chat, commands, true);
        }
        let place = self.chat.place();
        if who == Who::Partner
            && let Some(partner) = self.partner.as_mut()
        {
            if job != Job::Takeover || said.is_err() {
                // Nothing of it runs on beside the next step.
                let commands = partner.chat.end_shell();
                scene.shell_ended(who, &mut partner.chat, commands, false);
            }
            self.chat.tools.allow_as(&partner.chat.tools);
            let numbers = partner.chat.numbers.iter().cloned();
            self.chat.numbers.extend(numbers);
            if job == Job::Takeover
                && let Err(why) = partner.knows(place)
            {
                said = Err(why.into());
            }
        }
        said
    }

    fn bench(&mut self) -> String {
        self.copy_bench().unwrap_or_else(|| self.bench_in(None))
    }

    fn copy_bench(&mut self) -> Option<String> {
        let scene = self.scene;
        // The person may have made a file private since the last command.
        self.chat.tools.observe_secrets().ok()?;
        self.look_for_private_files(FILES, scene.cancel).ok()?;
        let end = Instant::now() + 2 * FILES;
        let copy = Copy::make(
            self.chat.folder(),
            &scene.config.home,
            self.private.as_deref(),
            end,
            scene.cancel,
        );
        copy.map(|copy| self.bench_in(Some(copy)))
    }

    fn change(&mut self) -> Option<Change> {
        let scene = self.scene;
        self.chat.tools.observe_secrets().ok()?;
        if let Err(why) = self.look_for_private_files(FILES, scene.cancel) {
            if !self.stopped() {
                self.tell(&why);
            }
            return None;
        }
        let clean = |text| scene.config.accounts.redact(text);
        let most = self.change_limit();
        let made = self.keep.as_mut().and_then(|keep| {
            let now = keep.mark(soon(), &go()).ok()?;
            let start = keep.start();
            keep.change(&start, &now, most, &clean, soon(), scene.cancel)
                .ok()
        });
        let change = match made {
            Some(change) => (!change.files.is_empty()).then_some(change),
            None => self
                .facts
                .iter()
                .any(|facts| facts.touched)
                .then(unavailable_change),
        };
        self.found_change = change.is_some();
        change
    }

    fn earlier(&self) -> &Unchecked {
        &self.earlier
    }

    fn keep_unchecked(&mut self, checked: Option<String>) {
        let Some(store) = &self.chat.store else {
            return;
        };
        if !self.facts[0].touched && !self.found_change {
            return;
        }
        let most = self.change_limit();
        // The person may have pressed Stop, so this does not take long.
        let end = Instant::now() + AT_THE_END;
        let accounts = &self.scene.config.accounts;
        let looked = self.look_for_private_files(AT_THE_END, &go()).is_ok();
        let made = self.keep.as_mut().filter(|_| looked).and_then(|keep| {
            let now = keep.observed(end, &go()).ok()?;
            let clean = |text| accounts.redact(text);
            keep.change(&keep.start(), &now, most, &clean, end, &go())
                .ok()
        });
        let change = match made {
            Some(change) if change.files.is_empty() || checked.as_ref() == Some(&change.id) => {
                return;
            }
            Some(change) => change,
            None => unavailable_change(),
        };
        self.earlier.add(change, most);
        self.earlier.save(store);
    }

    fn clear_unchecked(&mut self) {
        if !self.earlier.is_empty() {
            self.earlier = Unchecked::default();
            if let Some(store) = &self.chat.store {
                self.earlier.save(store);
            }
        }
    }

    fn set_aside(&mut self) -> Result<(), String> {
        let Some(keep) = &mut self.keep else {
            // Nothing was changed yet, so the files are as they were.
            return if self.facts[0].touched {
                Err(NO_COPIES.into())
            } else {
                Ok(())
            };
        };
        let first = keep.mark(soon(), &go())?;
        let start = keep.start();
        self.put_back(&start)?;
        self.first = Some(first);
        Ok(())
    }

    fn first_back(&mut self) -> Result<(), String> {
        if let Some(partner) = self.partner.as_mut() {
            let commands = partner.chat.end_shell();
            self.scene
                .shell_ended(Who::Partner, &mut partner.chat, commands, false);
        }
        match self.first.clone() {
            Some(first) => {
                let second = self.keep.as_mut().map(|keep| keep.mark(soon(), &go()));
                if let Err(why) = self.put_back(&first) {
                    let saved = self
                        .keep
                        .as_mut()
                        .map_or_else(String::new, |keep| keep.restore_info(&first, soon(), &go()));
                    return Err(self.scene.clean(&format!(
                        "The leader's files could not be put back. {why}{saved}"
                    )));
                }
                self.second = second.and_then(Result::ok);
            }
            None if self.facts[1].touched => return Err(NO_COPIES.into()),
            None => {}
        }
        if let Some(partner) = self.partner.as_mut() {
            let words =
                "Your work does not stay. The files are again as the other model left them.";
            if let Err(why) = partner.chat.note(note(words, Value::Null)) {
                log(&why);
            }
        }
        Ok(())
    }

    fn takeover_started(&self) -> bool {
        self.takeover_started
    }

    fn offer(&mut self, stays: Who) {
        let pair = self.scene.pair;
        let (other, names) = match stays {
            Who::Partner => (&self.first, [&pair.partner.model, &pair.leader.model]),
            Who::Leader => (&self.second, [&pair.leader.model, &pair.partner.model]),
        };
        let (Some(keep), Some(other), Some(store)) = (&mut self.keep, other, &self.chat.store)
        else {
            return;
        };
        let choice = Choice {
            message: unique(),
            at: self.chat.place(),
            leader: pair.leader.clone(),
            partner: pair.partner.clone(),
        };
        let offered = keep
            .offer(
                other,
                &choice.message,
                names.map(|name| &**name),
                soon(),
                &go(),
            )
            .and_then(|()| store.remember("exchange", &choice));
        if let Err(why) = offered {
            log(&format!("The other result cannot be taken back: {why}"));
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.facts[0].tests.seen().to_vec()
    }

    fn failed(&self) -> Option<(String, String)> {
        self.facts[0].failed.clone()
    }

    fn helped(&mut self) {
        self.facts[0].tests.helped();
    }

    fn again(&mut self, tests: &[Seen]) -> Vec<Seen> {
        let scene = self.scene;
        let (ended, updates) = scene.client.keep_updates(&scene.session, || {
            let mut ended = Vec::new();
            for test in tests {
                if self.stopped() {
                    break;
                }
                if let Some(keep) = &mut self.keep {
                    keep.before_call(soon(), &go());
                }
                let ran = self.chat.tools.again(
                    scene.config,
                    scene.client,
                    &scene.session,
                    (&test.folder, &test.command),
                    scene.cancel,
                );
                if let Some(keep) = &mut self.keep {
                    keep.after_call(soon(), &go());
                }
                let ran = ran.filter(|ran| !matches!(ran.code, Some(126 | 127)));
                ended.extend(ran.map(|ran| Seen {
                    passed: ran.code == Some(0),
                    ..test.clone()
                }));
            }
            ended
        });
        if let Err(why) = self.steps.tested(self.chat.store.as_ref(), updates) {
            log(&why);
        }
        ended
    }

    fn place(&self) -> usize {
        self.chat.place()
    }

    fn show(&mut self, mut row: Step) {
        if row.step == "takeover" && !row.status.is_empty() {
            row.commands = std::mem::take(&mut self.takeover_commands);
        }
        let scene = self.scene;
        let store = self.chat.store.as_ref();
        let shown = self.steps.show(
            scene.client,
            &scene.session,
            store,
            &scene.config.accounts,
            row,
        );
        // The work goes on without its row.
        if let Err(why) = shown {
            log(&why);
        }
    }

    fn busy(&mut self, now: &str) {
        let doing = Doing {
            short: now.to_owned(),
            said: format!("{now}.\n"),
        };
        self.scene.client.busy(&self.scene.session, &doing);
    }

    fn say(&mut self, answer: &str, note: Option<String>) -> Result<(), String> {
        self.scene
            .client
            .text(&self.scene.session, "agent_message_chunk", answer);
        if let Some(note) = note {
            self.chat.note(note)?;
            self.chat.add(Item::Assistant {
                text: answer.to_owned(),
                calls: Vec::new(),
                reasoning: None,
            })?;
        }
        if std::mem::take(&mut self.headed) {
            let whole =
                |item: &Item| matches!(item, Item::Assistant { calls, .. } if calls.is_empty());
            let answers = self.chat.said().enumerate();
            if let Some((at, _)) = answers.filter(|(_, item)| whole(item)).last() {
                self.steps.headed(self.chat.store.as_ref(), at)?;
            }
        }
        Ok(())
    }

    fn tell(&mut self, line: &str) {
        self.chat.later(self.scene.client, line.to_owned());
    }

    fn answered(&mut self, who: Who) {
        self.chat.answered_with(Some(self.scene.model(who)));
    }

    fn head(&mut self, line: &str) {
        let scene = self.scene;
        scene.client.notice(&scene.session, &format!("{line}\n\n"));
        self.headed = true;
    }

    fn partner_stopped(&mut self, step: &str, line: &str, why: &RequestError) {
        self.chat.keep_error(step, why);
        let Some((model, stopped)) = why.stopped() else {
            return;
        };
        let mut data = stopped.fields();
        data.insert("model".into(), model.into());
        self.chat.partner_stopped = Some(PartnerStopped {
            line: line.to_owned(),
            data: data.into(),
        });
    }

    fn close(&mut self) -> bool {
        self.scene.steering.close()
    }

    fn finish(
        &mut self,
        mut ended: Result<(&'static str, Who), RequestError>,
    ) -> Result<Ended, RequestError> {
        let scene = self.scene;
        self.chat.tools.own_end = false;
        // On every way out, and behind all that this message brought into the chat.
        if let Some(stopped) = &self.chat.partner_stopped
            && stopped.data["safetyStop"] == true
        {
            let line = stopped.line.clone();
            if let Err(why) =
                self.chat
                    .stopped_at_partner(&self.progress[0], &scene.pair.partner, line)
            {
                ended = Err(why.into());
            }
        }
        if self.woken
            && let Some(partner) = self.partner.as_mut()
            && let Some(mut marker) = self.chat.said().find_map(|item| match item {
                Item::Note {
                    declined: Some(declined),
                    ..
                } if declined.from == self.progress[0].turn_start => Some(item.clone()),
                _ => None,
            })
        {
            if let Item::Note {
                declined: Some(declined),
                ..
            } = &mut marker
            {
                // Behind a marker of its own there may be notes about this message.
                let began = self.progress[1].turn_start;
                let mut left = partner.chat.readable().map(|(at, _)| at);
                declined.from = left.find(|at| *at >= began).unwrap_or(began);
            }
            if let Err(why) = partner.chat.add(marker) {
                ended = Err(why.into());
            }
        }
        let late = self
            .partner
            .as_ref()
            .map(|partner| partner.chat.late.take());
        for line in late.into_iter().flatten() {
            self.chat.later(scene.client, line);
        }
        let [first, second] = &self.progress;
        let mut usage = first.usage;
        usage.add(second.usage);
        let ended = ended.map(|(reason, who)| {
            if who == Who::Partner {
                self.chat.wrote(&scene.pair.partner);
            }
            let mut model = self.progress[who as usize].model.clone();
            if let Some(stopped) = &self.chat.partner_stopped {
                // Without an answer there is no model to name, but the mark.
                model.get_or_insert_with(|| json!({}))["partnerStopped"] = stopped.data.clone();
            }
            Ended {
                // The person has read why, and a chat has no word of its own for it.
                reason: if reason == "paused" && !scene.client.is_order() {
                    "end_turn"
                } else {
                    reason
                },
                usage,
                model,
            }
        });
        let ended = ended.map_err(|mut why| {
            if let Some(stopped) = &self.chat.partner_stopped {
                let data = why.data.get_or_insert_with(|| json!({}).into());
                data["partnerStopped"] = stopped.data.clone();
            }
            why
        });
        self.chat.finish_answer(scene.client, scene.steering, ended)
    }
}
