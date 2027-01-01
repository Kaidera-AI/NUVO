// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    borrow::Cow,
    fs::{self, File},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::MutexGuard,
};

use nuvo_answers::{Ends, Part, Progress};

use crate::{
    config::{redact, redact_prefix},
    store::output::OutputDir,
};

const MAX_FILE_MB: usize = 50;
pub(super) const MAX_FILE: usize = MAX_FILE_MB * 1_000_000;
/// So many bytes may stand between `://` and the `@` of an address.
pub(crate) const MOST_BEFORE_HOST: usize = 4_096;
/// A shorter word alone before the `@` is a name.
const SHORTEST_TOKEN: usize = 20;

pub(super) struct Capture<'a> {
    dir: Option<&'a OutputDir>,
    secrets: &'a [&'a str],
    overlap: usize,
    progress: Progress,
    bytes: Vec<u8>,
    pending: String,
    held: String,
    most: usize,
    output: Ends,
    line: Ends,
    spool: Option<Spool<'a>>,
    defer_file: bool,
    #[cfg(test)]
    job_redactor: Option<&'a dyn Fn(String) -> String>,
}

pub(super) enum Source {
    Inline,
    Saved(File),
    Cut,
}

pub(super) fn plain_job(name: &str) -> String {
    let mut bytes = Vec::new();
    Progress::default().push(name.as_bytes(), |part| match part {
        Part::Text(text) => bytes.extend_from_slice(text),
        Part::Line | Part::Rewrite => bytes.push(b' '),
    });
    String::from_utf8_lossy(&bytes).into_owned()
}

