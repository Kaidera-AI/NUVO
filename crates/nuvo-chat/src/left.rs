// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What commands left running in the background. The model hears what has ended since its last
//! answer, also after NUVO was closed; an app that can show the programs hears of each one.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    client::{Client, lock},
    shell::Left,
    store::Store,
};

const SIDECAR: &str = "left";
const MOST: usize = 20;
/// So often a quiet chat looks whether its programs still run.
const LOOK: Duration = Duration::from_secs(if cfg!(target_os = "linux") { 2 } else { 5 });

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Ended,
    /// By the person, in the app.
    Stopped,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Program {
    left: Left,
    state: State,
    /// The app hears about a stop after the state is saved.
    #[serde(skip)]
    pending_stop: bool,
}

impl Program {
    fn told(&self) -> Value {
        let mut task = json!({
            "task_id": self.left.id(),
            "kind": "bash",
            "description": self.left.name,
        });
        if self.state == State::Running {
            task["sessionUpdate"] = json!("task_backgrounded");
            return task;
        }
        task["explicitly_killed"] = json!(self.state == State::Stopped);
        json!({"sessionUpdate": "task_completed", "task_snapshot": task})
    }
}

#[derive(Default)]
pub(crate) struct Background {
    programs: Mutex<Vec<Program>>,
    /// The file beside the chat does not say this yet.
    unsaved: AtomicBool,
    watched: AtomicBool,
}

const ENDED: &str = "[From NUVO, not the user] What ran in the background has ended:";
pub(crate) const STILL_RAN: &str = "[From NUVO, not the user] When the earlier part of this chat was shortened, these programs still ran in the background:";

/// A note that only informs. Others send the model back to its work, and then what the user asked
/// is still open.
pub(crate) fn only_informs(note: &str) -> bool {
    note.starts_with(ENDED) || note.starts_with(STILL_RAN)
}

impl Background {
    pub(crate) fn of(store: Option<&Store>) -> Self {
        let programs = store.and_then(|store| store.remembered(SIDECAR));
        Self {
            programs: Mutex::new(programs.unwrap_or_default()),
            ..Self::default()
        }
    }

    /// Bash has just said what it left running.
    pub(crate) fn add(&self, client: &Client, session: &str, running: Vec<Left>) {
        let mut programs = lock(&self.programs);
        for left in running {
            if programs.len() < MOST && !programs.iter().any(|program| program.left.is(&left)) {
                let program = Program {
                    left,
                    state: State::Running,
                    pending_stop: false,
                };
                self.unsaved.store(true, Ordering::Relaxed);
                client.background(session, &program.told());
                programs.push(program);
            }
        }
        drop(programs);
        self.look(client, session);
    }

    /// Whether one still runs. The app hears which ones have ended.
    pub(crate) fn look(&self, client: &Client, session: &str) -> bool {
        let mut programs = lock(&self.programs);
        let mut running: Vec<_> = programs
            .iter_mut()
            .filter(|program| program.state == State::Running)
            .collect();
        if running.is_empty() {
            return false;
        }
        let lefts: Vec<_> = running.iter().map(|program| &program.left).collect();
        let runs = Left::run(&lefts);
        for (program, runs) in running.iter_mut().zip(&runs) {
            if !runs {
                program.state = State::Ended;
                self.unsaved.store(true, Ordering::Relaxed);
                client.background(session, &program.told());
            }
        }
        runs.contains(&true)
    }

    /// The names of those that still run right now, as the person sees them. Nothing is changed
    /// or told.
    pub(crate) fn running(&self) -> Vec<String> {
        let programs = lock(&self.programs);
        let lefts: Vec<_> = programs
            .iter()
            .filter(|program| program.state == State::Running)
            .map(|program| &program.left)
            .collect();
        let runs = Left::run(&lefts);
        lefts
            .into_iter()
            .zip(runs)
            .filter(|(_, runs)| *runs)
            .map(|(left, _)| left.name.clone())
            .collect()
    }

    /// For the model, once: what it believes to run and what does not.
    pub(crate) fn ended(&self) -> Option<String> {
        let mut programs = lock(&self.programs);
        let ended: Vec<_> = programs
            .extract_if(.., |program| {
                program.state != State::Running && !program.pending_stop
            })
            .map(|program| {
                let by = match program.state {
                    State::Stopped => " (the user stopped it)",
                    _ => "",
                };
                format!("\n- {}{by}", program.left.name)
            })
            .collect();
        if ended.is_empty() {
            return None;
        }
        self.unsaved.store(true, Ordering::Relaxed);
        Some(format!(
            "{ENDED}{}\n\
             Do not say that it runs. Start it again when it is needed.",
            ended.concat()
        ))
    }

