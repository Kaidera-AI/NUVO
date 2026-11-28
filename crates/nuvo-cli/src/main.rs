// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{env, ffi::OsStr, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() == Some(OsStr::new("--version")) && args.next().is_none() {
        println!("nuvo {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    eprintln!("Usage: nuvo --version");
    ExitCode::from(2)
}
