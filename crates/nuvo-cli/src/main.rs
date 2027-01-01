// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

#![deny(clippy::disallowed_methods)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "test fixtures may start programs directly"
    )
)]

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    process::ExitCode,
};

#[cfg(target_os = "macos")]
use std::path::Path;

mod choose;
mod plan;
mod run;
mod update;

fn main() -> ExitCode {
    // Before anything starts a program or a thread: NUVO must hear when its programs end.
    if restore_sigchld().is_err() {
        eprintln!("{NO_SIGCHLD}");
        return ExitCode::from(1);
    }
    // First of all: no program that NUVO starts may find the key in its environment.
    nuvo_chat::take_key();
    let mut args = env::args_os().skip(1);
    let name = args.next();
    match name.as_deref().and_then(OsStr::to_str) {
        Some("--version") if args.next().is_none() => {
            let version = env!("CARGO_PKG_VERSION");
            match option_env!("NUVO_COMMIT").and_then(commit_tag) {
                Some(commit) => println!("nuvo {version} ({commit})"),
                None => println!("nuvo {version}"),
            }
            ExitCode::SUCCESS
        }
        Some("--help" | "-h" | "help") if args.next().is_none() => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        Some("acp") => command(
            "acp",
            ACP_HELP,
            |words| no_words(words).map(|()| chat()),
            args,
        ),
        Some("run") => run::dispatch(args),
        Some("answer") => command("answer", run::HELP, run::answer, args),
        Some("plan") => command("plan", plan::HELP, plan::run, args),
        Some("choose") => command(
            "choose",
            choose::HELP,
            |words| no_words(words).map(|()| choose::dispatch()),
            args,
        ),
        Some("update") => command(
            "update",
            update::HELP,
            |words| update::run(words, env::var_os("PATH")),
            args,
        ),
        Some("__end-mcp") if args.next().is_none() => {
            nuvo_chat::end_mcp_when_left();
            ExitCode::SUCCESS
        }
        // Started by NUVO itself, beside the closed box of an order.
        #[cfg(target_os = "macos")]
        Some("__end-box") => args
            .next()
            .as_deref()
            .map(Path::new)
            .map_or_else(usage, |place| {
                nuvo_chat::end_box_when_left(place, io::stdin().lock());
                ExitCode::SUCCESS
            }),
        _ => usage(),
    }
}

const NO_SIGCHLD: &str = "NUVO did not start, because the system refused to restore SIGCHLD, the signal that tells when a program ends.";

/// Gives SIGCHLD back to the system, so that every program NUVO starts is one it can wait for.
/// A program that started NUVO may have ignored it, and a child then carries the same; waiting
/// for any of them would only say ECHILD. `Err`: the system refused the change.
fn restore_sigchld() -> Result<(), ()> {
    // Only a default action is stored, nothing to run: the system reads it and keeps it.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGCHLD, &action, std::ptr::null_mut()) != 0 {
            return Err(());
        }
    }
    Ok(())
}

/// A command with help of its own: `--help` prints it. Other words go to `start`, which says which
/// of them it does not know. The first line of `help` is the usage line, which a refusal repeats.
fn command(
    name: &'static str,
    help: &'static str,
    start: impl FnOnce(Vec<OsString>) -> Result<ExitCode, Refused>,
    args: impl Iterator<Item = OsString>,
) -> ExitCode {
    let words: Vec<_> = args.collect();
    if words.iter().any(|word| word == "--help") {
        println!("{help}");
        return ExitCode::SUCCESS;
    }
    start(words).unwrap_or_else(|why| {
        eprintln!(
            "nuvo {name} {}.\n{}",
            match why {
                Refused::Word(word, place) => unknown_word(name, &word, place),
                Refused::Missing => "is missing a word".to_owned(),
                Refused::Account => "takes only - behind --account".to_owned(),
            },
            help.lines().next().unwrap_or_default()
        );
        ExitCode::from(2)
    })
}

fn unknown_place(name: &str, place: usize) -> String {
    if place == 1 {
        format!("does not know the word after {name}")
    } else {
        format!("does not know word {place} after {name}")
    }
}

fn unknown_word(name: &str, word: &OsStr, place: usize) -> String {
    if let Some(word) = shown(word) {
        return format!("does not know the word `{word}`");
    }
    unknown_place(name, place)
}

/// Why a command does not start with the words it got.
enum Refused {
    /// A word the command does not take.
    Word(OsString, usize),
    /// A word the command needs is not there.
    Missing,
    /// Something else than `-` behind `--account`, perhaps the key itself.
    Account,
}

impl Refused {
    fn word(word: impl AsRef<OsStr>, place: usize) -> Self {
        Self::Word(word.as_ref().to_owned(), place)
    }
}

/// A wrong word as a message may repeat it: only what is written as an option. Any other word, also
/// a short one, may be a key in the wrong place.
fn shown(word: &OsStr) -> Option<String> {
    let word = word.to_string_lossy();
    (word.len() <= 24
        && word.strip_prefix("--").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        }))
    .then(|| word.into_owned())
}

