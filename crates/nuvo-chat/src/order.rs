// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    ffi::OsString,
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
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
    agent::{self, Chat},
    client::{Client, POLL, lock, log},
    config::{Config, protect_provider_key},
    emx, fault, files,
    fusion::{
        self,
        partner::{go, soon},
    },
    model::{Access, Role},
    options::{Accounts, SAME_MODELS, Selection},
    review::OrderStart,
    sandbox::{LOOK, OrderSecrets, Place, Sandbox},
    second::{self, FILTERED, Second},
    shell::{Shell, collect_background, silent_boxes},
    stopped::Stopped,
    store::Item,
    tools::{Tools, check_refused},
};

const MAX_ACCOUNT: usize = 1024 * 1024;
const BAD_ACCOUNT: &str = "Invalid account on standard input.";
const QUESTION: &str = "QUESTION FOR THE LEAD:";

pub(crate) mod answer;
mod check;
pub(crate) use check::{Made, gate};
mod over;
mod plan;
mod review;

pub struct Order {
    pub order: PathBuf,
    pub emx: Option<PathBuf>,
    pub result: PathBuf,
    pub limit: Duration,
    pub read: Vec<PathBuf>,
    pub may_read: Vec<PathBuf>,
    pub hide_secrets: bool,
    pub env: Vec<OsString>,
    pub account_stdin: bool,
    pub check: Option<String>,
    pub reviewer: Option<String>,
    pub planner: Option<String>,
    /// The model that starts the order over when the check stays red.
    pub then: Option<String>,
}

pub fn not_started(message: &str) -> u8 {
    let message = message.replace(['\r', '\n'], " ");
    log(&message);
    let client = Client::for_order(Box::new(io::stdout()));
    Ending::new(3, "not_started", message).report(&client)
}

