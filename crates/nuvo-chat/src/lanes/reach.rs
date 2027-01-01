// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Which files a command can open that it does not name. A pattern is taken as wide as the shell
//! could take it: one question too many is better than a private file that nobody was asked about.

use std::path::{Path, PathBuf};

use super::{Left, Search, Unsaid, fitting};

/// Stands for a character that the shell takes as it is. No file has it in its name.
const PLAIN: char = '\u{1}';
/// Stands for what a variable or a command puts there.
const FILLED: char = '\u{2}';
/// Stands for braces with a name in them that begins with a dot, so it may be a hidden one.
const DOTTED: char = '\u{3}';
/// So far NUVO looks for the end of brackets or braces. Behind that they can be anything.
const INSIDE: usize = 200;
/// Nobody writes quotes and commands deeper inside each other. Then it can be any file.
const DEEP: usize = 100;

/// Whether another shell opens what stands between the quotes.
fn inner(command: &str) -> bool {
    let shell = |word: &str| ["sh", "bash", "dash", "zsh", "eval"].contains(&word);
    let mut words = command.split(|c: char| !c.is_ascii_alphanumeric());
    words.any(shell)
}

/// The command with nothing between its quotes that looks like the end of a step: in
/// `sed 's|a|b|'` there is no pipe.
fn without_quoted_ends(command: &str) -> String {
    if inner(command) {
        return command.into();
    }
    let (mut text, mut quote, mut escaped, mut depth) = (String::new(), None, false, 0);
    let mut before = ' ';
    for c in command.chars() {
        let quoted = quote == Some('\'') || quote == Some('"') && depth == 0;
        match c {
            _ if std::mem::take(&mut escaped) => {}
            '\\' if quote != Some('\'') => escaped = true,
            '\'' | '"' if quote.is_none() => (quote, depth) = (Some(c), 0),
            c if quote == Some(c) && depth == 0 => quote = None,
            '(' if quote == Some('"') && (before == '$' || depth > 0) => depth += 1,
            ')' if quote == Some('"') && depth > 0 => depth -= 1,
            _ => {}
        }
        before = c;
        text.push(if quoted && "|&;\n".contains(c) {
            PLAIN
        } else {
            c
        });
    }
    text
}

/// The command without the lines of `<<'END'`: the shell takes them as they are. When they go to
/// another shell they stay.
fn without_text(command: &str) -> String {
    let (mut kept, mut end) = (String::new(), None);
    for line in command.split_inclusive('\n') {
        if let Some(word) = &end {
            if line.trim() == word {
                end = None;
            }
            continue;
        }
        kept.push_str(line);
        let after = line
            .split_once("<<")
            .map(|(_, after)| after.trim_start_matches(['-', ' ']));
        end = after
            .filter(|_| !inner(line) && !line.contains("ssh "))
            .and_then(|after| {
                let quote = after.chars().next().filter(|c| "'\"".contains(*c))?;
                after[1..]
                    .split_once(quote)
                    .map(|(word, _)| word.to_owned())
            });
    }
    kept
}

