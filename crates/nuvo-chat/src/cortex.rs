// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Cortex through its own command: who is signed in, and the project memory.

use std::{
    io::Read,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::config::{Cortex, child, lies_in};

pub const PANE: &str = "CORTEX_PANE_ID";
const LIMIT: Duration = Duration::from_secs(10);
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
    if cortex.program.parent().is_some_and(|place| lies_in(place, folder)) {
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
        .spawn()
        .map_err(|error| format!("Cortex did not start: {error}"))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(pipe) = pipe {
                let _ = pipe.take(MAX_ANSWER).read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let out = read(process.stdout.take().map(|pipe| Box::new(pipe) as _));
    let err = read(process.stderr.take().map(|pipe| Box::new(pipe) as _));
    let end = Instant::now() + LIMIT;
    let status = loop {
        match process.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = process.kill();
                let _ = process.wait();
                return Err("Cortex did not answer in time.".into());
            }
        }
    };
    let (out, err) = (
        out.join().unwrap_or_default(),
        err.join().unwrap_or_default(),
    );
    if status.success() {
        Ok(out)
    } else {
        Err(plain(format!("{}{}", err.trim(), out.trim())))
    }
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
    let day = text(&record["created_at"]).chars().take(10).collect::<String>();
    let head = [text(&record["type"]), day, text(&record["state"])].join(", ");
    let why = text(&record["fields"]["why"]);
    let body = text(&record["body"]);
    let why = if why.is_empty() || body.contains(&why) { String::new() } else { format!("Why: {why}") };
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

/// The worker named by a message that opens with the line `boot <worker>`.
pub fn named(text: &str) -> Option<&str> {
    let mut words = text.trim_start().lines().next()?.split_whitespace();
    let (Some("boot"), Some(worker), None) = (words.next(), words.next(), words.next()) else {
        return None;
    };
    let plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    (worker.len() <= 32 && !worker.starts_with('-') && worker.bytes().all(plain)).then_some(worker)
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
        Some(worker) if worker != briefing.worker => Err(format!(
            "This chat works as {}. Open a new chat for {worker}.",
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
        "You are signed in to Cortex as {worker} ({role}), and this is your briefing. \
         Do not run boot again.\n"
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
        assert_eq!(named("\nboot ada \nThen fix it."), Some("ada"));
        for other in [
            "boot",
            "boot the server",
            "Boot ada",
            "boot ../ada",
            "boot --x",
            "reboot ada",
        ] {
            assert_eq!(named(other), None, "{other}");
        }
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
}
