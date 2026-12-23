// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::atomic::AtomicBool,
    time::Duration,
};

use nuvo_engine::{EngineError, NativeEngine, RunInput, RunOutcome, SkillSource, utc_now};
use nuvo_guard::{FileOperation, Guard, GuardRefusal, Request, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_provider::{ModelResponse, Provider, Refusal, WireFormat};
use nuvo_receipt::SealedReceipt;
use nuvo_secrets::ExclusionFilter;
use serde_json::json;
use uuid::Uuid;

use crate::control::ActiveTurn;

#[cfg(feature = "engine-fixture")]
mod fixture;
pub(crate) mod kos;
mod live;
mod profile;

enum Mode {
    Queue,
    Exact(String),
    Standalone(PathBuf),
}

struct Args {
    mode: Mode,
    config: Option<PathBuf>,
    skill: Option<String>,
    #[cfg(feature = "engine-fixture")]
    fixture: Option<PathBuf>,
    #[cfg(feature = "engine-fixture")]
    cut: bool,
}

#[derive(Clone, Copy)]
enum RunError {
    Usage,
    Config,
    Contract,
    Authority,
    Workspace(GuardRefusal),
    Execution,
    Held,
}

impl RunError {
    fn report(self) -> ExitCode {
        let (code, label) = match self {
            Self::Usage => (2, "invalid_arguments"),
            Self::Config => (3, "invalid_run_profile"),
            Self::Contract => (3, "cortex_contract_missing"),
            Self::Authority => (3, "authority_missing"),
            Self::Workspace(refusal) => (3, refusal.contract_code()),
            Self::Execution => (1, "run_failed"),
            Self::Held => (4, "work_held"),
        };
        eprintln!("{label}");
        ExitCode::from(code)
    }
}

pub(super) fn dispatch(args: impl Iterator<Item = OsString>) -> ExitCode {
    let mut args = args.peekable();
    if matches!(
        args.peek().and_then(|flag| flag.to_str()),
        Some("--order" | "--result" | "--minutes" | "--read" | "--env" | "--account")
    ) {
        return ExitCode::from(match parse_order(args) {
            Some(order) => match arm_order_signals() {
                Ok(()) => order.run(&ORDER_STOPPED),
                Err(()) => nuvo_chat::order_not_started("NUVO could not handle stop signals."),
            },
            None => nuvo_chat::order_not_started(
                "Usage: nuvo run --order FILE --result FILE --minutes N [--read PATH]... [--env NAME]... [--account -]",
            ),
        });
    }
    match parse(args).and_then(execute) {
        Ok(code) => ExitCode::from(code),
        Err(error) => error.report(),
    }
}

fn parse_order(mut args: impl Iterator<Item = OsString>) -> Option<nuvo_chat::Order> {
    let (mut order, mut result, mut limit) = (None, None, None);
    let mut read = Vec::new();
    let mut env = Vec::new();
    let mut account_stdin = false;
    while let Some(flag) = args.next() {
        let value = args.next()?;
        match flag.to_str()? {
            "--order" if order.is_none() => order = Some(PathBuf::from(value)),
            "--result" if result.is_none() => result = Some(PathBuf::from(value)),
            "--read" => read.push(PathBuf::from(value)),
            "--env" => env.push(value),
            "--account" if !account_stdin && value == "-" => account_stdin = true,
            "--minutes" if limit.is_none() => {
                let minutes = value.to_str()?.parse::<f64>().ok()?;
                limit = Some(Duration::try_from_secs_f64(minutes * 60.0).ok()?);
            }
            _ => return None,
        }
    }
    Some(nuvo_chat::Order {
        order: order?,
        result: result?,
        limit: limit?,
        read,
        env,
        account_stdin,
    })
}

static ORDER_STOPPED: AtomicBool = AtomicBool::new(false);

fn arm_order_signals() -> Result<(), ()> {
    #[cfg(target_os = "linux")]
    {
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
    }
    Ok(())
}

pub(super) fn integrated_rpc(path: &Path, channel: kos::Channel) -> ExitCode {
    match profile::run_integrated(path, channel) {
        Ok(code) => ExitCode::from(code),
        Err(error) => error.report(),
    }
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Args, RunError> {
    let (mut config, mut task, mut row, mut once) = (None, None, None, false);
    let mut skill = None;
    #[cfg(feature = "engine-fixture")]
    let (mut fixture, mut cut) = (None, false);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--config") if config.is_none() => {
                config = Some(PathBuf::from(args.next().ok_or(RunError::Usage)?))
            }
            Some("--task") if task.is_none() => {
                task = Some(PathBuf::from(args.next().ok_or(RunError::Usage)?))
            }
            Some("--skill") if skill.is_none() => {
                skill = Some(
                    args.next()
                        .and_then(|value| value.into_string().ok())
                        .ok_or(RunError::Usage)?,
                );
            }
            Some("--row") if row.is_none() => {
                let raw = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .ok_or(RunError::Usage)?;
                let id = Uuid::parse_str(&raw).map_err(|_| RunError::Usage)?;
                if id.hyphenated().to_string() != raw {
                    return Err(RunError::Usage);
                }
                row = Some(raw);
            }
            Some("--once") if !once => once = true,
            #[cfg(feature = "engine-fixture")]
            Some("--fixture-root") if fixture.is_none() => {
                fixture = Some(PathBuf::from(args.next().ok_or(RunError::Usage)?))
            }
            #[cfg(feature = "engine-fixture")]
            Some("--fixture-cut") if !cut => cut = true,
            _ => return Err(RunError::Usage),
        }
    }
    let mode = match (task, row, once) {
        (Some(task), None, false) => Mode::Standalone(task),
        (None, Some(row), true) => Mode::Exact(row),
        (None, None, false) => Mode::Queue,
        _ => return Err(RunError::Usage),
    };
    if skill.is_some() && !matches!(mode, Mode::Standalone(_)) {
        return Err(RunError::Usage);
    }
    #[cfg(feature = "engine-fixture")]
    if fixture.is_some() && (config.is_some() || skill.is_some())
        || cut && (fixture.is_none() || !matches!(mode, Mode::Exact(_)))
    {
        return Err(RunError::Usage);
    }
    Ok(Args {
        mode,
        skill,
        config: config.or_else(|| env::var_os("NUVO_RUN_CONFIG").map(PathBuf::from)),
        #[cfg(feature = "engine-fixture")]
        fixture,
        #[cfg(feature = "engine-fixture")]
        cut,
    })
}