    /// At the end of an answer, so that the next NUVO knows it too.
    pub(crate) fn save(
        &self,
        client: &Client,
        session: &str,
        store: Option<&Store>,
    ) -> Result<(), String> {
        self.save_programs(client, session, store, &mut lock(&self.programs))
    }

    fn save_programs(
        &self,
        client: &Client,
        session: &str,
        store: Option<&Store>,
        programs: &mut [Program],
    ) -> Result<(), String> {
        if self.unsaved.swap(false, Ordering::Relaxed)
            && let Some(store) = store
            && let Err(why) = store.remember(SIDECAR, &programs)
        {
            self.unsaved.store(true, Ordering::Relaxed);
            return Err(why);
        }
        for program in programs {
            if std::mem::take(&mut program.pending_stop) {
                client.background(session, &program.told());
            }
        }
        Ok(())
    }

    /// The person stops one of them in the app.
    pub(crate) fn stop(
        &self,
        client: &Client,
        session: &str,
        id: &str,
        store: Option<&Store>,
    ) -> Result<Value, String> {
        let outcome = |outcome| json!({"result": {"taskId": id, "outcome": outcome}});
        let mut programs = lock(&self.programs);
        // Hold the lock through the stop so the regular look cannot report a natural exit.
        let program = programs
            .iter_mut()
            .find(|program| program.state == State::Running && program.left.id() == id);
        let result = match program {
            Some(program) => match program.left.stop() {
                Ok(killed) => {
                    let (state, reply) = if killed {
                        (State::Stopped, "killed")
                    } else {
                        (State::Ended, "already_exited")
                    };
                    program.state = state;
                    program.pending_stop = true;
                    self.unsaved.store(true, Ordering::Relaxed);
                    outcome(reply)
                }
                Err(error) => {
                    self.unsaved.store(true, Ordering::Relaxed);
                    json!({"result": null, "error": error})
                }
            },
            None => outcome("already_exited"),
        };
        self.save_programs(client, session, store, &mut programs)?;
        Ok(result)
    }

