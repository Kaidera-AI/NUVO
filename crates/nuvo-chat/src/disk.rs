// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{Error, ErrorKind},
    path::Path,
};

use rustix::fs::statvfs;

const END: &str = "Make room, then go on.";
/// Less than this is no room to work in.
const LITTLE: u64 = 1024 * 1024;

fn cause(error: &Error) -> Option<&'static str> {
    match error.kind() {
        ErrorKind::StorageFull => Some("the disk is full. Make room, then go on."),
        ErrorKind::QuotaExceeded => {
            Some("your share of the disk is used up. Make room, then go on.")
        }
        _ => None,
    }
}

pub(crate) fn words(error: &Error) -> String {
    cause(error).map_or_else(|| error.to_string(), str::to_owned)
}

pub(crate) fn note(message: &str, error: &Error) -> String {
    let Some(why) = cause(error) else {
        return message.to_owned();
    };
    let (first, rest) = why.split_at(1);
    format!("{message} {}{rest}", first.to_ascii_uppercase())
}

/// Whether this message of NUVO says already what to do.
pub(crate) fn told(message: &str) -> bool {
    message.ends_with(END)
}

/// Of a failure that does not tell its cause, for example in a program that NUVO started: the full
/// disk behind it after `message`, else what was said.
pub(crate) fn or_full(place: &Path, message: &str, said: String) -> String {
    let disk = place.ancestors().find_map(|place| statvfs(place).ok());
    if disk.is_some_and(|disk| disk.f_bavail.saturating_mul(disk.f_frsize) < LITTLE) {
        note(message, &ErrorKind::StorageFull.into())
    } else {
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;

    #[test]
    fn quota_has_its_own_words_and_other_errors_keep_theirs() {
        assert_eq!(
            words(&Errno::DQUOT.into()),
            "your share of the disk is used up. Make room, then go on."
        );
        let other = Errno::IO.into();
        assert_eq!(words(&other), other.to_string());
        assert_eq!(note("Could not save.", &other), "Could not save.");
    }
}
