// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use nuvo_guard::{BundleSnapshot, FileOperation, Guard, GuardRefusal, Request, WorkspaceGuard};
use nuvo_secrets::{ExclusionFilter, Sink};
use sha2::{Digest, Sha256};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::is_nfc;

use crate::{LoadedSkill, Refusal, loaded, path_error, valid_pin};

/// A run-private directory and its independent bundle digest from the owner profile.
#[derive(Clone, Copy)]
pub struct SkillRootRef<'a> {
    pub path: &'a str,
    pub bundle_sha256: &'a str,
}

impl<'a> SkillRootRef<'a> {
    pub fn slug(self) -> &'a str {
        self.path.rsplit('/').nth(1).unwrap_or("")
    }
}

pub(crate) fn load(
    guard: &WorkspaceGuard,
    source: SkillRootRef<'_>,
    slug: &str,
    filter: &ExclusionFilter,
) -> Result<(LoadedSkill, BundleSnapshot), Refusal> {
    if !valid_pin(source.bundle_sha256) {
        return Err(Refusal::MissingPin);
    }
    let mut parts = source.path.rsplit('/');
    let digest = parts.next().ok_or(Refusal::MissingPin)?;
    if digest != source.bundle_sha256 {
        return Err(Refusal::DigestMismatch);
    }
    if parts.next() != Some(slug) || !parts.next().is_some_and(valid_source) {
        return Err(Refusal::PathDenied);
    }
    guard
        .authorize(Request {
            operation: FileOperation::List,
            path: source.path.into(),
        })
        .map_err(path_error)?;
    let snapshot = guard
        .pin_read_root(source.path)
        .map_err(root_open_error)?
        .snapshot_bundle()
        .map_err(path_error)?;
    let mut prefixes = BTreeMap::new();
    let mut hasher = Sha256::new();
    hasher.update(b"HELIX-SKILL-BUNDLE\0v1\0");
    for (path, file) in snapshot.files() {
        validate_path(path, &mut prefixes)?;
        hasher.update(b"F");
        hasher.update((path.len() as u32).to_be_bytes());
        hasher.update(path.as_bytes());
        hasher.update([u8::from(file.executable)]);
        hasher.update((file.bytes.len() as u64).to_be_bytes());
        hasher.update(&file.bytes);
    }
    hasher.update(b"E");
    if format!("{:x}", hasher.finalize()) != source.bundle_sha256 {
        return Err(Refusal::DigestMismatch);
    }
    let body = &snapshot
        .files()
        .get("SKILL.md")
        .ok_or(Refusal::MissingPin)?
        .bytes;
    filter
        .check_bytes(Sink::Journal, body)
        .map_err(|_| Refusal::LoadFailed)?;
    let skill = loaded(format!("{:x}", Sha256::digest(body)), body.clone())?;
    Ok((skill, snapshot))
}

fn valid_source(source: &str) -> bool {
    source
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_lowercase)
        && source.len() <= 64
        && source
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn validate_path<'a>(
    path: &'a str,
    prefixes: &mut BTreeMap<String, &'a str>,
) -> Result<(), Refusal> {
    if !is_nfc(path) {
        return Err(Refusal::PathDenied);
    }
    for end in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
        let prefix = &path[..end];
        // The standard library covers case pairs added after the fold table.
        let folded: String = prefix
            .chars()
            .flat_map(char::to_lowercase)
            .case_fold()
            .collect();
        if *prefixes.entry(folded).or_insert(prefix) != prefix {
            return Err(Refusal::PathDenied);
        }
    }
    Ok(())
}

fn root_open_error(error: GuardRefusal) -> Refusal {
    match error {
        GuardRefusal::NotFound => Refusal::RootMissing,
        _ => path_error(error),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use nuvo_guard::Rule;

    use super::*;

    #[test]
    fn missing_child_after_root_open_is_a_load_failure() {
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let workspace = temp.path().canonicalize().unwrap();
        let bundle = workspace.join("bundle");
        fs::create_dir(&bundle).unwrap();
        let child = bundle.join("SKILL.md");
        fs::write(&child, b"# Skill\n").unwrap();

        let guard = WorkspaceGuard::open(&workspace, &[Rule::Tree("bundle")], &[], &[]).unwrap();
        let root = guard.pin_read_root("bundle").unwrap();
        assert_eq!(root.snapshot("SKILL.md").unwrap(), b"# Skill\n");
        fs::remove_file(child).unwrap();

        // Exercise the error as seen while reading a child of an open root.
        let missing_child = root.snapshot("SKILL.md").unwrap_err();
        assert_eq!(missing_child, GuardRefusal::NotFound);
        assert!(guard.pin_read_root("bundle").is_ok());
        assert_eq!(path_error(missing_child), Refusal::LoadFailed);
    }
}
