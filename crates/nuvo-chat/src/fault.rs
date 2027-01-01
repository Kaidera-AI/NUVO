// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! One line for each turn in which a provider failed: numbers and words from fixed lists. No text
//! of a provider or a chat, no address, key, account, path or request number comes into it.

use std::{
    fs::{DirBuilder, File, OpenOptions, Permissions},
    io::{ErrorKind, Result, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rustix::fs::{FlockOperation, OFlags, flock};
use serde::Serialize;

use crate::{
    client::{Client, lock, utc},
    config::Config,
};

const FILE: &str = "faults.jsonl";
/// The one before, when the file was full.
const OLD: &str = "faults.old.jsonl";
const MOST: u64 = 1_000_000;
/// So long NUVO waits for another one that writes. Then its line is left out.
const PATIENCE: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    NoCapacity,
    TooManyRequests,
    QuotaUsedUp,
    SignInRefused,
    ContentFilter,
    ModelNotFound,
    RequestTooLarge,
    TimeOut,
    LineCut,
    AnswerBrokenOff,
    NotAvailable,
    Unknown,
}

/// The codes of providers that NUVO knows. Only these are ever written down.
const CODES: [(&str, Kind); 32] = [
    ("no_capacity", Kind::NoCapacity),
    ("server_is_overloaded", Kind::NoCapacity),
    ("overloaded_error", Kind::NoCapacity),
    // Kimi.
    ("engine_overloaded_error", Kind::NoCapacity),
    ("too_many_requests", Kind::TooManyRequests),
    ("rate_limit_exceeded", Kind::TooManyRequests),
    ("rate_limit_error", Kind::TooManyRequests),
    ("rate_limit_reached_error", Kind::TooManyRequests),
    ("RateLimitReached", Kind::TooManyRequests),
    ("slow_down", Kind::TooManyRequests),
    ("insufficient_quota", Kind::QuotaUsedUp),
    ("exceeded_current_quota_error", Kind::QuotaUsedUp),
    ("billing_error", Kind::QuotaUsedUp),
    ("enforced_spend_limit_reached", Kind::QuotaUsedUp),
    (
        "subscription_sharing_usage_limit_exceeded",
        Kind::QuotaUsedUp,
    ),
    ("authentication_error", Kind::SignInRefused),
    ("permission_error", Kind::SignInRefused),
    ("invalid_api_key", Kind::SignInRefused),
    ("content_filter", Kind::ContentFilter),
    ("model_not_found", Kind::ModelNotFound),
    ("not_found_error", Kind::ModelNotFound),
    ("context_length_exceeded", Kind::RequestTooLarge),
    ("model_context_window_exceeded", Kind::RequestTooLarge),
    ("request_too_large", Kind::RequestTooLarge),
    ("timeout_error", Kind::TimeOut),
    ("server_error", Kind::NotAvailable),
    ("api_error", Kind::NotAvailable),
    ("internal_server_error", Kind::NotAvailable),
    ("service_unavailable", Kind::NotAvailable),
    ("subscription_sharing_usage_unavailable", Kind::NotAvailable),
    ("subscription_sharing_user_unavailable", Kind::NotAvailable),
    ("invalid_request_error", Kind::Unknown),
];

pub(crate) fn known(code: &str) -> Option<(&'static str, Kind)> {
    CODES.into_iter().find(|(known, _)| *known == code)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Ended {
    WentOn,
    GivenUp,
    Stopped,
}

/// What failed last in a turn, and how often and how long NUVO tried in all of it.
#[derive(Debug, Serialize)]
pub(crate) struct Fault {
    pub model: String,
    pub kind: Kind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    pub size: &'static str,
    pub tries: u32,
    #[serde(serialize_with = "seconds")]
    pub waited: Duration,
    pub ended: Ended,
}

fn seconds<S: serde::Serializer>(waited: &Duration, to: S) -> std::result::Result<S::Ok, S::Error> {
    to.serialize_u64(waited.as_secs())
}

#[derive(Serialize)]
struct Line<'a> {
    time: String,
    program: &'a str,
    version: &'a str,
    #[serde(flatten)]
    fault: &'a Fault,
}

/// The size of a request in tokens, as NUVO estimates it.
pub(crate) fn size(tokens: usize) -> &'static str {
    match tokens {
        0..50_000 => "under_50k",
        50_000..200_000 => "50k_to_200k",
        200_000..500_000 => "200k_to_500k",
        _ => "over_500k",
    }
}

/// A name of a model may hold anything. Only a short plain one is written down, without the account
/// before it, which a person may have named.
pub(crate) fn model(id: &str) -> String {
    let id = id.split_once('/').map_or(id, |(_, model)| model);
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || b".-_/:".contains(&byte);
    if (1..=80).contains(&id.len()) && id.bytes().all(plain) {
        id.into()
    } else {
        "other".into()
    }
}

