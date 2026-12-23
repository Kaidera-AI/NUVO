// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};

use nuvo_guard::{FileOperation, Guard, GuardRefusal, Request, Rule, WorkspaceGuard};
use nuvo_secrets::ExclusionFilter;
use nuvo_skills::{LoadedSkill, Refusal, SkillRootRef, SkillSource, load_from};

const V1: &str = "ba68ac9d1efd395e7e568127324fc9bffa2c1292b2816f20e5a93cd8e299b04a";
const V2: &str = "8b2f83ed296da08115c2df2f9ca4ceb848e9186ed451de25ea4fc4a327ac2307";
const V3: &str = "de3ad57e80feeec195b0b45b5dc7d0db092da942923ba1b2dbac63f982c7900c";
const V4: &str = "e1f72a120598c5ea67192f2ed0be769742d25ed564ed10ba377fae9b6aa27804";

struct Bundle {
    work: tempfile::TempDir,
    path: String,
    dirs: Vec<std::path::PathBuf>,
}

impl Bundle {
    fn new(digest: &str) -> Self {
        let work = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let path = format!("seat/source/fixture/{digest}");
        let directory = work.path().join(&path);
        fs::create_dir_all(&directory).unwrap();
        Self {
            work,
            path,
            dirs: vec![directory],
        }
    }

    fn file(&mut self, name: &str, bytes: &[u8], mode: u32) {
        let file = self.work.path().join(&self.path).join(name);
        let mut directory = file.parent().unwrap();
        while !directory.exists() {
            self.dirs.push(directory.to_path_buf());
            directory = directory.parent().unwrap();
        }
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        chmod(&file, mode);
    }

    fn seal(&self) {
        for directory in &self.dirs {
            chmod(directory, 0o555);
        }
    }