/// The words that are patterns for the shell, with `*` for everything that it fills in itself:
/// `?`, `[ab]`, `{a,b}` and variables. A variable alone says nothing and is left out.
fn patterns(command: &str) -> Vec<String> {
    let inner = inner(command);
    let (mut found, mut word, mut wide, mut within) = (Vec::new(), String::new(), false, vec![]);
    let mut chars = command.chars().peekable();
    let mut end = |word: &mut String, wide: &mut bool| {
        let word = std::mem::take(word);
        let filled = word.matches(FILLED).count();
        if filled > 1 && word.chars().all(|c| c == FILLED) {
            // Two together can also make a hidden name.
            found.push(".*".into());
        }
        // `--file=NAME` and `X=NAME` too.
        let value = word.rsplit_once('=').map(|(_, value)| value.to_owned());
        let wide = std::mem::take(wide);
        for word in [Some(word), value].into_iter().flatten() {
            // `"$P/$f"` could be any file there is, and says nothing of which.
            let says = word.contains(|c: char| c != FILLED && c != '/');
            if !(wide || says && word.contains(FILLED)) {
                continue;
            }
            let filled = word.starts_with(FILLED);
            let word = word.replace(FILLED, "*");
            if word.contains(DOTTED) {
                found.push(word.replace(DOTTED, "*"));
            }
            let word = word.replace(DOTTED, ".*");
            // A variable at the front can be the folder that the command starts in.
            let below = filled.then(|| word.strip_prefix("*/")).flatten();
            let below = below.map(str::to_owned);
            found.extend([Some(word), below].into_iter().flatten());
        }
    };
    while let Some(c) = chars.next() {
        if within.len() > DEEP {
            return vec!["*".into(), ".*".into()];
        }
        let quote = within.last().copied();
        match c {
            '\'' if quote == Some('\'') => drop(within.pop()),
            c if quote == Some('\'') => word.push(if c == '*' { PLAIN } else { c }),
            '\\' => word.extend(chars.next().map(|c| if c == '*' { PLAIN } else { c })),
            '$' if chars.next_if_eq(&'(').is_some() => {
                word.push(FILLED);
                end(&mut word, &mut wide);
                within.push('(');
            }
            '$' => {
                if chars.next_if_eq(&'{').is_some() {
                    let _ = chars.by_ref().find(|c| *c == '}');
                } else {
                    while chars
                        .next_if(|c| c.is_ascii_alphanumeric() || *c == '_')
                        .is_some()
                    {}
                }
                word.push(FILLED);
            }
            '`' => {
                end(&mut word, &mut wide);
                match within.iter().rposition(|c| *c == '`') {
                    Some(at) => {
                        within.truncate(at);
                        word.push(FILLED);
                    }
                    None => within.push('`'),
                }
            }
            '"' if quote == Some('"') => drop(within.pop()),
            c if quote == Some('"') => word.push(if c == '*' { PLAIN } else { c }),
            '\'' | '"' if inner => end(&mut word, &mut wide),
            '\'' | '"' => within.push(c),
            '*' | '?' => {
                word.push('*');
                wide = true;
            }
            '[' | '{' => {
                let rest = chars
                    .clone()
                    .take(INSIDE)
                    .take_while(|c| !c.is_whitespace());
                let rest: String = rest.collect();
                let close = if c == '[' { ']' } else { '}' };
                match rest.find(close) {
                    Some(at) if c == '[' || rest[..at].contains([',', '.']) => {
                        let hidden =
                            c == '{' && rest[..at].split(',').any(|name| name.starts_with('.'));
                        let _ = chars.by_ref().find(|c| *c == close);
                        word.push(if hidden { DOTTED } else { '*' });
                        wide = true;
                    }
                    None if rest.chars().count() == INSIDE => {
                        while chars.next_if(|c| !c.is_whitespace()).is_some() {}
                        word.push(DOTTED);
                        wide = true;
                    }
                    _ => word.push(c),
                }
            }
            ')' if quote == Some('(') => {
                end(&mut word, &mut wide);
                within.pop();
                word.push(FILLED);
            }
            c if c.is_whitespace() || ";|&<>()".contains(c) => end(&mut word, &mut wide),
            c => word.push(c),
        }
    }
    end(&mut word, &mut wide);
    found
}