impl Order {
    pub fn run(&self, signal: &AtomicBool) -> u8 {
        let Some(deadline) = Instant::now()
            .checked_add(self.limit)
            .filter(|_| !self.limit.is_zero())
        else {
            return not_started("Invalid time limit.");
        };
        // An order holds more files open than a computer usually allows.
        #[cfg(target_os = "linux")]
        raise_open_files();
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
        crate::chatgpt::finish_renewals();
        match ended {
            Ok(ending) => ending.report(&client),
            Err(message) => match limits.ending() {
                Some(ending) => ending
                    // The time was over while another order was still running with this file.
                    .persist(
                        self.open_result().and_then(hold_result),
                        None,
                        None,
                        [None; 3],
                        &[],
                    )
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
        let _faults = fault::Turn {
            client,
            session: "",
            home: &config.home,
        };
        let pair = config.fusion(selection.as_ref())?;
        if pair.as_ref().is_some_and(|pair| {
            config
                .accounts
                .read()
                .same_model(&pair.leader, &pair.partner)
        }) {
            return Err(SAME_MODELS.into());
        }
        let partner = Mutex::default();
        let secrets = config.accounts.read().redactions();
        for (name, value) in &env {
            if secrets
                .provider_values()
                .any(|secret| value.contains(secret))
            {
                return Err(not_handed_on(
                    name,
                    "it holds a key of the provider account",
                ));
            }
        }
        let mut access = Access {
            accounts: &config.accounts,
            selection: selection.as_ref(),
            host: Some((client, "")),
            role: Role::Worker,
            gate: None,
            step: "",
        };
        let provider = access.provider().map_err(|error| error.message)?;
        // A second model is another offered model of the same account, and it can be asked.
        let other =
            |model: &Option<String>, role: Role, who: &str| -> Result<Option<Selection>, String> {
                let Some(model) = model else { return Ok(None) };
                let next = config
                    .accounts
                    .read()
                    .second(selection.as_ref(), model, who)?;
                second::access(&config, client, &next, role)
                    .provider()
                    .map_err(|_| format!("The {who} model is not configured for this account."))?;
                Ok(Some(next))
            };
        let reviewer = other(&self.reviewer, Role::Reviewer, "reviewer")?;
        let planner = other(&self.planner, Role::Planner, "planner")?;
        let then = other(&self.then, Role::Worker, "second")?.map(|next| Selection {
            // The level of its own entry. The first model's level says nothing about this one.
            effort: None,
            ..next
        });
        if then.is_some() {
            if self.check.is_none() {
                return Err("--then needs a check (--check).".into());
            }
            if pair.is_some() {
                return Err("Choose --then or a Fusion partner, not both.".into());
            }
            if then
                .as_ref()
                .zip(reviewer.as_ref())
                .is_some_and(|(then, reviewer)| config.accounts.read().same_model(then, reviewer))
            {
                return Err("The reviewer must be another model than the one of --then.".into());
            }
        }
        let redact = |text| config.accounts.redact(text);
        if self
            .check
            .as_deref()
            .is_some_and(|check| check.trim().is_empty())
        {
            return Err("The check (--check) is empty.".into());
        }
        // Such a check would never run, and the model would be paid to repair nothing.
        if self.may_read.is_empty()
            && let Some(refusal) = self
                .check
                .as_deref()
                .and_then(|command| check_refused(command, &[]))
        {
            return Err(refusal);
        }

        let folder = env::current_dir().map_err(|_| "The working folder is unavailable.")?;
        if !self.order.is_file() {
            return Err("The order must be a text file.".into());
        }
        let stop = || limits.expired();
        let private = if !self.account_stdin || self.hide_secrets || !self.may_read.is_empty() {
            let scan = OrderSecrets::scan(&folder, &self.may_read, limits.deadline, &stop);
            Some(Arc::new(scan.map_err(redact)?))
        } else {
            None
        };
        if let Some(private) = &private {
            if !self.may_read.is_empty()
                && let Some(refusal) = self
                    .check
                    .as_deref()
                    .and_then(|command| check_refused(command, private.command_names()))
            {
                return Err(refusal);
            }
            if private.hides_host_path(&self.order) {
                return Err("The order file must be outside the project's private files.".into());
            }
        }
        let result_file = || {
            if private
                .as_ref()
                .is_some_and(|private| private.hides_host_path(&self.result))
            {
                return Err("The result file must be outside the project's private files.".into());
            }
            let file = self.open_result()?;
            if let Some(private) = private.as_ref().filter(|private| private.has_files()) {
                let info = file
                    .metadata()
                    .map_err(|_| "The result file could not be inspected.")?;
                if private.protects(info.dev(), info.ino()) {
                    return Err(
                        "The result file must be outside the project's private files.".into(),
                    );
                }
            }
            Ok(file)
        };
        let text =
            fs::read_to_string(&self.order).map_err(|_| "The order could not be read as text.")?;
        if text.trim().is_empty() {
            return Err("The order file is empty.".into());
        }
        // Resolve links once, before the worker can change them; review these same roots.
        let read = self
            .read
            .iter()
            .map(|path| {
                Place::named(path)
                    .map_err(|err| format!("Cannot resolve --read {}: {err}", path.display()))
            })
            .collect::<Result<Vec<_>, String>>()
            .map_err(redact)?;
        let sign_ins = config.accounts.read().sign_ins();
        let shown = |place: &PathBuf| Sandbox::shows_part_of(place, &folder, &read);
        if sign_ins.iter().any(shown) {
            return Err("The commands of this order could read the sign-in of your ChatGPT plan: it lies inside the project or a folder given with --read. Start the order in a folder of its own.".into());
        }
        let selected = match &self.emx {
            Some(path) => {
                let path = Sandbox::outside(path, &folder, &read)?;
                Some(emx::for_order(&path, &text)?)
            }
            None => None,
        };
        let sandbox = Sandbox::new(&folder, &read, env.clone(), &stop)
            .and_then(|sandbox| sandbox.hiding(private.clone(), true))
            .map_err(redact)?;
        let folder = sandbox.folder.clone();
        let shell = Shell::order(sandbox, limits.deadline, cancel).map_err(redact)?;
        let _held = hold_result(result_file()?)?;
        let review_folder = folder.clone();
        // Inside the project the worker can put another folder in the place of one it may only read.
        let marks = || -> Vec<_> {
            let inside = read.iter().map(Place::real);
            inside
                .filter(|path| path.starts_with(&review_folder))
                .map(|path| path.metadata().ok().map(|info| (info.dev(), info.ino())))
                .collect()
        };
        let before = marks();
        let mut chat = Chat::order(&config, Tools::new(folder, shell));
        if then.is_some() {
            let keep = over::keep(&config, &review_folder, private.clone()).map_err(|why| {
                const HERE: &str = "--then cannot be used here.";
                crate::disk::or_full(&config.home, HERE, format!("{HERE} {why}"))
            })?;
            chat.keep = Some(keep);
        }
        let review_start = reviewer
            .as_ref()
            .and_then(|_| OrderStart::capture(&review_folder, &read, limits.deadline, cancel));
        if limits.expired() {
            if let Some(keep) = chat.keep.take() {
                keep.forget();
            }
            return Err("The order was interrupted during startup.".into());
        }

        // The model that begins, and the one that may start over.
        let names = [
            redact(provider.selection_id),
            then.as_ref().map_or_else(String::new, |model| {
                second::access(&config, client, model, Role::Worker)
                    .provider()
                    .map(|provider| redact(provider.selection_id))
                    .unwrap_or_default()
            }),
        ];
        let mut start = json!({
            "type": "start",
            "nuvo": env!("CARGO_PKG_VERSION"),
            "words": crate::agent::words_sign(),
            "model": names[0],
            "effort": provider.effort.map(redact),
        });
        if let Some(plan) = provider.plan {
            start["plan"] = json!(plan);
        }
        if let Some((ids, _)) = &selected {
            start["emx_rules"] = json!(ids.iter().map(|id| redact(id.clone())).collect::<Vec<_>>());
        }
        if let Some(private) = &private
            && !private.allowed().is_empty()
        {
            start["may_read"] = json!(
                private
                    .allowed()
                    .iter()
                    .map(|path| redact(private.relative(path)))
                    .collect::<Vec<_>>()
            );
        }
        client.send(&start);
        let mut steering = chat.steering();
        let order_text = redact(format!(
            "{}{}",
            selected.as_ref().map_or("", |(_, rules)| rules.as_str()),
            text
        ));
        let mut prompt = order_text.clone();
        let mut number = 0;
        let mut reviewed = 0;
        let mut check_line = None;
        let mut review_line = None;
        // The newer of the two lines stands last.
        let mut check_is_last = true;
        let mut accepted = false;
        // An app can let the order read private files. Another model gets none of them.
        let others = match &private {
            Some(private) => {
                if planner.is_some() || reviewer.is_some() || pair.is_some() || then.is_some() {
                    private.knows_all().map_err(redact)?;
                }
                Some(private.clone())
            }
            None if planner.is_some() || reviewer.is_some() || pair.is_some() => {
                Some(OrderSecrets::of_now(&review_folder, &stop).map_err(redact)?)
            }
            None => None,
        };
        chat.private.clone_from(&others);
        // As the project had them before the worker could change them.
        let notes = agent::notes(&review_folder).unwrap_or_default();
        let second = Second {
            folder: &review_folder,
            read: &read,
            notes: &notes,
            env: &env,
            deadline: limits.deadline,
            signal: limits.signal,
            cancel,
            secrets: others.as_ref(),
            in_chat: false,
        };
        let model_name = |selection, role| {
            second::access(&config, client, selection, role)
                .provider()
                .map(|provider| redact(provider.selection_id))
                .unwrap_or_else(|_| "unknown".into())
        };
        // How the order ends if it ends before the worker is asked.
        let mut early = None;
        if let Some(selection) = planner.as_ref() {
            let start = Instant::now();
            let access = second::access(&config, client, selection, Role::Planner);
            let plan = plan::ask(&config, client, second, &access, &order_text);
            let interrupted = limits.ending();
            client.send(&json!({
                "type": "plan", "ok": plan.is_ok() && interrupted.is_none(),
                "model": model_name(selection, Role::Planner),
                "seconds": start.elapsed().as_secs_f64(),
            }));
            match (interrupted, plan) {
                (Some(mut ending), _) => {
                    ending
                        .message
                        .push_str(" The planner was still at work, and nothing was changed.");
                    early = Some((ending, None));
                }
                (None, Err(error)) => early = Some((Ending::of(error), None)),
                (None, Ok(plan)) => match question(&plan) {
                    Some(asked) => {
                        let line = format!("{QUESTION}{asked}\n");
                        early = Some((self.question_ending(asked), Some(line)));
                    }
                    None => {
                        prompt = redact(format!(
                            "{order_text}\n\nAnother model read the project and suggests the plan below. It is advice: where it differs from the order above, the order decides.\n\n<plan>\n{}\n</plan>",
                            files::shorten_to(plan, plan::LONGEST),
                        ));
                    }
                },
            }
        }
        let task = prompt.clone();
        let mut said = Said::default();
        let mut background = Vec::new();
        let mut first: Option<over::First> = None;
        let mut who = None;
        let mut passed = false;
        // Why the partner was stopped. The order ends with that.
        let mut refused = None;
        let (ending, answer) = loop {
            if let Some(ended) = early.take() {
                break ended;
            }
            let stopped = chat
                .take(Item::user(prompt), &steering)
                .map_err(Into::into)
                .and_then(|()| {
                    if let Some(pair) = &pair {
                        fusion::turn(
                            &config, client, &mut chat, &partner, pair, cancel, &steering,
                        )
                    } else {
                        chat.answer(&config, client, cancel, &steering, &access)
                    }
                });
            refused = chat.partner_stopped.take();
            // Without a finished answer there are only pages for the partner, and they are no result.
            let unfinished = refused.is_some()
                && !stopped
                    .as_ref()
                    .is_ok_and(|ended| ended.reason == "end_turn");
            let last = chat
                .last_text()
                .filter(|_| !unfinished)
                .map(|text| redact(text.to_owned()));
            let texts = chat.report.take().map(redact).into_iter();
            texts.chain(last.clone()).for_each(|text| said.hear(text));
            let broken = stopped
                .as_ref()
                .err()
                .is_some_and(|error| error.message == crate::agent::BROKEN_CALLS);
            let answer = said.text().filter(|_| !broken);

            let ending = limits.ending().unwrap_or_else(|| match stopped {
                Ok(_) if refused.is_some() => Ending::new(1, "failed", PARTNER_STOPPED),
                Ok(ended) if ended.reason == "end_turn" => {
                    match last.as_deref().and_then(question) {
                        Some(asked) => self.question_ending(asked),
                        None => Ending::new(0, "finished", "The order ended."),
                    }
                }
                Ok(ended) => {
                    let says = redact(chat.provider_says());
                    let stopped = chat.stopped.take();
                    let by_filter = stopped.as_ref().is_some_and(|why| why.safety_stop);
                    let filter = if by_filter { FILTERED } else { "" };
                    let why = format!("The order ended: {}.{filter}{says}", ended.reason);
                    Ending {
                        data: stopped.map(|why| why.fields().into()),
                        ..Ending::new(1, "failed", why)
                    }
                }
                Err(error) => Ending::of(error),
            });
            let asks = ending.reason == "question" && self.check.is_some();
            if ending.reason != "finished" && !asks {
                break (ending, answer);
            }
            // The check and the reviewer see one settled project, not a background writer's next state.
            end_shell(&mut chat, &mut background, &config);
            let mut changed = chat.files_may_have_changed;
            if let Some(partner) = lock(&partner).as_mut() {
                end_shell(&mut partner.chat, &mut background, &config);
                changed |= partner.chat.files_may_have_changed;
            }
            // A question about work that is there: say what the check thinks of it, once.
            if asks && (!changed || limits.expired()) {
                break (ending, answer);
            }
            let mut check_output = String::new();
            if let Some(command) = self.check.as_deref() {
                let start = Instant::now();
                number += 1;
                let shown = redact(command.to_owned());
                let process = if secrets
                    .provider_values()
                    .any(|secret| command.contains(secret))
                {
                    Err("Remove the provider key from the check command.".into())
                } else {
                    chat.check_command(command, cancel)
                };
                if let Some(keep) = &mut chat.keep {
                    keep.before_call(soon(), &go());
                }
                let tools = &chat.tools;
                let look = || tools.observe_secrets();
                let attempt = check::Attempt::run(
                    || {
                        process.clone()?;
                        tools.check_box(command)
                    },
                    Some(&look),
                    limits.deadline,
                    cancel,
                    &secrets,
                );
                if let Some(span) = attempt.span
                    && let Some(private) = &private
                {
                    let _ = private.observe_until(true, Some(span), crate::client::log);
                }
                if let Some(keep) = &mut chat.keep {
                    keep.after_call(soon(), &go());
                }
                // What it left running must not change the project under the reviewer.
                end_shell(&mut chat, &mut background, &config);
                let expired = limits.ending();
                let how = match expired.as_ref().map(|ending| ending.reason) {
                    Some("time_limit") => "reached the order time limit",
                    Some(_) => "was stopped",
                    None => &attempt.how,
                };
                let ok = attempt.exit == Some(0);
                passed = ok;
                client.send(&json!({
                    "type": "check", "try": number, "ok": ok, "exit": attempt.exit,
                    "seconds": start.elapsed().as_secs_f64(),
                }));
                let summary = format!("Check `{shown}` {how}.");
                check_line = Some(redact(summary.replace(['\r', '\n'], " ")));
                check_is_last = true;
                if let Some(ending) = expired {
                    break (ending, answer);
                }
                if asks {
                    break (ending, answer);
                }
                if !attempt.ran {
                    break (
                        Ending::new(check::NOT_PASSED, "check_failed", summary),
                        answer,
                    );
                }
                if !ok {
                    if number == check::MAX_TRIES {
                        if let Some(next) = then.as_ref().filter(|_| first.is_none()) {
                            let begun = over::start(&mut chat, &config, answer.clone());
                            let provider = config.accounts.read().provider(Some(next));
                            client.send(&json!({
                                "type": "start_over", "ok": begun.is_ok(),
                                "model": names[1], "after": names[0],
                                "why": format!("The check failed {number} times."),
                                "effort": provider.ok().and_then(|it| it.effort).map(redact),
                            }));
                            match begun {
                                Ok(begun) => {
                                    first = Some(begun);
                                    access.selection = Some(next);
                                    steering = chat.steering();
                                    prompt = task.clone();
                                    said = Said::default();
                                    (number, reviewed) = (0, 0);
                                    (check_line, review_line) = (None, None);
                                    continue;
                                }
                                Err(why) => {
                                    who = Some(format!("{} did not start over: {why}", names[1]));
                                }
                            }
                        }
                        break (
                            Ending::new(
                                check::NOT_PASSED,
                                "check_failed",
                                format!("The check failed {number} times."),
                            ),
                            answer,
                        );
                    }
                    prompt = redact(format!(
                        "{summary}\nRepair the cause and leave the check unchanged.\n\n{}",
                        attempt.output
                    ));
                    continue;
                }
                check_output = attempt.output;
            }
            let Some(selection) = reviewer.as_ref() else {
                break (ending, answer);
            };
            reviewed += 1;
            check_is_last = false;
            let start = Instant::now();
            let same = if marks() == before {
                // No program of the order runs any more. The reviewer must not get what the
                // person has made private since the last command.
                private
                    .as_ref()
                    .map_or(Ok(0), |private| private.observe(false, crate::client::log))
                    .map_err(|error| {
                        format!("NUVO could not check for new private files because {error}.")
                    })
                    .and_then(|_| {
                        others
                            .as_ref()
                            .map_or(Ok(()), |list| list.look(None, LOOK, &stop))
                    })
                    .map_err(Into::into)
            } else {
                Err("A --read place inside the project was changed by the order.".into())
            };
            let verdict = same.and_then(|()| {
                review::ask(
                    &config,
                    client,
                    review::Input {
                        second,
                        access: second::access(&config, client, selection, Role::Reviewer),
                        order: &order_text,
                        start: review_start.as_ref(),
                        check: self
                            .check
                            .as_ref()
                            .map(|command| redact(command.clone()))
                            .as_deref()
                            .zip(check_line.as_deref())
                            .map(|(command, result)| (command, result, check_output.as_str())),
                    },
                )
            });
            let model = model_name(selection, Role::Reviewer);
            match verdict {
                Ok(verdict) => {
                    let interrupted = limits.ending();
                    let ok = verdict.ok && interrupted.is_none();
                    client.send(&json!({
                        "type": "review", "try": reviewed, "ok": ok,
                        "model": model, "seconds": start.elapsed().as_secs_f64(),
                    }));
                    if let Some(ending) = interrupted {
                        review_line = Some(format!("Review {reviewed} by {model}: interrupted."));
                        break (ending, answer);
                    }
                    review_line = Some(redact(
                        format!(
                            "Review {reviewed} by {model}: {}",
                            if verdict.ok {
                                &verdict.answer
                            } else {
                                &verdict.repairs
                            }
                        )
                        .replace(['\r', '\n'], " "),
                    ));
                    if verdict.ok {
                        // The yes was in time, and the order says it once.
                        accepted = true;
                        break (ending, answer);
                    }
                    if reviewed == review::MAX_TRIES {
                        let footer = if verdict.repair {
                            "REPAIR"
                        } else {
                            "no verdict"
                        };
                        review_line = Some(redact(format!(
                            "{}\nReview {reviewed} by {model}: {footer}",
                            verdict.repairs
                        )));
                        break (
                            Ending::new(
                                review::FAILED,
                                "review_failed",
                                format!(
                                    "The reviewer still found open repairs: {}",
                                    verdict.repairs
                                ),
                            ),
                            answer,
                        );
                    }
                    // The repair gets its own three tries at the check and a fresh shell.
                    number = 0;
                    prompt = redact(format!(
                        "Another model read your change and asks for repairs. Repair what it found:\n\n{}",
                        verdict.repairs
                    ));
                }
                Err(error) => {
                    client.send(&json!({
                        "type": "review", "try": reviewed, "ok": false,
                        "model": model, "seconds": start.elapsed().as_secs_f64(),
                    }));
                    review_line = Some(redact(
                        format!("Review {reviewed} by {model}: failed: {}", error.message)
                            .replace(['\r', '\n'], " "),
                    ));
                    break (Ending::of(error), answer);
                }
            }
        };
        end_shell(&mut chat, &mut background, &config);
        if let Some(partner) = lock(&partner).as_mut() {
            end_shell(&mut partner.chat, &mut background, &config);
        }
        let keep = chat.keep.take();
        drop(chat);
        let mut ending = limits
            .ending()
            .filter(|now| !accepted && now.reason != ending.reason)
            .unwrap_or(ending);
        ending.message = redact(ending.message);
        ending.background = background;
        let mut answer = answer;
        if let Some(mut keep) = keep {
            let mut by = usize::from(first.is_some());
            if let Some(first) = first {
                let [one, other] = &names;
                let asks = ending.reason == "question";
                let over = if asks {
                    format!("{other} started the order over. This question is from {other}.")
                } else {
                    let how = if number > 0 {
                        "its work did not pass the check either"
                    } else {
                        "did not come as far as the check"
                    };
                    format!("{other} started the order over, and {how}.")
                };
                who = Some(if passed {
                    format!(
                        "This is the work of {other}. {one} did not pass the check, so its files were put back first."
                    )
                } else if let Err(why) = first.back(&mut keep, &config) {
                    format!("{over} It is still in the project: {why}")
                } else {
                    by = 0;
                    if !asks {
                        answer = first.answer;
                    }
                    format!("{over} The project is as {one} left it.")
                });
            }
            ending.model = Some(names[by].clone());
            keep.forget();
        }
        let mut lines = [
            who.as_deref(),
            check_line.as_deref(),
            review_line.as_deref(),
        ];
        let head = refused.map(|refused| {
            ending.partner = Some(refused.data);
            redact(refused.line)
        });
        if check_is_last {
            lines[1..].reverse();
        }
        let mut footer = Vec::new();
        if let Some(private) = &private {
            if ending.code != 0 || ending.reason != "finished" {
                ending.hidden = private.hidden().into_iter().map(redact).collect();
            }
            footer = private.result_lines(&ending.hidden);
            footer
                .iter_mut()
                .for_each(|line| *line = redact(std::mem::take(line)));
        }
        // Opened anew: a check such as `make test` may have made the folder of the file again.
        Ok(ending.persist(
            result_file(),
            head.as_deref(),
            answer.as_deref(),
            lines,
            &footer,
        ))
    }

    /// With a check, 0 says that the check passed, and nothing else does.
    fn question_ending(&self, asked: &str) -> Ending {
        let code = if self.check.is_some() {
            check::NOT_PASSED
        } else {
            0
        };
        Ending::new(code, "question", asked.trim())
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

    fn open_result(&self) -> Result<fs::File, String> {
        let result = open_result(&self.result)?;
        let same = |file: &fs::File| {
            let (file, order) = (file.metadata().ok()?, self.order.metadata().ok()?);
            Some((file.dev(), file.ino()) == (order.dev(), order.ino()))
        };
        if same(&result) == Some(true) {
            return Err("The result file must not be the order itself.".into());
        }
        if self
            .emx
            .as_ref()
            .and_then(|path| path.metadata().ok())
            .zip(result.metadata().ok())
            .is_some_and(|(emx, result)| (emx.dev(), emx.ino()) == (result.dev(), result.ino()))
        {
            return Err("The result file must not be the --emx file.".into());
        }
        Ok(result)
    }

    fn configuration(&self, limits: Limits<'_>) -> Result<(Config, Option<Selection>), String> {
        if self.account_stdin {
            protect_provider_key()?;
            return account(&read_account(limits)?);
        }

        let mut config = Config::from_env()?;
        config.cortex = None;
        config.emx_file = None;
        let selection = config.accounts.read().initial();
        Ok((config, selection))
    }
}

const PARTNER_STOPPED: &str = "The order ended because the provider stopped the partner, or the partner refused. NUVO asked no other model.";

/// What the worker said about the order. A short word at the end, after a check or a repair, does
/// not take the place of the report on the whole order: it stands below it.
#[derive(Default)]
struct Said {
    report: Option<String>,
    later: Option<String>,
}

impl Said {
    fn hear(&mut self, text: String) {
        self.later = None;
        match &self.report {
            Some(report) if *report == text => {}
            Some(report) if text.len() * 2 < report.len() => self.later = Some(text),
            _ => self.report = Some(text),
        }
    }

    fn text(&self) -> Option<String> {
        let report = self.report.as_deref()?;
        Some(match &self.later {
            Some(later) => format!("{report}\n\nLater, after a check or a repair:\n{later}"),
            None => report.to_owned(),
        })
    }
}

/// What a model asks in the last line of its answer. Some write the line also when they have
/// nothing to ask: "None." is no question, and the check still has to run. "None?" is one.
fn question(answer: &str) -> Option<&str> {
    asked(answer.trim_end().lines().last()?)
}

/// The same for one line of it.
pub(crate) fn asked(line: &str) -> Option<&str> {
    let asked = line.strip_prefix(QUESTION)?;
    let word = asked.trim_matches(|sign: char| sign.is_whitespace() || "*_.!-".contains(sign));
    let nothing = matches!(
        word.to_ascii_lowercase().as_str(),
        "none" | "no" | "no question" | "no questions" | "nothing" | "n/a"
    );
    (!nothing).then_some(asked)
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
    if secret_env_name(name) {
        return Some("its name looks like a key, a token or a password");
    }
    let name = name.to_ascii_uppercase();
    let own = [
        "PATH",
        "HOME",
        "TMPDIR",
        "TERM",
        "PAGER",
        "ENV",
        "SHELLOPTS",
        "BASHOPTS",
    ];
    let own_start = ["LD_", "DYLD_", "BASH_", "GIT_", "NUVO_"];
    (own.contains(&name.as_str()) || own_start.iter().any(|start| name.starts_with(start)))
        .then_some("it could change the closed box")
}

pub(crate) fn secret_env_name(name: &str) -> bool {
    // An author is no secret, an authorization is.
    let name = name.to_ascii_uppercase();
    let name = name.replace("AUTHORI", "AUTH");
    let name = ["AUTHOR", "KEYRING", "KEYBOARD"]
        .iter()
        .fold(name, |name, word| name.replace(word, ""));
    [
        "KEY",
        "TOKEN",
        "SECRET",
        "PASS",
        "PWD",
        "CREDENTIAL",
        "AUTH",
        "COOKIE",
    ]
    .iter()
    .any(|part| name.contains(part))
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
            Some(Ending::new(
                4,
                "time_limit",
                "The order reached its time limit.",
            ))
        } else {
            None
        }
    }
}

fn end_shell(chat: &mut Chat, background: &mut Vec<String>, config: &Config) {
    collect_background(
        background,
        std::mem::take(&mut chat.tools.ended_background),
        config,
    );
    collect_background(background, chat.end_shell(), config);
}

struct Ending {
    code: u8,
    reason: &'static str,
    message: String,
    /// What the provider answered: `kind`, `status` and the fields of `Stopped`.
    data: Option<Value>,
    /// The partner's model with the fields of `Stopped`, if a filter took it out.
    partner: Option<Value>,
    background: Vec<String>,
    /// Whose work is in the project, when another model may have started over.
    model: Option<String>,
    /// Files that no program of the order could read, when it did not end well.
    hidden: Vec<String>,
}

impl Ending {
    /// Nobody can look into an order while it runs, so its last line says all that is known.
    fn of(error: crate::model::RequestError) -> Self {
        let mut message = error.message;
        if let Some(status) = error.data.as_ref().and_then(|data| data["status"].as_u64()) {
            message = format!("{} (status {status})", message.trim_end_matches('.'));
        }
        Self {
            data: error.data.map(|data| *data),
            ..Self::new(1, "failed", message)
        }
    }

