// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::VecDeque,
    io::{self, Read, Write},
    os::unix::process::ExitStatusExt,
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
};

use crate::{
    client::POLL,
    options::Redactions,
    process::{SpawnLocked, pipe},
    sandbox::{EndNote, SecretPaths, Span, disk_now},
    shell::{
        Ending, MOST_BEFORE_HOST, MOST_BOXES, PRIVATE_FILE_REPLACED, PRIVATE_FILES_CHANGE,
        nonblocking, own_session, without_address_secrets,
    },
};

const OUTPUT_BYTES: usize = 8 * 1024;
pub(super) const MAX_TRIES: u8 = 3;
/// The exit code of an order whose check did not pass.
pub(super) const NOT_PASSED: u8 = 6;

/// The box of a check, which private files it hides, and where its end is noted.
type CheckBox = (Command, SecretPaths, Option<EndNote>);
pub(crate) type Made = Result<CheckBox, String>;

pub(super) struct Attempt {
    /// Whether the model can try to repair the check.
    pub ran: bool,
    /// When the check itself ran, if it did.
    pub span: Option<Span>,
    pub exit: Option<i32>,
    pub how: String,
    pub output: String,
}

impl Attempt {
    pub fn run(
        mut make: impl FnMut() -> Made,
        look: Option<&dyn Fn() -> Result<usize, String>>,
        deadline: Instant,
        cancel: &AtomicBool,
        secrets: &Redactions,
    ) -> Self {
        // Keep enough preceding bytes to redact a key or an address that crosses the output cutoff.
        let values: Vec<_> = secrets.secret_values().collect();
        let longest = values.iter().map(|key| key.len()).max().unwrap_or(0);
        let capacity = OUTPUT_BYTES + MOST_BEFORE_HOST + longest;
        let mut span = None;
        let mut boxes = 0;
        let result = loop {
            boxes += 1;
            let result = make().and_then(|made| {
                capture(made, look, deadline, cancel, capacity, &mut span)
                    .map_err(|error| error.to_string())
            });
            match result {
                Ok(Captured::Changed) if boxes == MOST_BOXES => {
                    break Err(PRIVATE_FILES_CHANGE.into());
                }
                Ok(Captured::Changed) => {}
                result => break result,
            }
        };
        let ran = result.is_ok();
        let (exit, how, mut output) = match result {
            Ok(Captured::Finished(status, bytes)) => {
                let exit = status.and_then(|status| status.code());
                let how = match (exit, status.and_then(|status| status.signal())) {
                    (Some(code), _) => format!("ended with exit {code}"),
                    (None, Some(signal)) => format!("ended with signal {signal}"),
                    (None, None) => "was interrupted".into(),
                };
                let output = String::from_utf8_lossy(&bytes);
                let output = without_address_secrets(&output, &values, true).0;
                (exit, how, output.into_owned())
            }
            Ok(Captured::Stale | Captured::Changed) => (
                None,
                "was interrupted because a private file changed".into(),
                PRIVATE_FILE_REPLACED.into(),
            ),
            Err(error) => (
                None,
                format!("could not run: {}", error.trim_end_matches('.')),
                String::new(),
            ),
        };
        let cutoff = output.ceil_char_boundary(output.len().saturating_sub(OUTPUT_BYTES));
        let mut start = cutoff;
        // Omit any key crossing the cutoff before redacting the keys wholly within the tail.
        for key in secrets.secret_values().filter(|_| cutoff > 0) {
            let overlap = key.len() - 1;
            let before = output.ceil_char_boundary(cutoff.saturating_sub(overlap));
            let after = output.floor_char_boundary((cutoff + overlap).min(output.len()));
            if let Some(offset) = output[before..after].rfind(key) {
                start = start.max(before + offset + key.len());
            }
        }
        output.drain(..start);
        let output = secrets.redact(output);
        let start = output.ceil_char_boundary(output.len().saturating_sub(OUTPUT_BYTES));
        Self {
            ran,
            span,
            exit,
            how: secrets.redact(how),
            output: output[start..].to_owned(),
        }
    }
}

enum Captured {
    Finished(Option<ExitStatus>, Vec<u8>),
    Stale,
    /// Before the check began. Nothing of it ran.
    Changed,
}

/// Bash is ready in its box, says so with the word it got, and waits for a line. Then it becomes
/// the bash of the check, as if there had been no other. Without a line the check never starts.
const GATE: &str = r#"builtin printf '%s\n' "$1"; IFS= builtin read -r _ || builtin exit; exec "$BASH" -c "$2" </dev/null"#;