fn execute(args: Args) -> Result<u8, RunError> {
    #[cfg(feature = "engine-fixture")]
    if let Some(root) = args.fixture {
        return fixture::execute(&root, args.mode, args.cut);
    }
    match args.mode {
        Mode::Standalone(task) => profile::run(
            args.config.as_deref().ok_or(RunError::Config)?,
            &task,
            args.skill.as_deref(),
        ),
        Mode::Queue => profile::run_direct(
            args.config.as_deref().ok_or(RunError::Contract)?,
            nuvo_loop::DirectRequest::Next,
        ),
        Mode::Exact(row) => profile::run_direct(
            args.config.as_deref().ok_or(RunError::Contract)?,
            nuvo_loop::DirectRequest::Exact(row),
        ),
    }
}

struct Selection<'a> {
    wire: WireFormat,
    provider: &'a str,
    model: &'a str,
    profile: Option<[u8; 32]>,
    skill: Option<(SkillSource<'a>, &'a str)>,
}

impl Selection<'_> {
    fn run<P: Provider<Response = ModelResponse, Error = Refusal>>(
        &self,
        engine: &mut NativeEngine<P>,
        writer: &mut Writer,
        input: RunInput<'_>,
        remaining: &dyn Fn() -> Option<std::time::Duration>,
        stop: &ActiveTurn,
    ) -> Result<RunOutcome, EngineError> {
        engine.run_controlled(writer, input, self.skill, remaining, stop)
    }
}

fn standalone<P: Provider<Response = ModelResponse, Error = Refusal>>(
    provider: P,
    guard: WorkspaceGuard,
    journal_root: std::fs::File,
    task: &Path,
    filter: ExclusionFilter,
    selection: Selection<'_>,
) -> Result<u8, RunError> {
    let text = task_text(&guard, task)?;
    let id = Uuid::now_v7().to_string();
    let mut writer = Writer::acquire_at(
        journal_root,
        json!({"mode":"standalone","run_id":id}),
        &utc_now().map_err(|_| RunError::Execution)?,
        filter,
    )
    .map_err(|_| RunError::Authority)?;
    let mut engine = NativeEngine::new(provider, guard);
    let input = RunInput {
        task_id: "task-1",
        task: &text,
        turn_id: "turn-1",
        wire: selection.wire,
        provider: selection.provider,
        requested_model: selection.model,
        profile_sha256: selection.profile,
    };
    let result = selection
        .run(
            &mut engine,
            &mut writer,
            input,
            &|| Some(std::time::Duration::MAX),
            &ActiveTurn::default(),
        )
        .map_err(|_| RunError::Execution)?;
    match result {
        RunOutcome::Completed(receipt) => {
            output(&receipt, false)?;
            Ok(0)
        }
        RunOutcome::Failed(receipt) => {
            output(&receipt, false)?;
            Ok(1)
        }
        RunOutcome::Stopped(receipt) => {
            output(&receipt, false)?;
            Ok(4)
        }
        RunOutcome::Parked => Err(RunError::Held),
    }
}

pub(super) fn control_root(config: &Path) -> Result<std::fs::File, nuvo_cli::rpc::Refusal> {
    profile::control_root(config)
        .map_err(|_| nuvo_cli::rpc::Refusal::new("authority_missing", "admission"))
}

fn task_text(guard: &WorkspaceGuard, task: &Path) -> Result<String, RunError> {
    let path = task.to_str().ok_or(RunError::Usage)?;
    let admitted = guard
        .authorize(Request {
            operation: FileOperation::Read,
            path: path.to_owned(),
        })
        .map_err(|_| RunError::Authority)?;
    String::from_utf8(admitted.snapshot().map_err(|_| RunError::Authority)?)
        .map_err(|_| RunError::Usage)
}

fn output(receipt: &SealedReceipt, newline: bool) -> Result<(), RunError> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&receipt.canonical_json)
        .map_err(|_| RunError::Execution)?;
    if newline {
        stdout.write_all(b"\n").map_err(|_| RunError::Execution)?;
    }
    stdout.flush().map_err(|_| RunError::Execution)
}
