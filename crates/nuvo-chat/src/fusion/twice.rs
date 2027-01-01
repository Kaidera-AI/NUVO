// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Which tests ran, how they ended, and whether the same one failed twice.

use std::{
    collections::HashMap,
    path::{Component, Path, PathBuf},
};

/// One test as it was called, and how it ended the last time.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Seen {
    pub folder: PathBuf,
    pub command: String,
    pub passed: bool,
}

#[derive(Default)]
pub(crate) struct Tests {
    /// The commands ran in a box, so their paths may not be looked up out here.
    pub(crate) boxed: bool,
    seen: Vec<Seen>,
    failures: HashMap<(PathBuf, String), u8>,
}

impl Tests {
    /// A command ended. The words of the test when the same one has now failed twice.
    pub(crate) fn ran(&mut self, folder: &Path, command: &str, code: i32) -> Option<String> {
        if code < 0 || code == 126 || code == 127 || code >= 130 {
            return None;
        }
        let (mut folder, command) = test_command(folder, command)?;
        // `cd` in the command may name the project by a link.
        if !self.boxed
            && let Ok(real) = folder.canonicalize()
        {
            folder = real;
        }
        let passed = code == 0;
        if let Some(seen) = self
            .seen
            .iter_mut()
            .find(|s| s.folder == folder && s.command == command)
        {
            seen.passed = passed;
        } else {
            if self.seen.len() == 20 {
                let oldest = self.seen.iter().position(|s| s.passed).unwrap_or(0);
                self.seen.remove(oldest);
            }
            self.seen.push(Seen {
                folder: folder.clone(),
                command: command.clone(),
                passed,
            });
        }
        let count = self.failures.entry((folder, command.clone())).or_default();
        if passed {
            if *count < 2 {
                *count = 0;
            }
            None
        } else if *count < 2 {
            *count += 1;
            (*count == 2).then_some(command)
        } else {
            None
        }
    }

    /// Advice was given. Only two new failures count again.
    pub(crate) fn helped(&mut self) {
        self.failures.clear();
    }

    /// Every test that ran, with its last end, in the order of their first run.
    pub(crate) fn seen(&self) -> &[Seen] {
        &self.seen
    }
}

/// A test behind `| tail` or `| head` ends with the word of `tail`: green, also when the test is
/// red. The same command, so that the test's own end counts. Nothing for every other command.
pub(crate) fn with_its_own_end(command: &str) -> Option<String> {
    let words = words(command)?;
    if !words.iter().any(|word| word == "|") {
        return None;
    }
    test_command(Path::new("/"), command)?;
    Some(format!(
        "[[ -o pipefail ]]; __nuvo_was=$?; set -o pipefail\n{command}\n__nuvo_end=$?; [[ $__nuvo_was = 0 ]] || set +o pipefail; unset __nuvo_was; (exit $__nuvo_end)"
    ))
}

/// Whether a test program says that it found no test to run. That is no test that passed.
pub(crate) fn ran_none(text: &str) -> bool {
    let mut none = false;
    for line in text.lines().map(str::trim) {
        if line
            .strip_prefix('[')
            .and_then(|line| line.split_once(" bytes left out"))
            .is_some_and(|(bytes, _)| bytes.parse::<usize>().is_ok())
        {
            return false;
        }
        let cargo = line.strip_prefix("running ").and_then(|line| {
            line.strip_suffix(" tests")
                .or_else(|| line.strip_suffix(" test"))
        });
        let node = ["# tests ", "ℹ tests "]
            .iter()
            .find_map(|start| line.strip_prefix(start));
        let go = line.starts_with("ok  \t") || line.starts_with("?   \t");
        match cargo.or(node) {
            Some("0") => none = true,
            Some(_) => return false,
            None if go && line.ends_with(']') && line.contains("[no test") => none = true,
            None if go => return false,
            None => {}
        }
    }
    none
}

/// Whether the second result is better: it loses no test that passed before, and passes more.
pub(crate) fn better(first: &[Seen], second: &[Seen]) -> bool {
    let same = |a: &Seen, b: &Seen| a.folder == b.folder && a.command == b.command;
    !first.is_empty()
        && !second.is_empty()
        && first
            .iter()
            .filter(|s| s.passed)
            .all(|a| second.iter().any(|b| b.passed && same(a, b)))
        && second
            .iter()
            .filter(|s| s.passed)
            .any(|b| !first.iter().any(|a| a.passed && same(a, b)))
}

