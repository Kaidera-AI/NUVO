// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! EMX, the rules of a team for its work. Asked of Cortex when it can answer, else of a
//! rules file the host names. NUVO carries no rules of its own beyond `CORE`.

use std::{collections::BTreeSet, fs, io::Read, path::Path};

use rustix::fs::{CWD, Mode, OFlags, openat};
use serde::Deserialize;

use crate::{config::Config, cortex};

/// Used when Cortex gives no EMX page.
pub const CORE: &str = "\
How to work:
- If it can be undone and stays inside the task, do it, look at the real result and report it.
- If it takes several steps, say the goal and the check first, then build in pieces that each run.
- Deleting, publishing, spending, keys and customer data need the user's go first.
- Done means you saw it run. Say plainly what you did not check.
- Write the least code that does the job.
";

const NO_RULE: &str = "If none of these answers you, EMX has no rule.";
const SHOWN: usize = 3;
const MAX_FILE: u64 = 1024 * 1024;

pub(crate) fn for_order(path: &Path, order: &str) -> Result<(Vec<String>, String), String> {
    let error = "The --emx file must be a readable rules file of at most 1 MiB in format 1.";
    let bytes = read_rules(path, MAX_FILE).map_err(|_| error)?;
    let rules: Rules = serde_json::from_slice(&bytes).map_err(|_| error)?;
    if rules.format != 1 {
        return Err(error.into());
    }
    Ok(rules.for_order(order))
}

