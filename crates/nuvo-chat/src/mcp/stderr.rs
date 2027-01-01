// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io,
    process::ChildStderr,
    sync::{Arc, Mutex},
};

use rustix::{
    event::{PollFd, PollFlags, poll},
    io::{Errno, ioctl_fionread, read},
};

use super::{Program, without_secrets};
use crate::{client::lock, config::redact, shell::nonblocking};

const TAIL_BYTES: usize = 2048;
const MESSAGE_CHARS: usize = 300;
const PUBLIC_SETTING_CHARS: usize = 5;

pub(super) struct Capture {
    pipe: ChildStderr,
    tail: Mutex<Vec<u8>>,
}

impl Capture {
    pub(super) fn start(pipe: ChildStderr) -> io::Result<Arc<Self>> {
        nonblocking(&pipe)?;
        let capture = Arc::new(Self {
            pipe,
            tail: Mutex::new(Vec::new()),
        });
        let reader = Arc::clone(&capture);
        std::thread::Builder::new().spawn(move || {
            let mut fds = [PollFd::new(&reader.pipe, PollFlags::IN)];
            loop {
                match poll(&mut fds, None) {
                    Err(Errno::INTR) => continue,
                    Err(_) => break,
                    Ok(_) => {}
                }
                if reader.drain(&mut lock(&reader.tail)).is_err()
                    || fds[0]
                        .revents()
                        .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL)
                {
                    break;
                }
            }
        })?;
        Ok(capture)
    }

    fn drain(&self, tail: &mut Vec<u8>) -> rustix::io::Result<()> {
        // Take what is already in the pipe, even if the server is still writing.
        let mut available = ioctl_fionread(&self.pipe)?;
        let mut bytes = [0; TAIL_BYTES];
        while available > 0 {
            let count = available.min(TAIL_BYTES as u64) as usize;
            let read = match read(&self.pipe, &mut bytes[..count]) {
                Ok(0) | Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                other => other?,
            };
            let excess = (tail.len() + read).saturating_sub(TAIL_BYTES);
            tail.drain(..excess);
            tail.extend_from_slice(&bytes[..read]);
            available -= read as u64;
        }
        Ok(())
    }

    pub(super) fn failure(&self, why: &str, program: &Program, known: &[&str]) -> String {
        let mut tail = lock(&self.tail);
        let _ = self.drain(&mut tail);
        let secrets: Vec<_> = known
            .iter()
            .copied()
            .chain(
                program
                    .env
                    .iter()
                    .filter(|var| var.secret || var.value.chars().count() > PUBLIC_SETTING_CHARS)
                    .map(|var| var.value.as_str()),
            )
            .collect();
        let text = without_secrets(&String::from_utf8_lossy(&tail), &secrets)
            .replace(char::is_control, " ");
        let line = redact(
            text.split_whitespace().collect::<Vec<_>>().join(" "),
            &secrets,
        );
        let line = without_codes(&line);
        let start = line
            .char_indices()
            .rev()
            .nth(MESSAGE_CHARS - 1)
            .map_or(0, |(i, _)| i);
        let line = line[start..].trim();
        if line.is_empty() {
            format!("{why}.")
        } else {
            format!("{why}. Server error output: {line}")
        }
    }
}

/// A key can stand there in another form, such as base64. Long words that look like a code do not
/// go to the model; the names of files and modules stay.
fn without_codes(line: &str) -> String {
    let inside = |c: char| c.is_ascii_alphanumeric() || "+=_".contains(c);
    line.split_inclusive(|c| !inside(c))
        .map(|piece| {
            let word = piece.trim_end_matches(|c| !inside(c));
            let has = |kind: fn(&u8) -> bool| word.as_bytes().iter().any(kind);
            let mixed = has(u8::is_ascii_uppercase) && has(u8::is_ascii_lowercase);
            let code = has(u8::is_ascii_digit) && word.len() >= if mixed { 20 } else { 32 };
            if code {
                format!("[code removed]{}", &piece[word.len()..])
            } else {
                piece.to_owned()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_in_another_form_is_cut_out_and_plain_words_stay() {
        assert_eq!(
            without_codes("Basic c2FtcGxlIHNlcnZlciBzZXR0aW5n, é 0123456789abcdef0123456789abcdef"),
            "Basic [code removed], é [code removed]"
        );
        let plain = "Error: Cannot find module '/work/ann/Projects2027/node_modules/@model/server-files/dist/index.js' in ModuleNotFoundErrorHandler";
        assert_eq!(without_codes(plain), plain);
    }
}
