// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    ffi::OsString,
    io::{self, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

use nuvo_engine::{NativeEngine, RunInput, RunOutcome, SkillRoot, utc_now};
use nuvo_guard::{FileOperation, Guard, GuardRefusal, Request, WorkspaceGuard};
use nuvo_journal::Writer;
use nuvo_provider::{ModelResponse, Provider, Refusal, WireFormat};
use nuvo_receipt::SealedReceipt;
use nuvo_secrets::ExclusionFilter;
use serde_json::json;
use uuid::Uuid;

#[cfg(feature = "engine-fixture")]
mod fixture;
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
    match parse(args).and_then(execute) {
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
    skill: Option<(Option<SkillRoot<'a>>, &'a str)>,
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
    let result = match selection.skill {
        Some((root, slug)) => engine.run_with_skill(&mut writer, input, root, slug),
        None => engine.run(&mut writer, input),
    }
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
        RunOutcome::Parked => Err(RunError::Held),
    }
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