impl<'a> Capture<'a> {
    pub(super) fn new(dir: Option<&'a OutputDir>, secrets: &'a [&'a str], most: usize) -> Self {
        Self {
            dir,
            secrets,
            overlap: secrets
                .iter()
                .map(|word| word.len().saturating_sub(1))
                .max()
                .unwrap_or(0),
            progress: Progress::default(),
            bytes: Vec::new(),
            pending: String::new(),
            held: String::new(),
            most,
            output: Ends::new(most),
            line: Ends::new(most),
            spool: None,
            defer_file: false,
            #[cfg(test)]
            job_redactor: None,
        }
    }

    pub(super) fn defer_file(&mut self) {
        self.defer_file = true;
    }

    #[cfg(test)]
    pub(super) fn with_job_redactor(
        mut self,
        redact: Option<&'a dyn Fn(String) -> String>,
    ) -> Self {
        self.job_redactor = redact;
        self
    }

    pub(super) fn clean_job(&self, name: String) -> String {
        let name = redact(plain_job(&name), self.secrets);
        #[cfg(test)]
        if let Some(redact) = self.job_redactor {
            return redact(name);
        }
        name
    }

    pub(super) fn finish_with_status(mut self, status: &str) -> (String, Source) {
        if self.overlap >= super::MAX_PIECE as usize {
            let status = redact(status.to_owned(), self.secrets);
            let (text, source) = self.finish(false);
            return (format!("{text}\n{status}"), source);
        }
        // A command can stop with an unfinished terminal escape or a progress update.
        self.progress = Progress::default();
        self.decode(true);
        self.clean(true);
        if self.line.byte_count() != 0 {
            self.push(b"\n");
        }
        self.push(status.as_bytes());
        self.finish(false)
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        if self.overlap >= super::MAX_PIECE as usize {
            return;
        }
        let mut progress = std::mem::take(&mut self.progress);
        progress.push(bytes, |part| match part {
            Part::Text(bytes) => {
                self.bytes.extend_from_slice(bytes);
                self.decode(false);
                self.clean(false);
            }
            Part::Line => {
                self.decode(true);
                self.clean(true);
                self.keep("\n");
                self.output.append(&self.line);
                self.line.clear();
            }
            Part::Rewrite => {
                self.bytes.clear();
                self.pending.clear();
                self.held.clear();
                self.line.clear();
                if let Some(spool) = &mut self.spool
                    && spool.rewind(self.output.byte_count()).is_err()
                {
                    self.spool = None;
                }
            }
        });
        self.progress = progress;
    }

    fn decode(&mut self, done: bool) {
        let mut end = self.bytes.len();
        if !done {
            let tail = &self.bytes[end.saturating_sub(4)..];
            if let Some(start) = tail.iter().rposition(|byte| byte & 0xc0 != 0x80)
                && std::str::from_utf8(&tail[start..])
                    .is_err_and(|error| error.error_len().is_none())
            {
                end -= tail.len() - start;
            }
        }
        self.pending
            .push_str(&String::from_utf8_lossy(&self.bytes[..end]));
        self.bytes.drain(..end);
    }

    fn clean(&mut self, done: bool) {
        let mut pending = std::mem::take(&mut self.pending);
        let through = if done {
            pending.len()
        } else {
            pending.floor_char_boundary(pending.len().saturating_sub(self.overlap))
        };
        if through > 0 {
            let (clean, used) = redact_prefix(&pending, self.secrets, through);
            self.held.push_str(&clean);
            pending.drain(..used);
        }
        self.pending = pending;
        let held = std::mem::take(&mut self.held);
        let (clean, rest) = without_address_secrets(&held, self.secrets, done);
        self.keep(&clean);
        self.held.push_str(rest);
    }

    fn keep(&mut self, text: &str) {
        let before = self
            .output
            .byte_count()
            .saturating_add(self.line.byte_count());
        if before.saturating_add(text.len()) > self.most
            && let Some(dir) = self.dir.take()
        {
            self.spool = Spool::new(
                dir,
                self.secrets,
                self.output.first(),
                self.line.first(),
                self.defer_file,
            )
            .ok();
        }
        if let Some(spool) = &mut self.spool
            && spool.write(text).is_err()
        {
            self.spool = None;
        }
        self.line.push(text);
    }

    pub(super) fn finish(mut self, reported: bool) -> (String, Source) {
        if self.overlap >= super::MAX_PIECE as usize {
            return (
                "[NUVO could not safely clean the output with the configured provider header.]"
                    .into(),
                Source::Cut,
            );
        }
        self.decode(true);
        self.clean(true);
        self.output.append(&self.line);
        // The short answer can spare the last newline unless it is the whole output.
        let trim_end = reported && self.output.byte_count() > 1;
        let (note, source) = if self.output.bytes(trim_end) <= self.most {
            (String::new(), Source::Inline)
        } else if let Some(spool) = self.spool
            && let Ok((path, source)) = spool.finish(self.secrets)
        {
            let note = if matches!(source, Source::Cut) {
                format!("; the first {MAX_FILE_MB} MB is in {}", path.display())
            } else {
                format!("; all of it is in {}", path.display())
            };
            (note, source)
        } else {
            ("; NUVO could not save the full output".into(), Source::Cut)
        };
        (self.output.render(&note, trim_end), source)
    }
}

/// The text with nothing secret before the `@` of an address, and what may still be the beginning of
/// an address and has to wait.
pub(crate) fn without_address_secrets<'a>(
    text: &'a str,
    secrets: &[&str],
    done: bool,
) -> (Cow<'a, str>, &'a str) {
    let mut clean = String::new();
    let (mut sent, mut from) = (0, 0);
    let mut rest = match text {
        _ if done => text.len(),
        _ if text.ends_with(":/") => text.len() - 2,
        _ => text.len() - usize::from(text.ends_with(':')),
    };
    while let Some(at) = text[from..].find("://") {
        let start = from + at + "://".len();
        let ends = |c: char| c.is_whitespace() || "/?#'\"()[]{}<>".contains(c);
        let limit = text.floor_char_boundary(start + MOST_BEFORE_HOST + 1);
        let end = match text[start..limit].find(ends) {
            Some(at) => start + at,
            None if !done && text.len() <= start + MOST_BEFORE_HOST => {
                rest = start - "://".len();
                break;
            }
            None => limit,
        };
        if let Some((user, _)) = text[start..end].rsplit_once('@')
            && let Some((keep, marker)) = address_secret(user)
        {
            // The marker must not complete a key that NUVO knows.
            let joins = |secret: &&str| secret.contains(['[', ']']) || marker.contains(*secret);
            clean.push_str(&text[sent..start + keep]);
            clean.push_str(if secrets.iter().any(joins) {
                "█"
            } else {
                marker
            });
            sent = start + user.len();
        }
        // The next `://` can begin with the last colon.
        from = end - usize::from(text[..end].ends_with(':'));
    }
    if sent == 0 {
        return (text[..rest].into(), &text[rest..]);
    }
    clean.push_str(&text[sent..rest]);
    (clean.into(), &text[rest..])
}