/// One request of a turn has ended: with a fault on its way, or without.
pub(crate) fn met(client: &Client, session: &str, fault: Option<Fault>, went_on: bool) {
    let mut faults = lock(&client.faults);
    let before = faults.get_mut(session);
    match (fault, before) {
        (Some(mut fault), before) => {
            if let Some(before) = before {
                fault.tries += before.tries;
                fault.waited += before.waited;
            }
            faults.insert(session.into(), fault);
        }
        // What was given up did not end the turn.
        (None, Some(before)) if went_on => before.ended = Ended::WentOn,
        _ => {}
    }
}

/// Lives as long as a turn, and writes its line at the end. A disk that refuses it disturbs nobody.
pub(crate) struct Turn<'a> {
    pub client: &'a Client,
    pub session: &'a str,
    /// NUVO's own folder. Empty in an order with an account of its own.
    pub home: &'a Path,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let Some(fault) = lock(&self.client.faults).remove(self.session) else {
            return;
        };
        let home = if self.home.as_os_str().is_empty() {
            Config::folder().unwrap_or_default()
        } else {
            PathBuf::from(self.home)
        };
        if !home.as_os_str().is_empty() {
            let _ = write(&home, &fault);
        }
    }
}

fn write(home: &Path, fault: &Fault) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| time.as_secs());
    let mut line = serde_json::to_vec(&Line {
        time: utc(now),
        program: "nuvo",
        version: env!("CARGO_PKG_VERSION"),
        fault,
    })?;
    line.push(b'\n');
    DirBuilder::new().recursive(true).mode(0o700).create(home)?;
    let path = home.join(FILE);
    // Looking, moving and writing are one step for one NUVO at a time. The folder holds the lock, because the
    // file gets another name when it is full.
    let folder = File::open(home)?;
    let begun = Instant::now();
    while flock(&folder, FlockOperation::NonBlockingLockExclusive).is_err() {
        if begun.elapsed() > PATIENCE {
            return Err(ErrorKind::WouldBlock.into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut file = open(&path)?;
    if file.metadata()?.len() + line.len() as u64 > MOST {
        std::fs::rename(&path, home.join(OLD))?;
        file = open(&path)?;
    }
    let before = file.metadata()?.len();
    file.write_all(&line).inspect_err(|_| {
        // Half a line would run into the next one.
        let _ = file.set_len(before);
    })
}

/// The file for the lines, and nobody else can read it. What is not a plain file of this user with one
/// name stays as it is: a link, a pipe or a second name leads somewhere else.
fn open(path: &Path) -> Result<File> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(flags.bits().cast_signed())
        .open(path)?;
    let info = file.metadata()?;
    if !info.is_file() || info.nlink() != 1 || info.uid() != rustix::process::geteuid().as_raw() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    if info.mode() & 0o7777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    fn a_fault() -> Fault {
        Fault {
            model: "m".into(),
            kind: Kind::NoCapacity,
            status: None,
            code: None,
            size: size(0),
            tries: 1,
            waited: Duration::ZERO,
            ended: Ended::GivenUp,
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_file_that_others_can_read_is_closed_before_a_line_goes_in() {
        let home = tempfile::tempdir().unwrap();
        let (path, old) = (home.path().join(FILE), home.path().join(OLD));
        for wide in [0o644, 0o666, 0o640] {
            fs::write(&path, "there\n").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(wide)).unwrap();
            write(home.path(), &a_fault()).unwrap();
            assert_eq!(mode(&path), 0o600);
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.starts_with("there\n{") && text.lines().count() == 2);
        }
        // Also the one that is full and gets the other name.
        fs::write(&path, "x".repeat(MOST as usize)).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        write(home.path(), &a_fault()).unwrap();
        assert_eq!((mode(&path), mode(&old)), (0o600, 0o600));
    }

    #[test]
    fn only_a_plain_file_of_its_own_gets_a_line() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(FILE);
        let other = home.path().join("other");
        for text in ["other\n".to_owned(), "x".repeat(MOST as usize)] {
            fs::write(&other, &text).unwrap();
            fs::set_permissions(&other, fs::Permissions::from_mode(0o644)).unwrap();
            let untouched = || fs::read_to_string(&other).unwrap() == text && mode(&other) == 0o644;
            symlink(&other, &path).unwrap();
            assert!(write(home.path(), &a_fault()).is_err());
            assert!(untouched() && path.symlink_metadata().unwrap().is_symlink());
            fs::remove_file(&path).unwrap();
            // A second name of a file is that file.
            fs::hard_link(&other, &path).unwrap();
            assert!(write(home.path(), &a_fault()).is_err());
            assert!(untouched());
            fs::remove_file(&path).unwrap();
        }
        // A pipe, also one that somebody reads.
        let pipe = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(pipe.unwrap().success());
        assert!(write(home.path(), &a_fault()).is_err());
        let mut reader = OpenOptions::new()
            .read(true)
            .custom_flags(OFlags::NONBLOCK.bits().cast_signed())
            .open(&path)
            .unwrap();
        assert!(write(home.path(), &a_fault()).is_err());
        assert_eq!(std::io::Read::read(&mut reader, &mut [0; 9]).unwrap(), 0);
        assert!(!home.path().join(OLD).exists());
    }

    #[test]
    fn a_line_is_left_out_while_another_nuvo_writes() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(FILE);
        let full = "x".repeat(MOST as usize);
        fs::write(&path, &full).unwrap();
        // Whatever the other one holds, the folder or the file.
        let folder = File::open(home.path()).unwrap();
        flock(&folder, FlockOperation::LockExclusive).unwrap();
        let begun = SystemTime::now();
        assert!(write(home.path(), &a_fault()).is_err());
        assert!(begun.elapsed().unwrap() < Duration::from_secs(5));
        assert!(fs::read_to_string(&path).unwrap() == full);
        assert!(!home.path().join(OLD).exists());
        drop(folder);
        // Then one line, one file before it, and never more than that.
        write(home.path(), &a_fault()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..40 {
                        fs::OpenOptions::new().read(true).open(&path).ok();
                        write(home.path(), &a_fault()).unwrap();
                    }
                });
            }
        });
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 161);
        assert!(
            text.lines()
                .all(|line| line.starts_with('{') && line.ends_with('}'))
        );
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_full_disk_leaves_no_half_line_behind() {
        crate::small_disk::mounted(
            "fault::tests::a_full_disk_leaves_no_half_line_behind",
            |home| {
                let path = home.join(FILE);
                // There is room for a few letters of the next line.
                let there = format!("{}\n", "x".repeat(4085));
                fs::write(&path, &there).unwrap();
                let filler = crate::small_disk::fill(home);
                assert!(write(home, &a_fault()).is_err());
                assert!(fs::read_to_string(&path).unwrap() == there);
                fs::remove_file(filler).unwrap();
                write(home, &a_fault()).unwrap();
                let lines = fs::read_to_string(&path).unwrap();
                assert!(lines.lines().nth(1).unwrap().starts_with('{'));
            },
        );
    }

    #[test]
    fn the_file_is_private_stays_small_and_keeps_one_older_one() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().join("new");
        let client = Client::new(Box::new(std::io::sink()));
        let fault = |model: &str, tries, ended| Fault {
            model: self::model(model),
            kind: Kind::NoCapacity,
            status: Some(429),
            code: known("no_capacity").map(|(code, _)| code),
            size: size(250_000),
            tries,
            waited: Duration::from_millis(62_500),
            ended,
        };
        let turn = || Turn {
            client: &client,
            session: "s",
            home: &home,
        };
        // A turn without a fault leaves nothing.
        drop(turn());
        assert!(!home.exists());
        // A turn is one line, whatever failed in it.
        let now = turn();
        met(&client, "s", Some(fault("a/b", 2, Ended::WentOn)), true);
        met(&client, "s", Some(fault("a/b", 3, Ended::GivenUp)), false);
        met(&client, "s", None, true);
        drop(now);
        let path = home.join(FILE);
        let first = fs::read_to_string(&path).unwrap();
        assert!(
            first.ends_with(
                r#""model":"b","kind":"no_capacity","status":429,"code":"no_capacity","size":"200k_to_500k","tries":5,"waited":125,"ended":"went_on"}
"#
            ),
            "{first}"
        );
        assert_eq!(first.lines().count(), 1);
        assert_eq!((mode(&home), mode(&path)), (0o700, 0o600));

        fs::write(&path, "x".repeat(MOST as usize)).unwrap();
        fs::write(home.join(OLD), "older").unwrap();
        met(
            &client,
            "s",
            Some(fault("Jane Doe", 1, Ended::Stopped)),
            false,
        );
        drop(turn());
        assert_eq!(fs::metadata(home.join(OLD)).unwrap().len(), MOST);
        let last = fs::read_to_string(&path).unwrap();
        assert!(last.contains(r#""model":"other""#) && last.lines().count() == 1);

        // Nobody writes while another NUVO is at it: it may cut the file back.
        let other = File::open(&home).unwrap();
        flock(&other, FlockOperation::LockExclusive).unwrap();
        met(&client, "s", Some(fault("a", 1, Ended::Stopped)), false);
        drop(turn());
        assert_eq!(fs::read_to_string(&path).unwrap(), last);
        drop(other);
        met(&client, "s", Some(fault("a", 1, Ended::Stopped)), false);
        drop(turn());
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);

        // Where nothing can be written, the turn ends all the same.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        met(&client, "s", Some(fault("a", 1, Ended::Stopped)), false);
        drop(turn());
    }
}
