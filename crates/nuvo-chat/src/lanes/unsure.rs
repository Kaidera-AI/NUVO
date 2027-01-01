// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The last look at a command: does it read files that its words do not say for sure? Values that
//! NUVO knows are put in. What it does not know could be any name. NUVO asks only if a private file
//! lies where the command can reach it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use super::{Left, Search, Unsaid, enter, fitting, reach, search, takes_next};

/// Stands for what NUVO does not know.
const ANY: char = '\u{2}';
const ANY_TEXT: &str = "\u{2}";
/// Stands behind `ANY` for a name that `rg` lists: neither hidden nor left out by git.
const SEEN: char = '\u{3}';
/// Stands for a `*` that the shell takes as it is. No file has it in its name.
const PLAIN: char = '\u{1}';
/// More values than these for one word count as not known.
const MANY: usize = 64;
/// So far NUVO looks for the end of brackets or braces. Without one the command can read anything.
const INSIDE: usize = 200;
/// Nobody writes commands deeper inside each other.
const DEEP: usize = 20;
/// A step with more words than these can read anything.
const WORDS: usize = 10_000;
/// Private files of packages are samples. A command that goes in there by name is looked at.
const PACKAGES: [&str; 5] = [".git", "node_modules", "target", ".venv", "venv"];

/// These show what is in the files that they get.
const SHOWS: [&str; 45] = [
    "cat", "tac", "head", "tail", "less", "more", "nl", "grep", "egrep", "fgrep", "zgrep", "rg",
    "sed", "awk", "gawk", "mawk", "cut", "sort", "uniq", "diff", "cmp", "comm", "paste", "join",
    "strings", "od", "xxd", "hexdump", "base64", "base32", "fold", "fmt", "pr", "column", "rev",
    "expand", "tar", "jq", "yq", "source", ".", "dd", "split", "zcat", "sdiff",
];
/// Their first word is what they look for or do, and no file.
const FIRST_IS_NO_FILE: [&str; 11] = [
    "grep", "egrep", "fgrep", "zgrep", "rg", "sed", "awk", "gawk", "mawk", "jq", "yq",
];
/// What these print is never the name of a file of the project.
const NO_NAMES: [&str; 10] = [
    "which", "mktemp", "date", "id", "whoami", "hostname", "uname", "nproc", "wc", "seq",
];
const KEYWORDS: [&str; 11] = [
    "if", "then", "else", "elif", "do", "while", "until", "!", "time", "{", "}",
];
const STARTERS: [&str; 10] = [
    "sudo", "env", "nohup", "nice", "timeout", "command", "exec", "stdbuf", "builtin", "setsid",
];
const SHELLS: [&str; 5] = ["sh", "bash", "dash", "zsh", "eval"];

/// A word with everything it may stand for.
type Word = Vec<String>;

#[derive(Default)]
struct Step {
    words: Vec<Word>,
    /// What stands behind `<`.
    reads: Vec<Word>,
    piped: bool,
}

struct Look<'a> {
    values: &'a BTreeMap<String, String>,
    own: HashMap<String, Word>,
    places: Vec<PathBuf>,
    /// The folder the command is in when every `cd` succeeds.
    here: PathBuf,
    /// After a `cd` to a place that is not known.
    lost: bool,
    /// A `*` stands for hidden names too.
    dots: bool,
    secret: &'a dyn Fn(&Path) -> bool,
    left: &'a mut Left,
    seen: HashSet<(PathBuf, String)>,
    /// The names that the step before hands on, if they are known better than "any".
    handed: Option<Vec<String>>,
}

/// `values` are those of the variables that earlier commands set. `doubt`: another look could not
/// tell, so every private file below the places of this command counts.
pub(crate) fn unsure(
    command: &str,
    values: &BTreeMap<String, String>,
    place: &Path,
    secret: &dyn Fn(&Path) -> bool,
    (doubt, dots): (bool, bool),
    left: &mut Left,
) -> Option<Unsaid> {
    let mut look = Look {
        values,
        own: HashMap::new(),
        places: vec![place.to_owned()],
        here: place.to_owned(),
        lost: false,
        dots,
        secret,
        left,
        seen: HashSet::new(),
        handed: None,
    };
    match look.script(command, 0) {
        Ok(true) if doubt => look.any_below("*"),
        Ok(true) => Ok(()),
        // Nobody can take these words apart: they can read everything.
        Ok(false) => look.any_below("*"),
        Err(found) => Err(found),
    }
    .err()
}

/// `Err` is the end of the look: a private file, or no time left.
type Looked = Result<(), Unsaid>;

