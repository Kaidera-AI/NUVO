// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Cortex through its own command: who is signed in, and the project memory.

use std::{
    io::{self, Read},
    os::fd::AsFd,
    path::Path,
    process::{Child, Stdio},
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::config::{Cortex, child, lies_in};
use crate::process::SpawnLocked;
use crate::shell::nonblocking;

pub const PANE: &str = "CORTEX_PANE_ID";
const LIMIT: Duration = Duration::from_secs(10);
/// How long NUVO waits after Cortex ended for what a holder of its pipe may still write.
const CLOSE: Duration = Duration::from_secs(2);
/// After Cortex ended, a pipe that stays open but gives nothing new for this long is done.
const QUIET: Duration = Duration::from_millis(200);
const MAX_ANSWER: u64 = 1024 * 1024;
const MAX_BRIEFING: usize = 40 * 1024;

/// `pane` is the name under which Cortex keeps who this chat is. A chat has no
/// terminal, which Cortex would take otherwise.
pub fn run(
    cortex: &Cortex,
    folder: &Path,
    pane: Option<&str>,
    args: &[&str],
) -> Result<String, String> {
    let (command, rest) = args.split_first().ok_or("No Cortex command.")?;
    if cortex
        .program
        .parent()
        .is_some_and(|place| lies_in(place, folder))
    {
        return Err("The program cortex lies in this project, so NUVO does not start it.".into());
    }
    let mut process = child(&cortex.program);
    process.args(command.split(' '));
    if let Some(profile) = &cortex.profile {
        process.args(["--profile", profile]);
    }
    if let Some(pane) = pane {
        process.env(PANE, pane);
    }
    let mut process = process
        .args(rest)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_locked()
        .map_err(|error| format!("Cortex did not start: {error}"))?;
    // Both pipes are read without waiting, as `read_git` reads Git's: a program that Cortex
    // started, or one that began in the same moment, may hold a pipe open long after Cortex
    // wrote the last of its answer.
    let pipes = [pipe(process.stdout.take()), pipe(process.stderr.take())];
    let [out, err] = match pipes {
        [Ok(out), Ok(err)] => [out, err],
        [Err(why), _] | [_, Err(why)] => {
            stop(&mut process, false);
            return Err(why);
        }
    };
    let mut pipes = [out, err];
    let mut text = [Vec::new(), Vec::new()];
    let mut open = [true, true];
    let end = Instant::now() + LIMIT;
    let (mut status, mut fresh_at, mut closed_by) = (None, end, end);
    let status = loop {
        let mut fresh = false;
        for ((pipe, text), open) in pipes.iter_mut().zip(text.iter_mut()).zip(open.iter_mut()) {
            fresh |= match take(pipe.as_mut(), text, open) {
                Ok(fresh) => fresh,
                Err(error) => {
                    stop(&mut process, status.is_some());
                    return Err(format!("Cortex's answer could not be read: {error}"));
                }
            };
        }
        match status {
            None => match process.try_wait() {
                Ok(Some(found)) => {
                    status = Some(found);
                    fresh_at = Instant::now();
                    closed_by = fresh_at + CLOSE;
                }
                Ok(None) if Instant::now() < end => {}
                _ => {
                    stop(&mut process, false);
                    return Err("Cortex did not answer in time.".into());
                }
            },
            // Both pipes are closed: everything is in.
            Some(_) if !open[0] && !open[1] => break status.take().unwrap(),
            Some(_) => {
                if fresh {
                    fresh_at = Instant::now();
                }
                // What Cortex wrote was in the pipes when it ended; a holder that goes on
                // writing may keep NUVO only until `CLOSE`.
                if fresh_at.elapsed() >= QUIET || Instant::now() >= closed_by {
                    break status.take().unwrap();
                }
            }
        }
        if !fresh {
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    if status.success() {
        Ok(String::from_utf8_lossy(&text[0]).into_owned())
    } else {
        let said = plain(format!(
            "{}{}",
            String::from_utf8_lossy(&text[1]).trim(),
            String::from_utf8_lossy(&text[0]).trim()
        ));
        Err(if said.is_empty() {
            format!("Cortex failed without a word ({status}).")
        } else {
            said
        })
    }
}

/// A pipe of Cortex, read without waiting. One that is missing counts as closed and empty.
fn pipe(pipe: Option<impl Read + AsFd + 'static>) -> Result<Box<dyn Read>, String> {
    let Some(pipe) = pipe else {
        return Ok(Box::new(io::empty()));
    };
    nonblocking(&pipe).map_err(|error| format!("Cortex's answer could not be read: {error}"))?;
    Ok(Box::new(pipe))
}

/// Ends Cortex on a way out that is not its own end, as at the time limit, and waits for it. One
/// that ended is only waited for: its number may belong to another program already. Programs
/// that Cortex left behind on purpose are not touched.
fn stop(process: &mut Child, ended: bool) {
    if !ended {
        let _ = process.kill();
    }
    let _ = process.wait();
}

/// The most one call of `take` reads, so that it ends also where something always has more.
const ONE_CALL: u64 = 4 * MAX_ANSWER;

/// What a pipe holds just now, up to `ONE_CALL` in one call. Of all that came only the first
/// `MAX_ANSWER` bytes are kept and the rest is thrown away, so that Cortex, which may have more
/// to say, can still end. Says whether bytes were kept; a pipe that came to its end is closed
/// from then on.
fn take(pipe: &mut dyn Read, text: &mut Vec<u8>, open: &mut bool) -> io::Result<bool> {
    if !*open {
        return Ok(false);
    }
    let mut buffer = [0; 64 * 1024];
    let mut fresh = false;
    let mut seen = 0;
    while seen < ONE_CALL {
        match pipe.read(&mut buffer) {
            Ok(0) => {
                *open = false;
                return Ok(true);
            }
            Ok(size) => {
                seen += size as u64;
                let room = MAX_ANSWER.saturating_sub(text.len() as u64) as usize;
                fresh |= size.min(room) > 0;
                text.extend_from_slice(&buffer[..size.min(room)]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error),
        }
    }
    Ok(fresh)
}

/// Asked for JSON, Cortex also refuses in JSON. A person gets its sentence.
fn plain(answer: String) -> String {
    let title = serde_json::from_str::<Value>(&answer)
        .ok()
        .and_then(|answer| answer["error"]["title"].as_str().map(str::to_owned));
    title.unwrap_or(answer)
}

/// All of one record. Without JSON, Cortex shows only its title.
pub fn record(answer: &str) -> String {
    let Ok(record) = serde_json::from_str::<Value>(answer) else {
        return answer.to_owned();
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let day = text(&record["created_at"])
        .chars()
        .take(10)
        .collect::<String>();
    let head = [text(&record["type"]), day, text(&record["state"])].join(", ");
    let why = text(&record["fields"]["why"]);
    let body = text(&record["body"]);
    let why = if why.is_empty() || body.contains(&why) {
        String::new()
    } else {
        format!("Why: {why}")
    };
    [head, text(&record["summary"]), why, body]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub struct Briefing {
    pub worker: String,
    pub text: String,
    /// The EMX page came with it.
    pub emx: bool,
}

/// The worker named by a message that opens with the line `boot <worker>` or
/// `boot <worker>@<project>`, which Cortex asks for when a name is in two projects.
pub fn named(text: &str) -> Option<&str> {
    let mut words = text.trim_start().lines().next()?.split_whitespace();
    let (Some("boot" | "Boot"), Some(worker), None) = (words.next(), words.next(), words.next())
    else {
        return None;
    };
    let plain = |word: &str| {
        let letter = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        !word.is_empty() && word.len() <= 32 && !word.starts_with('-') && word.bytes().all(letter)
    };
    let mut parts = worker.splitn(2, '@');
    parts.all(plain).then_some(worker)
}

/// With a name, Cortex also remembers it for the later commands of this chat. A
/// host's own profile stands over that: every later command would still use it.
pub fn briefing(
    cortex: &Cortex,
    folder: &Path,
    worker: Option<&str>,
    pane: &str,
) -> Result<Briefing, String> {
    let named = worker.filter(|_| cortex.profile.is_none());
    let answer = match named {
        Some(worker) => run(
            cortex,
            folder,
            Some(pane),
            &["boot", worker, "--format", "json"],
        )?,
        None => run(cortex, folder, None, &["boot", "--format", "json"])?,
    };
    let boot: Value = serde_json::from_str(&answer).map_err(|_| "Cortex sent no briefing.")?;
    let briefing = compose(&boot).ok_or("Cortex named no worker.")?;
    match worker {
        Some(worker) if worker.split('@').next() != Some(&briefing.worker) => Err(format!(
            "This chat works as {}. Open a new chat for {worker}.",
            briefing.worker
        )),
        // The profile names no project, so nobody can say that it is this one.
        Some(worker) if worker.contains('@') && cortex.profile.is_some() => Err(format!(
            "The app that started this chat has signed it in to Cortex as {}, in the project it \
             chose. Another project cannot be chosen here.",
            briefing.worker
        )),
        _ => Ok(briefing),
    }
}

fn compose(boot: &Value) -> Option<Briefing> {
    let worker = boot["identity"]["name"].as_str()?.to_owned();
    let role = boot["identity"]["role"].as_str().unwrap_or("worker");
    let list = |name: &str| boot[name].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut text = format!(
        "NUVO has signed you in to Cortex as {worker} ({role}), and this is your briefing. When the \
         person writes `boot {worker}`, it is already done: say in one or two lines who you are and \
         what waits for you. Do not run boot again.\n"
    );
    for (name, title) in [("claimed", "in your hand"), ("pending", "waiting for you")] {
        if !list(name).is_empty() {
            let rows = serde_json::to_string(list(name)).unwrap_or_default();
            text.push_str(&format!("Handoffs {title}: {rows}\n"));
        }
    }
    let mut emx = false;
    for skill in list("skills") {
        let slug = skill["slug"].as_str().unwrap_or_default();
        let Some(body) = skill["body"].as_str() else {
            let what = skill["description"].as_str().unwrap_or_default();
            text.push_str(&format!(
                "Skill {slug}: {what} Read it with: cortex boot --skill-body {slug}\n"
            ));
            continue;
        };
        emx |= body.contains("Efficiency Matrix");
        text.push_str(&format!("\n<skill name=\"{slug}\">\n{body}\n</skill>\n"));
    }
    for rule in list("rule_layers") {
        if let Some(body) = rule["body"].as_str() {
            text.push_str(&format!("\n<rules>\n{body}\n</rules>\n"));
        }
    }
    if text.len() > MAX_BRIEFING {
        let mut end = MAX_BRIEFING;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[The briefing is longer. Read the rest with: cortex boot]\n");
    }
    Some(Briefing { worker, text, emx })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_plain_boot_line_names_a_worker() {
        assert_eq!(named("boot ada"), Some("ada"));
        assert_eq!(named("Boot ada"), Some("ada"));
        assert_eq!(named("\nboot ada \nThen fix it."), Some("ada"));
        assert_eq!(named("boot ada@shop"), Some("ada@shop"));
        for other in [
            "boot",
            "boot the server",
            "boot Ada",
            "boot ../ada",
            "boot --x",
            "boot ada@",
            "boot @shop",
            "boot ada@shop.example",
            "reboot ada",
        ] {
            assert_eq!(named(other), None, "{other}");
        }
    }

    #[test]
    fn a_failure_without_a_word_still_says_what_happened() {
        let cortex = |program: &str| Cortex {
            program: crate::config::find(program).unwrap(),
            profile: None,
        };
        let why = run(&cortex("false"), Path::new("/"), None, &["search"]).unwrap_err();
        assert!(
            why.starts_with("Cortex failed without a word (exit status: 1)"),
            "{why}"
        );
        assert_eq!(
            run(&cortex("true"), Path::new("/"), None, &["search"]).unwrap(),
            ""
        );
    }

    #[test]
    fn a_refusal_is_a_sentence() {
        let refusal = r#"{"error":{"code":"worker_profile_not_found","title":"Install it."}}"#;
        assert_eq!(plain(refusal.into()), "Install it.");
        assert_eq!(plain("not signed in".into()), "not signed in");
        assert_eq!(plain(r#"{"error":{}}"#.into()), r#"{"error":{}}"#);
    }

    #[test]
    fn a_record_is_read_with_its_text() {
        let answer = json!({"type": "decision", "created_at": "2026-12-23T04:55:09Z", "state": "active",
            "summary": "We ship on Fridays", "body": "The shop is open then.", "fields": {"why": "fewer calls"}});
        assert_eq!(
            record(&answer.to_string()),
            "decision, 2026-12-23, active\n\nWe ship on Fridays\n\nWhy: fewer calls\n\nThe shop is open then."
        );
        assert_eq!(record("no JSON"), "no JSON");
    }

    #[test]
    fn a_briefing_names_the_worker_and_carries_the_page() {
        let boot = json!({
            "identity": {"name": "ada", "role": "worker"},
            "pending": [{"title": "Fix it"}],
            "skills": [{"slug": "w", "body": "This is the Efficiency Matrix"}, {"slug": "z", "body": null}],
            "rule_layers": [{"body": "Be kind"}],
        });
        let briefing = compose(&boot).unwrap();
        assert_eq!(briefing.worker, "ada");
        assert!(briefing.emx);
        for part in ["Fix it", "Efficiency Matrix", "--skill-body z", "Be kind"] {
            assert!(briefing.text.contains(part), "{part}");
        }
        assert!(compose(&json!({})).is_none());
    }

    /// Cortex is `sh` here, so a test can say exactly what it prints and what it leaves behind.
    fn sh() -> Cortex {
        Cortex {
            program: crate::config::find("sh").unwrap(),
            profile: None,
        }
    }

    /// A program that Cortex started holds the pipe open. The answer is there once Cortex ended.
    #[test]
    fn an_answer_arrives_although_a_program_cortex_started_holds_the_pipe() {
        let started = Instant::now();
        let answer = run(
            &sh(),
            Path::new("/"),
            None,
            &["-c", "printf 'the answer'; sleep 30 & exit 0"],
        )
        .unwrap();
        assert_eq!(answer, "the answer");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn the_words_of_a_failed_cortex_arrive_although_a_program_holds_the_pipe() {
        let why = run(
            &sh(),
            Path::new("/"),
            None,
            &["-c", "printf 'why it failed' >&2; sleep 30 & exit 1"],
        )
        .unwrap_err();
        assert!(why.contains("why it failed"), "{why}");
    }

    #[test]
    fn a_long_answer_arrives_whole_although_a_program_holds_the_pipe() {
        let answer = run(
            &sh(),
            Path::new("/"),
            None,
            &[
                "-c",
                "head -c 300000 /dev/zero | tr '\\0' a; sleep 30 & exit 0",
            ],
        )
        .unwrap();
        assert_eq!(answer.len(), 300_000);
        assert!(answer.bytes().all(|byte| byte == b'a'));
    }

    /// More than NUVO keeps: the first MAX_ANSWER bytes arrive, and Cortex can still end.
    #[test]
    fn an_answer_over_the_limit_is_cut_and_cortex_can_end() {
        let started = Instant::now();
        let answer = run(
            &sh(),
            Path::new("/"),
            None,
            &["-c", "head -c 2000000 /dev/zero | tr '\\0' a; exit 0"],
        )
        .unwrap();
        assert_eq!(answer.len() as u64, MAX_ANSWER, "{}", answer.len());
        assert!(answer.bytes().all(|byte| byte == b'a'));
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
    }

    /// One that goes on printing cannot hold NUVO longer than the short wait, nor fill its memory.
    #[test]
    fn a_holder_that_prints_for_ever_does_not_hold_nuvo_long() {
        let started = Instant::now();
        let answer = run(
            &sh(),
            Path::new("/"),
            None,
            &["-c", "while true; do echo x; sleep 0.1; done & exit 0"],
        )
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "{:?}",
            started.elapsed()
        );
        assert!(answer.starts_with("x\n"), "{answer:?}");

        let answer = run(&sh(), Path::new("/"), None, &["-c", "yes & exit 0"]).unwrap();
        assert!(answer.len() as u64 <= MAX_ANSWER, "{}", answer.len());
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
