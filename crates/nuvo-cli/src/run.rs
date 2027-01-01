// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    ffi::OsString, path::PathBuf, process::ExitCode, sync::atomic::AtomicBool, time::Duration,
};

use super::Refused;

pub(super) const HELP: &str = "\
Usage: nuvo answer [--account -]

Sends the question on standard input to the model and prints its answer, for example a commit
message. The model gets no tools and sees nothing of your project but what you send. The exit
code is 0 when the whole answer arrived. With --account -, an app writes one JSON object instead:
the question, the account and the model as ACCOUNT/MODEL; the last line of the output is then a
JSON-RPC response. Choose the model with the variables NUVO_PROVIDER_URL, NUVO_PROVIDER_KEY,
NUVO_PROVIDER_FORMAT and NUVO_MODEL, or with NUVO_PLAN=chatgpt and NUVO_MODEL.";

pub(super) const ORDER_ARGUMENTS: &str = "--order FILE --result FILE --minutes N [--emx FILE] [--read PATH]... [--env NAME]... [--account -] [--hide-secrets] [--may-read PATH]... [--check COMMAND] [--reviewer MODEL] [--planner MODEL] [--then MODEL]";

const PRIVATE_FILES: &str = "\
An order hides files such as .env from its programs. Repeat --may-read PATH for each existing
private file the worker, the --then model and the check may read. It stays read-only. Give its
path relative to the project, with no links and no .. components. With --account -, give
--hide-secrets or --may-read to hide these files from the worker, the planner and the check.
Programs can still read what was committed to Git earlier. Files added during the order are not hidden.";

/// Every option of `nuvo run`. A line that begins with one of them is an order that did not start;
/// any other line is a wrong call of nuvo.
const OPTIONS: [&str; 13] = [
    "--order",
    "--emx",
    "--result",
    "--minutes",
    "--read",
    "--may-read",
    "--hide-secrets",
    "--env",
    "--account",
    "--check",
    "--reviewer",
    "--planner",
    "--then",
];

pub(super) fn dispatch(args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut args = args.peekable();
    if args.next_if(|flag| flag == "--help").is_some() {
        if args.peek().is_some() {
            eprintln!("Nothing may stand behind --help.");
            return super::usage();
        }
        println!("Usage: nuvo run {ORDER_ARGUMENTS}");
        println!("\n{PRIVATE_FILES}");
        return ExitCode::SUCCESS;
    }
    let begins_an_order = args
        .peek()
        .and_then(|flag| flag.to_str())
        .is_some_and(|flag| OPTIONS.contains(&flag));
    let order = match parse_order(args) {
        Ok(order) => order,
        // The sentence comes first; the usage stays readable behind it.
        Err(why) if begins_an_order => {
            return ExitCode::from(nuvo_chat::order_not_started(&format!(
                "{why} Usage: nuvo run {ORDER_ARGUMENTS}"
            )));
        }
        Err(why) => {
            eprintln!("{why}");
            return super::usage();
        }
    };
    match arm_order_signals() {
        Ok(()) => {
            // A run starts like a chat: the version checks itself and looks once a day.
            crate::update::start();
            ExitCode::from(order.run(&ORDER_STOPPED))
        }
        Err(()) => ExitCode::from(nuvo_chat::order_not_started(
            "NUVO could not handle stop signals.",
        )),
    }
}

/// One question on standard input, one answer. `Err`: a word it does not know, or one missing.
pub(super) fn answer(args: Vec<OsString>) -> Result<ExitCode, Refused> {
    let app = match args.as_slice() {
        [] => false,
        [flag, value] if flag == "--account" && value == "-" => true,
        [flag, ..] if flag != "--account" => return Err(Refused::word(flag, 1)),
        [_] => return Err(Refused::Missing),
        [_, value, ..] if value != "-" => return Err(Refused::Account),
        [_, _, word, ..] => return Err(Refused::word(word, 3)),
        _ => unreachable!("every other shape of the words is named above"),
    };
    // Ctrl-C ends NUVO at once while it reads. Afterwards it still says what the call cost.
    let answered = nuvo_chat::Question::read(app)
        .and_then(|question| {
            arm_order_signals().map_err(|()| "NUVO could not handle stop signals.")?;
            Ok(question.answer(&ORDER_STOPPED))
        })
        .unwrap_or_else(|why| nuvo_chat::question_refused(app, why));
    Ok(ExitCode::from(u8::from(!answered)))
}

