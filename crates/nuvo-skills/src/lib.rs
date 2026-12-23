// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Pinned local skill files. A loaded body is private until the engine records its admission.

use nuvo_guard::{BundleSnapshot, GuardRefusal, WorkspaceGuard};
use nuvo_journal::parse_unique;
use nuvo_secrets::{ExclusionFilter, SecretFilter, Sink};
use sha2::{Digest, Sha256};

mod bundle;

pub use bundle::SkillRootRef;

pub trait SkillFiles {
    type LoadedSkill;
    type Error;

    fn load(&mut self, slug: &str) -> Result<Self::LoadedSkill, Self::Error>;
    fn drop_skill(&mut self, skill: Self::LoadedSkill) -> Result<(), Self::Error>;
}

/// Taken from the admitted binding or owner-only local profile.
#[derive(Clone, Copy)]
pub struct SkillRoot<'a> {
    pub path: &'a str,
    pub lock_sha256: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub enum SkillSource<'a> {
    Legacy(Option<SkillRoot<'a>>),
    Managed(SkillRootRef<'a>),
}

pub struct LoadedSkill {
    pub sha256: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    InvalidSlug,
    MissingPin,
    PinMismatch,
    RootMissing,
    DigestMismatch,
    PathDenied,
    LoadFailed,
}

impl Refusal {
    pub const fn contract_code(self) -> &'static str {
        match self {
            Self::InvalidSlug => "skill_invalid_slug",
            Self::MissingPin => "skill_pin_missing",
            Self::PinMismatch => "skill_pin_mismatch",
            Self::RootMissing => "skill_root_missing",
            Self::DigestMismatch => "skill_digest_mismatch",
            Self::PathDenied => "skill_path_denied",
            Self::LoadFailed => "skill_load_failed",
        }
    }
}

pub fn load(
    guard: &WorkspaceGuard,
    source: Option<SkillRoot<'_>>,
    slug: &str,
    filter: &ExclusionFilter,
) -> Result<LoadedSkill, Refusal> {
    load_from(guard, SkillSource::Legacy(source), slug, filter).map(|(skill, _)| skill)
}

pub fn load_from(
    guard: &WorkspaceGuard,
    source: SkillSource<'_>,
    slug: &str,
    filter: &ExclusionFilter,
) -> Result<(LoadedSkill, Option<BundleSnapshot>), Refusal> {
    if slug.is_empty()
        || slug.len() > 64
        || !slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
    {
        return Err(Refusal::InvalidSlug);
    }
    filter
        .check_bytes(Sink::Journal, slug.as_bytes())
        .map_err(|_| Refusal::LoadFailed)?;
    match source {
        SkillSource::Legacy(source) => {
            load_legacy(guard, source, slug, filter).map(|skill| (skill, None))
        }
        SkillSource::Managed(source) => {
            bundle::load(guard, source, slug, filter).map(|(skill, bundle)| (skill, Some(bundle)))
        }
    }
}

fn load_legacy(
    guard: &WorkspaceGuard,
    source: Option<SkillRoot<'_>>,
    slug: &str,
    filter: &ExclusionFilter,
) -> Result<LoadedSkill, Refusal> {
    let source = source.ok_or(Refusal::PathDenied)?;
    let root = guard.pin_read_root(source.path).map_err(path_error)?;
    let lock_pin = source
        .lock_sha256
        .filter(|value| valid_pin(value))
        .ok_or(Refusal::MissingPin)?;
    let lock = root.snapshot("skills-lock.json").map_err(|error| {
        if error == GuardRefusal::NotFound {
            Refusal::MissingPin
        } else {
            path_error(error)
        }
    })?;
    filter
        .check_bytes(Sink::Journal, &lock)
        .map_err(|_| Refusal::LoadFailed)?;
    if format!("{:x}", Sha256::digest(&lock)) != lock_pin {
        return Err(Refusal::PinMismatch);
    }
    let lock = parse_unique(&lock).ok_or(Refusal::MissingPin)?;
    if lock["version"].as_u64() != Some(2) {
        return Err(Refusal::MissingPin);
    }
    let pin = lock["skills"][slug]["computedHash"]
        .as_str()
        .filter(|pin| valid_pin(pin))
        .ok_or(Refusal::MissingPin)?;

    let bytes = root
        .snapshot(&format!("{slug}/SKILL.md"))
        .map_err(path_error)?;
    let bytes = filter
        .filter(Sink::Journal, &bytes)
        .map_err(|_| Refusal::LoadFailed)?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    if sha256 != pin {
        return Err(Refusal::PinMismatch);
    }
    loaded(sha256, bytes)
}

fn loaded(sha256: String, bytes: Vec<u8>) -> Result<LoadedSkill, Refusal> {
    let body = String::from_utf8(bytes).map_err(|_| Refusal::LoadFailed)?;
    if body.trim().is_empty() {
        return Err(Refusal::LoadFailed);
    }
    Ok(LoadedSkill { sha256, body })
}

fn valid_pin(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn path_error(error: GuardRefusal) -> Refusal {
    match error {
        GuardRefusal::PathOutOfScope
        | GuardRefusal::PathEscape
        | GuardRefusal::CredentialPath
        | GuardRefusal::GuardDenied
        | GuardRefusal::PathChanged => Refusal::PathDenied,
        _ => Refusal::LoadFailed,
    }
}