    /// While nobody asks anything, the app still hears when one ends.
    pub(crate) fn watch(self: &Arc<Self>, client: &Arc<Client>, session: &str) {
        if !client.shows_background() || self.watched.swap(true, Ordering::Relaxed) {
            return;
        }
        let (background, client) = (Arc::downgrade(self), Arc::clone(client));
        let session = session.to_owned();
        std::thread::spawn(move || {
            while let Some(background) = background.upgrade() {
                if !background.look(&client, &session) {
                    background.watched.store(false, Ordering::Relaxed);
                    return;
                }
                drop(background);
                std::thread::sleep(LOOK);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn a_saved_program_from_another_boot_has_ended() {
        use crate::process::SpawnLocked;
        use std::os::unix::process::CommandExt;

        let mut child = crate::shell::Ending(
            std::process::Command::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn_locked()
                .unwrap(),
        );
        let left = Left::of(&child.0, "fixture");
        let id = left.id();
        let mut saved = serde_json::to_value(left).unwrap();
        let boot_id = saved["boot_id"].clone();
        saved["boot_id"] = json!("another boot");
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "fixture").unwrap();
        let save = |left| {
            store
                .remember(SIDECAR, &json!([{"left":left,"state":"running"}]))
                .unwrap();
        };
        save(saved.clone());
        let client = Client::new(Box::new(std::io::sink()));
        let reopen = || Background::of(Some(&store));
        let background = reopen();
        assert!(!background.look(&client, "fixture"));
        assert!(background.ended().unwrap().contains("fixture"));

        let background = reopen();
        let reply = background
            .stop(&client, "fixture", &id, Some(&store))
            .unwrap();
        assert_eq!(reply["result"]["outcome"], "already_exited");
        assert!(child.0.try_wait().unwrap().is_none());

        assert!(boot_id.is_string());
        saved["boot_id"] = boot_id;
        save(saved.clone());
        assert!(reopen().look(&client, "fixture"));
        saved.as_object_mut().unwrap().remove("boot_id");
        save(saved);
        assert!(reopen().look(&client, "fixture"));
    }

    #[test]
    fn a_recorded_child_keeps_a_program_running_after_its_parent_has_gone() {
        use std::os::unix::process::CommandExt;

        let sleeper = || {
            crate::shell::Ending(
                std::process::Command::new("sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .unwrap(),
            )
        };
        let mut parent = sleeper();
        let mut child = sleeper();
        let mut left = serde_json::to_value(Left::of(&parent.0, "fixture")).unwrap();
        let child_process = serde_json::to_value(Left::of(&child.0, "")).unwrap();
        left["known"] = json!({ child.0.id().to_string(): child_process["started"] });
        let left: Left = serde_json::from_value(left).unwrap();
        let id = left.id();
        parent.0.kill().unwrap();
        parent.0.wait().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "fixture").unwrap();
        let background = Background::of(Some(&store));
        let client = Client::new(Box::new(std::io::sink()));
        background.add(&client, "fixture", vec![left]);
        background.save(&client, "fixture", Some(&store)).unwrap();
        let background = Background::of(Some(&store));
        assert!(background.look(&client, "fixture"));
        assert!(background.ended().is_none());
        let reply = background
            .stop(&client, "fixture", &id, Some(&store))
            .unwrap();
        assert_eq!(reply["result"]["outcome"], "killed", "{reply}");
        child.0.wait().unwrap();
        assert!(!background.look(&client, "fixture"));
        assert!(background.ended().unwrap().contains("fixture"));
    }

    #[test]
    fn a_reused_process_number_is_already_gone() {
        use std::os::unix::process::CommandExt;

        let mut child = crate::shell::Ending(
            std::process::Command::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let mut stale = serde_json::to_value(Left::of(&child.0, "fixture")).unwrap();
        stale["started"] = json!("older");
        let left: Left = serde_json::from_value(stale).unwrap();
        let id = left.id();
        let background = Background::default();
        lock(&background.programs).push(Program {
            left,
            state: State::Running,
            pending_stop: false,
        });
        let client = Client::new(Box::new(std::io::sink()));
        let reply = background.stop(&client, "fixture", &id, None).unwrap();
        assert!(child.0.try_wait().unwrap().is_none());
        assert_eq!(reply["result"]["outcome"], "already_exited");
    }

    #[test]
    fn a_retried_stop_reports_completion_once_it_is_saved() {
        use std::io::{BufRead, BufReader, Seek};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "fixture").unwrap();
        let blocked = dir.path().join("chats/fixture.left.new");
        std::fs::create_dir(&blocked).unwrap();
        let mut output = tempfile::tempfile().unwrap();
        let client = Client::new(Box::new(output.try_clone().unwrap()));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/background":true}}}));
        let background = Background::of(Some(&store));
        let mut child = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = Left::of(&child, "fixture program");
        let id = left.id();
        background.add(&client, "fixture", vec![left]);
        let stop = || background.stop(&client, "fixture", &id, Some(&store));
        let mut completed = || {
            output.rewind().unwrap();
            BufReader::new(&mut output)
                .lines()
                .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
                .filter(|message| message["method"] == "_kaidera/task_completed")
                .count()
        };
        assert!(stop().is_err());
        child.wait().unwrap();
        assert_eq!(completed(), 0);
        std::fs::remove_dir(blocked).unwrap();
        let retry = stop().unwrap();
        assert_eq!(completed(), 1);
        assert_eq!(retry["result"]["outcome"], "already_exited");
        assert!(
            Background::of(Some(&store))
                .ended()
                .unwrap()
                .contains("the user stopped it")
        );
        assert_eq!(stop().unwrap()["result"]["outcome"], "already_exited");
        assert_eq!(completed(), 1);
    }

    /// The regular look may see the end of a program before its stop is over.
    #[test]
    fn a_stopped_program_has_not_ended_by_itself() {
        let client = Client::new(Box::new(std::io::sink()));
        for _ in 0..3 {
            let mut child = std::process::Command::new("sleep")
                .arg("97")
                .spawn()
                .unwrap();
            let left = Left::of(&child, "sleep 97");
            let id = left.id();
            let background = Background::default();
            background.add(&client, "chat", vec![left]);
            let stopping = AtomicBool::new(true);
            let looked = std::sync::Barrier::new(2);
            let outcome = std::thread::scope(|scope| {
                scope.spawn(|| {
                    background.look(&client, "chat");
                    looked.wait();
                    while stopping.load(Ordering::Relaxed) {
                        // Give Stop a chance to take the lock between looks.
                        std::thread::sleep(Duration::from_millis(1));
                        background.look(&client, "chat");
                    }
                });
                looked.wait();
                let outcome = background.stop(&client, "chat", &id, None);
                stopping.store(false, Ordering::Relaxed);
                outcome
            });
            child.wait().unwrap();
            let outcome = outcome.unwrap();
            assert_eq!(outcome["result"]["outcome"], "killed", "{outcome}");
            let told = background.ended().unwrap();
            assert!(told.contains("- sleep 97 (the user stopped it)"), "{told}");
        }
    }

    /// Bash says on each turn what it left running, also what it said on the turn before.
    #[test]
    fn a_program_that_bash_reports_again_is_not_listed_twice() {
        let mut child = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = Left::of(&child, "sleep 97");
        let background = Background::default();
        let client = Client::new(Box::new(std::io::sink()));
        background.add(&client, "chat", vec![left.clone()]);
        background.add(&client, "chat", vec![left]);
        assert_eq!(lock(&background.programs).len(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!background.look(&client, "chat"));
        let told = background.ended().unwrap();
        assert_eq!(told.matches("- sleep 97").count(), 1, "{told}");
    }

    /// What the app has heard so far about the programs. The file is opened afresh for each
    /// look, so a write never moves the reading, and a message that is not fully written has
    /// no newline at its end yet and is left out.
    fn heard(output: &tempfile::NamedTempFile, method: &str) -> Vec<Value> {
        use std::io::Read;

        let mut text = String::new();
        output.reopen().unwrap().read_to_string(&mut text).unwrap();
        text.split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|message| message["method"] == method)
            .map(|message| message["params"]["update"].clone())
            .collect()
    }

    /// Only an app that shows them hears of the programs, each one as it comes and as it ends.
    #[test]
    fn the_app_hears_of_a_program_when_it_comes_and_when_it_ends_by_itself() {
        let output = tempfile::NamedTempFile::new().unwrap();
        let client = Client::new(Box::new(output.reopen().unwrap()));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/background":true}}}));
        let mut child = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = Left::of(&child, "sleep 97");
        let id = left.id();
        let background = Background::default();
        background.add(&client, "chat", vec![left]);
        let shown = heard(&output, "_kaidera/task_backgrounded");
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert_eq!(shown[0]["task_id"], id);

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!background.look(&client, "chat"));
        let shown = heard(&output, "_kaidera/task_completed");
        assert_eq!(shown.len(), 1, "{shown:?}");
        let task = &shown[0]["task_snapshot"];
        assert_eq!(task["task_id"], id);
        assert_eq!(task["explicitly_killed"], false);
    }

    /// Stop came after the program had ended by itself, and NUVO was closed before the next
    /// prompt. The model hears of it once, not on every prompt and not again after a restart.
    #[test]
    fn an_ended_program_is_told_to_the_model_once_also_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path(), "fixture").unwrap();
        let client = Client::new(Box::new(std::io::sink()));
        let mut child = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = Left::of(&child, "sleep 97");
        let id = left.id();
        let background = Background::of(Some(&store));
        background.add(&client, "fixture", vec![left]);
        child.kill().unwrap();
        child.wait().unwrap();
        let reply = background
            .stop(&client, "fixture", &id, Some(&store))
            .unwrap();
        assert_eq!(reply["result"]["outcome"], "already_exited");

        let background = Background::of(Some(&store));
        assert!(background.ended().unwrap().contains("- sleep 97\n"));
        assert!(background.ended().is_none());
        background.save(&client, "fixture", Some(&store)).unwrap();
        assert!(Background::of(Some(&store)).ended().is_none());
    }

