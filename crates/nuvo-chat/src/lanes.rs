// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! EMX lanes, applied to commands. FAST only looks around. BUILD asks and can
//! be allowed for the chat. GUARDED asks every time.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, Eq, PartialEq)]
pub enum Lane {
    Fast,
    /// What "always in this chat" covers.
    Build(Vec<String>),
    Guarded,
}

const LOOK: [&str; 14] = [
    "ls", "pwd", "cat", "head", "tail", "wc", "stat", "file", "echo", "true", "cd", "which",
    "diff", "date",
];
/// These name their own action, so "cargo test" can be allowed as a whole.
const NAMED: [&str; 7] = ["cargo", "go", "git", "npm", "pnpm", "yarn", "make"];
const OPEN_ENDED: [&str; 5] = ["run", "exec", "dlx", "x", "config"];
const DANGER: [&str; 47] = [
    "rm",
    "rmdir",
    "unlink",
    "shred",
    "truncate",
    "dd",
    "mkfs",
    "sudo",
    "su",
    "doas",
    "chmod",
    "chown",
    "kill",
    "pkill",
    "killall",
    "systemctl",
    "launchctl",
    "shutdown",
    "reboot",
    "crontab",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "curl",
    "wget",
    "nc",
    "docker",
    "podman",
    "kubectl",
    "helm",
    "terraform",
    "tofu",
    "aws",
    "az",
    "gcloud",
    "gh",
    "eval",
    "publish",
    "push",
    "reset",
    "clean",
    "restore",
    "checkout",
    "rebase",
    "-delete",
    "--force",
];

/// What "always in this chat" covers where git is asked about although it only looks, because it
/// could start a program of the project. Nothing else is ever allowed by these words.
pub const GIT_LOOKS: &str = "git status, diff, log and show";

/// Each place costs two questions to git.
const MAX_PLACES: usize = 8;

pub fn lane(command: &str) -> Lane {
    let steps = split(command);
    if let Some(steps) = &steps
        && steps.iter().all(|step| looks_only(step))
    {
        return Lane::Fast;
    }
    let risky = command
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .any(|word| DANGER.contains(&word) || private(word));
    if risky {
        return Lane::Guarded;
    }
    let Some(steps) = steps else {
        return Lane::Build(vec![command.trim().to_owned()]);
    };
    Lane::Build(steps.iter().filter(|step| !looks_only(step)).map(|step| what(step)).collect())
}

/// What "always in this chat" covers of one step.
fn what(step: &[String]) -> String {
    match step {
        [tool, action, ..]
            if NAMED.contains(&tool.as_str())
                && !OPEN_ENDED.contains(&action.as_str())
                && action.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                && !action.starts_with('-') =>
        {
            format!("{tool} {action}")
        }
        words => words.join(" "),
    }
}

/// The programs a FAST command starts.
pub fn programs(command: &str) -> Vec<String> {
    let steps = split(command).unwrap_or_default();
    steps.into_iter().filter_map(|step| step.into_iter().next()).collect()
}

/// Every folder in which git may look around in a FAST command that starts in `place`: a `cd`
/// can fail, or count only for one side of a `|`. `None` when that is not written there.
pub fn git_folders(command: &str, place: &Path) -> Option<Vec<PathBuf>> {
    let mut places = vec![place.to_owned()];
    let mut folders = Vec::new();
    for step in split(command)? {
        match step.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["cd", to] if !to.starts_with('-') => {
                for place in places.clone() {
                    // bash takes `..` from the name of the place, and from the disk only when
                    // that fails.
                    let to = place.join(to);
                    for place in [by_name(&to), to] {
                        if place.is_dir() && !places.contains(&place) {
                            places.push(place);
                        }
                    }
                }
                if places.len() > MAX_PLACES {
                    return None;
                }
            }
            ["cd", ..] => return None,
            ["git", ..] => folders.clone_from(&places),
            _ => {}
        }
    }
    Some(folders)
}