    fn new(code: u8, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            reason,
            message: message.into(),
            data: None,
            partner: None,
            background: Vec::new(),
            model: None,
            hidden: Vec::new(),
        }
    }

    /// `head` stands before everything a model says.
    fn persist(
        self,
        file: Result<fs::File, String>,
        head: Option<&str>,
        answer: Option<&str>,
        lines: [Option<&str>; 3],
        footer: &[String],
    ) -> Self {
        let message = format!("{}\n", self.message.replace(['\r', '\n'], " "));
        let text = answer.unwrap_or(&message);
        // The words of the model say what it did, not why the order ended before its end.
        let reason = (answer.is_some()
            && !matches!(
                self.reason,
                "finished" | "question" | "check_failed" | "review_failed"
            )
            && !lines
                .iter()
                .flatten()
                .any(|line| line.contains(message.trim_end())))
        .then(|| message.trim_end());
        let written = file.and_then(|mut file| {
            file.set_len(0)
                .and_then(|()| head.map_or(Ok(()), |head| writeln!(file, "{head}\n")))
                .and_then(|()| file.write_all(text.as_bytes()))
                .and_then(|()| {
                    let lines = lines.into_iter().chain([reason]).flatten();
                    if !text.ends_with('\n') && lines.clone().next().is_some() {
                        file.write_all(b"\n")?;
                    }
                    let mut has_lines = false;
                    for line in lines {
                        writeln!(file, "{line}")?;
                        has_lines = true;
                    }
                    if !self.background.is_empty() {
                        if !has_lines && !text.ends_with('\n') {
                            file.write_all(b"\n")?;
                        }
                        writeln!(
                            file,
                            "\nEnded with this run: {}.",
                            self.background.join("; ")
                        )?;
                    }
                    if !footer.is_empty()
                        && self.background.is_empty()
                        && !has_lines
                        && !text.ends_with('\n')
                    {
                        file.write_all(b"\n")?;
                    }
                    for line in footer {
                        writeln!(file, "{line}")?;
                    }
                    Ok(())
                })
                .map_err(|error| crate::disk::note("The result file could not be written.", &error))
        });
        if let Err(message) = written {
            log(&message);
            if self.code == 0 {
                return Ending {
                    partner: self.partner,
                    background: self.background,
                    model: self.model,
                    hidden: self.hidden,
                    ..Ending::new(1, "failed", message)
                };
            }
        }
        self
    }