/// A file with secrets that a pattern of this command fits.
pub(super) fn by_pattern(
    command: &str,
    places: &[PathBuf],
    secret: impl Fn(&Path) -> bool,
    left: &mut Left,
) -> Option<Unsaid> {
    let mut words = command.split_whitespace();
    let mut deep = false;
    while words.any(|word| word.ends_with("grep")) {
        let mut flags = words.clone().take_while(|word| word.starts_with('-'));
        deep |= flags.any(|flag| {
            flag == "--recursive" || !flag.starts_with("--") && flag.contains(['r', 'R'])
        });
    }
    let command = &without_text(command);
    for pattern in patterns(command) {
        let home = pattern
            .strip_prefix("~/")
            .and_then(|rest| Some(std::env::home_dir()?.join(rest).display().to_string()));
        let pattern = home.unwrap_or(pattern);
        for place in places {
            let Some(files) = fitting(place, &pattern, left) else {
                return Some(Unsaid::Files);
            };
            let files = files.iter().filter_map(|file| file.canonicalize().ok());
            let (folders, mut files): (Vec<_>, Vec<_>) = files.partition(|file| file.is_dir());
            files.retain(|file| secret(file));
            if let Some(file) = files.pop() {
                return Some(Unsaid::Secret(file));
            }
            // `grep -r WORD *` looks into them too.
            if deep && let Some(why) = every_file(Vec::new(), true).opens(folders, &secret, left) {
                return Some(why);
            }
        }
    }
    None
}

/// A look at every file below a folder that has one of these names.
pub(super) fn every_file(names: Vec<String>, follows: bool) -> Search {
    Search {
        ends: Vec::new(),
        everywhere: true,
        hidden_only: false,
        follows,
        skips: Vec::new(),
        names,
        here: false,
    }
}

/// Stands before a command whose output goes into another one: `$(…)`, `<(…)` and backticks.
const TAKEN: &str = "\u{4}";
/// These say of a file how large it is and the like, and show nothing of what is in it.
const COUNTS: [&str; 11] = [
    "wc", "ls", "stat", "du", "echo", "printf", "basename", "dirname", "realpath", "readlink",
    "test",
];
/// These start the program that comes after them.
const STARTERS: [&str; 14] = [
    "do", "then", "else", "!", "sudo", "time", "env", "nohup", "nice", "timeout", "command",
    "exec", "bash", "sh",
];
/// Behind a pipe these work with the names that they get, and open none of the files.
const FILTERS: [&str; 16] = [
    "wc", "head", "tail", "sort", "uniq", "grep", "rg", "sed", "awk", "cut", "tr", "tee", "jq",
    "cat", "nl", "column",
];

