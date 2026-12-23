// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::ExitCode,
};

use nuvo_cli::{doctor, rpc};
use nuvo_secrets::ExclusionFilter;

mod control;
#[cfg(feature = "engine-fixture")]
mod engine_fixture;
mod run;
mod update;

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match command.as_deref().and_then(OsStr::to_str) {
        Some("--version") if args.next().is_none() => {
            let version = env!("CARGO_PKG_VERSION");
            match option_env!("NUVO_COMMIT").and_then(commit_tag) {
                Some(commit) => println!("nuvo {version} ({commit})"),
                None => println!("nuvo {version}"),
            }
            ExitCode::SUCCESS
        }
        Some("acp") if args.next().is_none() => chat(),
        Some("run") => run::dispatch(args),
        Some("rpc") => serve_rpc(args),
        Some("stop") => stop(args),
        Some("update") => {
            update::hand_over(args.collect(), env::var_os("PATH")).unwrap_or_else(usage)
        }
        Some("doctor") => {
            let rest = (args.next(), args.next(), args.next());
            if let (Some(option), Some(profile), None) = rest
                && option == OsStr::new("--config")
            {
                let report = doctor::inspect(Path::new(&profile));
                println!("{report}");
                return ExitCode::from(u8::from(!report.ok()));
            }
            usage()
        }
        #[cfg(feature = "engine-fixture")]
        Some("__engine-fixture") => engine_fixture::dispatch(args),
        _ => usage(),
    }
}

/// A Mac shows the environment a program was started with to every program of
/// the same user (`ps -E`). NUVO has read the key by now: write over it there.
#[cfg(any(test, target_os = "macos"))]
fn blank(name: &std::ffi::CStr) {
    // Nothing else runs yet, and nobody holds a pointer into the environment.
    unsafe {
        let value = libc::getenv(name.as_ptr());
        if !value.is_null() {
            value.write_bytes(b'x', libc::strlen(value));
        }
    }
}

#[cfg(test)]
#[test]
fn a_blanked_value_is_gone_from_the_environment() {
    unsafe { env::set_var("NUVO_TEST_BLANK", "invented") };
    blank(c"NUVO_TEST_BLANK");
    assert_eq!(env::var("NUVO_TEST_BLANK").unwrap(), "xxxxxxxx");
    blank(c"NUVO_TEST_BLANK_NOT_SET");
}

/// A chat for a host that speaks the Agent Client Protocol, such as KOS.
fn chat() -> ExitCode {
    match nuvo_chat::Config::from_env() {
        Ok(config) => {
            #[cfg(target_os = "macos")]
            blank(c"NUVO_PROVIDER_KEY");
            nuvo_chat::serve(config, io::stdin().lock(), Box::new(io::stdout()));
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::from(1)
        }
    }
}

fn serve_rpc(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let config = match (args.next(), args.next(), args.next()) {
        (None, None, None) => env::var_os("NUVO_RUN_CONFIG").map(PathBuf::from),
        (Some(flag), Some(path), None) if flag == "--config" => Some(path.into()),
        _ => return usage(),
    };
    let config = match run::kos::Channel::inherited() {
        Ok(Some(channel)) => {
            if let Some(config) = config {
                return run::integrated_rpc(&config, channel);
            }
            None
        }
        Ok(None) => config,
        Err(_) => None,
    };
    let filter = ExclusionFilter::default();
    let stdin = io::stdin().lock();
    let stdout = io::stdout().lock();
    let (result, default_status) = match config {
        Some(config) => (
            rpc::serve_with_interrupt(&filter, stdin, stdout, |params| {
                let root = run::control_root(&config)?;
                control::interrupt(&root, params)
            }),
            0,
        ),
        None => (
            rpc::serve(&mut rpc::ClosedAdmission, &filter, stdin, stdout),
            1,
        ),
    };
    if result.is_err() {
        eprintln!("RPC framing ended");
        ExitCode::from(1)
    } else {
        ExitCode::from(default_status)
    }
}

fn stop(mut args: impl Iterator<Item = OsString>) -> ExitCode {
    let (mut id, mut reason, mut config) = (None, None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--run") if id.is_none() => {
                let Some(value) = args.next().and_then(|id| id.into_string().ok()) else {
                    return usage();
                };
                id = Some(value);
            }
            Some("--reason") if reason.is_none() => {
                let Some(value) = args.next().and_then(|reason| reason.into_string().ok()) else {
                    return usage();
                };
                reason = Some(value);
            }
            Some("--config") if config.is_none() => {
                let Some(path) = args.next() else {
                    return usage();
                };
                config = Some(PathBuf::from(path));
            }
            _ => return usage(),
        }
    }
    let (Some(id), Some(config)) = (
        id,
        config.or_else(|| env::var_os("NUVO_RUN_CONFIG").map(PathBuf::from)),
    ) else {
        return usage();
    };
    let result = run::control_root(&config)
        .and_then(|root| control::stop(&root, &id, reason.as_deref().unwrap_or("operator")));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.code);
            ExitCode::from(3)
        }
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "Usage: nuvo --version | update [--check] [--back] [--json] | acp | run --order FILE --result FILE --minutes N [--read PATH]... [--env NAME]... [--account -] | run [--config FILE] [--task FILE [--skill SLUG] | --row UUID --once] | stop --run ID [--config FILE] [--reason operator|security_revoke] | rpc [--config FILE] | doctor --config FILE"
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
    use super::commit_tag;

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
