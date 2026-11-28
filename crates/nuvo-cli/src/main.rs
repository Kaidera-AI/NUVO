// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{env, ffi::OsStr, io, path::Path, process::ExitCode};

use nuvo_cli::{doctor, rpc};
use nuvo_secrets::ExclusionFilter;

#[cfg(feature = "engine-fixture")]
mod engine_fixture;
mod run;

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    match command.as_deref().and_then(OsStr::to_str) {
        Some("--version") if args.next().is_none() => {
            println!("nuvo {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("run") => run::dispatch(args),
        Some("rpc") if args.next().is_none() => {
            let result = rpc::serve(
                &mut rpc::ClosedAdmission,
                &ExclusionFilter::default(),
                io::stdin().lock(),
                io::stdout().lock(),
            );
            if result.is_err() {
                eprintln!("RPC framing ended");
            }
            ExitCode::from(1)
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

fn usage() -> ExitCode {
    eprintln!(
        "Usage: nuvo --version | run [--config FILE] [--task FILE [--skill SLUG] | --row UUID --once] | rpc | doctor --config FILE"
    );
    ExitCode::from(2)
}
