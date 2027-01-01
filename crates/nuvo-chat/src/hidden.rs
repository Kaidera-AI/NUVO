//! Under Full access nothing is asked, so the values of known private files are hidden from the
//! model: they go into the one registry that keeps the account keys out of everything.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use serde_json::Value;

use crate::{config::SHORTEST_KEY, lanes::private_path, options::Accounts, sandbox::OrderSecrets};

pub(crate) const LINE: &str = "NUVO hid values of private files in this result.";
pub(crate) const REFUSED: &str = "The new content has the marker of a hidden value, so writing it would replace the value that NUVO hid with the marker; leave that line as it is.";
const MARKERS: [&str; 2] = ["[key removed]", "█"];
const LARGEST_FILE: u64 = 256 * 1024;
const MOST_FILES: usize = 200;
const MOST_VALUES: usize = 2_000;
const LONGEST_VALUE: usize = 4_096;
const MOST_TIME: Duration = Duration::from_secs(5);

/// What the registry keeps. It only grows: a value that was private once stays hidden, also when
/// its file changes or goes.
#[derive(Clone, Default)]
pub(crate) struct Hidden {
    /// Full access holds at the moment.
    pub(crate) on: bool,
    pub(crate) values: BTreeSet<String>,
    read: BTreeMap<PathBuf, (u64, Option<SystemTime>)>,
    named: BTreeSet<PathBuf>,
    /// What the last walk through the project found.
    listed: Vec<PathBuf>,
}

thread_local! {
    static REPLACED: RefCell<Option<BTreeSet<String>>> = const { RefCell::new(None) };
}

/// From here on, remember what the cleaning on this thread replaces.
pub(crate) fn watch() {
    REPLACED.set(Some(BTreeSet::new()));
}

pub(crate) fn replaced(value: &str) {
    REPLACED.with_borrow_mut(|seen| {
        if let Some(seen) = seen
            && !seen.contains(value)
        {
            seen.insert(value.to_owned());
        }
    });
}

/// Whether a hidden value was replaced since `watch`, and its marker is in this result.
pub(crate) fn hid(accounts: &Accounts, result: &str) -> bool {
    let seen = REPLACED.take().unwrap_or_default();
    let registry = accounts.read();
    registry.hidden.on
        && MARKERS.iter().any(|marker| result.contains(marker))
        && !seen.is_disjoint(&registry.hidden.values)
}

/// Whether the new content would put a marker where a value was.
pub(crate) fn writes_marker(accounts: &Accounts, old: &str, new: &str) -> bool {
    let hidden = &accounts.read().hidden;
    hidden.on
        && !hidden.values.is_empty()
        && MARKERS
            .iter()
            .any(|marker| new.matches(marker).count() > old.matches(marker).count())
}

/// Read what is private now. `words` are those of a command, `place` is where it runs. Gives back
/// the limit that was passed, if one was.
pub(crate) fn refresh(
    accounts: &Accounts,
    full_access: bool,
    folder: &Path,
    place: &Path,
    words: &str,
    walk: bool,
) -> Option<String> {
    // A copy: another call must find the values there while the files are read.
    let mut hidden = {
        let mut registry = accounts.read();
        registry.hidden.on = full_access;
        registry.hidden.clone()
    };
    let mut over = None;
    if full_access {
        over = hidden.collect(folder, place, words, walk);
    }
    // Another call may have read meanwhile.
    let mut registry = accounts.read();
    hidden.values.append(&mut registry.hidden.values);
    hidden.named.append(&mut registry.hidden.named);
    registry.hidden = hidden;
    drop(registry);
    over
}

impl Hidden {
    fn collect(&mut self, folder: &Path, place: &Path, words: &str, walk: bool) -> Option<String> {
        let end = Instant::now() + MOST_TIME;
        let mut over = None;
        self.named.extend(named(place, words));
        if walk {
            let (listed, why) = OrderSecrets::private_paths(folder, MOST_TIME);
            self.listed = listed;
            over = why;
        }
        let mut files = 0;
        for path in self.named.iter().chain(&self.listed) {
            let Ok(info) = fs::metadata(path) else {
                continue;
            };
            if !info.is_file() {
                continue;
            }
            files += 1;
            if files > MOST_FILES {
                return Some(format!("there are more than {MOST_FILES} private files"));
            }
            let state = (info.len(), info.modified().ok());
            if self.read.get(path) == Some(&state) {
                continue;
            }
            if info.len() > LARGEST_FILE {
                over = Some(format!("{} is larger than 256 KB", path.display()));
                continue;
            }
            if Instant::now() > end {
                return Some("reading the private files took too long".into());
            }
            let mut bytes = Vec::new();
            if fs::File::open(path)
                .and_then(|file| file.take(LARGEST_FILE).read_to_end(&mut bytes))
                .is_err()
            {
                continue;
            }
            for value in values(&String::from_utf8_lossy(&bytes)) {
                if value.len() > LONGEST_VALUE || self.values.len() >= MOST_VALUES {
                    over = Some(format!("{} holds too much to hide", path.display()));
                } else {
                    self.values.insert(value);
                }
            }
            self.read.insert(path.clone(), state);
        }
        over
    }
}

