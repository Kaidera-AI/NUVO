// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env, fs,
    io::Write,
    os::fd::{AsRawFd, BorrowedFd},
    process::{Command, Stdio},
};

use rustix::{
    io::{FdFlags, fcntl_setfd, pread},
    process::{Resource, Rlimit, getrlimit, setrlimit},
};

const TEST: &str = "sandbox::descriptors::only_intended_files_reach_a_program";
const MODE: &str = "NUVO_TEST_DESCRIPTORS";
const PASSED: &str = "NUVO_TEST_PASSED_DESCRIPTOR";
const OPEN: &str = "NUVO_TEST_OPEN_DESCRIPTOR";
const WORD: &[u8] = b"fixture-tangerine";
/// Three that the shell of a box uses, and one above the limit that counts later.
const OTHERS: [i32; 4] = [83, 84, 85, 5_000];
const LOW_LIMIT: u64 = 256;
const F_GETFD: i32 = 1;

unsafe extern "C" {
    fn dup2(old: i32, new: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

#[test]
fn only_intended_files_reach_a_program() {
    let program = env::current_exe().unwrap();
    match env::var(MODE).as_deref() {
        Ok("look") => look(),
        Ok("open") => {
            let commands = [
                crate::config::child(&program),
                crate::config::child(&program),
            ];
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(WORD).unwrap();
            let ordinary = file.as_raw_fd();
            assert!(ordinary > 2 && !OTHERS.contains(&ordinary));
            fcntl_setfd(&file, FdFlags::empty()).unwrap();
            let allowed = getrlimit(Resource::Nofile);
            let limit = |current| {
                let limit = Rlimit {
                    current: Some(current),
                    ..allowed
                };
                setrlimit(Resource::Nofile, limit).unwrap();
            };
            limit(6_000);
            for number in OTHERS {
                // This test has its own process and no other test uses these numbers here.
                assert_eq!(unsafe { dup2(ordinary, number) }, number);
            }
            // A file that is open stays open when the limit goes below its number.
            limit(LOW_LIMIT);
            let [first, second] = commands;
            let mut commands = [first, crate::config::child(&program), second];
            for (pass, command) in [false, false, true].into_iter().zip(&mut commands) {
                command
                    .args(["--exact", TEST])
                    .env(MODE, "look")
                    .env(OPEN, ordinary.to_string())
                    .env_remove(PASSED)
                    .stdin(Stdio::null());
                if pass {
                    let intended = file.try_clone().unwrap();
                    #[cfg(target_os = "linux")]
                    {
                        command.env(PASSED, intended.as_raw_fd().to_string());
                        super::system::pass(command, intended);
                    }
                    #[cfg(target_os = "macos")]
                    command.env(PASSED, "0").stdin(intended);
                }
                assert!(command.status().unwrap().success());
            }
            #[cfg(target_os = "linux")]
            {
                crate::command::mark_listed().unwrap();
                let mut command = Command::new(&program);
                command.args(["--exact", TEST]).env(MODE, "look");
                command.env(OPEN, ordinary.to_string()).stdin(Stdio::null());
                assert!(command.status().unwrap().success());
            }
        }
        _ => {
            assert!(
                Command::new(program)
                    .args(["--exact", TEST])
                    .env(MODE, "open")
                    .status()
                    .unwrap()
                    .success()
            );
        }
    }
}

fn look() {
    let ordinary: i32 = env::var(OPEN).unwrap().parse().unwrap();
    let passed = env::var(PASSED).ok().map(|fd| fd.parse::<i32>().unwrap());
    let mut listed: Vec<i32> = fs::read_dir("/dev/fd")
        .unwrap()
        .map(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .parse()
                .unwrap()
        })
        .collect();
    // A Mac may leave a number above the limit out of the list.
    for number in OTHERS {
        if !listed.contains(&number) {
            listed.push(number);
        }
    }
    let mut open = Vec::new();
    for number in listed {
        // F_GETFD checks a number without taking ownership. The listing has already closed.
        if unsafe { fcntl(number, F_GETFD) } >= 0 {
            open.push(number);
            if number == ordinary || OTHERS.contains(&number) || passed == Some(number) {
                // This number is open and this test does not close it.
                let file = unsafe { BorrowedFd::borrow_raw(number) };
                let mut bytes = [0; WORD.len()];
                let read = pread(file, &mut bytes[..], 0);
                assert_eq!(
                    read == Ok(WORD.len()) && bytes == WORD,
                    passed == Some(number)
                );
            }
        }
    }
    open.sort_unstable();
    let mut expected = vec![0, 1, 2];
    expected.extend(passed.filter(|&number| number > 2));
    assert_eq!(open, expected);
}