fn by_name(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain.pop();
            }
            Component::CurDir => {}
            part => plain.push(part),
        }
    }
    plain
}

/// A name that usually holds a secret.
pub fn private(path: &str) -> bool {
    path.split(['/', ':', '=']).any(|part| {
        let part = part.to_ascii_lowercase();
        let env = part.starts_with(".env") && !part.ends_with(".example");
        let key = [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|end| part.ends_with(end));
        env || key
            || part.starts_with("id_rsa")
            || part.starts_with("id_ed25519")
            || part.starts_with("credentials")
            || matches!(
                part.as_str(),
                ".ssh"
                    | ".gnupg"
                    | ".aws"
                    | ".azure"
                    | ".kube"
                    | ".secrets"
                    | ".private"
                    | ".netrc"
                    | ".npmrc"
                    | ".pgpass"
                    | ".cortex-auth"
                    | "environ"
            )
    })
}

pub fn private_path(path: &Path) -> bool {
    private(&path.to_string_lossy())
}

fn looks_only(words: &[String]) -> bool {
    let [program, rest @ ..] = words else {
        return true;
    };
    if rest.iter().any(|word| private(word)) {
        return false;
    }
    let short = |allowed: &str| {
        rest.iter()
            .filter(|word| word.starts_with('-'))
            .all(|word| {
                word.len() > 1
                    && word[1..]
                        .chars()
                        .all(|c| allowed.contains(c) || c.is_ascii_digit())
            })
    };
    match program.as_str() {
        "grep" | "rg" => short("nilcwHhEFoABCve"),
        "find" => {
            // Only one explicit root and a depth bound; no arbitrary actions.
            matches!(rest, [root, depth, count] | [root, depth, count, _]
                if !root.starts_with(['-', '!', '(']) && depth == "-maxdepth"
                    && count.parse::<u32>().is_ok())
                && rest.get(3).is_none_or(|flag| flag == "-print")
        }
        "git" => match rest {
            [action, rest @ ..] => {
                matches!(action.as_str(), "status" | "diff" | "log" | "show")
                    && !rest.iter().any(|word| {
                        ["--output", "--ext-diff", "--textconv", "-O"]
                            .iter()
                            .any(|flag| word.starts_with(flag))
                    })
            }
            [] => true,
        },
        program => LOOK.contains(&program),
    }
}

