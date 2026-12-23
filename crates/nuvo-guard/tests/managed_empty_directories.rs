// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{fs, os::unix::fs::PermissionsExt};

use nuvo_guard::{GuardRefusal, Rule, WorkspaceGuard};

// KOS 645cd370512362c7197248c3189da54b11ff57a5, native/skill-bundle/tests/fixtures/managed-snapshot-v1.tsv.
const FIXTURE: &str = include_str!("fixtures/managed-snapshot-v1.tsv");

fn entries(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').filter(|entry| *entry != "-")
}

#[test]
fn managed_bundle_refuses_empty_directories() {
    let rows = FIXTURE
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 4);
    for row in rows {
        let [case, outcome, files, directories]: [&str; 4] =
            row.split('\t').collect::<Vec<_>>().try_into().unwrap();
        let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let workspace = temp.path().canonicalize().unwrap();
        let root = workspace.join("bundle");
        fs::create_dir(&root).unwrap();
        for file in entries(files) {
            assert_eq!(file, "SKILL.md", "{case}");
            let skill = root.join(file);
            fs::write(&skill, b"verified").unwrap();
            fs::set_permissions(skill, fs::Permissions::from_mode(0o444)).unwrap();
        }

        let mut read_only_dirs = vec![root.clone()];
        for directory in entries(directories) {
            let path = root.join(directory);
            fs::create_dir(&path).unwrap();
            read_only_dirs.push(path);
        }
        let guard = WorkspaceGuard::open(&workspace, &[Rule::Tree("bundle")], &[], &[]).unwrap();
        for dir in &read_only_dirs {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let snapshot = guard
            .pin_read_root("bundle")
            .and_then(|root| root.snapshot_bundle());
        for dir in &read_only_dirs {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        match outcome {
            "accept" => {
                let snapshot = snapshot.unwrap();
                assert_eq!(snapshot.files().len(), 1, "{case}");
                assert_eq!(snapshot.files()["SKILL.md"].bytes, b"verified", "{case}");
            }
            "refuse" => assert_eq!(snapshot.err(), Some(GuardRefusal::PathEscape), "{case}"),
            _ => panic!("unknown outcome {outcome} for {case}"),
        }
    }
}