impl Look<'_> {
    /// Whether the text could be taken apart.
    fn script(&mut self, text: &str, depth: usize) -> Result<bool, Unsaid> {
        if depth > DEEP {
            return Ok(false);
        }
        let mut read = Reader {
            chars: text.chars().collect(),
            at: 0,
            depth,
        };
        let mut piped = false;
        loop {
            let Some((mut step, end)) = read.step(self)? else {
                return Ok(false);
            };
            step.piped = piped;
            self.step(step, depth)?;
            piped = end == Some('|');
            if !piped {
                self.handed = None;
            }
            if end.is_none() {
                return Ok(true);
            }
        }
    }

    fn step(&mut self, step: Step, depth: usize) -> Looked {
        if depth > DEEP || step.words.len() > WORDS {
            return self.any_below("*");
        }
        for word in &step.reads {
            self.file(word)?;
        }
        let mut words = &step.words[..];
        loop {
            let first = words.first().map(|word| only(word));
            match first {
                Some(Some(word)) if KEYWORDS.contains(&word) => words = &words[1..],
                Some(Some(word)) if STARTERS.contains(&word) => {
                    words = &words[1..];
                    // Its flags, times and settings.
                    while words.len() > 1
                        && only(&words[0]).is_none_or(|word| {
                            word.starts_with(['-', '+']) || digits(word) || word.contains('=')
                        })
                    {
                        words = &words[1..];
                    }
                }
                _ => break,
            }
        }
        let Some((program, rest)) = words.split_first() else {
            return Ok(());
        };
        let Some(program) = only(program).map(|name| name.rsplit('/').next().unwrap_or(name))
        else {
            // `$TOOL FILE` can be any program.
            return rest.iter().try_for_each(|word| self.file(word));
        };
        let handed = self.handed.take();
        match program {
            "cd" | "pushd" => {
                match rest.iter().find(|word| only(word) != Some("--")) {
                    Some(to) if to.iter().all(|to| !to.contains([ANY, '*']) && to != "-") => {
                        for to in to {
                            let full = enter(&mut self.places, &mut self.here, to).is_none();
                            self.lost |= full;
                        }
                    }
                    _ => self.lost = true,
                }
                Ok(())
            }
            "for" | "select" => {
                if let (Some(name), Some(_)) =
                    (rest.first().and_then(|word| only(word)), rest.get(2))
                {
                    let several = rest[2..].iter().flatten().cloned().collect();
                    self.set(name, several);
                } else if let Some(name) = rest.first().and_then(|word| only(word)) {
                    self.set(name, vec![ANY.into()]);
                }
                Ok(())
            }
            "read" | "mapfile" | "readarray" | "getopts" => {
                let given = handed.unwrap_or_else(|| vec![ANY.into()]);
                for name in rest.iter().filter_map(|word| only(word)) {
                    self.set(name, given.clone());
                }
                Ok(())
            }
            "xargs" => self.xargs(rest, handed, depth),
            shell if SHELLS.contains(&shell) => self.shell(shell, rest, depth),
            "find" | "ls" => {
                self.handed = Some(self.found(program, rest));
                if program == "find" {
                    self.exec(rest, depth)?;
                }
                Ok(())
            }
            _ if SHOWS.contains(&program) => {
                self.shows(program, rest, step.piped)?;
                // `find … | sort | xargs cat`: the names are still those of `find`.
                self.handed = if program == "rg" {
                    listed(rest).or(handed)
                } else {
                    handed
                };
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// `sh -c TEXT`, `eval TEXT`, `sh FILE`.
    fn shell(&mut self, shell: &str, rest: &[Word], depth: usize) -> Looked {
        let texts: Vec<&Word> = if shell == "eval" {
            rest.iter().collect()
        } else {
            let flag =
                |word: &Word| only(word).is_some_and(|w| w.starts_with('-') && w.contains('c'));
            let Some(at) = rest.iter().position(flag) else {
                return Ok(());
            };
            rest.get(at + 1).into_iter().collect()
        };
        let mut text = String::new();
        for word in texts {
            let Some(word) = only(word) else {
                return self.any_below("*");
            };
            text.push_str(word);
            text.push(' ');
        }
        if text.contains(ANY)
            && !text
                .trim_matches([ANY, ' '])
                .contains(char::is_alphanumeric)
        {
            return self.any_below("*");
        }
        if self.script(&text, depth + 1)? {
            Ok(())
        } else {
            self.any_below("*")
        }
    }

    /// The program behind `xargs` gets names that nobody wrote here.
    fn xargs(&mut self, rest: &[Word], handed: Option<Vec<String>>, depth: usize) -> Looked {
        let mut at = 0;
        let mut mark = None;
        while let Some(word) = rest.get(at).and_then(|word| only(word)) {
            if !word.starts_with('-') {
                break;
            }
            if let Some(own) = word.strip_prefix("-I") {
                mark = Some(own.to_owned()).filter(|own| !own.is_empty());
                if mark.is_none() {
                    at += 1;
                    mark = rest.get(at).and_then(|word| only(word)).map(str::to_owned);
                }
            } else if ["-n", "-P", "-L", "-d", "-s", "-a"].contains(&word) {
                at += 1;
            }
            at += 1;
        }
        let given = handed.unwrap_or_else(|| vec![ANY.into()]);
        let mut words = rest.get(at..).unwrap_or_default().to_vec();
        match mark {
            Some(mark) => {
                for word in &mut words {
                    *word = combine(word, |text| {
                        given.iter().map(|name| text.replace(&mark, name)).collect()
                    });
                }
            }
            None => words.push(given),
        }
        let step = Step {
            words,
            ..Step::default()
        };
        self.step(step, depth + 1)
    }

    /// `find … -exec PROGRAM … {} ;`
    fn exec(&mut self, rest: &[Word], depth: usize) -> Looked {
        let is = |word: &Word, names: &[&str]| only(word).is_some_and(|word| names.contains(&word));
        let run = |word: &Word| is(word, &["-exec", "-execdir", "-ok", "-okdir"]);
        let Some(at) = rest.iter().position(run) else {
            return Ok(());
        };
        let given = self.handed.clone().unwrap_or_default();
        let words = rest[at + 1..]
            .iter()
            .take_while(|word| !is(word, &[";", "+"]));
        let words = words.map(|word| {
            combine(word, |text| {
                given.iter().map(|name| text.replace("{}", name)).collect()
            })
        });
        let step = Step {
            words: words.collect(),
            ..Step::default()
        };
        self.step(step, depth + 1)
    }

    /// The names that `find` and `ls` give on, as far as they are known.
    fn found(&self, program: &str, rest: &[Word]) -> Vec<String> {
        let flag = |word: &Word| only(word).is_some_and(|w| w.starts_with(['-', '!', '(']));
        let find = program == "find";
        let own = rest
            .iter()
            .position(flag)
            .filter(|_| find)
            .unwrap_or(rest.len());
        let (from, tests) = rest.split_at(own);
        let mut from: Vec<_> = from
            .iter()
            .filter(|w| !flag(w))
            .flatten()
            .cloned()
            .collect();
        if from.is_empty() {
            from.push(".".into());
        }
        // For `find` a `*` in quotes is a pattern too.
        let text = |word: &Word| only(word).unwrap_or("*").replace(PLAIN, "*");
        let tests: Vec<_> = tests.iter().map(text).collect();
        let tests: Vec<_> = tests.iter().map(String::as_str).collect();
        let names = if find {
            reach::names(&tests)
        } else {
            Vec::new()
        };
        if !find {
            // `ls` hides what begins with a dot, unless it is asked for it.
            let all = rest.iter().filter_map(|word| only(word)).any(|word| {
                ["--all", "--almost-all"].contains(&word)
                    || word.starts_with('-') && !word.starts_with("--") && word.contains(['a', 'A'])
            });
            let below = from.iter().flat_map(|from| {
                let hidden = all.then(|| format!("{from}/.*"));
                [Some(from.clone()), Some(format!("{from}/*")), hidden]
            });
            return below.flatten().collect();
        }
        let names = if names.is_empty() {
            vec!["*".to_owned()]
        } else {
            names
        };
        let several = from.iter().flat_map(|from| {
            names
                .iter()
                .map(move |name| format!("{from}/{ANY}/{}", name.replace('*', &ANY.to_string())))
        });
        several.collect()
    }

    fn shows(&mut self, program: &str, rest: &[Word], piped: bool) -> Looked {
        let mut files = Vec::new();
        let mut first = FIRST_IS_NO_FILE.contains(&program);
        let grep = program.ends_with("grep");
        let mut flags = String::new();
        let mut words = rest.iter();
        while let Some(word) = words.next() {
            let Some(flag) = only(word).filter(|word| word.starts_with('-') && word.len() > 1)
            else {
                if !std::mem::take(&mut first) {
                    files.push(word);
                }
                continue;
            };
            if let Some((_, value)) = flag
                .split_once('=')
                .filter(|(flag, _)| flag.starts_with("--file"))
            {
                self.file(&[value.to_owned()])?;
            }
            if flag == "--recursive" || flag == "--dereference-recursive" {
                flags.push('r');
            }
            if flag.starts_with("--") {
                if flag.starts_with("--regexp") || flag.starts_with("--file") {
                    first = false;
                }
                if ["--arg", "--argjson"].contains(&flag) {
                    let _ = (words.next(), words.next());
                }
                continue;
            }
            flags.push_str(&flag[1..]);
            let last = |ends: &[char]| flag.ends_with(ends);
            if (grep || program == "rg" || program == "sed") && flag.contains('e') {
                first = false;
            }
            if grep && takes_next(flag)
                || program == "sed" && last(&['e'])
                || program.ends_with("awk") && ["-v", "-F"].contains(&flag)
            {
                words.next();
            } else if last(&['f']) && FIRST_IS_NO_FILE.contains(&program) {
                // The file with what it looks for or does.
                first = false;
                if let Some(word) = words.next() {
                    self.file(word)?;
                }
            }
        }
        // It works on what it gets.
        let here = [vec![".".to_owned()]];
        let recursive = match program {
            "rg" => true,
            "diff" => true,
            "tar" => rest
                .first()
                .and_then(|word| only(word))
                .is_some_and(|word| word.contains('c')),
            _ => grep && flags.contains(['r', 'R']),
        };
        if program == "tar" && !recursive {
            return Ok(());
        }
        if files.is_empty() {
            if recursive && (grep || program == "rg" && !piped) {
                files.extend(&here);
            } else {
                return Ok(());
            }
        }
        for word in files {
            self.file(word)?;
            if recursive {
                self.below(program, rest, word)?;
            }
        }
        Ok(())
    }

    /// A program that goes into the folders it gets.
    fn below(&mut self, program: &str, rest: &[Word], folder: &Word) -> Looked {
        let first = |word: &Word| word.first().cloned().unwrap_or_default();
        let program = if program.ends_with("grep") {
            "grep"
        } else {
            program
        };
        let words: Vec<_> = std::iter::once(program.to_owned())
            .chain(rest.iter().map(first))
            .collect();
        let how = match (program, search(&words)) {
            ("rg", Some(how)) if words.iter().any(|word| rg_opens_all(word)) => Search {
                hidden_only: false,
                everywhere: true,
                ..how
            },
            // Nothing hidden and nothing that git leaves out.
            ("rg", Some(how)) => how,
            // `rg --files` shows names.
            ("rg", None) => return Ok(()),
            ("grep", Some(how)) => how,
            _ => reach::every_file(Vec::new(), true),
        };
        for folder in folder {
            let known = !folder.contains(ANY) && !self.lost;
            let mut how = how.clone();
            if !known {
                how.skips.extend(PACKAGES.map(str::to_owned));
            }
            let folders = self.folders(if known { folder } else { above(folder) })?;
            self.opens(&how, folders)?;
        }
        Ok(())
    }

    fn folders(&mut self, name: &str) -> Result<Vec<PathBuf>, Unsaid> {
        let mut folders = Vec::new();
        for place in self.places.clone() {
            let found = fitting(&place, name, self.left).ok_or(Unsaid::Files)?;
            let real = found
                .into_iter()
                .filter_map(|path| path.canonicalize().ok());
            folders.extend(real.filter(|path| path.is_dir()));
        }
        folders.sort();
        folders.dedup();
        Ok(folders)
    }

    fn opens(&mut self, how: &Search, folders: Vec<PathBuf>) -> Looked {
        match how.opens(folders, self.secret, self.left) {
            Some(found) => Err(found),
            None => Ok(()),
        }
    }

    fn any_below(&mut self, name: &str) -> Looked {
        self.lost = true;
        self.file(&[name.replace('*', &ANY.to_string())])
    }

    fn set(&mut self, name: &str, values: Word) {
        let known = self.own.entry(name.to_owned()).or_default();
        known.extend(values);
        known.sort();
        known.dedup();
        if known.len() > MANY {
            *known = vec![ANY.into()];
        }
    }
}

impl Look<'_> {
    /// A word that a program takes as a file. Without `ANY` it is what the disk says; with it, any
    /// private file whose name can end like this.
    fn file(&mut self, word: &[String]) -> Looked {
        for name in word {
            let wide = name.replace('*', if self.dots { ANY_TEXT } else { "*" });
            let name = &wide;
            if name.starts_with('-') && name.len() > 1 {
                continue;
            }
            if !name.contains(ANY) && !self.lost {
                for place in self.places.clone() {
                    let found = fitting(&place, name, self.left).ok_or(Unsaid::Files)?;
                    let mut real = found.iter().filter_map(|path| path.canonicalize().ok());
                    if let Some(file) = real.find(|path| path.is_file() && (self.secret)(path)) {
                        return Err(Unsaid::Secret(file));
                    }
                }
                continue;
            }
            // A path from the top is known also after a `cd` that is not.
            let end = name
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .replace(ANY, "*");
            for folder in self.folders(above(name))? {
                if !self.seen.insert((folder.clone(), end.clone())) {
                    continue;
                }
                let mut how = reach::every_file(vec![end.replace(SEEN, "").to_lowercase()], true);
                if end.contains(SEEN) {
                    (how.hidden_only, how.everywhere) = (true, false);
                }
                how.skips = PACKAGES.map(str::to_owned).to_vec();
                self.opens(&how, vec![folder])?;
            }
        }
        Ok(())
    }

    /// What a variable may stand for.
    fn value(&self, name: &str) -> Word {
        let mut known = self.own.get(name).cloned().unwrap_or_default();
        match name {
            "PWD" => known.push(".".into()),
            "HOME" => known.extend(home()),
            _ => known.extend(self.values.get(name).map(|value| shown(value))),
        }
        if known.is_empty() {
            known.push(ANY.into());
        }
        known
    }
}

/// The names that `rg` gives on with `--files` or `-l`.
fn listed(rest: &[Word]) -> Option<Vec<String>> {
    let words: Vec<_> = rest.iter().map(|word| only(word).unwrap_or("*")).collect();
    let short = |word: &str| word.starts_with('-') && !word.starts_with("--") && word.contains('l');
    let lists = |word: &&str| ["--files", "--files-with-matches"].contains(word) || short(word);
    if !words.iter().any(lists) {
        return None;
    }
    let mut ends = Vec::new();
    let mut each = words.iter();
    while let Some(word) = each.next() {
        let (flag, value) = super::rg_flag(word);
        if !["-g", "--glob", "-t", "--type"].contains(&flag) {
            continue;
        }
        let value = value
            .or_else(|| each.next().copied())
            .unwrap_or("*")
            .replace(PLAIN, "*");
        if !value.starts_with('!') {
            // A pattern brings back what is hidden.
            let known = if flag.contains('t') {
                super::kind(&value)
            } else {
                super::ends(&value)
            };
            ends.extend(known.unwrap_or_else(|| vec![String::new()]));
        }
    }
    if ends.is_empty() && !words.iter().any(|word| rg_opens_all(word)) {
        return Some(vec![format!("{ANY}{SEEN}")]);
    }
    if ends.is_empty() {
        ends.push(String::new());
    }
    Some(ends.iter().map(|end| format!("{ANY}{end}")).collect())
}

/// Whether `rg` also opens what is hidden or what git leaves out: `--hidden`, `--no-ignore`, `-uu`,
/// `-nuu`, `-.`.
pub(super) fn rg_opens_all(word: &str) -> bool {
    let long = ["--hidden", "--no-ignore", "--unrestricted"];
    let short = word.strip_prefix('-').filter(|rest| !rest.starts_with('-'));
    // Behind these letters stands a value: `-tlua`, `-g*.lua`.
    let own = short.and_then(|flags| {
        flags
            .split(['t', 'T', 'g', 'e', 'f', 'r', 'E', 'd', 'j'])
            .next()
    });
    long.iter().any(|flag| word.starts_with(flag))
        || own.is_some_and(|flags| flags.contains(['u', '.']))
}

/// The folder above everything in a name that is not known.
fn above(name: &str) -> &str {
    let known = name.split([ANY, '*']).next().unwrap_or_default();
    match known.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((above, _)) => above,
        None => ".",
    }
}