// Keep shell words intact, including quotes, while separating the operators that matter here.
fn words(line: &str) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' => {
                word.push(c);
                loop {
                    let next = chars.next()?;
                    word.push(next);
                    if next == c {
                        break;
                    }
                    if c == '"' && matches!(next, '$' | '`') {
                        return None;
                    }
                    if next == '\\' && c == '"' {
                        word.push(chars.next()?);
                    }
                }
            }
            '\\' => {
                word.push(c);
                word.push(chars.next()?);
            }
            ' ' | '\t' => {
                if !word.is_empty() {
                    tokens.push(std::mem::take(&mut word));
                }
            }
            '&' if chars.next_if_eq(&'&').is_some() => {
                if !word.is_empty() {
                    tokens.push(std::mem::take(&mut word));
                }
                tokens.push("&&".into());
            }
            '|' if chars.peek() != Some(&'|') => {
                if !word.is_empty() {
                    tokens.push(std::mem::take(&mut word));
                }
                tokens.push("|".into());
            }
            '>' if word == "2"
                && chars.next_if_eq(&'&').is_some()
                && chars.next_if_eq(&'1').is_some() =>
            {
                word.clear();
            }
            ';' | '\n' | '\r' | '&' | '|' | '<' | '>' | '`' | '$' | '(' | ')' => return None,
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    for token in &mut tokens {
        if token.len() >= 2 {
            let quote = token.as_bytes()[0];
            if matches!(quote, b'\'' | b'"') && token.as_bytes()[token.len() - 1] == quote {
                let inner = &token[1..token.len() - 1];
                if !inner.is_empty()
                    && inner
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-._/:=+".contains(c))
                {
                    *token = inner.to_owned();
                }
            }
        }
    }
    Some(tokens)
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let mut chars = name.chars();
        chars
            .next()
            .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
            && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
    })
}

fn is_test(mut words: &[String]) -> bool {
    if words.iter().any(|w| {
        [
            "--help",
            "--version",
            "--list",
            "--no-run",
            "--collect-only",
        ]
        .contains(&w.as_str())
    }) {
        return false;
    }
    let mut via_exec = false;
    loop {
        while words.first().is_some_and(|w| assignment(w)) {
            words = &words[1..];
        }
        let skip = match words.first().map(String::as_str) {
            Some("timeout")
                if words.len() >= 3
                    && words[1].chars().next().is_some_and(|c| c.is_ascii_digit()) =>
            {
                2
            }
            Some("nice") if words.get(1).is_some_and(|w| w == "-n") && words.len() >= 4 => 3,
            Some("nice" | "env" | "time") => 1,
            Some("uv" | "poetry") if words.get(1).is_some_and(|w| w == "run") => 2,
            Some("pnpm") if words.get(1).is_some_and(|w| w == "exec") => {
                via_exec = true;
                2
            }
            Some("npx") => {
                via_exec = true;
                1
            }
            _ => break,
        };
        words = &words[skip..];
    }
    let first = words.first().map(String::as_str).unwrap_or("");
    let second = words.get(1).map(String::as_str).unwrap_or("");
    let third = words.get(2).map(String::as_str).unwrap_or("");
    match first {
        "cargo" => {
            matches!(second, "test" | "clippy" | "check" | "build")
                || second == "nextest" && third == "run"
        }
        "python" | "python3" => second == "-m" && matches!(third, "pytest" | "unittest"),
        "go" => matches!(second, "test" | "vet" | "build"),
        "npm" => {
            second == "test"
                || second == "run"
                    && (third.starts_with("test") || matches!(third, "build" | "lint"))
        }
        "yarn" | "pnpm" | "bun" | "deno" | "mvn" | "gradle" | "./gradlew" | "dotnet" | "rake"
        | "swift" | "mix" => second == "test",
        "make" => matches!(second, "test" | "check"),
        "bundle" => second == "exec" && third == "rspec",
        "pytest" | "tox" | "ctest" | "rspec" | "phpunit" => true,
        "jest" | "vitest" | "tsc" => via_exec,
        _ => {
            let name = first.rsplit('/').next().unwrap_or("");
            name != "test" && (name.contains("test") || name.contains("check"))
                || first.contains('/') && name == "test"
        }
    }
}