/// A command that takes no word after it.
fn no_words(words: Vec<OsString>) -> Result<(), Refused> {
    match words.as_slice() {
        [] => Ok(()),
        [word, ..] => Err(Refused::word(word, 1)),
    }
}

const ACP_HELP: &str = "\
Usage: nuvo acp

A chat in an editor or app that speaks the Agent Client Protocol (ACP), such as KOS. You do not
start it by hand: give the editor the full path of nuvo as the command and acp as the argument.
NUVO takes no other word. Choose the model with the variables NUVO_PROVIDER_URL, NUVO_PROVIDER_KEY,
NUVO_PROVIDER_FORMAT and NUVO_MODEL, or sign in with `nuvo plan sign-in chatgpt` and set
NUVO_PLAN=chatgpt and NUVO_MODEL.";

/// A chat for a host that speaks the Agent Client Protocol, such as KOS.
fn chat() -> ExitCode {
    update::start();
    match nuvo_chat::Config::from_env() {
        Ok(config) => {
            nuvo_chat::serve(config, io::stdin().lock(), Box::new(io::stdout()));
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::from(1)
        }
    }
}

const HELP: &str = "\
NUVO lets an AI model work on your code. Choose the model with the variables NUVO_PROVIDER_URL,
NUVO_PROVIDER_KEY, NUVO_PROVIDER_FORMAT and NUVO_MODEL.

  nuvo acp         a chat in an editor or app that speaks the Agent Client Protocol
  nuvo run         one task from an order file, in a closed box:
                   nuvo run --order FILE --result FILE --minutes N
  nuvo answer      one text without tools: the question comes on standard input,
                   the answer goes to standard output
  nuvo plan        use your ChatGPT plan instead of a key: nuvo plan sign-in chatgpt,
                   then NUVO_PLAN=chatgpt and NUVO_MODEL; models, status and sign-out too
  nuvo update      install the newest release; --check only looks, --back returns to the
                   version before, --by-itself or --ask says how NUVO updates itself,
                   --json gives a reply for programs
  nuvo --version   the version

Each command explains itself: nuvo run --help shows every option of an order.
More: https://github.com/Kaidera-AI/NUVO";

fn usage() -> ExitCode {
    eprintln!(
        "Usage: nuvo --help | --version | acp | run {} | answer [--account -] | plan {} [--json] | update [--check] [--back] [--by-itself|--ask] [--json] | choose",
        run::ORDER_ARGUMENTS,
        plan::ARGUMENTS
    );
    ExitCode::from(2)
}

/// The first seven characters of the commit given at build time, if it looks like one.
fn commit_tag(commit: &str) -> Option<&str> {
    let hex = commit.bytes().all(|byte| byte.is_ascii_hexdigit());
    (hex && (7..=40).contains(&commit.len())).then(|| &commit[..7])
}

#[cfg(test)]
mod tests {
    use super::{commit_tag, shown, unknown_word};
    use std::ffi::{OsStr, OsString};

    #[test]
    fn unknown_words_do_not_repeat_mixed_or_numeric_text() {
        assert_eq!(shown(OsStr::new("abc123")), None);
        assert_eq!(shown(OsStr::new("Mixed")), None);
        assert_eq!(shown(OsStr::new("short-key")), None);
        assert_eq!(shown(OsStr::new("-short-key")), None);
        assert_eq!(shown(OsStr::new("--unknown")), Some("--unknown".into()));
        let words = [OsString::from("abc123")];
        assert_eq!(
            unknown_word("acp", &words[0], 1),
            "does not know the word after acp"
        );
        let words = [OsString::from("sign-in"), OsString::from("abc123")];
        assert_eq!(
            unknown_word("plan", &words[1], 2),
            "does not know word 2 after plan"
        );
    }

    #[test]
    fn repeated_numeric_word_names_the_first_unknown_place() {
        let words = ["sign-in", "chatgpt", "--port", "1234", "1234", "1234"].map(OsString::from);
        let error = super::plan::run(words.into()).err().unwrap();
        let super::Refused::Word(word, place) = error else {
            panic!("wrong refusal")
        };
        assert_eq!(
            unknown_word("plan", &word, place),
            "does not know word 5 after plan"
        );
    }

    #[test]
    fn commit_tag_keeps_the_first_seven_characters_of_a_hex_commit() {
        assert_eq!(commit_tag("abc1234"), Some("abc1234"));
        assert_eq!(commit_tag("0123456789abcdef"), Some("0123456"));
        assert_eq!(commit_tag("ABCDEF1"), Some("ABCDEF1"));
        assert_eq!(commit_tag(&"f".repeat(40)), Some("fffffff"));
    }

    #[test]
    fn commit_tag_rejects_anything_else() {
        assert_eq!(commit_tag(""), None);
        assert_eq!(commit_tag("abc123"), None);
        assert_eq!(commit_tag("z123456"), None);
        assert_eq!(commit_tag("abc123 "), None);
        assert_eq!(commit_tag("abc123\n"), None);
        assert_eq!(commit_tag(&"a".repeat(41)), None);
    }
}