/// Where the secret begins in what stands before the `@` of an address, and what takes its place.
fn address_secret(user: &str) -> Option<(usize, &'static str)> {
    let name_like = |c: char| c.is_ascii_alphanumeric() || "_-".contains(c);
    let Some((name, password)) = user.split_once(':') else {
        let token = user.len() >= SHORTEST_TOKEN
            && user.chars().all(name_like)
            && user.contains(|c: char| c.is_ascii_digit());
        return token.then_some((0, "[key removed]"));
    };
    // Examples and variables help a programmer and hide nothing.
    let example = password == name
        || password.chars().all(|c| c == '*')
        || password
            .strip_prefix('$')
            .is_some_and(|variable| variable.chars().all(name_like))
        || ["password", "pass", "pw", "secret", "token"]
            .iter()
            .any(|word| password.eq_ignore_ascii_case(word));
    (!example).then_some((name.len() + 1, "[password removed]"))
}

struct Spool<'a> {
    dir: &'a OutputDir,
    destination: Option<(PathBuf, MutexGuard<'a, usize>)>,
    file: BufWriter<File>,
    room: u64,
    written: usize,
    edge: String,
    full: bool,
    end: String,
    keep: bool,
}

impl<'a> Spool<'a> {
    fn new(
        dir: &'a OutputDir,
        secrets: &[&str],
        first: &str,
        line: &str,
        defer_file: bool,
    ) -> io::Result<Self> {
        let (file, destination) = if defer_file {
            // The box can read saved output. Keep this file unnamed until the command is checked.
            (dir.unnamed()?, None)
        } else {
            let (path, file, writing) = dir.file()?;
            (file, Some((path, writing)))
        };
        let mut spool = Self {
            dir,
            destination,
            file: BufWriter::new(file),
            room: 0,
            written: 0,
            edge: String::new(),
            full: false,
            end: redact(
                format!("\n[Output ends here. The file reached its {MAX_FILE_MB} MB limit.]\n"),
                secrets,
            ),
            keep: false,
        };
        if spool.destination.as_ref().is_some_and(|(path, _)| {
            let name = path.to_string_lossy();
            secrets.iter().any(|secret| name.contains(secret))
        }) {
            return Err(io::Error::other(
                "The path contains a configured provider secret.",
            ));
        }
        spool.write(first)?;
        spool.write(line)?;
        Ok(spool)
    }

    fn write(&mut self, text: &str) -> io::Result<()> {
        if self.full {
            return Ok(());
        }
        let size = self.written + self.edge.len();
        let fit = text.floor_char_boundary(MAX_FILE - size);
        self.full = fit < text.len();
        let text = &text[..fit];
        // Keep the last few bytes in memory so the notice fits if more output arrives.
        let mut end = 0;
        if self.edge.is_empty() {
            let room = MAX_FILE - self.end.len() - self.written;
            end = text.floor_char_boundary(room);
            self.write_bytes(&text.as_bytes()[..end])?;
        }
        self.edge.push_str(&text[end..]);
        Ok(())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        let size = self.written + bytes.len();
        if size as u64 > self.room
            && let Some((path, _)) = &self.destination
        {
            self.room = self.dir.room(path, size as u64)?;
        }
        self.file.write_all(bytes)?;
        self.written = size;
        Ok(())
    }

    fn rewind(&mut self, kept: usize) -> io::Result<()> {
        if kept > self.written + self.edge.len() {
            return Ok(());
        }
        if kept < self.written {
            self.file.seek(SeekFrom::Start(kept as u64))?;
            self.file.get_ref().set_len(kept as u64)?;
            self.written = kept;
        }
        self.edge.truncate(kept - self.written);
        self.full = false;
        Ok(())
    }