fn test_command(folder: &Path, line: &str) -> Option<(PathBuf, String)> {
    let tokens = words(line)?;
    let mut folder = folder.to_path_buf();
    let mut commands = Vec::new();
    for (index, step) in tokens.split(|w| w == "&&").enumerate() {
        if step.is_empty() {
            return None;
        }
        if index == 0 && step.first().is_some_and(|w| w == "cd") {
            if step.len() != 2 {
                return None;
            }
            let path = step[1].trim_matches(['\'', '"']);
            folder.push(path);
            continue;
        }
        let mut pipes = step.split(|w| w == "|");
        let test = pipes.next()?;
        if !is_test(test) {
            return None;
        }
        // Not `grep`: it ends with whether it found something, and that says nothing of the test.
        for pipe in pipes {
            if !pipe
                .first()
                .is_some_and(|w| matches!(w.as_str(), "tail" | "head"))
            {
                return None;
            }
        }
        commands.push(test.join(" "));
    }
    if commands.is_empty() {
        return None;
    }
    let mut clean = PathBuf::new();
    for part in folder.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if clean.file_name().is_some() => {
                clean.pop();
            }
            Component::ParentDir if clean.has_root() => {}
            _ => clean.push(part.as_os_str()),
        }
    }
    Some((clean, commands.join(" && ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_test_commands_not_output_or_inspection() {
        let commands = [
            "cd /app && python -m pytest tests/test_a.py -x -q 2>&1 | tail -20",
            "A=1 timeout 30 nice env time uv run pytest -q",
            "cargo test && cargo clippy",
            "poetry run pytest",
            "npx jest",
            "npx vitest",
            "npx tsc",
            "pnpm exec vitest",
            "npm run test:unit",
            "npm run build",
            "npm run lint",
            "yarn test",
            "pnpm test",
            "bun test",
            "deno test",
            "cargo nextest run",
            "cargo check",
            "cargo build",
            "python3 -m unittest",
            "tox",
            "go test ./...",
            "go vet ./...",
            "go build ./...",
            "make test",
            "make check",
            "ctest",
            "mvn test",
            "gradle test",
            "./gradlew test",
            "dotnet test",
            "rspec",
            "bundle exec rspec",
            "rake test",
            "phpunit",
            "swift test",
            "mix test",
            "./scripts/check-all.sh",
            "run_tests",
        ];
        for command in commands {
            let mut tests = Tests::default();
            tests.ran(Path::new("/app"), command, 1);
            assert_eq!(tests.seen().len(), 1, "{command}");
        }
        for command in [
            "echo pytest",
            "test -f file",
            "cargo test --help",
            "pytest '--help'",
            "pytest --version",
            "pytest --collect-only",
            "cargo test --no-run",
            "pytest --list",
            "cargo test; echo ok",
            "cargo test && echo ok",
            "pytest | cat",
            "pytest -q | grep fail",
            "pytest || true",
            "pytest \"$(command)\"",
            "npx other",
        ] {
            let mut tests = Tests::default();
            tests.ran(Path::new("/app"), command, 1);
            assert!(tests.seen().is_empty(), "{command}");
        }
    }

    #[test]
    fn failures_are_per_test_and_advice_is_once_until_helped() {
        let mut tests = Tests::default();
        let dir = Path::new("/app");
        let a = "cd /app && python -m pytest tests/test_a.py -x -q 2>&1 | tail -20";
        let same = "python   -m pytest 'tests/test_a.py' -x -q | head -10";
        assert_eq!(tests.ran(dir, a, 1), None);
        assert_eq!(tests.ran(dir, "pytest tests/test_b.py", 1), None);
        assert!(tests.ran(dir, same, 1).is_some());
        assert_eq!(tests.ran(dir, same, 1), None);
        tests.ran(dir, same, 0);
        assert_eq!(tests.ran(dir, same, 1), None);
        assert_eq!(tests.ran(dir, same, 1), None);
        tests.helped();
        assert_eq!(tests.ran(dir, same, 1), None);
        assert!(tests.ran(dir, same, 1).is_some());
        tests.helped();
        tests.ran(dir, same, 1);
        tests.ran(dir, same, 0);
        assert_eq!(tests.ran(dir, same, 1), None);
        for code in [126, 127, 130, 137] {
            assert_eq!(tests.ran(dir, same, code), None);
        }
        assert!(tests.ran(dir, same, 1).is_some());
        assert_eq!(tests.ran(Path::new("/else"), same, 1), None);
        assert_eq!(tests.seen().len(), 3);
    }

    #[test]
    fn a_test_behind_tail_ends_with_its_own_word() {
        let dir = tempfile::tempdir().unwrap();
        let start = dir.path().canonicalize().unwrap();
        let child = start.join("child");
        std::fs::create_dir(&child).unwrap();
        for (command, place) in [
            ("./run-tests | tail -2", &start),
            ("cd child && ./run-tests 2>&1 | head -5", &child),
        ] {
            let command = with_its_own_end(command).unwrap();
            let script = format!(
                "function ./run-tests {{ echo red; return 3; }}\n{command}\necho \"$? $PWD\"; false | true; echo $?"
            );
            let done = std::process::Command::new("bash")
                .args(["-c", &script])
                .current_dir(&start)
                .output()
                .unwrap();
            let text = String::from_utf8(done.stdout).unwrap();
            assert_eq!(
                text,
                format!("red\n3 {}\n0\n", place.display()),
                "{command}"
            );
        }
        for other in [
            "pytest -q",
            "pytest | grep fail",
            "ls | tail",
            "pytest; ls | tail",
        ] {
            assert_eq!(with_its_own_end(other), None, "{other}");
        }
    }

    #[test]
    fn compound_commands_and_evicted_failures_keep_their_identity() {
        let mut tests = Tests::default();
        let dir = Path::new("/app");
        let combined = "cd /app/sub/.. && cargo test 2>&1 | tail -20 && cargo check";
        assert_eq!(tests.ran(dir, combined, 1), None);
        assert_eq!(tests.ran(dir, "cargo test", 1), None);
        for i in 0..20 {
            tests.ran(dir, &format!("pytest {i}.py"), 1);
        }
        assert_eq!(tests.seen().len(), 20);
        assert!(
            tests
                .ran(dir, "cargo test && cargo check | head -3", 1)
                .is_some()
        );
        assert!(tests.ran(dir, "cargo test", 1).is_some());
    }

    #[test]
    fn seen_retains_first_order_and_prefers_evicting_passes() {
        let mut tests = Tests::default();
        let dir = Path::new("/app");
        for i in 0..20 {
            tests.ran(dir, &format!("pytest {i}.py"), if i == 1 { 0 } else { 1 });
        }
        tests.ran(dir, "pytest 0.py", 0);
        tests.ran(dir, "pytest 20.py", 1);
        assert_eq!(tests.seen().len(), 20);
        assert_eq!(tests.seen()[0].command, "pytest 1.py");
        assert!(tests.seen()[0].passed);
        assert!(!tests.seen().iter().any(|s| s.command == "pytest 0.py"));
    }

    #[test]
    fn a_run_without_a_test_is_none_that_passed() {
        for (none, text) in [
            (
                true,
                "running 0 tests\n\ntest result: ok. 0 passed; 0 failed",
            ),
            (false, "running 0 tests\n\n   running 1 test\ntest a ... ok"),
            (
                true,
                "?   \texample/a\t[no test files]\nok  \texample/b\t0.01s [no tests to run]",
            ),
            (
                false,
                "?   \texample/a\t[no test files]\nok  \texample/b\t0.01s",
            ),
            (true, "ℹ tests 0\nℹ pass 0"),
            (false, "# tests 3\n# pass 3"),
            (false, "running 0 tests\n[500 bytes left out]\nfinished"),
            (
                false,
                "running 0 tests\n[500 bytes left out; NUVO could not save the full output]\nfinished",
            ),
            (false, "All good."),
            (false, ""),
        ] {
            assert_eq!(ran_none(text), none, "{text}");
        }
    }

    #[test]
    fn better_requires_no_lost_passes_and_a_new_pass() {
        let item = |command: &str, passed| Seen {
            folder: PathBuf::from("/app"),
            command: command.into(),
            passed,
        };
        let first = [item("pytest a", true), item("pytest b", false)];
        assert!(better(
            &first,
            &[item("pytest a", true), item("pytest b", true)]
        ));
        assert!(!better(&first, &[item("pytest b", true)]));
        assert!(!better(
            &first,
            &[item("pytest a", false), item("pytest b", true)]
        ));
        assert!(!better(&first, &[item("pytest a", true)]));
        assert!(!better(&[], &[]));
        assert!(!better(&[], &[item("pytest a", true)]));
        let mut elsewhere = item("pytest a", true);
        elsewhere.folder = PathBuf::from("/else");
        assert!(!better(&first, &[elsewhere, item("pytest b", true)]));
    }

    #[test]
    fn a_second_run_that_recorded_no_test_at_all_is_not_better() {
        let item = |command: &str, passed| Seen {
            folder: PathBuf::from("/app"),
            command: command.into(),
            passed,
        };
        // The same result twice is `better_requires_no_lost_passes_and_a_new_pass` (563).
        // What that test never asks: a first run with passes, and a second that recorded nothing.
        let run = [item("pytest a", true), item("pytest b", false)];
        assert!(!better(&run, &[]), "a second run with no test cannot win");
    }

    #[test]
    fn a_cd_moves_the_folder_and_leaves_the_command_alone() {
        let mut tests = Tests::default();
        // The same failing test, written once with a leading `cd` and once from
        // inside the folder it names: two ways to say one test in one place.
        let first = tests.ran(Path::new("/app"), "cd backend && pytest -q", 1);
        assert_eq!(first, None, "the first red run says nothing yet");
        let second = tests.ran(Path::new("/app/backend"), "pytest -q", 1);
        assert_eq!(
            second.as_deref(),
            Some("pytest -q"),
            "the cd is not part of the test's name, and both runs are the same test"
        );
        assert_eq!(tests.seen().len(), 1, "one test, not two");
        assert_eq!(tests.seen()[0].folder, Path::new("/app/backend"));
        // A `cd` that names a folder and something else is refused.
        let mut broken = Tests::default();
        assert_eq!(broken.ran(Path::new("/app"), "cd a b && pytest", 1), None);
        assert!(broken.seen().is_empty());
    }
}