    /// After an answer with nothing running the watcher has stopped. A program that starts
    /// later is watched again, so the app hears when it ends while nobody asks anything.
    #[test]
    fn a_program_that_starts_after_the_watcher_stopped_is_watched_again() {
        use std::time::Instant;

        let output = tempfile::NamedTempFile::new().unwrap();
        let client = Arc::new(Client::new(Box::new(output.reopen().unwrap())));
        client.meet(&json!({"clientCapabilities":{"_meta":{"kaidera/background":true}}}));
        let background = Arc::new(Background::default());
        background.watch(&client, "chat");
        let end = Instant::now() + Duration::from_secs(10);
        while background.watched.load(Ordering::Relaxed) {
            assert!(Instant::now() < end, "the watcher did not stop");
            std::thread::sleep(Duration::from_millis(1));
        }

        let mut child = std::process::Command::new("sleep")
            .arg("97")
            .spawn()
            .unwrap();
        let left = Left::of(&child, "sleep 97");
        let id = left.id();
        background.add(&client, "chat", vec![left]);
        child.kill().unwrap();
        child.wait().unwrap();
        background.watch(&client, "chat");
        let end = Instant::now() + Duration::from_secs(10);
        while !heard(&output, "_kaidera/task_completed")
            .iter()
            .any(|update| update["task_snapshot"]["task_id"] == id)
        {
            assert!(
                Instant::now() < end,
                "the app did not hear that the program ended"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