fn home() -> Option<String> {
    Some(std::env::home_dir()?.to_string_lossy().into_owned())
}

/// A value as the shell puts it into a word: a `*` in it is a pattern.
fn shown(value: &str) -> String {
    value.replace(['?', '['], "*")
}

fn digits(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_digit())
}

/// The word, if there is only one that it can be.
fn only(word: &Word) -> Option<&str> {
    match &word[..] {
        [word] if !word.starts_with(ANY) => Some(word),
        _ => None,
    }
}

fn combine(word: &Word, with: impl Fn(&str) -> Vec<String>) -> Word {
    let mut all: Vec<_> = word.iter().flat_map(|text| with(text)).collect();
    all.sort();
    all.dedup();
    if all.is_empty() || all.len() > MANY {
        return vec![ANY.into()];
    }
    all
}

fn add(word: &mut Word, ends: &[String]) {
    *word = combine(word, |text| {
        ends.iter().map(|end| format!("{text}{end}")).collect()
    });
}

fn push(word: &mut Word, c: char) {
    word.iter_mut().for_each(|text| text.push(c));
}

/// Takes a script apart the way the shell does, as far as it matters which files are read.
struct Reader {
    chars: Vec<char>,
    at: usize,
    depth: usize,
}

/// Text that stands behind `<<` and has not been read yet: its end, whether the shell leaves it as
/// it is, and whether the program is another shell.
struct Text {
    end: String,
    plain: bool,
}