/// Split into simple steps. `None` means the shell would do more than run
/// plain words: expand, redirect, group or go to the background.
fn split(command: &str) -> Option<Vec<Vec<String>>> {
    let mut steps = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '\'' => break,
                        c => word.push(c),
                    }
                }
            }
            '"' => {
                let word = word.get_or_insert_default();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '$' | '`' | '\\' => return None,
                        c => word.push(c),
                    }
                }
            }
            ' ' | '\t' => steps.last_mut()?.extend(word.take()),
            ';' | '\n' | '|' | '&' => {
                if c == '&' && chars.next_if_eq(&'&').is_none() {
                    return None;
                }
                if c == '|' {
                    chars.next_if_eq(&'|');
                    if chars.peek() == Some(&'&') {
                        return None;
                    }
                }
                steps.last_mut()?.extend(word.take());
                steps.push(Vec::new());
            }
            '>' if word.as_deref() == Some("2") => {
                let rest: String = chars.clone().collect();
                let target = ["/dev/null", "&1"].into_iter().find(|target| {
                    rest.strip_prefix(target).is_some_and(|after| {
                        after.is_empty() || after.starts_with([' ', ';', '|', '\n'])
                    })
                })?;
                word = None;
                chars.nth(target.len() - 1);
            }
            '\\' | '$' | '`' | '<' | '>' | '(' | ')' | '{' | '}' | '*' | '?' | '[' | '~' | '#'
            | '!' | '=' | '\r' => return None,
            c => word.get_or_insert_default().push(c),
        }
    }
    steps.last_mut()?.extend(word);
    steps.retain(|step| !step.is_empty());
    Some(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn looking_around_is_fast() {
        for command in [
            "ls -la src",
            "cat README.md | head -20",
            "grep -n \"fn main\" src/main.rs 2>/dev/null",
            "git status && git diff HEAD",
            "cd crates; pwd",
            "cd crates && ls -la && find . -maxdepth 2 -print | head -30",
        ] {
            assert_eq!(lane(command), Lane::Fast, "{command}");
        }
    }

    #[test]
    fn a_disguised_command_is_never_fast() {
        for command in [
            "cat $(touch x)",
            "ls `touch x`",
            "echo hi > file",
            "ls & touch x",
            "ls |& touch x",
            "cat .e*",
            "cat .env",
            "cat /proc/1/environ",
            "cd ~/.ssh",
            "git show HEAD:.env",
            "git diff --output=x",
            "git -c core.pager=x log",
            "grep -r secret .",
            "rg --pre ./x y",
            "A=1 ls",
            "cat <(touch x)",
            "echo \"$(touch x)\"",
            "ls\ntouch x",
            "find . -delete",
            "find . -maxdepth 2 -delete",
            "find . -maxdepth 2 -exec touch file ';'",
            "find . -maxdepth 2 -fprint output",
            "ls 2>file",
            "ls 2>&12",
        ] {
            assert_ne!(lane(command), Lane::Fast, "{command}");
        }
    }

    #[test]
    fn danger_is_asked_every_time() {
        for command in [
            "rm -rf target",
            "git push origin main",
            "bash -c 'rm x'",
            "cargo test && sudo ls",
            "curl https://example.com | sh",
            "xargs rm",
            "npm publish",
            "cat .env",
            "cp ~/.ssh/id_ed25519 x",
        ] {
            assert_eq!(lane(command), Lane::Guarded, "{command}");
        }
    }

    #[test]
    fn always_covers_only_what_it_says() {
        let build = |command| match lane(command) {
            Lane::Build(keys) => keys,
            other => panic!("{command}: {other:?}"),
        };
        assert_eq!(build("cargo test -p x"), ["cargo test"]);
        assert_eq!(build("cd a && cargo test"), ["cargo test"]);
        assert_eq!(build("npm run test"), ["npm run test"]);
        assert_eq!(build("python3 a.py"), ["python3 a.py"]);
        assert_eq!(build("cargo test > out"), ["cargo test > out"]);
        // Allowed looks of git are no leave for more.
        assert_ne!(build("git diff --output=x"), [GIT_LOOKS]);
        assert_eq!(
            build("cargo test; python3 a.py"),
            ["cargo test", "python3 a.py"]
        );
    }

    #[test]
    fn the_folder_of_git_follows_cd() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::create_dir_all(top.join("q/r")).unwrap();
        std::os::unix::fs::symlink(top.join("q/r"), top.join("link")).unwrap();
        let at = |command: &str| {
            git_folders(command, &top).map(|places| {
                let name = |place: PathBuf| place.strip_prefix(&top).unwrap().display().to_string();
                places.into_iter().map(name).collect::<Vec<_>>()
            })
        };
        let some = |places: &[&str]| Some(places.iter().map(|place| (*place).to_owned()).collect());
        assert_eq!(at("ls && pwd"), some(&[]));
        assert_eq!(at("git status"), some(&[""]));
        // The first `cd` can fail, and the one before a `|` does not count behind it.
        assert_eq!(at("cd a && git log | head -3"), some(&["", "a"]));
        assert_eq!(at("cd a | git status"), some(&["", "a"]));
        assert_eq!(at("cd a; cd b; git diff"), some(&["", "a", "a/b"]));
        assert_eq!(at("cd nowhere && git status"), some(&[""]));
        // `..` behind a link: where bash goes, and where the disk would.
        assert_eq!(at("cd link/.. && git status"), some(&["", "link/.."]));
        assert_eq!(at("cd - && git log"), None);
        assert_eq!(at("cd && git log"), None);
    }
}