    fn report(self, client: &Client) -> u8 {
        let mut event = json!({"type": "end", "reason": self.reason, "message": self.message});
        if let Some(model) = &self.model {
            event["model"] = json!(model);
        }
        let spent = client.spent();
        if !spent.is_empty() {
            event["spent"] = json!(spent);
        }
        if !self.background.is_empty() {
            event["ended_in_background"] = json!(self.background);
        }
        if !self.hidden.is_empty() {
            event["hidden"] = json!(self.hidden);
        }
        let silent_boxes = silent_boxes();
        if !silent_boxes.is_empty() {
            event["silent_boxes"] = json!(silent_boxes);
        }
        if let Some(data) = &self.data {
            for name in ["kind", "status", "providerCode", "requestId", "plan"] {
                if let Some(value) = data.get(name) {
                    event[name] = value.clone();
                }
            }
            let stopped = Stopped::from_fields(data).map(|stopped| stopped.fields());
            for (name, value) in stopped.into_iter().flatten() {
                event[&name] = value;
            }
        }
        if let Some(partner) = self.partner {
            // Whoever looks for a stop finds it, also when the leading model did the work.
            for mark in ["safetyStop", "refused", "unexplained"] {
                if partner[mark] == true {
                    event[mark] = true.into();
                }
            }
            event["partnerStopped"] = partner;
        }
        client.send(&event);
        self.code
    }
}

