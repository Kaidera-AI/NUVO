// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::{START_LOCK_LIMIT, SpawnLocked, with_lock};
use std::{
    process::{Command, Stdio},
    sync::{Mutex, TryLockError, mpsc},
    thread,
    time::{Duration, Instant},
};

#[test]
fn the_lock_is_free_while_the_child_is_still_running() {
    let lock = Mutex::new(());
    let mut child = with_lock(&lock, || {
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
        Command::new("sh")
            .args(["-c", "cat >/dev/null"])
            .stdin(Stdio::piped())
            .spawn_locked()
            .unwrap()
    });
    assert!(lock.try_lock().is_ok());
    assert!(child.try_wait().unwrap().is_none());
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_start_goes_ahead_after_the_lock_limit() {
    let lock = Mutex::new(());
    let held = lock.lock().unwrap();
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let began = Instant::now();
            let child = with_lock(&lock, || Command::new("true").spawn_locked());
            send.send(began.elapsed()).unwrap();
            assert!(child.unwrap().wait().unwrap().success());
        });
        let elapsed = receive.recv_timeout(START_LOCK_LIMIT + Duration::from_secs(3));
        drop(held);
        assert!(elapsed.unwrap() >= START_LOCK_LIMIT);
    });
}

#[test]
fn a_poisoned_lock_still_serializes_starts() {
    let lock = Mutex::new(());
    thread::scope(|scope| {
        assert!(
            scope
                .spawn(|| {
                    let _held = lock.lock().unwrap();
                    panic!("poison the lock");
                })
                .join()
                .is_err()
        );
    });
    with_lock(&lock, || {
        assert!(matches!(lock.try_lock(), Err(TryLockError::WouldBlock)));
    });
}

#[test]
fn start_and_wait_capture_both_streams_like_output() {
    fn command() -> Command {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "cat; head -c 2097152 /dev/zero; head -c 2097152 /dev/zero >&2; exit 7",
        ]);
        command
    }

    let expected = command().output().unwrap();
    let actual = command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_locked()
        .unwrap()
        .wait_with_output()
        .unwrap();
    assert_eq!(actual, expected);
}
