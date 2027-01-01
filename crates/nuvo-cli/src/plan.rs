// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! `nuvo plan`: work with a subscription instead of a key.

use std::{
    env,
    ffi::OsString,
    io::{self, BufRead, IsTerminal, Write},
    process::{ExitCode, Stdio},
    sync::mpsc,
};

use nuvo_chat::plan::{self, Account, Failed, SignIn};
use nuvo_chat::process::SpawnLocked;
use serde_json::{Value, json};

use super::Refused;

pub(super) const ARGUMENTS: &str =
    "sign-in chatgpt [--port N] [--new] | models chatgpt | status chatgpt | sign-out chatgpt";

pub(super) const HELP: &str = "\
Usage: nuvo plan sign-in chatgpt | models chatgpt | status chatgpt | sign-out chatgpt

Uses your ChatGPT plan instead of a key. `nuvo plan sign-in chatgpt` opens OpenAI's page; then
start NUVO with NUVO_PLAN=chatgpt and NUVO_MODEL, a model that `nuvo plan models chatgpt` lists.
`nuvo plan status chatgpt` says who is signed in, and `nuvo plan sign-out chatgpt` ends it here and
at OpenAI. `sign-in` takes --new to put another account in the place of the one from before, and
--port N for the port of this computer where NUVO waits for the browser. Every command takes
--json for its answer in JSON, one object per line.";

struct Wish {
    json: bool,
    port: Option<u16>,
    new: bool,
}

/// `Err`: a word it does not know, or one missing.
pub(super) fn run(args: Vec<OsString>) -> Result<ExitCode, Refused> {
    let words: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let [command, rest @ ..] = words.as_slice() else {
        return Err(Refused::Missing);
    };
    if !matches!(
        command.as_str(),
        "sign-in" | "models" | "status" | "sign-out"
    ) {
        return Err(Refused::word(command, 1));
    }
    let [plan, rest @ ..] = rest else {
        return Err(Refused::Missing);
    };
    if plan != "chatgpt" {
        return Err(Refused::word(plan, 2));
    }
    let mut wish = Wish {
        json: false,
        port: None,
        new: false,
    };
    let signs_in = command == "sign-in";
    let mut rest = rest.iter().enumerate();
    while let Some((index, word)) = rest.next() {
        match word.as_str() {
            "--json" => wish.json = true,
            "--new" if signs_in => wish.new = true,
            "--port" if signs_in => {
                let Some((index, port)) = rest.next() else {
                    return Err(Refused::Missing);
                };
                match port.parse::<u16>().ok().filter(|port| *port > 0) {
                    Some(port) => wish.port = Some(port),
                    None => return Err(Refused::word(port, index + 3)),
                }
            }
            _ => return Err(Refused::word(word, index + 3)),
        }
    }
    let done = match command.as_str() {
        "sign-in" => sign_in(&wish),
        "models" => models(&wish),
        "status" => status(&wish),
        _ => sign_out(&wish),
    };
    Ok(match done {
        Ok(code) => code,
        Err(Failed { reason, message }) => {
            if wish.json {
                say(&json!({"type": "failed", "reason": reason, "message": message}));
            } else {
                eprintln!("{message}");
            }
            ExitCode::FAILURE
        }
    })
}

fn say(line: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}").and_then(|()| out.flush());
}