/// The value behind an option. Err: one sentence that names what is wrong.
fn value(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<OsString, String> {
    match args.next() {
        // A word that is an option itself was not meant to be the value.
        Some(value) if !value.to_str().is_some_and(|word| OPTIONS.contains(&word)) => Ok(value),
        _ => Err(format!("The option {option} needs a value.")),
    }
}

fn minutes(value: OsString) -> Result<Duration, String> {
    value
        .to_str()
        .and_then(|minutes| minutes.parse::<f64>().ok())
        .and_then(|minutes| Duration::try_from_secs_f64(minutes * 60.0).ok())
        .ok_or_else(|| "The option --minutes needs a number of minutes, for example 10.".into())
}

/// Keeps what an option gave. A second one is a wrong line, whatever its value.
fn once<T>(slot: &mut Option<T>, option: &str, given: T) -> Result<(), String> {
    match slot.replace(given) {
        None => Ok(()),
        Some(_) => Err(format!("The option {option} is given twice.")),
    }
}

/// The words behind `run`. Err: one sentence that says what is wrong and names the option.
fn parse_order(args: impl Iterator<Item = OsString>) -> Result<nuvo_chat::Order, String> {
    let count = std::cell::Cell::new(0);
    let mut args = args.inspect(|_| count.set(count.get() + 1));
    let (mut order, mut result, mut limit) = (None, None, None);
    let mut read = Vec::new();
    let mut may_read = Vec::new();
    let mut hide_secrets = None;
    let mut env = Vec::new();
    let mut account = None;
    let mut check = None;
    let mut reviewer = None;
    let mut planner = None;
    let mut then = None;
    let mut emx = None;
    while let Some(flag) = args.next() {
        let unknown = || match super::shown(&flag) {
            Some(word) => format!("NUVO does not know the option {word}."),
            None => format!("NUVO {}.", super::unknown_place("run", count.get())),
        };
        let Some(flag) = flag.to_str() else {
            return Err(unknown());
        };
        match flag {
            "--order" => once(&mut order, flag, PathBuf::from(value(&mut args, flag)?))?,
            "--emx" => once(&mut emx, flag, PathBuf::from(value(&mut args, flag)?))?,
            "--result" => once(&mut result, flag, PathBuf::from(value(&mut args, flag)?))?,
            "--read" => read.push(PathBuf::from(value(&mut args, flag)?)),
            "--may-read" => may_read.push(PathBuf::from(value(&mut args, flag)?)),
            "--hide-secrets" => once(&mut hide_secrets, flag, ())?,
            "--env" => env.push(value(&mut args, flag)?),
            "--account" => {
                if value(&mut args, flag)? != "-" {
                    return Err("The option --account takes only - as its value.".into());
                }
                once(&mut account, flag, ())?;
            }
            "--check" => once(&mut check, flag, text(&mut args, flag)?)?,
            "--reviewer" => once(&mut reviewer, flag, text(&mut args, flag)?)?,
            "--planner" => once(&mut planner, flag, text(&mut args, flag)?)?,
            "--then" => once(&mut then, flag, text(&mut args, flag)?)?,
            "--minutes" => once(&mut limit, flag, minutes(value(&mut args, flag)?)?)?,
            _ => return Err(unknown()),
        }
    }
    Ok(nuvo_chat::Order {
        order: order.ok_or("The option --order is missing.")?,
        emx,
        result: result.ok_or("The option --result is missing.")?,
        limit: limit.ok_or("The option --minutes is missing.")?,
        read,
        may_read,
        hide_secrets: hide_secrets.is_some(),
        env,
        account_stdin: account.is_some(),
        check,
        reviewer,
        planner,
        then,
    })
}

/// A model name or a command: it must be text.
fn text(args: &mut impl Iterator<Item = OsString>, option: &str) -> Result<String, String> {
    value(args, option)?
        .into_string()
        .map_err(|_| format!("NUVO cannot read the value of {option}."))
}

static ORDER_STOPPED: AtomicBool = AtomicBool::new(false);

fn arm_order_signals() -> Result<(), ()> {
    extern "C" fn stop(_signal: libc::c_int) {
        ORDER_STOPPED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    // This process only runs one order. The handler only stores to a lock-free atomic.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = stop as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in [libc::SIGTERM, libc::SIGINT] {
            if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                return Err(());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_run_word_is_identified_by_position() {
        let args = ["--order", "task", "abc123"]
            .into_iter()
            .map(OsString::from);
        let error = parse_order(args).err().unwrap();
        assert_eq!(error, "NUVO does not know word 3 after run.");
    }
}