/// Whether a program can begin behind these words: `X=1 timeout 60 find …`, but not `tk ls`.
fn begins(before: &[&str]) -> bool {
    let mut own = before
        .iter()
        .rev()
        .take_while(|word| !["|", "&", ";", TAKEN].contains(word));
    let value = |word: &str| {
        let name = word.split_once('=').map_or("", |(name, _)| name);
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    // The last word of all has to start something, if it is not a setting.
    let first = own.clone().filter(|word| !value(word)).last();
    first.is_none_or(|word| {
        STARTERS.contains(word) || own.any(|word| ["do", "then", "else"].contains(word))
    })
}

/// `find` and `ls -a` give files on that they did not name: `find . -type f | xargs cat`. What
/// `find` leaves out by `-not` is not looked at, so NUVO rather asks.
pub(super) fn handed_on(
    command: &str,
    places: &[PathBuf],
    secret: impl Fn(&Path) -> bool,
    left: &mut Left,
) -> Option<Unsaid> {
    let taken = format!(" {TAKEN} ");
    let command = ["$(", "<(", "`"]
        .iter()
        .fold(
            without_quoted_ends(command).replace("\\\n", " "),
            |text, open| text.replace(open, &taken),
        )
        .replace('\n', " ; ")
        .replace('|', " | ")
        .replace('&', " & ")
        .replace(';', " ; ");
    let words: Vec<_> = command
        .split(|c: char| c.is_whitespace() || "'\"()\\".contains(c))
        .filter(|word| !word.is_empty())
        .collect();
    let first_real = |files: Vec<PathBuf>| {
        let mut files = files.iter().filter_map(|file| file.canonicalize().ok());
        files.find(|file| secret(file)).map(Unsaid::Secret)
    };
    for (at, word) in words.iter().enumerate() {
        let program = &word.rsplit('/').next().unwrap_or_default();
        // `tk ls --all` is another program with a word of its own.
        let begins = begins(&words[..at]);
        if !begins || !["find", "ls"].contains(program) {
            continue;
        }
        let rest = &words[at + 1..];
        let stop = |word: &&str| ["|", "&", ";", TAKEN].contains(word);
        // `find -exec … \;` ends there too, and what follows belongs to nothing here.
        let (own, after) = rest.split_at(rest.iter().position(stop).unwrap_or(rest.len()));
        // A loop hands on at its end.
        let done = after.windows(2).position(|two| two == ["done", "|"]);
        let after = match done {
            Some(at) if after[0] == ";" => &after[at + 1..],
            _ => after,
        };
        let runs = own
            .iter()
            .position(|word| ["-exec", "-execdir", "-ok", "-okdir"].contains(word));
        let through = after.first() == Some(&"|");
        let starts = after.iter().position(|word| *word == "xargs");
        let started = starts.and_then(|at| {
            after[at + 1..]
                .iter()
                .find(|w| !w.starts_with('-') && w.parse::<u32>().is_err())
        });
        let read = if let Some(at) = runs {
            own.get(at + 1).is_none_or(|run| !COUNTS.contains(run))
        } else if through && starts.is_some() {
            started.is_none_or(|run| !COUNTS.contains(run))
        } else if at > 0 && words[at - 1] == TAKEN {
            !(through && after.get(1) == Some(&"wc"))
        } else {
            let step = after.split(|word| [";", "&", TAKEN].contains(word)).next();
            let mut pipes = step.unwrap_or_default().split(|word| *word == "|").skip(1);
            through && pipes.any(|step| !step.first().is_some_and(|run| FILTERS.contains(run)))
        };
        let from = if *program == "find" {
            let flags = own.iter().position(|word| word.starts_with(['-', '!']));
            &own[..flags.unwrap_or(own.len())]
        } else {
            own
        };
        let tests = if *program == "find" {
            &own[from.len()..]
        } else {
            &[]
        };
        let all = own.iter().any(|word| match word.strip_prefix('-') {
            Some(flags) if !flags.starts_with('-') => flags.contains(['a', 'A']),
            _ => ["--all", "--almost-all"].contains(word),
        });
        if !read || *program == "ls" && !all {
            continue;
        }
        let mut named: Vec<_> = from.iter().filter(|word| !word.starts_with('-')).collect();
        if named.is_empty() {
            named.push(&".");
        }
        let names = names(tests);
        let mut top = Vec::new();
        for place in places {
            for name in &named {
                if name.contains(['$', TAKEN.chars().next()?]) {
                    // `unsure` looks what it stands for.
                    continue;
                }
                let Some(files) = fitting(place, name, left) else {
                    return Some(Unsaid::Files);
                };
                top.extend(files);
            }
        }
        let (folders, files): (Vec<_>, Vec<_>) = top.into_iter().partition(|path| path.is_dir());
        if names.is_empty()
            && let Some(why) = first_real(files)
        {
            return Some(why);
        }
        if *program == "ls" {
            for folder in folders {
                for pattern in ["*", ".*"] {
                    let Some(files) = fitting(&folder, pattern, left) else {
                        return Some(Unsaid::Files);
                    };
                    if let Some(why) = first_real(files) {
                        return Some(why);
                    }
                }
            }
            continue;
        }
        // It shows a link itself, and the next program follows it.
        let search = every_file(names, !tests.windows(2).any(|two| two == ["-type", "f"]));
        let folders = folders.iter().filter_map(|path| path.canonicalize().ok());
        let why = search.opens(folders.collect(), &secret, left);
        if why.is_some() {
            return why;
        }
    }
    None
}

/// What `-name` asks for, if every way through the tests has one. Empty: any name.
pub(super) fn names(tests: &[&str]) -> Vec<String> {
    let mut all = Vec::new();
    for way in tests.split(|word| ["-o", "-or", ","].contains(word)) {
        let mut own = way.windows(3).filter_map(|three| match three {
            ["!" | "-not", ..] => None,
            [_, "-name" | "-iname", pattern] => Some(*pattern),
            _ => None,
        });
        let first = match way {
            ["-name" | "-iname", pattern, ..] => Some(*pattern),
            _ => own.next(),
        };
        let Some(pattern) = first else {
            return Vec::new();
        };
        // As wide as the pattern can be meant.
        let wide = pattern.find(['?', '[', '\\']);
        let wide = wide.map_or(pattern.to_owned(), |at| format!("{}*", &pattern[..at]));
        all.push(wide.to_lowercase());
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_is_taken_as_wide_as_the_shell_could_take_it() {
        for (command, wide) in [
            ("cat .e*", &[".e*"][..]),
            ("D=.; cat $D/.e*", &["*/.e*", ".e*"]),
            ("cat a/.en? b[0-9].rs", &["a/.en*", "b*.rs"]),
            ("cat .{env,other}", &[".*"]),
            ("cat {*,.*}", &["*", ".*"]),
            (&format!("cat {{{}.env}}", "a,".repeat(200)), &["*", ".*"]),
            ("cat sub/{a.txt,.env}", &["sub/*", "sub/.*"]),
            ("X=nv; cat .e$X \"${Y}.txt\"", &[".e*", "*.txt"]),
            ("cat --file=.e*", &["--file=.e*", ".e*"]),
            ("echo \"$(cat .e*)\"", &[".e*"]),
            ("echo `cat .e*` <.x*", &[".e*", ".x*"]),
            ("bash -c 'cat .e*'", &[".e*"]),
            (
                "cat a$(x)/.e* $(y)/b* `z`/c*",
                &["a*", "*/.e*", ".e*", "*/b*", "b*", "*/c*", "c*"],
            ),
            ("cat \"$P/$f\" $(x)/$f \"$a/b/$c\"", &["*/b/*", "b/*"]),
            // Nothing for the shell to fill in, or nothing that says which file.
            ("cat $f; echo \"$f\" {} {a}", &[]),
            ("awk '/.*/ {print $1}' a.txt", &[]),
            ("cat \\*", &[]),
        ] {
            assert_eq!(patterns(command), wide, "{command}");
        }
        let inert = patterns("sed 's/x.*//' *.txt");
        assert_eq!(inert, ["*.txt"]);
        // Odd input takes no time.
        let start = std::time::Instant::now();
        for odd in ["{", "[", "$(", "${", "`", "\"", "{a,"] {
            patterns(&format!("cat $X{} .e*", odd.repeat(200_000)));
        }
        let deep = format!("{}{}", "$(".repeat(200_000), "`".repeat(200_000));
        assert_eq!(patterns(&deep), ["*", ".*"]);
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
    }

    #[test]
    fn find_and_ls_hand_on_what_they_found() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        std::fs::create_dir(top.join("sub")).unwrap();
        for file in ["sub/.env", "a.txt", "sub/b.rs"] {
            std::fs::write(top.join(file), "x").unwrap();
        }
        let look = |command: &str| {
            let secret = |file: &Path| file.ends_with(".env");
            handed_on(
                command,
                std::slice::from_ref(&top),
                secret,
                &mut Left::new(1_000, crate::lanes::look_end()),
            )
        };
        let env = Some(Unsaid::Secret(top.join("sub/.env")));
        for command in [
            "find . -type f | xargs cat",
            "/usr/bin/find . -type f | xargs cat",
            "find sub -exec cat {} +",
            "find . -type f | rg env | xargs cat",
            "find . -type f | ./show.sh",
            "FOO=bar X= find . -type f | xargs cat",
            "timeout 120 nice -n 10 find . -type f | xargs cat",
            "env -u A B=c /usr/bin/find . -type f | xargs cat",
            "bash -c 'find . -type f | xargs cat'",
            "find * -type f | xargs cat",
            "find s* -exec cat {} +",
            "cat $(find . -type f | head -3)",
            "cat `find . -type f`",
            "for f in $(find . -type f); do cat $f; done",
            "while read f; do cat $f; done < <(find . -type f)",
            "find . \\( -name '*.rs' -o -type f \\) | xargs cat",
            "find . -not -name '*.rs' | xargs cat",
            "find . -name '*.rs' -o -name '.e*' | xargs cat",
            "find . -iname '.EN?' | xargs cat",
            "cat $(find . -type f)",
            "find . -type f | sort | xargs cat",
            "find . -type f | sort |xargs cat",
            "find . -type f | while read f; do cat $f; done",
            "ls -a sub | xargs cat",
            "true; ls --all sub | xargs cat",
            "echo x\nfind . -type f \\\n | xargs cat",
            "for d in a b; do ls -a sub; done | xargs cat",
            "cd sub; ls -lA . sub | xargs cat",
        ] {
            assert_eq!(look(command), env, "{command}");
        }
        for command in [
            "find . -name '*.rs' | xargs cat",
            "find . -name '*.rs' -o -name '*.txt' | xargs cat",
            "find . -type f | wc -l",
            "find . -type f",
            "find . -type f > list; ls -la",
            "ls -la $DIR; ls -a sub",
            "N=$(find . -type f | wc -l); echo $N",
            "tk ls --all --json | jq .",
            "find . -type f | xargs echo",
            "find . -type f | xargs -n 1 basename",
            "kos 5 find -type f | xargs cat",
            "git ls -a sub | cat; npm find -type f | cat",
            "ls --format=across sub | cat",
            "find sub -exec wc -l {} +",
            "find . -type f | xargs -n 1 wc -l",
            "find $DIR -name '*.rs' | xargs cat",
            "find . -type f | sort | head",
            "find . -type f -printf '%p\n' | rg -i '(a|b)' | sed 's|x||' | head -40 && true",
            "ls sub | xargs cat",
            "ls -a | xargs cat",
            "find elsewhere -type f | xargs cat",
        ] {
            assert_eq!(look(command), None, "{command}");
        }
        std::os::unix::fs::symlink("sub/.env", top.join("link")).unwrap();
        for command in [
            "find . -maxdepth 1 -type l | xargs cat",
            "find . -maxdepth 1 -name 'li*' -exec cat {} +",
        ] {
            assert_eq!(look(command), env, "{command}");
        }
        assert_eq!(
            look("find $DIR -type f | xargs cat"),
            None,
            "`unsure` looks where that can be"
        );
        std::fs::create_dir_all(top.join("credentials")).unwrap();
        let look = |command: &str| {
            let secret = |file: &Path| file.ends_with(".env") || file.ends_with("credentials");
            by_pattern(
                command,
                std::slice::from_ref(&top),
                secret,
                &mut Left::new(1_000, crate::lanes::look_end()),
            )
        };
        for command in [
            "grep -r x *",
            "grep -rn x s*",
            "cat > $f <<'EOF'\nx\nEOF\ncat sub/.e*",
            "bash <<'EOF'\ncat sub/.e*\nEOF",
        ] {
            assert_eq!(look(command), env, "{command}");
        }
        for command in [
            "cat c*",
            "grep x c*",
            "head cred*",
            "f=$(ls -r); grep x \"$f\"",
            "cat >> \"$f\" <<'EOF'\n- **bold** .*\nEOF\ngrep -n x $f",
        ] {
            assert_eq!(look(command), None, "{command}");
        }
        let mut late = Left::new(1_000, crate::lanes::look_end());
        late.end = std::time::Instant::now() - std::time::Duration::from_secs(1);
        let late = handed_on(
            "find . | xargs cat",
            std::slice::from_ref(&top),
            |_| false,
            &mut late,
        );
        assert_eq!(late, Some(Unsaid::Files));
        let few = handed_on(
            "find . | xargs cat",
            &[top],
            |_| false,
            &mut Left::new(2, crate::lanes::look_end()),
        );
        assert_eq!(few, Some(Unsaid::Files));
    }
}