fn sign_in(wish: &Wish) -> Result<ExitCode, Failed> {
    let waiting = SignIn::open(wish.port, wish.new)?;
    if wish.json {
        // The app opens the page. It may hand in the address of the last page as one line.
        say(&json!({"type": "open", "url": waiting.address(), "port": waiting.port()}));
    } else {
        let opened = has_screen() && open(waiting.address());
        println!(
            "{}\n\n{}\n",
            if opened {
                "Your browser opens OpenAI's page. If not, open this address:"
            } else {
                "Open this address in a browser and allow NUVO to use your ChatGPT plan:"
            },
            waiting.address()
        );
        if !opened {
            println!(
                "If that browser runs on another computer, its last page cannot be shown there. Copy the address of that page, which begins with http://127.0.0.1:{}, and paste it here.\n",
                waiting.port()
            );
        }
    }
    let (sender, copied) = mpsc::channel();
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if !line.trim().is_empty() && sender.send(line).is_err() {
                break;
            }
        }
        // The end of the input is no wish to stop: an app may have closed it at once.
    });
    let account = waiting.finish(&copied, |note| {
        if wish.json {
            say(&json!({"type": "note", "message": note}));
        } else {
            println!("{note}");
        }
    })?;
    if wish.json {
        say(&told("signed_in", &account));
        return Ok(code(account.plan));
    }
    let who = account.email.as_deref().unwrap_or("your ChatGPT account");
    if !account.plan {
        println!(
            "Signed in as {who}, but without the right to use the plan. Start again and allow it, or use a model with a key."
        );
        return Ok(ExitCode::FAILURE);
    }
    println!(
        "You're using your ChatGPT plan in NUVO, as {who}. What NUVO asks a model counts toward the plan and its limits. See and limit it here: https://chatgpt.com/settings/usage"
    );
    match plan::models() {
        Ok(models) if !models.is_empty() => {
            println!("\nModels of the plan:");
            for model in &models {
                println!("  {:24} {}", model.id, model.label);
            }
            println!(
                "\nStart NUVO with NUVO_PLAN=chatgpt NUVO_MODEL={}",
                models[0].id
            );
        }
        Ok(_) => println!("The plan names no model for NUVO just now."),
        Err(why) => println!("The list of models did not come: {}", why.message),
    }
    Ok(ExitCode::SUCCESS)
}

fn models(wish: &Wish) -> Result<ExitCode, Failed> {
    let models = plan::models()?;
    if wish.json {
        let models: Vec<_> = models
            .iter()
            .map(|model| json!({"id": model.id, "label": model.label}))
            .collect();
        say(&json!({"type": "models", "plan": "chatgpt", "models": models}));
    } else {
        for model in models {
            println!("{:24} {}", model.id, model.label);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn status(wish: &Wish) -> Result<ExitCode, Failed> {
    let account = plan::status()?;
    let ready = account.as_ref().is_some_and(|account| account.plan);
    if wish.json {
        let nobody =
            json!({"type": "status", "plan": "chatgpt", "signedIn": false, "usesPlan": false});
        say(&account.map_or(nobody, |account| told("status", &account)));
        return Ok(code(ready));
    }
    let who = |account: &Account| account.email.clone().unwrap_or_else(|| account.id.clone());
    match &account {
        Some(account) if account.plan => println!("Signed in as {}.", who(account)),
        Some(account) if account.signed_in => println!(
            "Signed in as {}, but without the right to use the plan.",
            who(account)
        ),
        _ => println!("Not signed in. Start with: nuvo plan sign-in chatgpt"),
    }
    Ok(code(ready))
}

fn sign_out(wish: &Wish) -> Result<ExitCode, Failed> {
    let ended = plan::sign_out()?;
    if wish.json {
        say(&json!({"type": "signed_out", "plan": "chatgpt", "endedAtOpenAI": ended}));
    } else if ended {
        println!("Signed out.");
    } else {
        println!(
            "Signed out on this computer. OpenAI could not be told: take NUVO away in the settings of ChatGPT too."
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn told(kind: &str, account: &Account) -> Value {
    json!({
        "type": kind, "plan": "chatgpt", "account": account.id, "email": account.email,
        "signedIn": account.signed_in, "usesPlan": account.plan,
    })
}

fn code(good: bool) -> ExitCode {
    if good {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn has_screen() -> bool {
    let set = |name| env::var_os(name).is_some_and(|value| !value.is_empty());
    if !io::stdout().is_terminal() || set("SSH_CONNECTION") {
        return false;
    }
    cfg!(target_os = "macos") || set("DISPLAY") || set("WAYLAND_DISPLAY")
}

fn open(address: &str) -> bool {
    let program = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    let started = nuvo_chat::command(program)
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_locked();
    started.is_ok_and(|mut opener| {
        std::thread::spawn(move || opener.wait());
        true
    })
}