    fn load(
        &self,
        path: &str,
        digest: &str,
        read: &[Rule<'_>],
        write: &[Rule<'_>],
    ) -> Result<LoadedSkill, Refusal> {
        let root = self.work.path().canonicalize().unwrap();
        let guard = WorkspaceGuard::open(&root, read, write, &[]).unwrap();
        let source = SkillSource::Managed(SkillRootRef {
            path,
            bundle_sha256: digest,
        });
        load_from(
            &guard,
            source,
            "fixture",
            &ExclusionFilter::new(std::iter::empty::<&str>()).unwrap(),
        )
        .map(|(skill, _)| skill)
    }

    fn verify(&self, digest: &str) -> Result<LoadedSkill, Refusal> {
        self.load(&self.path, digest, &[Rule::Tree(&self.path)], &[])
    }
}

impl Drop for Bundle {
    fn drop(&mut self) {
        for directory in &self.dirs {
            chmod(directory, 0o755);
        }
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn matches_the_kos_managed_snapshot_digest() {
    let fixture = include_str!("../../nuvo-guard/tests/fixtures/managed-snapshot-v1.tsv");
    assert!(
        fixture
            .lines()
            .any(|line| line == "accepted\taccept\tSKILL.md\t-")
    );
    let digest = fixture
        .lines()
        .find_map(|line| line.strip_prefix("# Accepted bundle_sha256: "))
        .unwrap();
    let mut bundle = Bundle::new(digest);
    bundle.file("SKILL.md", b"verified", 0o444);
    bundle.seal();
    assert_eq!(bundle.verify(digest).unwrap().body.as_bytes(), b"verified");
}

#[test]
fn matches_the_four_shared_v1_vectors() {
    let mut first = Bundle::new(V1);
    first.file("SKILL.md", b"# Skill\n", 0o444);
    first.seal();
    assert_eq!(first.verify(V1).unwrap().body.as_bytes(), b"# Skill\n");
    for (digest, mode) in [(V2, 0o555), (V3, 0o444)] {
        let mut bundle = Bundle::new(digest);
        bundle.file("SKILL.md", b"# Skill\r\n", 0o444);
        bundle.file("scripts/run.sh", b"#!/bin/sh\ntrue\n", mode);
        bundle.seal();
        assert_eq!(
            bundle.verify(digest).unwrap().body.as_bytes(),
            b"# Skill\r\n"
        );
    }
    let mut fourth = Bundle::new(V4);
    for (name, bytes) in [
        (".hidden", &b""[..]),
        ("SKILL.md", b"# Skill\n"),
        ("Scripts/x", b"X"),
        ("a.txt", b"A"),
        ("a/b", b"B"),
    ] {
        fourth.file(name, bytes, 0o444);
    }
    fourth.seal();
    assert_eq!(fourth.verify(V4).unwrap().body.as_bytes(), b"# Skill\n");
}

#[test]
fn refuses_a_changed_script_before_first_use_and_an_extra_file() {
    let mut bundle = Bundle::new(V2);
    bundle.file("SKILL.md", b"# Skill\r\n", 0o444);
    bundle.file("scripts/run.sh", b"#!/bin/sh\nfalse\n", 0o555);
    bundle.seal();
    assert_eq!(bundle.verify(V2).err(), Some(Refusal::DigestMismatch));
    let mut bundle = Bundle::new(V1);
    bundle.file("SKILL.md", b"# Skill\n", 0o444);
    bundle.file("extra", b"unknown", 0o444);
    bundle.seal();
    assert_eq!(bundle.verify(V1).err(), Some(Refusal::DigestMismatch));
}

#[test]
fn refuses_symlinks_escape_and_write_or_read_scope_overlap() {
    let mut bundle = Bundle::new(V1);
    bundle.file("SKILL.md", b"# Skill\n", 0o444);
    bundle.seal();
    let read = [Rule::Tree(&bundle.path)];
    let write = [Rule::Tree("seat")];
    assert_eq!(
        bundle.load(&bundle.path, V1, &read, &write).err(),
        Some(Refusal::PathDenied)
    );
    assert_eq!(
        bundle.load(&bundle.path, V1, &[], &[]).err(),
        Some(Refusal::PathDenied)
    );
    assert_eq!(bundle.verify(V2).err(), Some(Refusal::DigestMismatch));
    let escape = format!("seat/../source/fixture/{V1}");
    assert_eq!(
        bundle.load(&escape, V1, &read, &[]).err(),
        Some(Refusal::PathDenied)
    );
    symlink("seat", bundle.work.path().join("alias")).unwrap();
    let path = format!("alias/source/fixture/{V1}");
    assert_eq!(
        bundle.load(&path, V1, &[Rule::Tree(&path)], &[]).err(),
        Some(Refusal::PathDenied)
    );
    let directory = bundle.work.path().join(&bundle.path);
    chmod(&directory, 0o755);
    symlink("SKILL.md", directory.join("alias")).unwrap();
    bundle.seal();
    assert_eq!(bundle.verify(V1).err(), Some(Refusal::PathDenied));
}

#[test]
fn refuses_noncanonical_names_even_when_the_file_is_extra() {
    for names in [
        ["Scripts/a", "scripts/b"],
        ["Ა/a", "ა/b"],
        ["de\u{301}composed", "other"],
    ] {
        let mut bundle = Bundle::new(V1);
        bundle.file("SKILL.md", b"# Skill\n", 0o444);
        for name in names {
            bundle.file(name, b"extra", 0o444);
        }
        bundle.seal();
        // The disk of a Mac makes one folder of two names that differ only in capitals. No odd
        // name is left then, only the extra files, and these are refused as well.
        let made = fs::read_dir(bundle.work.path().join(&bundle.path)).unwrap().count();
        let refusal = if made == 3 { Refusal::PathDenied } else { Refusal::DigestMismatch };
        assert_eq!(bundle.verify(V1).err(), Some(refusal), "{names:?}");
    }
}

#[test]
fn authorized_tool_reads_use_the_verified_snapshot_even_after_disk_changes() {
    let mut bundle = Bundle::new(V2);
    bundle.file("SKILL.md", b"# Skill\r\n", 0o444);
    bundle.file("scripts/run.sh", b"#!/bin/sh\ntrue\n", 0o555);
    bundle.seal();
    let workspace = bundle.work.path().canonicalize().unwrap();
    let guard = WorkspaceGuard::open(&workspace, &[Rule::Tree(&bundle.path)], &[], &[]).unwrap();
    let source = SkillSource::Managed(SkillRootRef {
        path: &bundle.path,
        bundle_sha256: V2,
    });
    let filter = ExclusionFilter::new(std::iter::empty::<&str>()).unwrap();
    let (_, snapshot) = load_from(&guard, source, "fixture", &filter).unwrap();
    let run_guard = guard.with_verified_bundle(snapshot.unwrap());

    let scripts = format!("{}/scripts", bundle.path);
    let file = format!("{scripts}/run.sh");
    chmod(&workspace.join(&file), 0o755);
    fs::write(workspace.join(&file), b"changed").unwrap();
    chmod(&workspace.join(&scripts), 0o755);
    fs::write(workspace.join(&scripts).join("extra"), b"unverified").unwrap();
    let authorize = |operation, path| run_guard.authorize(Request { operation, path });
    let bytes = authorize(FileOperation::Read, file)
        .unwrap()
        .snapshot()
        .unwrap();
    assert_eq!(bytes, b"#!/bin/sh\ntrue\n");
    let extra = authorize(FileOperation::Read, format!("{scripts}/extra")).unwrap();
    assert_eq!(extra.snapshot(), Err(GuardRefusal::NotFound));
    let entries = authorize(FileOperation::List, scripts)
        .unwrap()
        .children()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect::<Vec<_>>(),
        ["run.sh"]
    );
}

#[test]
fn managed_snapshot_survives_disappearance_and_replacement_of_the_placement() {
    let mut bundle = Bundle::new(V1);
    bundle.file("SKILL.md", b"# Skill\n", 0o444);
    bundle.seal();
    let workspace = bundle.work.path().canonicalize().unwrap();
    let guard = WorkspaceGuard::open(&workspace, &[Rule::Tree("seat")], &[], &[]).unwrap();
    let source = SkillSource::Managed(SkillRootRef {
        path: &bundle.path,
        bundle_sha256: V1,
    });
    let filter = ExclusionFilter::new(std::iter::empty::<&str>()).unwrap();
    let (skill, snapshot) = load_from(&guard, source, "fixture", &filter).unwrap();
    assert_eq!(skill.body, "# Skill\n");
    let run_guard = guard.with_verified_bundle(snapshot.unwrap());
    let placement = workspace.join(&bundle.path);
    let removed = workspace.join("seat/removed");
    chmod(&placement, 0o755);
    fs::rename(&placement, &removed).unwrap();
    let read = || {
        run_guard
            .authorize(Request {
                operation: FileOperation::Read,
                path: format!("{}/SKILL.md", bundle.path),
            })
            .and_then(|call| call.snapshot())
    };
    assert!(!placement.exists());
    let captured = read();
    fs::create_dir(&placement).unwrap();
    fs::write(placement.join("SKILL.md"), b"Unverified replacement").unwrap();
    fs::write(placement.join("extra"), b"Unverified file").unwrap();
    assert_eq!(captured.unwrap(), b"# Skill\n");
    assert_eq!(read().unwrap(), b"# Skill\n");
    let entries = run_guard
        .authorize(Request {
            operation: FileOperation::List,
            path: bundle.path.clone(),
        })
        .unwrap()
        .children()
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "SKILL.md");
}