impl Reader {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.at).copied()
    }

    fn next(&mut self) -> Option<char> {
        let next = self.peek();
        self.at += usize::from(next.is_some());
        next
    }

    fn next_if(&mut self, want: char) -> bool {
        let is = self.peek() == Some(want);
        self.at += usize::from(is);
        is
    }

    /// The next step and the sign that ends it. `None`: these words cannot be taken apart.
    fn step(&mut self, look: &mut Look<'_>) -> Result<Option<(Step, Option<char>)>, Unsaid> {
        let mut step = Step::default();
        let mut texts: Vec<Text> = Vec::new();
        let mut begins = true;
        loop {
            let Some(c) = self.peek() else {
                return Ok(Some((step, None)));
            };
            match c {
                '\n' => {
                    self.at += 1;
                    for text in std::mem::take(&mut texts) {
                        let body = self.text(&text.end);
                        let first = step.words.first().and_then(|word| only(word));
                        if first.is_some_and(|word| SHELLS.contains(&word)) {
                            if !look.script(&body, self.depth + 1)? {
                                return Ok(None);
                            }
                        } else if !text.plain {
                            let mut inner = Reader {
                                chars: body.chars().collect(),
                                at: 0,
                                depth: self.depth + 1,
                            };
                            if inner.quoted(look, None)?.is_none() {
                                return Ok(None);
                            }
                        }
                    }
                    return Ok(Some((step, Some('\n'))));
                }
                c if c.is_whitespace() => self.at += 1,
                '\\' if self.chars.get(self.at + 1) == Some(&'\n') => self.at += 2,
                '#' => {
                    while self.peek().is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                ';' | '&' | '|' | '(' | ')' => {
                    self.at += 1;
                    let double = self.next_if(c);
                    if c == '&' && self.peek() == Some('>') {
                        continue;
                    }
                    if c == '|' && !double {
                        self.next_if('&');
                    }
                    let end = if c == '|' && double { ';' } else { c };
                    return Ok(Some((step, Some(end))));
                }
                '<' | '>' if self.chars.get(self.at + 1) != Some(&'(') => {
                    self.at += 1;
                    let double = self.next_if(c);
                    let triple = double && self.next_if(c);
                    let text = c == '<' && double && !triple;
                    let _ = text && self.next_if('-') || self.next_if('&') || self.next_if('|');
                    while self.peek().is_some_and(|c| c == ' ' || c == '\t') {
                        self.at += 1;
                    }
                    let from = self.at;
                    let Some(word) = self.word(look)? else {
                        return Ok(None);
                    };
                    if text {
                        let end: String = self.chars[from..self.at].iter().collect();
                        texts.push(Text {
                            plain: end.contains(['\'', '"', '\\']),
                            end: end.replace(['\'', '"', '\\'], ""),
                        });
                    } else if c == '<' && !double {
                        step.reads.push(word);
                    }
                }
                _ => {
                    let from = self.at;
                    if begins && self.set(look)? {
                        continue;
                    }
                    self.at = from;
                    let Some(word) = self.word(look)? else {
                        return Ok(None);
                    };
                    if self.at == from {
                        return Ok(None);
                    }
                    // `2>file`: the number belongs to the sign behind it.
                    if self.peek().is_some_and(|c| "<>".contains(c))
                        && only(&word).is_some_and(|word| word.chars().all(|c| c.is_ascii_digit()))
                    {
                        continue;
                    }
                    let first = only(&word);
                    let sets = ["export", "local", "declare", "typeset", "readonly"];
                    begins &= first.is_some_and(|word| {
                        KEYWORDS.contains(&word) || sets.contains(&word) || word == "env"
                    });
                    if !first.is_some_and(|word| sets.contains(&word)) {
                        step.words.push(word);
                    }
                }
            }
        }
    }

    /// `NAME=VALUE`, `NAME+=VALUE`, `NAME=(A B)`. Whether there was one.
    fn set(&mut self, look: &mut Look<'_>) -> Result<bool, Unsaid> {
        let from = self.at;
        while self
            .peek()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.at += 1;
        }
        let name: String = self.chars[from..self.at].iter().collect();
        let more = self.next_if('+');
        if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) || !self.next_if('=') {
            return Ok(false);
        }
        if self.next_if('(') {
            let mut all = Vec::new();
            loop {
                while self.peek().is_some_and(char::is_whitespace) {
                    self.at += 1;
                }
                if self.next_if(')') {
                    break;
                }
                let at = self.at;
                match self.word(look)? {
                    Some(word) if self.at > at => all.extend(word),
                    _ => return Ok(false),
                }
            }
            look.set(&name, all);
            return Ok(true);
        }
        let Some(mut word) = self.word(look)? else {
            return Ok(false);
        };
        if more {
            let mut before = look.value(&name);
            add(&mut before, &word);
            word = before;
        }
        look.set(&name, word);
        Ok(true)
    }

    /// The lines up to this one.
    fn text(&mut self, end: &str) -> String {
        let mut text = String::new();
        while self.peek().is_some() {
            let mut line = String::new();
            while let Some(c) = self.next().filter(|c| *c != '\n') {
                line.push(c);
            }
            if line.trim_start_matches('\t') == end {
                break;
            }
            text.push_str(&line);
            text.push('\n');
        }
        text
    }

    /// One word. `None` when a quote or a bracket has no end.
    fn word(&mut self, look: &mut Look<'_>) -> Result<Option<Word>, Unsaid> {
        let mut word = vec![String::new()];
        while let Some(c) = self.peek() {
            let start = word == [""];
            match c {
                c if c.is_whitespace() || ";&|()".contains(c) => break,
                '<' | '>' if self.chars.get(self.at + 1) == Some(&'(') => {
                    self.at += 2;
                    if !self.inner(look, ')')? {
                        return Ok(None);
                    }
                    add(&mut word, &["/dev/fd/0".into()]);
                }
                '<' | '>' => break,
                '\'' => {
                    self.at += 1;
                    let mut text = String::new();
                    loop {
                        match self.next() {
                            None => return Ok(None),
                            Some('\'') => break,
                            Some('*') => text.push(PLAIN),
                            Some(c) => text.push(c),
                        }
                    }
                    add(&mut word, &[text]);
                }
                '"' => {
                    self.at += 1;
                    let Some(text) = self.quoted(look, Some('"'))? else {
                        return Ok(None);
                    };
                    add(&mut word, &text);
                }
                '\\' => {
                    self.at += 1;
                    match self.next() {
                        Some('\n') | None => {}
                        Some('*') => push(&mut word, PLAIN),
                        Some(c) => push(&mut word, c),
                    }
                }
                '$' | '`' => {
                    let Some(value) = self.value(look)? else {
                        return Ok(None);
                    };
                    add(&mut word, &value);
                }
                '~' if start => {
                    self.at += 1;
                    add(&mut word, &[home().unwrap_or_else(|| ANY.into())]);
                }
                '{' | '[' if self.endless(c) => return Ok(None),
                '{' if self.several(look, &mut word)? => {}
                '[' | '?' => {
                    // As wide as it can be meant.
                    self.at += 1;
                    if c == '[' {
                        let rest = &self.chars[self.at..];
                        let end = rest.iter().take(INSIDE).take_while(|c| !c.is_whitespace());
                        if let Some(end) = end.clone().position(|c| *c == ']') {
                            self.at += end + 1;
                        }
                    }
                    add(&mut word, &["*".into()]);
                }
                c => {
                    self.at += 1;
                    push(&mut word, c);
                }
            }
        }
        Ok(Some(word))
    }

    /// Whether this bracket has no end for so long that nobody can have meant one.
    fn endless(&self, open: char) -> bool {
        let close = if open == '[' { ']' } else { '}' };
        let inside = self.chars[self.at + 1..].iter().take(INSIDE);
        let inside = inside.take_while(|c| **c != close && !c.is_whitespace());
        inside.count() == INSIDE
    }

    /// `{a,b}`. Whether it was one.
    fn several(&mut self, look: &mut Look<'_>, word: &mut Word) -> Result<bool, Unsaid> {
        let from = self.at;
        let rest = self.chars[from + 1..].iter();
        let inside: String = rest
            .take(INSIDE)
            .take_while(|c| **c != '}' && !c.is_whitespace())
            .collect();
        let end = from + 1 + inside.chars().count();
        if self.chars.get(end) != Some(&'}') || !inside.contains([',', '.']) {
            return Ok(false);
        }
        self.at = end + 1;
        if inside.contains(['{', '\'', '"', '`']) || !inside.contains(',') {
            add(word, &[ANY.into()]);
            return Ok(true);
        }
        let mut all = Vec::new();
        for part in inside.split(',') {
            let mut part = Reader {
                chars: part.chars().collect(),
                at: 0,
                depth: self.depth + 1,
            };
            all.extend(part.word(look)?.unwrap_or_else(|| vec![ANY.into()]));
        }
        add(word, &all);
        Ok(true)
    }

    /// Text between double quotes, or a whole text in which the shell fills in values.
    fn quoted(&mut self, look: &mut Look<'_>, end: Option<char>) -> Result<Option<Word>, Unsaid> {
        let mut word = vec![String::new()];
        loop {
            match self.peek() {
                None => return Ok(end.is_none().then_some(word)),
                Some(c) if Some(c) == end => {
                    self.at += 1;
                    return Ok(Some(word));
                }
                Some('$' | '`') => {
                    let Some(value) = self.value(look)? else {
                        return Ok(None);
                    };
                    add(&mut word, &value);
                }
                Some('\\') => {
                    self.at += 1;
                    match self.next() {
                        Some('\n') | None => {}
                        Some(c) if "\"\\$`".contains(c) => push(&mut word, c),
                        Some(c) => add(&mut word, &[format!("\\{c}")]),
                    }
                }
                Some(c) => {
                    self.at += 1;
                    push(&mut word, if c == '*' { PLAIN } else { c });
                }
            }
        }
    }

    /// What stands behind `$`, or between backticks.
    fn value(&mut self, look: &mut Look<'_>) -> Result<Option<Word>, Unsaid> {
        let any = || Ok(Some(vec![ANY.into()]));
        // `${A:-${B:-…}}` goes deeper without a script of its own.
        if self.depth > DEEP {
            return Ok(None);
        }
        if self.next() == Some('`') {
            let from = self.at;
            while self.next().is_some_and(|c| c != '`') {}
            let text: String = self.chars[from..self.at].iter().collect();
            let Some(text) = text.strip_suffix('`') else {
                return Ok(None);
            };
            let text = text.replace("\\`", "`").replace("\\$", "$");
            return Ok(look.script(&text, self.depth + 1)?.then(|| said(&text)));
        }
        match self.peek() {
            Some('(') if self.chars.get(self.at + 1) == Some(&'(') => {
                let mut deep = 0;
                while let Some(c) = self.next() {
                    deep += i32::from(c == '(') - i32::from(c == ')');
                    if deep == 0 {
                        return Ok(Some(vec!["0".into()]));
                    }
                }
                Ok(None)
            }
            Some('(') => {
                self.at += 1;
                let from = self.at;
                if !self.inner(look, ')')? {
                    return Ok(None);
                }
                let text: String = self.chars[from..self.at - 1].iter().collect();
                Ok(Some(said(&text)))
            }
            Some('{') => {
                self.at += 1;
                let from = self.at;
                let mut deep = 1;
                while deep > 0 {
                    match self.next() {
                        None => return Ok(None),
                        Some('{') => deep += 1,
                        Some('}') => deep -= 1,
                        Some(_) => {}
                    }
                }
                let text: String = self.chars[from..self.at - 1].iter().collect();
                if text.starts_with('#') {
                    return Ok(Some(vec!["0".into()]));
                }
                let whole = text.strip_suffix("[@]").or(text.strip_suffix("[*]"));
                let name = whole.unwrap_or(&text);
                let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
                let end = name.find(|c| !word(c)).unwrap_or(name.len());
                if name[end..].is_empty() || name[end..].starts_with('[') && name.ends_with(']') {
                    Ok(Some(look.value(&name[..end])))
                } else if text.contains(['$', '`']) && !self.fills(look, &text[end..])? {
                    Ok(None)
                } else {
                    any()
                }
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let from = self.at;
                while self
                    .peek()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    self.at += 1;
                }
                let name: String = self.chars[from..self.at].iter().collect();
                Ok(Some(look.value(&name)))
            }
            Some(c) if "$?!#-".contains(c) => {
                self.at += 1;
                Ok(Some(vec!["0".into()]))
            }
            Some(c) if c.is_ascii_digit() || "@*".contains(c) => {
                self.at += 1;
                any()
            }
            // `$'…'` and `$"…"`: what follows is read as a quote.
            Some('\'' | '"') => Ok(Some(vec![String::new()])),
            _ => Ok(Some(vec!["$".into()])),
        }
    }

    /// Commands inside a value such as `${A:-$(cat b)}`.
    fn fills(&self, look: &mut Look<'_>, text: &str) -> Result<bool, Unsaid> {
        let mut inner = Reader {
            chars: text.chars().collect(),
            at: 0,
            depth: self.depth + 1,
        };
        Ok(inner.quoted(look, None)?.is_some())
    }

    /// Commands up to this bracket, which are a script of their own.
    fn inner(&mut self, look: &mut Look<'_>, end: char) -> Result<bool, Unsaid> {
        let from = self.at;
        let (mut deep, mut quote) = (1, None);
        while let Some(c) = self.next() {
            match c {
                '\\' if quote != Some('\'') => _ = self.next(),
                '\'' | '"' if quote.is_none() => quote = Some(c),
                c if quote == Some(c) => quote = None,
                '(' if quote != Some('\'') => deep += 1,
                c if c == end && quote != Some('\'') => {
                    deep -= 1;
                    if deep == 0 {
                        let text: String = self.chars[from..self.at - 1].iter().collect();
                        let handed = look.handed.take();
                        let whole = look.script(&text, self.depth + 1);
                        look.handed = handed;
                        return whole;
                    }
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

/// What a command between `$(` and `)` can print.
fn said(text: &str) -> Word {
    let mut words = text.split_whitespace();
    match words.next() {
        Some("pwd") if words.next().is_none() => vec![".".into()],
        Some("command") if words.next() == Some("-v") => vec!["/dev/null".into()],
        Some(first) if NO_NAMES.contains(&first) && !text.contains(['|', ';', '&', '\n']) => {
            vec!["/dev/null".into()]
        }
        _ => vec![ANY.into()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_doubt_finds_what_the_places_hold() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for folder in ["one", "clean", "clean2"] {
            fs::create_dir(top.join(folder)).unwrap();
            fs::write(top.join(folder).join("a.txt"), "rye").unwrap();
        }
        fs::write(top.join("one/.env"), "x").unwrap();
        let values = ["A", "B"].map(|name| {
            (
                name.to_owned(),
                if name == "A" { "clean" } else { "clean2" }.to_owned(),
            )
        });
        let values = BTreeMap::from(values);
        let look = |command: &str, doubt| {
            crate::lanes::unsure(
                command,
                &values,
                &top,
                &top,
                &|_| false,
                (doubt, false),
                crate::lanes::look_end(),
            )
        };
        let env = Some(Unsaid::Secret(top.join("one/.env")));
        assert_eq!(look("diff -r $A $B", true), env);
        assert_eq!(look("diff -r $A $B", false), None);
        for command in ["find $X -type f | xargs cat", "cat $(find $X -type f)"] {
            assert_eq!(look(command, false), env, "{command}");
        }
        for command in [
            "find $X -name '*' -print0 | xargs -0 cat",
            "find $X -name \"*\" -exec cat {} +",
        ] {
            assert_eq!(look(command, false), env, "{command}");
        }
        // `rg` opens what is hidden only if it is told to, but a visible private file always.
        for command in ["rg x", "rg x one", "rg --files", "rg x clean | cat"] {
            assert_eq!(look(command, false), None, "{command}");
        }
        for command in [
            "rg --hidden x",
            "rg -nuu x one",
            "rg --unrestricted x | cat",
        ] {
            assert_eq!(look(command, false), env, "{command}");
        }
        let key = top.join("one/server.key");
        fs::write(&key, "x").unwrap();
        assert_eq!(look("rg x one", false), Some(Unsaid::Secret(key)));
        assert_eq!(look("rg x clean", false), None);
        assert_eq!(look("rg -g '*.txt' x one", false), None);
        fs::create_dir(top.join(".git")).unwrap();
        fs::write(top.join(".gitignore"), "*.key\n").unwrap();
        assert_eq!(look("rg x one", false), None, "git leaves it out");
        // With a slash in front the rule is for the top folder only.
        fs::write(top.join(".gitignore"), "/server.key\n").unwrap();
        for command in ["rg x one", "rg x", "rg x one | head"] {
            let key = Some(Unsaid::Secret(top.join("one/server.key")));
            assert_eq!(look(command, false), key, "{command}");
        }
        fs::remove_file(top.join("one/server.key")).unwrap();
        // What `rg` lists is neither hidden nor ignored.
        for command in [
            "rg --files | xargs cat",
            "rg --files -g '*.txt' | xargs grep -n x",
            "rg -l x one | sort | xargs head",
            "rg -t rust --files | xargs cat",
        ] {
            assert_eq!(look(command, false), None, "{command}");
        }
        for command in [
            "rg --files --hidden | xargs cat",
            "rg -luu x | xargs cat",
            "rg --files -g '.e*' | xargs cat",
        ] {
            assert_eq!(look(command, false), env, "{command}");
        }
        fs::write(top.join("one/server.pem"), "x").unwrap();
        let pem = Some(Unsaid::Secret(top.join("one/server.pem")));
        assert_eq!(look("rg --files | xargs cat", false), pem);
        assert_eq!(look("find $X -name '*.txt' | xargs cat", false), None);
        // When no time or no number of names is left, nothing counts as seen.
        let secret = |file: &Path| file.ends_with(".env");
        for (names, late) in [(2, false), (1_000, true)] {
            let mut left = Left::new(names, crate::lanes::look_end());
            if late {
                left.end = std::time::Instant::now() - std::time::Duration::from_secs(1);
            }
            let found = unsure("cat $X", &values, &top, &secret, (false, false), &mut left);
            assert_eq!(found, Some(Unsaid::Files));
        }
    }

    #[test]
    fn long_and_odd_commands_come_to_an_end() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path();
        let none = BTreeMap::new();
        let begin = std::time::Instant::now();
        let long = "a line of text, it is long\n".repeat(20_000);
        let odd = [
            format!("cat <<EOF > a.txt\n{long}EOF\n"),
            format!("cat '{long}'"),
            "$(".repeat(50_000),
            "`".repeat(50_001),
            "{a,b}".repeat(5_000),
            format!("cat {}", "$A{a,b}*".repeat(2_000)),
            "for a in $(ls); do ".repeat(3_000),
            "${A:-".repeat(20_000),
            format!("cat {}x{}", "${A:-".repeat(20_000), "}".repeat(20_000)),
            format!("cat {} | cat", "[".repeat(200_000)),
            format!("cat {} | cat", "{".repeat(200_000)),
            "cat <<".repeat(20_000),
            "a=(".repeat(20_000),
            "<(".repeat(20_000),
            "\\".into(),
            "$".into(),
            "$'".into(),
            "cat <<''".into(),
            "xargs ".repeat(100_000) + "cat | cat",
            "find . -exec ".repeat(50_000) + "cat | cat",
            "xargs -I".into(),
            "sh -c".into(),
            "find -exec".into(),
            "é=ü; cat ${é} \u{2}\u{1}".into(),
        ];
        for command in &odd {
            let _ = crate::lanes::unsure(
                command,
                &none,
                top,
                top,
                &|_| false,
                (true, true),
                crate::lanes::look_end(),
            );
        }
        let took = begin.elapsed();
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }
}
