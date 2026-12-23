// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

use nuvo_guard::{FileOperation, Guard, GuardRefusal, Request, Rule, WorkspaceGuard};

fn request(operation: FileOperation, path: &str) -> Request {
    Request {
        operation,
        path: path.to_owned(),
    }
}

#[test]
fn rejects_a_live_path_resolving_to_the_pinned_bundle_inode() {
    let temp = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let workspace = temp.path().canonicalize().unwrap();
    let root = workspace.join("managed");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("SKILL.md"), b"verified").unwrap();
    fs::set_permissions(root.join("SKILL.md"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    let guard = WorkspaceGuard::open(
        &workspace,
        &[Rule::Tree(".")],
        &[Rule::Tree("alternate")],
        &[],
    )
    .unwrap();
    let snapshot = guard
        .pin_read_root("managed")
        .unwrap()
        .snapshot_bundle()
        .unwrap();
    let guard = guard.with_verified_bundle(snapshot);
    let alternate = workspace.join("alternate");
    fs::rename(&root, &alternate).unwrap();
    fs::set_permissions(&alternate, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(
        alternate.join("SKILL.md"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::write(alternate.join("SKILL.md"), b"unverified").unwrap();

    let read = |path: &str| {
        guard
            .authorize(request(FileOperation::Read, path))
            .unwrap()
            .snapshot()
    };
    assert_eq!(read("managed/SKILL.md").unwrap(), b"verified");
    assert_eq!(read("alternate/SKILL.md"), Err(GuardRefusal::GuardDenied));
    assert_eq!(
        guard
            .authorize(request(FileOperation::List, "alternate"))
            .unwrap()
            .children(),
        Err(GuardRefusal::GuardDenied)
    );
    let call = guard
        .authorize(request(FileOperation::Write, "alternate/new"))
        .unwrap();
    assert!(matches!(
        call.prepare_write(),
        Err(GuardRefusal::GuardDenied)
    ));
    assert!(!alternate.join("new").exists());
}

#[test]
#[ignore = "requires provisioned case-insensitive volume; set NUVO_CASE_INSENSITIVE_FIXTURE"]
fn refuses_case_insensitive_aliases_under_broad_read_and_alternate_write_rules() {
    let root = std::env::var_os("NUVO_CASE_INSENSITIVE_FIXTURE").unwrap();
    let root = Path::new(&root);
    let managed = "Café/source/skill/bundle";
    let alias = "CAFÉ/source/skill/BUNDLE";
    let actual = fs::metadata(root.join(managed)).unwrap();
    let alternate = fs::metadata(root.join(alias)).unwrap();
    assert_eq!(
        (actual.dev(), actual.ino()),
        (alternate.dev(), alternate.ino())
    );
    let read = [Rule::Tree(".")];
    for write in [
        Rule::Tree("CAFÉ"),
        Rule::Tree(alias),
        Rule::File("CAFÉ/source/skill/BUNDLE/new"),
    ] {
        let guard = WorkspaceGuard::open(root, &read, &[write], &[]).unwrap();
        assert!(matches!(
            guard.pin_read_root(managed).unwrap().snapshot_bundle(),
            Err(GuardRefusal::GuardDenied)
        ));
    }

    let guard = WorkspaceGuard::open(root, &read, &[], &[]).unwrap();
    assert!(matches!(
        guard.pin_read_root(alias).unwrap().snapshot_bundle(),
        Err(GuardRefusal::GuardDenied)
    ));
    let snapshot = guard
        .pin_read_root(managed)
        .unwrap()
        .snapshot_bundle()
        .unwrap();
    let guard = guard.with_verified_bundle(snapshot);
    let read = |path: &str| {
        guard
            .authorize(request(FileOperation::Read, path))
            .unwrap()
            .snapshot()
    };
    assert_eq!(
        read(&format!("{managed}/SKILL.md")).unwrap(),
        b"pinned fixture\n"
    );
    assert_eq!(
        read(&format!("{alias}/SKILL.md")),
        Err(GuardRefusal::GuardDenied)
    );
    assert_eq!(read("outside/task.md").unwrap(), b"live outside\n");
    let call = guard
        .authorize(request(FileOperation::List, alias))
        .unwrap();
    assert_eq!(call.children(), Err(GuardRefusal::GuardDenied));
}