/// The private files that the words of a command name, also outside the project.
fn named(place: &Path, words: &str) -> BTreeSet<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut bases = vec![place.to_owned()];
    let mut found = BTreeSet::new();
    let ends = |c: char| c.is_whitespace() || "'\"`;|&<>()=".contains(c);
    for word in words.split(ends).filter(|word| !word.is_empty()).take(200) {
        let word = word
            .replacen("${HOME}", &home, 1)
            .replacen("$HOME", &home, 1);
        let word = match word.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
            _ => word,
        };
        // Of a pattern, the folder before it.
        let word = match word.find(['*', '?', '[']) {
            Some(at) => &word[..word[..at].rfind('/').map_or(0, |slash| slash + 1)],
            None => &word,
        };
        for base in bases.clone() {
            let path = base.join(word);
            let real = path.canonicalize().unwrap_or_else(|_| path.clone());
            if real.is_dir() {
                if private_path(&path) || private_path(&real) {
                    let entries = fs::read_dir(&real).into_iter().flatten().flatten();
                    found.extend(entries.take(MOST_FILES).map(|entry| entry.path()));
                }
                if bases.len() < 8 && !bases.contains(&real) {
                    bases.push(real);
                }
            } else if real.is_file() && (private_path(&path) || private_path(&real)) {
                found.insert(real);
            }
        }
    }
    found
}

/// The secret strings of one private file: values, not names and not ordinary words.
fn values(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    match serde_json::from_str::<Value>(text) {
        Ok(json @ (Value::Object(_) | Value::Array(_))) => strings("", &json, &mut found),
        _ => lines(text, &mut found),
    }
    found
}

fn strings(name: &str, value: &Value, found: &mut Vec<String>) {
    match value {
        Value::String(text) if text.contains('\n') => lines(text, found),
        Value::String(text) => keep(name, text, found),
        Value::Array(items) => items.iter().for_each(|item| strings(name, item, found)),
        Value::Object(fields) => fields
            .iter()
            .for_each(|(name, item)| strings(name, item, found)),
        _ => {}
    }
}

fn lines(text: &str, found: &mut Vec<String>) {
    let mut block = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("-----") {
            block = line.starts_with("-----BEGIN");
            continue;
        }
        if block {
            if !line.contains(": ") && line.len() >= SHORTEST_KEY {
                found.push(line.to_owned());
            }
            continue;
        }
        let line = line.trim_start_matches(['#', ';', ' ']);
        let line = line.strip_prefix("export ").unwrap_or(line);
        if line.starts_with('[') {
            continue;
        }
        let mut words = line.split_whitespace();
        while let Some(word) = words.next() {
            // As in `.netrc`.
            if word == "password"
                && let Some(value) = words.next()
            {
                keep("password", value, found);
            }
        }
        let parts = line
            .split_once('=')
            .filter(|(name, _)| !name.trim_end().contains(' '))
            .or_else(|| line.split_once(": "));
        if let Some((name, value)) = parts {
            let value = value.trim();
            let value = match value.chars().next() {
                Some(quote @ ('"' | '\'')) => value[1..].split(quote).next().unwrap_or_default(),
                _ => value.split(" #").next().unwrap_or_default(),
            };
            keep(name, value.trim().trim_end_matches([',', ';']), found);
        } else if !line.contains(char::is_whitespace) && !line.ends_with(':') {
            // One bare token, or a line as in `.pgpass`.
            let last = match line.matches(':').count() {
                4 if !line.contains("://") => line.rsplit(':').next().unwrap_or(line),
                _ => line,
            };
            keep("token", last, found);
        }
    }
}

fn keep(name: &str, value: &str, found: &mut Vec<String>) {
    if let Some((_, rest)) = value.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if let Some((user, _)) = authority.rsplit_once('@') {
            let password = user.split_once(':').map_or(user, |(_, password)| password);
            if password.len() >= SHORTEST_KEY && !password.starts_with('$') {
                found.push(password.to_owned());
            }
        }
        return;
    }
    let name = name.to_ascii_lowercase();
    let secret = [
        "key",
        "secret",
        "token",
        "pass",
        "pwd",
        "credential",
        "auth",
    ]
    .iter()
    .any(|word| name.contains(word));
    let number = value
        .chars()
        .all(|c| c.is_ascii_digit() || ".-_:,".contains(c));
    let path = ["/", "./", "../", "~/", "$"]
        .iter()
        .any(|start| value.starts_with(start));
    // Under a name that does not speak of a key, only what looks made by a machine: a long run of
    // letters and digits together. Names, hosts and mail addresses are the words of the work.
    let word = !secret
        && (value.contains('@')
            || !value
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|part| {
                    part.len() >= 12
                        && part.contains(|c: char| c.is_ascii_digit())
                        && part.contains(|c: char| c.is_ascii_alphabetic())
                }));
    let common = [
        "localhost",
        "password",
        "changeme",
        "development",
        "production",
    ]
    .iter()
    .any(|common| value.eq_ignore_ascii_case(common));
    if value.len() >= SHORTEST_KEY && !number && !path && !word && !common {
        found.push(value.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_told_from_names_and_ordinary_words() {
        let env = "# x\nexport API_KEY='invented-one-1'\nMODE=production\nHOST=localhost\nPORT=123456789\nDIR=/var/lib/thing\nDB=postgres://ann:invented-two@db/x\napi_token: invented-three # no\nAPP_NAME=orchard-web\nBRANCH=feature-login\nHOST2=db-01.example.invalid\nMAIL=somebody2024abcdef@example.invalid\nOTHER=a1b2c3d4e5f6a7b8\ninvented-bare-token\n-----BEGIN KEY-----\naW52ZW50ZWQ\n-----END KEY-----\n";
        assert_eq!(
            values(env),
            [
                "invented-one-1",
                "invented-two",
                "invented-three",
                "a1b2c3d4e5f6a7b8",
                "invented-bare-token",
                "aW52ZW50ZWQ"
            ]
        );
        assert_eq!(
            values(r#"{"a":{"client_secret":"invented-four"},"on":true}"#),
            ["invented-four"]
        );
    }
}