/// The one account that an app gives, and the model it chose there.
fn account(input: &Value) -> Result<(Config, Option<Selection>), String> {
    let accounts = Accounts::for_host();
    let choice = {
        let mut registry = accounts.read();
        let input = input.as_object().ok_or(BAD_ACCOUNT)?;
        let account = input
            .get("account")
            .filter(|value| value.is_object())
            .ok_or(BAD_ACCOUNT)?;
        registry.set(account).map_err(|_| BAD_ACCOUNT)?;
        let model = input
            .get("model")
            .and_then(Value::as_str)
            .ok_or(BAD_ACCOUNT)?;
        registry.require_concrete(model)?;
        let mut choice = registry
            .select(None, "model", model)
            .map_err(|_| BAD_ACCOUNT)?;
        if let Some(effort) = input.get("effort") {
            let effort = effort.as_str().ok_or(BAD_ACCOUNT)?;
            choice = registry
                .select(Some(&choice), "thought_level", effort)
                .map_err(|_| BAD_ACCOUNT)?;
        }
        choice
    };
    Ok((
        Config {
            accounts,
            home: PathBuf::new(),
            emx_file: None,
            cortex: None,
        },
        Some(choice),
    ))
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

/// An order keeps one file open for each path named with `--read`, and one more for each box:
/// more than the usual soft limit of open files allows. The soft limit goes up, never down, and
/// the hard one stays; the programs in the box inherit it. When it cannot be raised, the order
/// goes on as before. A Mac holds no path open, so it needs nothing here.
#[cfg(target_os = "linux")]
fn raise_open_files() {
    const MOST: u64 = 65_536;
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile);
    // No number is infinity.
    let soft = limit.current.unwrap_or(u64::MAX);
    let wanted = MOST.min(limit.maximum.unwrap_or(u64::MAX));
    if soft < wanted
        && let Err(error) = rustix::process::setrlimit(
            rustix::process::Resource::Nofile,
            rustix::process::Rlimit {
                current: Some(wanted),
                maximum: limit.maximum,
            },
        )
    {
        log(&format!(
            "The limit of open files could not be raised: {error}"
        ));
    }
}

