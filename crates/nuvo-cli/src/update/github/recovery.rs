// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    process::{Child, ExitCode},
};

#[cfg(not(test))]
use std::{os::unix::process::CommandExt, process::Stdio};

#[cfg(not(test))]
use nuvo_chat::process::SpawnLocked;

use super::{Error, Installation, identity};

pub(crate) const RECOVER_COMMAND: &str = "__update-recover";
const READY: u8 = 1;
const COMMIT: u8 = 2;

pub(super) struct Watcher(Option<Child>);

impl Watcher {
    #[cfg(not(test))]
    pub(super) fn start(files: &Installation<'_>) -> Result<Self, Error> {
        // Keep the lock and the old copy alive if the updating process is killed.
        let mut child = nuvo_chat::command(files.program)
            .arg(RECOVER_COMMAND)
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(files.write(files.directory.try_clone())?)
            .process_group(0)
            .spawn_locked()
            .map_err(|_| Error::Failed)?;
        let ready = child
            .stdout
            .take()
            .is_some_and(|pipe| received(pipe, READY));
        if ready {
            Ok(Self(Some(child)))
        } else {
            let _ = child.kill();
            let _ = child.wait();
            Err(Error::Failed)
        }
    }

    #[cfg(test)]
    pub(super) fn start(_: &Installation<'_>) -> Result<Self, Error> {
        // Unit tests install shell scripts. The CLI test exercises recovery with NUVO itself.
        Ok(Self(None))
    }

    pub(super) fn finish(self, commit: bool) -> bool {
        let Some(mut child) = self.0 else {
            return true;
        };
        let sent = child
            .stdin
            .take()
            .is_some_and(|mut signal| !commit || signal.write_all(&[COMMIT]).is_ok());
        child.wait().is_ok_and(|status| status.success()) && sent
    }
}

pub(crate) fn recover() -> ExitCode {
    ExitCode::from(u8::from(watch().is_err()))
}

fn watch() -> Result<(), Error> {
    let program = env::current_exe()
        .and_then(|file| file.canonicalize())
        .map_err(|_| Error::Locate)?;
    let folder = program.parent().ok_or(Error::Locate)?;
    let directory = File::from(
        io::stderr()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|_| Error::Failed)?,
    );
    let meta = directory.metadata().map_err(|_| Error::Failed)?;
    let dir = identity(folder).map_err(|_| Error::Locate)?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != dir {
        return Err(Error::Failed);
    }
    let files = Installation::with_lock(&program, directory, false)?;
    let original = files.write(identity(&program))?;
    {
        let mut ready = io::stdout().lock();
        files.write(ready.write_all(&[READY]))?;
        files.write(ready.flush())?;
    }
    if !received(io::stdin().lock(), COMMIT) {
        files.write(files.restore(original))?;
    }
    Ok(())
}

fn received(mut channel: impl Read, signal: u8) -> bool {
    let mut byte = [0];
    channel.read_exact(&mut byte).is_ok() && byte == [signal]
}
