// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! EMX, the rules of a team for its work. Asked of Cortex when it can answer, else of a
//! rules file the host names. NUVO carries no rules of its own beyond `CORE`.

use std::{collections::BTreeSet, fs, path::Path};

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
        Some(Ok(answer)) => return Ok(answer),
        Some(Err(why)) if why.contains("unrecognized subcommand") => {
            "This Cortex has no EMX yet.".to_owned()
        }
        Some(Err(why)) => why,
        None => "Cortex is not installed.".to_owned(),
    };
    let Some(path) = &config.emx_file else {
        return Err(format!("{refused} No EMX rules file is set either."));
    };
    let rules: Rules = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|rules: &Rules| rules.format == 1)
        .ok_or("The EMX rules file cannot be read.")?;
    Ok(rules.answer(question))
}

/// Lower-case words without the smallest ones, cut to a simple stem.
fn words(text: &str) -> BTreeSet<String> {
    const SKIP: [&str; 34] = [
        "the", "and", "for", "are", "was", "who", "how", "what", "when", "where", "which", "why",
        "does", "did", "you", "your", "our", "can", "should", "with", "that", "this", "from",
        "have", "has", "had", "will", "would", "must", "any", "all", "its", "not", "but",
    ];
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() > 2 && !SKIP.contains(word))
        .map(|word| {
            ["ings", "ers", "ing", "ed", "es", "er", "s", "e"]
                .iter()
                .find_map(|end| word.strip_suffix(end).filter(|stem| stem.len() > 2))
                .unwrap_or(word)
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
        scored
            .into_iter()
            .take(SHOWN)
            .map(|(_, rule)| rule)
            .collect()
    }

    fn answer(&self, question: &str) -> String {
        let mut out = String::from("Searched by words only.\n\n");
        for (index, rule) in self.nearest(question).into_iter().enumerate() {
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
            }
            out.push_str(&format!("Rule: {}\n\n", rule.id));
        }
        out.push_str(&format!("{NO_RULE} EMX {}", self.version));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rule_is_never_shown_without_its_exception() {
        let rules: Rules = serde_json::from_str(
            r#"{"format":1,"version":"t","rules":[
            {"id":"a","title":"The reviewer is not the author","statement":"Someone else reviews."},
            {"id":"b","title":"Small fixes","statement":"A typo needs nobody."},
            {"id":"c","title":"Folders","statement":"Documents live on the share."}],
            "links":[{"from":"b","kind":"exception_to","to":"a","when":"it is a typo"}]}"#,
        )
        .unwrap();
        let answer = rules.answer("Can the author be the reviewer?");
        assert!(answer.contains("1. The reviewer is not the author"));
        assert!(answer.contains("Except, when it is a typo: Small fixes. A typo needs nobody."));
        assert!(!answer.contains("Folders"));
        assert!(answer.ends_with("EMX has no rule. EMX t"));
        assert!(rules.answer("zebra").contains(NO_RULE));
    }

    /// Run by hand: NUVO_EMX_FILE=... NUVO_EMX_QUESTIONS=... cargo test -- --ignored
    #[test]
    #[ignore = "needs the EMX file and its open practice questions"]
    fn practice_questions() {
        let read = |name| fs::read_to_string(std::env::var(name).unwrap()).unwrap();
        let rules: Rules = serde_json::from_str(&read("NUVO_EMX_FILE")).unwrap();
        let (mut asked, mut right) = (0, 0);
        for line in read("NUVO_EMX_QUESTIONS").lines() {
            let case: serde_json::Value = serde_json::from_str(line).unwrap();
            let wanted: Vec<_> = case["rules"].as_array().unwrap().iter().collect();
            if wanted.is_empty() {
                continue;
            }
            asked += 1;
            let shown = rules.nearest(case["question"].as_str().unwrap());
            right += usize::from(
                shown
                    .iter()
                    .any(|rule| wanted.iter().any(|w| *w == &rule.id)),
            );
        }
        println!("right rule in the first {SHOWN}: {right} of {asked}");
    }
}
