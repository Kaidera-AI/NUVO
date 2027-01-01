// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{self, PipeReader, PipeWriter},
    os::unix::process::CommandExt,
    process::{Child, Command},
};

#[cfg(any(target_os = "macos", test))]
use std::{
    sync::{Mutex, TryLockError},
    thread,
    time::{Duration, Instant},
};

#[cfg(any(target_os = "macos", test))]
const START_LOCK_LIMIT: Duration = Duration::from_secs(2);
#[cfg(any(target_os = "macos", test))]
const START_LOCK_POLL: Duration = Duration::from_millis(10);

#[cfg(any(target_os = "macos", test))]
fn with_lock<T>(lock: &Mutex<()>, start: impl FnOnce() -> T) -> T {
    let began = Instant::now();
    let _held = loop {
        match lock.try_lock() {
            Ok(held) => break Some(held),
            Err(TryLockError::Poisoned(error)) => break Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => {
                let left = START_LOCK_LIMIT.saturating_sub(began.elapsed());
                if left.is_zero() {
                    // A start stuck in the system must not block other starts indefinitely.
                    break None;
                }
                thread::sleep(left.min(START_LOCK_POLL));
            }
        }
    };
    start()
}

fn during_start<T>(start: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "macos")]
    {
        // A Mac sets close-on-exec after opening a pipe. Keep other starts out of that gap.
        static START_LOCK: Mutex<()> = Mutex::new(());
        with_lock(&START_LOCK, start)
    }
    #[cfg(not(target_os = "macos"))]
    start()
}

pub trait SpawnLocked {
    /// Start the configured command. The lock is free again before the caller waits.
    fn spawn_locked(&mut self) -> io::Result<Child>;

    /// Replace this process and return the error if it could not be replaced.
    fn exec_locked(&mut self) -> io::Error;
}

impl SpawnLocked for Command {
    #[allow(
        clippy::disallowed_methods,
        reason = "start while the pipe lock is held"
    )]
    fn spawn_locked(&mut self) -> io::Result<Child> {
        during_start(|| self.spawn())
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "replace the process while the pipe lock is held"
    )]
    fn exec_locked(&mut self) -> io::Error {
        during_start(|| self.exec())
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "open both pipe ends while the pipe lock is held"
)]
pub fn pipe() -> io::Result<(PipeReader, PipeWriter)> {
    during_start(io::pipe)
}

#[cfg(test)]
mod tests;
