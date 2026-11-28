// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{env, ffi::OsStr, process::ExitCode};

#[cfg(feature = "engine-fixture")]
mod engine_fixture;
mod run;

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    if command.as_deref() == Some(OsStr::new("--version")) && args.next().is_none() {
        println!("nuvo {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    if command.as_deref() == Some(OsStr::new("run")) {
        return run::dispatch(args);
    }

    #[cfg(feature = "engine-fixture")]
    if command.as_deref() == Some(OsStr::new("__engine-fixture")) {
        return engine_fixture::dispatch(args);
    }

    eprintln!("Usage: nuvo --version | run [--config FILE] [--task FILE | --row UUID --once]");
    ExitCode::from(2)
}