/// The words for the bash of a check that waits until NUVO has looked once more.
pub(crate) fn gate(command: &str) -> [&str; 5] {
    ["-c", GATE, "bash", READY, command]
}

const READY: &str = "__nuvo_check_is_ready__";

fn capture(
    (mut command, private_files, end): CheckBox,
    look: Option<&dyn Fn() -> Result<usize, String>>,
    deadline: Instant,
    cancel: &AtomicBool,
    capacity: usize,
    span: &mut Option<Span>,
) -> io::Result<Captured> {
    let stopped = || cancel.load(Ordering::Relaxed) || Instant::now() >= deadline;
    if stopped() {
        return Ok(Captured::Finished(None, Vec::new()));
    }
    if private_files.stale() {
        return Ok(Captured::Stale);
    }
    let (mut reader, writer) = pipe()?;
    nonblocking(&reader)?;
    own_session(&mut command);
    let mut child = Ending(
        command
            .stdin(if look.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(writer.try_clone()?)
            .stdout(writer)
            .spawn_locked()?,
    );
    drop(command);
    let mut waits = look.zip(child.0.stdin.take());
    let ran = |began| Span {
        began,
        over: SystemTime::UNIX_EPOCH,
    };
    if waits.is_none() {
        *span = Some(ran(disk_now()));
    }

    let mut tail = VecDeque::new();
    let mut buf = [0; OUTPUT_BYTES];
    let mut ended = false;
    let mut status = None;
    let mut check_private = Instant::now() + POLL;
    let status = loop {
        let now = Instant::now();
        if now >= check_private && !private_files.is_empty() {
            check_private = now + POLL;
            if private_files.stale() {
                return Ok(Captured::Stale);
            }
        }
        if stopped() {
            break None;
        }
        if status.is_none() {
            status = child.0.try_wait()?;
        }
        if !ended {
            match reader.read(&mut buf) {
                Ok(0) => ended = true,
                Ok(size) => {
                    tail.extend(&buf[..size]);
                    if let Some((look, _)) = &waits
                        && let Some(at) = ready(tail.make_contiguous())
                    {
                        tail.drain(at);
                        if look().map_err(io::Error::other)? != private_files.hidden()
                            || private_files.stale()
                        {
                            return Ok(Captured::Changed);
                        }
                        if let Some((_, mut input)) = waits.take() {
                            *span = Some(ran(disk_now()));
                            input.write_all(b"\n")?;
                        }
                    }
                    tail.drain(..tail.len().saturating_sub(capacity));
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        if status.is_some() {
            break status;
        }
        let wait = POLL.min(deadline.saturating_duration_since(Instant::now()));
        if ended {
            std::thread::sleep(wait);
        } else {
            let mut fds = [PollFd::new(&reader, PollFlags::IN)];
            let wait = Timespec {
                tv_sec: 0,
                tv_nsec: wait.subsec_nanos().into(),
            };
            match poll(&mut fds, Some(&wait)) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    };
    if private_files.stale() {
        return Ok(Captured::Stale);
    }
    #[cfg(all(test, target_os = "linux"))]
    AFTER.with_borrow_mut(|make| make.take().map(|make| make()));
    if let Some(span) = span
        && status.is_some()
    {
        let now = SystemTime::now();
        let over = match &end {
            Some(end) => end.time(),
            // On a Mac NUVO only sees that it is over.
            None => cfg!(target_os = "macos").then_some(now),
        };
        // Without a note that can be right nothing new is the check's.
        let over = over.filter(|over| *over >= span.began && *over <= now);
        span.over = over.unwrap_or(SystemTime::UNIX_EPOCH);
    }
    Ok(Captured::Finished(status, tail.into()))
}

/// The line with the word that says that bash is ready, and its end.
fn ready(said: &[u8]) -> Option<std::ops::Range<usize>> {
    let word = READY.as_bytes();
    let at = said.windows(word.len()).position(|part| part == word)?;
    let end = at + word.len() + 1;
    (said.len() >= end).then_some(at..end)
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// What a test does between the end of the check and the look at its files.
    static AFTER: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn captures_the_end_of_both_streams_and_the_exit_status() {
        let mut command = Command::new("/bin/bash");
        command.args([
            "--noprofile",
            "--norc",
            "-c",
            "printf '%09000d' 0; printf 'end' >&2; exit 101",
        ]);
        let Captured::Finished(status, tail) = capture(
            (command, SecretPaths::default(), None),
            None,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
            OUTPUT_BYTES,
            &mut None,
        )
        .unwrap() else {
            panic!("check output was discarded");
        };
        assert_eq!(status.and_then(|status| status.code()), Some(101));
        assert_eq!(tail.len(), OUTPUT_BYTES);
        assert!(tail[..OUTPUT_BYTES - 3].iter().all(|&byte| byte == b'0'));
        assert!(tail.ends_with(b"end"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_check_has_a_session_of_its_own() {
        let mut command = Command::new("/bin/bash");
        command.args(["-c", "read -a own < /proc/$$/stat; [ ${own[5]} = $$ ]"]);
        let soon = Instant::now() + Duration::from_secs(5);
        let Captured::Finished(status, _) = capture(
            (command, SecretPaths::default(), None),
            None,
            soon,
            &AtomicBool::new(false),
            1,
            &mut None,
        )
        .unwrap() else {
            panic!("check output was discarded");
        };
        assert_eq!(status.and_then(|status| status.code()), Some(0));
    }

    /// NUVO calls a start off by closing the input. That is no line, so the check must not run.
    #[test]
    fn a_check_that_was_called_off_never_runs() {
        let folder = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/bash");
        command.current_dir(&folder).args(gate("touch ran"));
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn_locked()
            .unwrap();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(!folder.path().join("ran").exists());
    }

    /// The person makes a private file when the bash of the check is ready, and one when the check
    /// and all it started have ended. The check makes one too, at its very end, and says in some
    /// ways that it ended later.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_check_owns_only_what_it_made_itself() {
        use crate::shell::CLOCK_STEP;
        use std::{cell::Cell, fs, sync::Arc};

        // A little later than now, so that it is over when NUVO looks.
        let later = format!(
            "t=$((${{EPOCHREALTIME/[^0-9]/}} + 30000)); printf '{READY}%s.%s\\n' ${{t:0:10}} ${{t:10}}"
        );
        let mut wrong = Vec::new();
        for (words, exit, coming, boxes) in [
            ("exit 7".to_owned(), 7, 1, 2),
            // A program that is left behind says it after the end, as long as its box is there.
            (
                format!("(while :; do {later}; done) & sleep 0.1; exit 7"),
                7,
                1,
                2,
            ),
            (format!("{later}; kill -9 $$"), 128 + 9, 1, 2),
            (
                format!("({later}; kill -9 $PPID $$) & wait; exit 7"),
                128 + 9,
                1,
                2,
            ),
            ("exit 7".to_owned(), 7, 9, MOST_BOXES),
        ] {
            let project = tempfile::tempdir().unwrap();
            let folder = project.path().canonicalize().unwrap();
            fs::write(folder.join(".env"), []).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let scanned =
                crate::sandbox::OrderSecrets::scan(&folder, &[], deadline, &|| false).unwrap();
            let secrets = Arc::new(scanned);
            let sandbox = crate::sandbox::Sandbox::new(&folder, &[], Vec::new(), &|| false)
                .unwrap()
                .hiding(Some(secrets.clone()), true)
                .unwrap();
            let accounts = crate::options::Accounts::for_host();
            let redactions = accounts.read().redactions();
            let (made, left) = (Cell::new(0), Cell::new(coming));
            let after = folder.join(".env.after");
            AFTER.with_borrow_mut(|make| {
                *make = Some(Box::new(move || {
                    std::thread::sleep(2 * CLOCK_STEP);
                    fs::write(after, "ordinary test data").unwrap();
                    std::thread::sleep(2 * CLOCK_STEP);
                }));
            });
            let look = || {
                if left.get() > 0 {
                    left.set(left.get() - 1);
                    let name = format!(".env.before-{}", left.get());
                    fs::write(folder.join(name), "ordinary test data").unwrap();
                    std::thread::sleep(2 * CLOCK_STEP);
                }
                sandbox.observe_secrets(|| false)
            };
            let attempt = Attempt::run(
                || {
                    made.set(made.get() + 1);
                    let (mut command, private_files, end) = sandbox
                        .command_with_end(&sandbox.launcher()?)
                        .map_err(|error| error.to_string())?;
                    let words = format!("touch ran; echo own > .env.own; {words}");
                    command.args(gate(&words));
                    Ok((command, private_files, end))
                },
                Some(&look),
                deadline,
                &AtomicBool::new(false),
                &redactions,
            );
            assert_eq!(made.get(), boxes, "{words}");
            if boxes == MOST_BOXES {
                assert!(!attempt.ran && attempt.span.is_none());
                assert!(attempt.how.contains("kept changing"), "{}", attempt.how);
                assert!(!folder.join("ran").exists());
                continue;
            }
            assert_eq!(attempt.exit, Some(exit), "{words}: {}", attempt.output);
            assert!(folder.join("ran").exists() && folder.join(".env.after").exists());
            secrets.observe_until(true, attempt.span, |_| ()).unwrap();
            secrets.observe(false, |_| ()).unwrap();
            let hidden = secrets.hidden();
            if hidden != [".env", ".env.after", ".env.before-0"] {
                wrong.push(format!("{words}: {hidden:?}"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Nothing in the box has the note of the end open, also not its first process.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_check_cannot_reach_the_note_of_its_end() {
        let project = tempfile::tempdir().unwrap();
        let folder = project.path().canonicalize().unwrap();
        let sandbox = crate::sandbox::Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        let accounts = crate::options::Accounts::for_host();
        let redactions = accounts.read().redactions();
        let look = || Ok(0_usize);
        let attempt = Attempt::run(
            || {
                let (mut command, private_files, end) = sandbox
                    .command_with_end(&sandbox.launcher()?)
                    .map_err(|error| error.to_string())?;
                command.args(gate(
                    "exec 7</dev/null; for f in /proc/[0-9]*/fd/*; do echo \"$f $(readlink $f)\"; done",
                ));
                Ok((command, private_files, end))
            },
            Some(&look),
            Instant::now() + Duration::from_secs(10),
            &AtomicBool::new(false),
            &redactions,
        );
        assert_eq!(attempt.exit, Some(0));
        // It sees its own files and those of the first process, and the note is none of them.
        assert!(
            attempt.output.contains("/fd/7 /dev/null"),
            "{}",
            attempt.output
        );
        assert!(attempt.output.contains("/proc/1/fd/"), "{}", attempt.output);
        assert!(!attempt.output.contains("nuvo-end"), "{}", attempt.output);
        assert!(attempt.span.unwrap().over > SystemTime::UNIX_EPOCH);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_check_with_a_replaced_private_file_has_no_output_or_exit_code() {
        let project = tempfile::tempdir().unwrap();
        let folder = project.path().canonicalize().unwrap();
        std::fs::write(folder.join(".env"), []).unwrap();
        std::fs::write(folder.join("new"), []).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let private_files = crate::sandbox::OrderSecrets::scan(&folder, &[], deadline, &|| false)
            .unwrap()
            .snapshot()
            .unwrap();
        let mut command = Command::new("/bin/bash");
        command.current_dir(&folder).args([
            "-c",
            "echo ordinary output; mv new .env; sleep 1; touch ended",
        ]);
        let accounts = crate::options::Accounts::for_host();
        let secrets = accounts.read().redactions();
        let mut made = Some((command, private_files, None));
        let attempt = Attempt::run(
            || made.take().ok_or_else(String::new),
            None,
            deadline,
            &AtomicBool::new(false),
            &secrets,
        );
        assert!(attempt.ran);
        assert_eq!(attempt.exit, None);
        assert_eq!(attempt.output, PRIVATE_FILE_REPLACED);
        assert!(!folder.join("ended").exists());
    }

    #[test]
    fn output_hides_the_password_of_an_address() {
        let accounts = crate::options::Accounts::for_host();
        let secrets = accounts.read().redactions();
        for after in [0, OUTPUT_BYTES - 12, OUTPUT_BYTES - 5, OUTPUT_BYTES] {
            let mut command = Command::new("printf");
            let rest = "a".repeat(after);
            command.args(["%s", &format!("https://name:pearwhistle@host {rest}")]);
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut made = Some((command, SecretPaths::default(), None));
            let attempt = Attempt::run(
                || made.take().ok_or_else(String::new),
                None,
                deadline,
                &AtomicBool::new(false),
                &secrets,
            );
            assert!(!attempt.output.contains("whistle"), "{after}");
            assert!(attempt.output.ends_with(&rest));
            assert_eq!(
                after == 0,
                attempt.output.contains("name:[password removed]@host")
            );
        }
    }

    #[test]
    fn output_excludes_bytes_before_the_cutoff_and_a_key_crossing_it() {
        use crate::{config::Provider, options::Accounts};

        let fixture = format!("fixture-{}-end", "x".repeat(100));
        let provider = Provider::new(
            Some("http://localhost/v1".into()),
            Some(fixture.clone()),
            Some("chat_completions".into()),
            Some("fixture".into()),
            None,
        );
        let accounts = Accounts::from_start(provider, "");
        let secrets = accounts.read().redactions();
        let filler = "a".repeat(OUTPUT_BYTES - fixture.len() - fixture.len() / 2);
        let mut command = Command::new("printf");
        command.args(["%s", &format!("before cutoff{fixture}{filler}{fixture}")]);
        let mut made = Some((command, SecretPaths::default(), None));
        let attempt = Attempt::run(
            || made.take().ok_or_else(String::new),
            None,
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
            &secrets,
        );
        assert!(attempt.output == format!("{filler}[key removed]"));
    }
}
