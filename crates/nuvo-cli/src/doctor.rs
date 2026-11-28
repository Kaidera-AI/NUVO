// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Local, read-only diagnostics with fixed labels and no private values.

use std::{
    fmt,
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use nuvo_journal::parse_unique;
use nuvo_provider::Catalogue;
use rustix::{
    fs::{self, Mode, OFlags},
    process::geteuid,
};
use serde::Deserialize;
use serde_json::Value;

const MAX_PROFILE_BYTES: u64 = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Check {
    Pass,
    Refused,
    Skipped,
}

impl Check {
    fn label(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Refused => "refused",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug)]
pub struct Report {
    pub install: Check,
    pub config: Check,
    pub journal_root: Check,
    pub provider_slots: Check,
}

impl Report {
    pub fn ok(&self) -> bool {
        [
            self.install,
            self.config,
            self.journal_root,
            self.provider_slots,
        ]
        .iter()
        .all(|value| *value == Check::Pass)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(output, "install={}", self.install.label())?;
        writeln!(output, "config={}", self.config.label())?;
        writeln!(output, "journal_root={}", self.journal_root.label())?;
        write!(output, "provider_slots={}", self.provider_slots.label())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    schema_version: u64,
    journal_root: PathBuf,
    provider_catalogue: Value,
    provider_slots: Vec<String>,
}

pub fn inspect(profile: &Path) -> Report {
    let installed = std::env::current_exe()
        .ok()
        .and_then(|path| path.metadata().ok())
        .is_some_and(|metadata| metadata.is_file() && metadata.mode() & 0o111 != 0);
    let mut report = Report {
        install: pass(installed),
        config: Check::Refused,
        journal_root: Check::Skipped,
        provider_slots: Check::Skipped,
    };
    if let Some(config) = load(profile) {
        report.config = Check::Pass;
        report.journal_root = pass(open_private(&config.journal_root, true).is_some());
        report.provider_slots = pass(configured_slots(&config));
    }
    report
}

fn pass(ok: bool) -> Check {
    if ok { Check::Pass } else { Check::Refused }
}

fn load(path: &Path) -> Option<Config> {
    let file = open_private(path, false)?;
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_PROFILE_BYTES {
        return None;
    }
    let config: Config = serde_json::from_value(parse_unique(&bytes)?).ok()?;
    (config.schema_version == 1).then_some(config)
}

fn open_private(path: &Path, directory: bool) -> Option<File> {
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file_flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY;
    let mut parts = path.components().peekable();
    if parts.next() != Some(Component::RootDir) || parts.peek().is_none() {
        return None;
    }
    let mut opened = File::from(fs::open("/", directory_flags, Mode::empty()).ok()?);
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return None;
        };
        let want_directory = directory || parts.peek().is_some();
        let flags = if want_directory {
            directory_flags
        } else {
            file_flags
        };
        opened = File::from(fs::openat(&opened, Path::new(name), flags, Mode::empty()).ok()?);
        let metadata = opened.metadata().ok()?;
        if want_directory != metadata.is_dir()
            || (!want_directory && (!metadata.is_file() || metadata.nlink() != 1))
        {
            return None;
        }
    }
    let metadata = opened.metadata().ok()?;
    let mode = if directory { 0o700 } else { 0o600 };
    (metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o7777 == mode).then_some(opened)
}

fn configured_slots(config: &Config) -> bool {
    let Ok(bytes) = serde_json::to_vec(&config.provider_catalogue) else {
        return false;
    };
    if config.provider_slots.is_empty() || Catalogue::from_json(&bytes).is_err() {
        return false;
    }
    let Some(slots) = config.provider_catalogue["slots"].as_array() else {
        return false;
    };
    config.provider_slots.iter().all(|wanted| {
        slots
            .iter()
            .any(|slot| slot["id"].as_str() == Some(wanted.as_str()))
    })
}