/// Open without blocking and refuse anything but an ordinary file, so a pipe
/// nobody writes into cannot hang NUVO.
fn read_rules(path: &Path, most: u64) -> Result<Vec<u8>, ()> {
    let file: fs::File = openat(
        CWD,
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| ())?
    .into();
    if !file.metadata().map_err(|_| ())?.is_file() {
        return Err(());
    }
    let mut bytes = Vec::new();
    file.take(most.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > most {
        return Err(());
    }
    Ok(bytes)
}

#[derive(Deserialize)]
struct Rules {
    format: u32,
    version: String,
    rules: Vec<Rule>,
    #[serde(default)]
    links: Vec<Link>,
}

#[derive(Deserialize)]
struct Rule {
    id: String,
    title: String,
    statement: String,
    #[serde(default)]
    application: Option<String>,
    #[serde(default)]
    exception: Option<String>,
}

#[derive(Deserialize)]
struct Link {
    from: String,
    kind: String,
    to: String,
    #[serde(default)]
    when: Option<String>,
}

pub fn available(config: &Config) -> bool {
    config.cortex.is_some() || config.emx_file.is_some()
}

pub fn ask(
    config: &Config,
    folder: &Path,
    pane: Option<&str>,
    question: &str,
) -> Result<String, String> {
    let from_cortex = config
        .cortex
        .as_ref()
        .map(|cortex| cortex::run(cortex, folder, pane, &["emx", "--", question]));
    let refused = match from_cortex {
        Some(Ok(answer)) if !answer.trim().is_empty() => return Ok(answer),
        Some(Ok(_)) => "Cortex gave an empty answer.".to_owned(),
        Some(Err(why)) if why.contains("unrecognized subcommand") => {
            "This Cortex has no EMX yet.".to_owned()
        }
        Some(Err(why)) => why,
        None => "Cortex is not installed.".to_owned(),
    };
    let Some(path) = &config.emx_file else {
        return Err(format!("{refused} No EMX rules file is set either."));
    };
    let refused_read = "The EMX rules file cannot be read.";
    // A person names this file, and only the rules for the question go to the model.
    let bytes = read_rules(path, u64::MAX).map_err(|_| refused_read)?;
    let rules: Rules = serde_json::from_slice(&bytes)
        .ok()
        .filter(|rules: &Rules| rules.format == 1)
        .ok_or(refused_read)?;
    Ok(rules.answer(question))
}

const SKIP: [&str; 34] = [
    "the", "and", "for", "are", "was", "who", "how", "what", "when", "where", "which", "why",
    "does", "did", "you", "your", "our", "can", "should", "with", "that", "this", "from", "have",
    "has", "had", "will", "would", "must", "any", "all", "its", "not", "but",
];

/// Lower-case words for checking whether a rule actually contains them.
fn terms(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Leave out the smallest words and cut the others to a simple stem for ranking.
fn words(text: &str) -> BTreeSet<String> {
    terms(text)
        .into_iter()
        .filter(|word| word.len() > 2 && !SKIP.contains(&word.as_str()))
        .map(|word| {
            ["ings", "ers", "ing", "ed", "es", "er", "s", "e"]
                .iter()
                .find_map(|end| word.strip_suffix(end).filter(|stem| stem.len() > 2))
                .unwrap_or(&word)
                .to_owned()
        })
        .collect()
}

impl Rules {
    fn nearest(&self, question: &str) -> Vec<&Rule> {
        let asked = words(question);
        let texts: Vec<_> = self
            .rules
            .iter()
            .map(|rule| {
                let how = rule.application.as_deref().unwrap_or_default();
                (
                    words(&rule.title),
                    words(&format!("{} {how}", rule.statement)),
                )
            })
            .collect();
        let mut scored: Vec<(f64, &Rule)> = Vec::new();
        for (rule, (title, body)) in self.rules.iter().zip(&texts) {
            let score: f64 = asked
                .iter()
                .map(|word| {
                    // A word few rules use says more than one they all use.
                    let used = texts
                        .iter()
                        .filter(|(title, body)| title.contains(word) || body.contains(word))
                        .count();
                    let weight = (1.0 + self.rules.len() as f64 / used.max(1) as f64).ln();
                    let length = 1.0 + body.len() as f64 / 100.0;
                    weight
                        * (f64::from(u8::from(title.contains(word)))
                            + f64::from(u8::from(body.contains(word))) / length)
                })
                .sum();
            if score > 0.0 {
                scored.push((score, rule));
            }
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        scored.into_iter().map(|(_, rule)| rule).collect()
    }

    fn answer(&self, question: &str) -> String {
        let mut out = String::from("Searched by words only.\n\n");
        self.write_rules(&mut out, self.nearest(question).into_iter().take(SHOWN));
        out.push_str(&format!("{NO_RULE} EMX {}", self.version));
        out
    }

    fn for_order(&self, order: &str) -> (Vec<String>, String) {
        let question: String = order
            .trim_start()
            .split_inclusive('\n')
            .take_while(|line| !line.trim().is_empty())
            .flat_map(str::chars)
            .take(2_000)
            .collect();
        let asked = terms(&question);
        let rules: Vec<_> = self
            .nearest(&question)
            .into_iter()
            .filter(|rule| {
                let text = terms(&format!("{} {}", rule.title, rule.statement));
                asked.intersection(&text).take(2).count() == 2
            })
            .take(SHOWN)
            .collect();
        let ids = rules.iter().map(|rule| rule.id.clone()).collect();
        let mut out = String::new();
        if !rules.is_empty() {
            out.push_str("Rules of this team that may fit. If one does not fit, leave it out.\n\n");
            self.write_rules(&mut out, rules.into_iter());
            // Without this line an order that says "must" reads like one more rule, and a model does nothing.
            out.push_str("End of the rules. This is the order; carry it out now:\n\n");
        }
        (ids, out)
    }

    fn write_rules<'a>(&self, out: &mut String, rules: impl Iterator<Item = &'a Rule>) {
        for (index, rule) in rules.enumerate() {
            out.push_str(&format!(
                "{}. {}\n{}\n",
                index + 1,
                rule.title,
                rule.statement
            ));
            if let Some(how) = &rule.application {
                out.push_str(&format!("How: {how}\n"));
            }
            if let Some(exception) = &rule.exception {
                out.push_str(&format!("Except: {exception}\n"));
            }
            for link in &self.links {
                let (label, other) = match link.kind.as_str() {
                    "exception_to" if link.to == rule.id => ("Except", &link.from),
                    "replaced_by" if link.from == rule.id => ("Replaced by", &link.to),
                    "needs_first" if link.from == rule.id => ("Read first", &link.to),
                    _ => continue,
                };
                let Some(other) = self.rules.iter().find(|rule| rule.id == *other) else {
                    continue;
                };
                let when = link.when.as_deref().map(|when| format!(", when {when}"));
                let when = when.unwrap_or_default();
                out.push_str(&format!(
                    "{label}{when}: {}. {}\n",
                    other.title, other.statement
                ));
                if let Some(exception) = &other.exception {
                    out.push_str(&format!("But not: {exception}\n"));
                }
            }
            out.push_str(&format!("Rule: {}\n\n", rule.id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_rules_need_two_distinct_words_in_title_or_statement() {
        let rules: Rules = serde_json::from_str(
            r#"{"format":1,"version":"t","rules":[
            {"id":"a","title":"Paint doors","statement":"Use blue paint.","exception":"Except windows."},
            {"id":"b","title":"Paint","statement":"One word.","application":"blue doors"},
            {"id":"c","title":"Other","statement":"Nothing matches."},
            {"id":"d","title":"UI paint","statement":"Use a brush."}]}"#,
        ).unwrap();
        let (ids, text) = rules.for_order("Paint blue doors\n\nOther");
        assert_eq!(ids, ["a"]);
        assert!(text.contains("Except: Except windows."));
        assert!(!text.contains("One word."));
        assert_eq!(rules.for_order("\n \r\nPaint blue doors\n").0, ["a"]);
        assert!(rules.for_order("paint paint\n\nblue doors").0.is_empty());
        assert!(rules.for_order("painted blue").0.is_empty());
        assert_eq!(rules.for_order("UI paint").0, ["d"]);
        assert!(rules.for_order("unrelated").1.is_empty());
        let long = format!("{} blue doors", "é".repeat(2_000));
        assert!(rules.for_order(&long).0.is_empty());
        assert!(rules.for_order("paint\r\n \r\nblue doors").0.is_empty());
    }

    #[test]
    fn order_file_must_be_format_one_and_at_most_one_mib() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules.json");
        assert!(for_order(&path, "paint blue doors").is_err());
        let valid = r#"{"format":1,"version":"test","rules":[]}"#;
        let mut content = valid.to_owned();
        content.push_str(&" ".repeat(MAX_FILE as usize - content.len()));
        fs::write(&path, &content).unwrap();
        assert_eq!(
            for_order(&path, "anything").unwrap(),
            (vec![], String::new())
        );
        content.push(' ');
        fs::write(&path, &content).unwrap();
        assert!(for_order(&path, "anything").is_err());
        fs::write(&path, valid.replace("\"format\":1", "\"format\":2")).unwrap();
        assert!(for_order(&path, "anything").is_err());
        fs::write(&path, "bad").unwrap();
        assert!(for_order(&path, "anything").is_err());
    }

    #[test]
    fn ask_refuses_a_pipe_instead_of_hanging() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rules.fifo");
        // By the system's own tool: rustix makes none on a Mac.
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let config = Config {
            accounts: crate::options::Accounts::from_start(Err("none".to_owned()), ""),
            home: dir.path().to_owned(),
            emx_file: Some(path),
            cortex: None,
        };
        let folder = dir.path().to_owned();
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || send.send(ask(&config, &folder, None, "paint")));
        let answer = recv
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("ask hung on a pipe nobody writes into");
        assert_eq!(answer, Err("The EMX rules file cannot be read.".to_owned()));
    }

    #[test]
    fn a_rule_is_never_shown_without_its_exception() {
        let rules: Rules = serde_json::from_str(
            r#"{"format":1,"version":"t","rules":[
            {"id":"a","title":"The reviewer is not the author","statement":"Someone else reviews."},
            {"id":"b","title":"Small fixes","statement":"A typo needs nobody.","exception":"The licence."},
            {"id":"c","title":"Folders","statement":"Documents live on the share."}],
            "links":[{"from":"b","kind":"exception_to","to":"a","when":"it is a typo"}]}"#,
        )
        .unwrap();
        let answer = rules.answer("Can the author be the reviewer?");
        assert!(answer.contains("1. The reviewer is not the author"));
        assert!(answer.contains(
            "Except, when it is a typo: Small fixes. A typo needs nobody.\nBut not: The licence."
        ));
        assert!(!answer.contains("Folders"));
        assert!(answer.ends_with("EMX has no rule. EMX t"));
        assert!(rules.answer("zebra").contains(NO_RULE));
    }
}