    fn finish(mut self, secrets: &[&str]) -> io::Result<(PathBuf, Source)> {
        let ending = if self.full {
            std::mem::take(&mut self.end)
        } else {
            std::mem::take(&mut self.edge)
        };
        self.write_bytes(ending.as_bytes())?;
        self.file.flush()?;
        // A command whose output was held can now give it the usual name.
        let full = self.full;
        if self.destination.is_none() {
            let mut saved = Self::new(self.dir, secrets, "", "", false)?;
            let path = &saved.destination.as_ref().unwrap().0;
            self.dir.room(path, self.written as u64)?;
            self.file.seek(SeekFrom::Start(0))?;
            // As two plain files, the system would copy them itself and wait for the disk first.
            let held: &mut dyn Read = self.file.get_mut();
            io::copy(held, &mut saved.file)?;
            saved.file.flush()?;
            self = saved;
        }
        let source = if full {
            Source::Cut
        } else {
            // Keep the open file so the caller never opens a name taken from command output.
            Source::Saved(self.file.get_ref().try_clone()?)
        };
        self.keep = true;
        Ok((self.destination.as_ref().unwrap().0.clone(), source))
    }
}

impl Drop for Spool<'_> {
    fn drop(&mut self) {
        if !self.keep
            && let Some((path, _)) = &self.destination
        {
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod answers {
    use super::*;

    fn captured(input: &str, secrets: &[&str], piece: usize) -> String {
        let mut capture = Capture::new(None, secrets, input.len() + 256);
        for bytes in input.as_bytes().chunks(piece) {
            capture.push(bytes);
        }
        capture.finish(false).0
    }

    #[test]
    fn address_passwords_are_hidden() {
        let input = "https://name:plumwhistle@host/x.git ssh://:pearwhistle@host\n\
                     git+ssh://git:peach@plum@host ftp://user:☃@host\n\
                     https://name:pear$plum@host https://name:pear*plum@host x://a://b:c@host";
        let expected = "https://name:[password removed]@host/x.git ssh://:[password removed]@host\n\
                        git+ssh://git:[password removed]@host ftp://user:[password removed]@host\n\
                        https://name:[password removed]@host https://name:[password removed]@host \
                        x://a://b:[password removed]@host";
        assert!(captured(input, &[], input.len()) == expected);
    }

    #[test]
    fn lone_address_tokens_are_hidden() {
        let input = "https://invented-sample_1234@host https://sample-identifier_23@host";
        let expected = "https://[key removed]@host https://[key removed]@host";
        assert!(captured(input, &[], input.len()) == expected);
    }

    #[test]
    fn ordinary_addresses_and_placeholders_stay_visible() {
        let input = "ssh://git@host ssh://deploy-user@host https://short-sample_1234@host\n\
                     https://sample-identifier_2@host\n\
                     https://invented-sample-name@host https://sample.name_12345678@host\n\
                     https://name:$PASS@host https://name:${PASS}@host\n\
                     https://name:{password}@host https://name:<password>@host\n\
                     https://name:***@host https://%s:%s@host\n\
                     postgres://postgres:postgres@host https://name:@host\n\
                     https://name:Password@host https://name:pass@host https://name:PW@host\n\
                     https://name:SeCrEt@host https://name:TOKEN@host\n\
                     https://host/a:b@c https://host?x=a:b@c https://host#x=a:b@c\n\
                     https://host x:a@b https://host\u{2003}x:a@b https://host'x:a@b\n\
                     https://host\"x:a@b https://host[x:a@b https://host(x:a@b HTTPS://[::1]";
        assert_eq!(captured(input, &[], 1), input);
    }

    #[test]
    fn split_addresses_clean_the_same_way_and_stop_at_line_end() {
        let input = "row: https://name:pearwhistle@host\nhttps://invented-sample_1234@host\n\
                     https://host:port\nname:peach@host\nhttps://:☃@host";
        let expected = "row: https://name:[password removed]@host\nhttps://[key removed]@host\n\
                        https://host:port\nname:peach@host\nhttps://:[password removed]@host";
        for piece in 1..=input.len() {
            assert!(
                captured(input, &[], piece) == expected,
                "piece size {piece}"
            );
        }
    }

    #[test]
    fn address_markers_and_known_secrets_are_cleaned_together() {
        let input = "https://name:pearwhistle@host https://invented-sample_1234@host\n\
                     https://demo:plumwhistle@host";
        let values = ["removed]@host", "plumwhistle@host"];
        let expected = "https://name:█@host https://█@host\nhttps://demo:█";
        for piece in 1..=input.len() {
            assert!(
                captured(input, &values, piece) == expected,
                "piece size {piece}"
            );
        }
    }

    #[test]
    fn an_address_marker_cannot_complete_a_known_secret() {
        let input = "https://name:pearwhistle@host";
        let values = ["password"];
        for piece in [1, input.len()] {
            let text = captured(input, &values, piece);
            assert!(values.iter().all(|value| !text.contains(value)));
            assert!(!text.contains("pearwhistle"));
            assert!(text.starts_with("https://name:") && text.ends_with("@host"));
        }
    }

    #[test]
    fn rewritten_addresses_are_cleaned_in_the_kept_file() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let mut capture = Capture::new(Some(&dir), &[], 64);
        let input = "first\nworking working working working https://old:plumwhistle@host waiting\r\
                     https://name:pearwhistle@host\n\
                     https://invented-sample_1234@host\n";
        for byte in input.as_bytes() {
            capture.push(std::slice::from_ref(byte));
        }
        let (text, source) = capture.finish(true);
        assert!(matches!(source, Source::Saved(_)));
        let file = fs::read_to_string(dir.path().join("output-1.txt")).unwrap();
        assert!(!text.contains("pearwhistle"));
        assert!(
            file == "first\nhttps://name:[password removed]@host\nhttps://[key removed]@host\n"
        );
    }

    #[test]
    fn deferred_output_has_no_name_until_it_is_kept() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let input = "ordinary output\n".repeat(100);
        let mut capture = Capture::new(Some(&dir), &[], 64);
        capture.defer_file();
        capture.push(input.as_bytes());
        assert!(capture.spool.is_some());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let (_, source) = capture.finish(true);
        assert!(matches!(source, Source::Saved(_)));
        assert_eq!(
            fs::read_to_string(dir.path().join("output-1.txt")).unwrap(),
            input
        );
    }

    #[test]
    fn ordinary_punctuation_streams_without_waiting_for_the_line() {
        let row = "item: left@right ".repeat(120_000);
        let mut capture = Capture::new(None, &[], 64);
        capture.push(b"done");
        assert_eq!(capture.line.byte_count(), 4);
        for bytes in row.as_bytes().chunks(17) {
            capture.push(bytes);
        }
        assert_eq!(capture.line.byte_count(), 4 + row.len());
    }

    #[test]
    fn address_lookahead_is_bounded() {
        let start = format!("https://name:{}", "plum".repeat(1_100));
        let mut capture = Capture::new(None, &[], 64);
        capture.push(start.as_bytes());
        assert_eq!(capture.line.byte_count(), start.len());
        let input = format!("{start}@host https://name:pearwhistle@host");
        let expected = format!("{start}@host https://name:[password removed]@host");
        for piece in [1, input.len()] {
            assert!(captured(&input, &[], piece) == expected);
        }
        let exact = format!("https://name:{}@host", "p".repeat(4_096 - "name:".len()));
        let long_host = format!("https://name:pearwhistle@{}", "h".repeat(4_100));
        let expected_host = format!("https://name:[password removed]@{}", "h".repeat(4_100));
        for piece in [1, exact.len()] {
            assert!(captured(&exact, &[], piece) == "https://name:[password removed]@host");
            assert!(captured(&long_host, &[], piece) == expected_host);
        }
    }

    #[test]
    fn output_over_the_chat_limit_removes_the_oldest_file() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let older: Vec<_> = (0..4)
            .map(|_| {
                let (path, file, _writing) = dir.file().unwrap();
                file.set_len(MAX_FILE as u64).unwrap();
                path
            })
            .collect();
        let mut capture = Capture::new(Some(&dir), &[], 512);
        capture.push("row\n".repeat(5_000).as_bytes());
        assert!(!older[0].exists());
        let (text, source) = capture.finish(true);
        assert!(matches!(source, Source::Saved(_)));
        let (_, name) = text.split_once("; all of it is in ").unwrap();
        let (name, _) = name.split_once("]\n").unwrap();
        assert!(std::path::Path::new(name).is_file());
        assert!(!older[0].exists());
        assert!(older[1..].iter().all(|path| path.is_file()));
    }

    #[test]
    fn a_secret_is_not_in_the_kept_file() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let sample = "sample".repeat(3);
        let suffix = "fresh";
        let joining = format!("removed]{suffix}");
        let values = [sample.as_str(), joining.as_str()];
        let mut capture = Capture::new(Some(&dir), &values, 512);
        capture.push(b"first\x1b[31m error\x1b[0m\r\n");
        capture.push(b"working 1%\r");
        capture.push(b"working 100%\n");
        capture.push("another row\n".repeat(70).as_bytes());
        capture.push(b"\xe2\x98");
        capture.push(b"\x83\n");
        capture.push(b"last ");
        capture.push(&sample.as_bytes()[..7]);
        capture.push(b"\x1b[");
        capture.push(b"0m");
        capture.push(&sample.as_bytes()[7..]);
        capture.push(suffix.as_bytes());
        capture.push(b"\n");
        let (text, _) = capture.finish(true);
        let file = fs::read_to_string(dir.path().join("output-1.txt")).unwrap();

        assert!(!text.contains(&sample));
        assert!(!file.contains(&sample));
        assert!(!text.contains(&joining));
        assert!(!file.contains(&joining));
        assert!(text.starts_with("first error\nworking 100%\n"));
        assert!(file.starts_with("first error\nworking 100%\n"));
        assert!(text.ends_with("☃\nlast █fresh"));
        assert!(file.ends_with("☃\nlast █fresh\n"));
        assert!(text.contains("; all of it is in /"));
        assert!(text.len() <= 512);
    }

    #[test]
    fn an_endless_output_does_not_fill_the_disk() {
        let project = tempfile::tempdir().unwrap();
        let dir = OutputDir::new(project.path(), |_| true).unwrap();
        let mut capture = Capture::new(Some(&dir), &[], 512);
        let chunk = vec![b'x'; super::super::MAX_PIECE as usize];
        capture.push(b"first error\n");
        for _ in 0..=MAX_FILE / chunk.len() {
            capture.push(&chunk);
        }
        // A progress update can replace a line that already reached the file limit.
        capture.push(b"\rdone\n");
        for _ in 0..=MAX_FILE / chunk.len() {
            capture.push(&chunk);
        }
        capture.push(b"\nlast error\n");
        let (text, source) = capture.finish(true);
        assert!(matches!(source, Source::Cut));
        assert!(text.starts_with("first error\ndone\n"));
        assert!(text.ends_with("last error"));
        assert!(text.contains(&format!("; the first {MAX_FILE_MB} MB is in ")));
        assert!(text.len() <= 512);

        let mut file = File::open(dir.path().join("output-1.txt")).unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX_FILE as u64);
        let mut head = [0; b"first error\ndone\n".len()];
        file.read_exact(&mut head).unwrap();
        assert_eq!(&head, b"first error\ndone\n");
        file.seek(SeekFrom::End(-100)).unwrap();
        let mut tail = String::new();
        file.read_to_string(&mut tail).unwrap();
        assert!(tail.ends_with("MB limit.]\n"));
    }

    /// Without a folder to save in, the model hears that it saw only part of the output.
    #[test]
    fn the_model_hears_when_the_full_output_could_not_be_saved() {
        let mut capture = Capture::new(None, &[], 64);
        capture.push("row\n".repeat(40).as_bytes());
        let (text, source) = capture.finish(true);
        assert!(matches!(source, Source::Cut));
        assert!(
            text.contains("; NUVO could not save the full output"),
            "{text}"
        );
        assert!(text.contains("row"));
    }
}