/// The caller may name any file, also by a link of its own. But a project must not lead the
/// result out of itself: from the place where the path enters the project, no link counts and
/// there is no way back.
/// Two orders must not write to the same file: only the words of the later one would be left, and
/// both would say that they are finished. Held as long as the file is open.
fn hold_result(result: fs::File) -> Result<fs::File, String> {
    use rustix::fs::{FlockOperation, flock};
    // A disk that knows no locks keeps nobody out.
    if flock(&result, FlockOperation::NonBlockingLockExclusive) == Err(Errno::WOULDBLOCK) {
        return Err(
            "Another program holds this result file, probably an order that is still running. Give each order its own --result."
                .into(),
        );
    }
    Ok(result)
}

fn open_result(path: &Path) -> Result<fs::File, String> {
    const NOT_OPEN: &str = "The result file could not be opened.";
    let project = env::current_dir()
        .and_then(|folder| folder.canonicalize())
        .map_err(|_| NOT_OPEN)?;
    let names = |path: &Path| -> Vec<OsString> {
        path.components()
            .rev()
            .map(|part| part.as_os_str().to_owned())
            .collect()
    };
    let mut left = names(&project.join(path));
    let mut real = PathBuf::new();
    let mut links = 0;
    while let Some(name) = left.pop() {
        let within = real.starts_with(&project);
        if name == ".." {
            if within && real != project {
                return Err(
                    "The path of the result file must not go back with .. in the project.".into(),
                );
            }
            real.pop();
            continue;
        }
        let next = real.join(&name); // For the name `/` that is `/`.
        // An open file of the caller has no name that its link could tell.
        let open = real.starts_with("/proc") && real.ends_with("fd");
        if !within
            && !open
            && let Ok(to) = next.read_link()
        {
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
        real = if open && !left.is_empty() {
            next.canonicalize().map_err(|_| NOT_OPEN)?
        } else {
            next
        };
    }
    let flags = OFlags::WRONLY | OFlags::CREATE;
    let mode = Mode::RUSR | Mode::WUSR;
    match real.strip_prefix(&project) {
        Ok(below) => files::folder(&project)
            .and_then(|project| files::open_below(&project, below, flags, mode))
            .map_err(|error| match Errno::from_io_error(&error) {
                Some(Errno::LOOP | Errno::NOTDIR) => {
                    "The result file must not be a link of the project.".into()
                }
                Some(_) => crate::disk::note(NOT_OPEN, &error),
                None => format!("The result file could not be opened. {error}"),
            }),
        Err(_) => files::open_agreed(&real, flags, mode)
            .map_err(|error| crate::disk::note(NOT_OPEN, &error)),
    }
}

#[cfg(test)]
mod tests {
    use super::{Ending, Limits, Order, Said, collect_background, refused_env};
    use crate::{
        client::Client,
        config::{Config, Provider},
        model::Usage,
        options::Accounts,
    };
    use serde_json::{Value, json};
    use std::{
        fs,
        io::Read,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    #[test]
    fn order_hands_on_proxy_environment_and_keeps_it_redacted() {
        if std::env::var_os("NUVO_TEST_ORDER_PROXY").is_some() {
            let address = std::env::var("HTTPS_PROXY").unwrap();
            let folder = tempfile::tempdir().unwrap();
            let order = Order {
                order: folder.path().join("missing-order"),
                emx: None,
                result: folder.path().join("result"),
                limit: Duration::from_secs(10),
                read: vec![],
                may_read: vec![],
                hide_secrets: false,
                env: vec!["HTTPS_PROXY".into()],
                account_stdin: false,
                check: None,
                reviewer: None,
                planner: None,
                then: None,
            };
            assert!(order.environment().unwrap() == vec![("HTTPS_PROXY".into(), address.clone())]);
            let stop = AtomicBool::new(false);
            let limits = Limits {
                deadline: Instant::now() + order.limit,
                signal: &stop,
            };
            let client = Client::for_order(Box::new(Vec::<u8>::new()));
            assert_eq!(
                order.start(&client, limits, &stop).err().as_deref(),
                Some("The order must be a text file.")
            );
            assert!(
                !Accounts::for_host()
                    .redact(address)
                    .contains(&"a".repeat(10))
            );
            return;
        }
        let address = format!("http://user:{}@localhost:1234", "a".repeat(10));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "order::tests::order_hands_on_proxy_environment_and_keeps_it_redacted",
            ])
            .env("NUVO_TEST_ORDER_PROXY", "1")
            .env("HTTPS_PROXY", address)
            .env("NUVO_PROVIDER_URL", "http://localhost/v1")
            .env("NUVO_MODEL", "fixture")
            .env_remove("NUVO_PROVIDER_KEY")
            .env_remove("NUVO_PLAN")
            .env_remove("NUVO_PARTNER")
            .env_remove("NUVO_FUSION")
            .env_remove("NUVO_MODELS")
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn background_is_cleaned_before_cutting_and_appears_in_both_results() {
        let fixture = format!("fixture {} end", "x".repeat(20));
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            Some(fixture.clone()),
            Some("chat_completions".into()),
            Some("fixture".into()),
            None,
        );
        let config = Config {
            accounts: Accounts::from_start(provider, ""),
            home: std::path::PathBuf::new(),
            emx_file: None,
            cortex: None,
        };
        let mut background = Vec::new();
        let mut commands = vec![format!("{}{}", "a".repeat(70), fixture)];
        commands.extend((0..8).map(|n| format!("sleep {n}")));
        collect_background(&mut background, commands, &config);
        assert_eq!(background.len(), 5);
        assert_eq!(background[0], format!("{}[key remov", "a".repeat(70)));
        assert!(
            background
                .iter()
                .all(|command| command.chars().count() <= 80)
        );
        let result = tempfile::NamedTempFile::new().unwrap();
        let event = tempfile::NamedTempFile::new().unwrap();
        let mut ending = Ending::new(0, "finished", "Done.");
        ending.background = background.clone();
        let file = Ok(result.reopen().unwrap());
        let ending = ending.persist(file, None, Some("Done."), [None; 3], &[]);
        assert_eq!(
            fs::read_to_string(result.path()).unwrap(),
            format!("Done.\n\nEnded with this run: {}.\n", background.join("; "))
        );
        ending.report(&Client::for_order(Box::new(event.reopen().unwrap())));
        let mut text = String::new();
        event.reopen().unwrap().read_to_string(&mut text).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["ended_in_background"], serde_json::json!(background));
    }

    #[test]
    fn usage_lines_for_two_models_add_up_in_the_order_end() {
        let event = tempfile::NamedTempFile::new().unwrap();
        let client = Client::for_order(Box::new(event.reopen().unwrap()));
        let calls = [
            ("a/one", "answer", 8),
            ("b/two", "review", 5),
            ("a/one", "shorten", 3),
        ];
        for (model, purpose, input) in calls {
            let usage = Usage {
                input,
                output: 2,
                ..Usage::default()
            };
            client.call_usage("", purpose, model, None, (usage, false), Some(0.25));
        }
        Ending::new(0, "finished", "Done.").report(&client);
        let wire = fs::read_to_string(event.path()).unwrap();
        let lines: Vec<Value> = wire
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), calls.len() + 1);
        for (line, (model, purpose, input)) in lines.iter().zip(calls) {
            assert_eq!(line["type"], "usage");
            assert_eq!(line["model"], model);
            assert_eq!(line["purpose"], purpose);
            assert_eq!(line["usage"]["input_tokens"], input);
            assert_eq!(line["usage"]["output_tokens"], 2);
            assert_eq!(line["cost"], json!({"amount": 0.25, "currency": "USD"}));
        }
        let end = &lines[calls.len()];
        assert_eq!(end["type"], "end");
        assert_eq!(
            end["spent"],
            json!([
                {"model":"a/one", "calls":2, "input_tokens":11, "output_tokens":4,
                    "cached_input_tokens":0, "cached_write_tokens":0, "cost":{"amount":0.5, "currency":"USD"}},
                {"model":"b/two", "calls":1, "input_tokens":5, "output_tokens":2,
                    "cached_input_tokens":0, "cached_write_tokens":0, "cost":{"amount":0.25, "currency":"USD"}},
            ])
        );
    }

    #[test]
    fn a_report_stands_once_and_a_short_later_word_below_it() {
        let report = "R".repeat(100);
        let (short, longer) = ("s".repeat(49), "l".repeat(70));
        let later = |word: &str| format!("{report}\n\nLater, after a check or a repair:\n{word}");
        for (texts, whole) in [
            (vec![&report], report.clone()),
            (vec![&report, &report], report.clone()),
            (vec![&report, &short], later(&short)),
            (vec![&report, &short, &report], report.clone()),
            (vec![&report, &longer], longer.clone()),
            (vec![&report, &short, &longer, &report], report.clone()),
        ] {
            let mut said = Said::default();
            texts.into_iter().for_each(|text| said.hear(text.clone()));
            assert_eq!(said.text().as_deref(), Some(whole.as_str()));
        }
        assert_eq!(Said::default().text(), None);
    }

    #[test]
    fn environment_names_must_be_safe() {
        for name in [
            "A",
            "_",
            "_1",
            "SHOP_SETTING",
            "build_mode",
            "LD",
            "GITHUB",
            "BASH",
            "NUVO",
        ] {
            assert!(refused_env(name).is_none(), "{name}");
        }
        for name in [
            "",
            "1ST",
            "A-B",
            "A=B",
            "A B",
            "é",
            "A\nB",
            "my_key",
            "tokenize",
            "SECRET",
            "Password",
            "pWd",
            "credentials",
            "oauth",
            "CookieJar",
            "PATH",
            "home",
            "TMPDIR",
            "term",
            "PAGER",
            "env",
            "SHELLOPTS",
            "bashopts",
            "LD_PRELOAD",
            "ld_any",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "bash_any",
            "GIT_DIR",
            "git_any",
            "NUVO_MODEL",
            "nuvo_any",
        ] {
            assert!(refused_env(name).is_some(), "{name}");
        }
    }

    // Two callers lean on `asked`: the order hears the last line of an answer (890), the agent
    // every line of the reply (agent.rs:1040). Both get the same three answers from it.

    // A turn that says nothing arrives as an empty text, and `hear` counts it as the shortest
    // word there is (874: 0 * 2 < any report), so it stands as the word below the report and the
    // result file ends with that header and nothing under it. Ignored: the repair is one guard at
    // the top of `Said::hear`, outside the tests module.
}
