// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

use nuvo_guard::{Effect, EffectGate, GuardRefusal, Rule, WorkspaceGuard};
use nuvo_tools::{Evidence, EvidenceRefusal, FileToolError, Output, TOOL_NAMES, Tool, Tools};

#[derive(Default)]
struct Proof {
    paths: usize,
    admissions: usize,
    intents: usize,
    confirmations: usize,
    omit_input: bool,
    refuse_intent: bool,
    replace_input: bool,
    swap: Option<(PathBuf, PathBuf)>,
}

impl EffectGate for Proof {
    fn commit_effect(&mut self, _: &Effect) -> bool {
        self.intents += 1;
        if let Some((path, destination)) = self.swap.take() {
            fs::rename(&path, path.with_extension("original")).unwrap();
            symlink(destination, path).unwrap();
        }
        !self.refuse_intent
    }

    fn confirm_effect(&mut self, _: &Effect) -> bool {
        self.confirmations += 1;
        true
    }
}

impl Evidence for Proof {
    fn verify_path(&mut self, _: &str) -> Result<(), EvidenceRefusal> {
        self.paths += 1;
        Ok(())
    }

    fn filter_and_admit(&mut self, _: &str, contents: &[u8]) -> Result<Vec<u8>, EvidenceRefusal> {
        if self.omit_input {
            return Err(EvidenceRefusal);
        }
        self.admissions += 1;
        if self.replace_input {
            return Ok(b"filtered".to_vec());
        }
        Ok(contents.to_vec())
    }
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap().join("repo");
    fs::create_dir(&root).unwrap();
    (directory, root)
}

fn scoped(root: &Path, reads: &[Rule<'_>], writes: &[Rule<'_>]) -> WorkspaceGuard {
    WorkspaceGuard::open(
        root,
        reads,
        writes,
        &[Rule::File("private/worker-material")],
    )
    .unwrap()
}

#[test]
fn tool_surface_has_exactly_the_five_in_process_operations() {
    assert_eq!(TOOL_NAMES, ["read", "list", "grep", "write", "edit"]);
}

#[test]
fn scoped_read_list_grep_write_and_edit_use_evidence() {
    let (_temporary, root) = fixture();
    fs::create_dir(root.join("docs")).unwrap();
    fs::write(root.join("docs/story"), "first\nsecond\n").unwrap();
    let guard = scoped(&root, &[Rule::Tree("docs")], &[Rule::Tree("docs")]);
    let mut tools = Tools::new(Proof::default());

    assert_eq!(
        tools.run(&guard, "docs/story", Tool::Read).unwrap(),
        Output::Read(b"first\nsecond\n".to_vec())
    );
    assert!(
        matches!(tools.run(&guard, "docs", Tool::List).unwrap(), Output::List(entries) if entries.len() == 1 && entries[0].name == "story")
    );
    assert!(
        matches!(tools.run(&guard, "docs/story", Tool::Grep { needle: "second".into() }).unwrap(),
        Output::Grep(hits) if hits.len() == 1 && hits[0].line == 2 && hits[0].text == "second")
    );
    assert!(
        matches!(tools.run(&guard, "docs/story", Tool::Edit { old: "second".into(), new: "changed".into() }).unwrap(),
        Output::Write(effect) if effect.previous.is_some())
    );
    assert!(
        matches!(tools.run(&guard, "docs/new", Tool::Write { bytes: b"new".to_vec() }).unwrap(),
        Output::Write(effect) if effect.previous.is_none())
    );
    assert_eq!(
        fs::read(root.join("docs/story")).unwrap(),
        b"first\nchanged\n"
    );
    assert_eq!(fs::read(root.join("docs/new")).unwrap(), b"new");
    let proof = tools.into_evidence();
    assert_eq!(
        (proof.admissions, proof.intents, proof.confirmations),
        (3, 2, 2)
    );
}

#[test]
fn denied_scope_and_credential_floor_apply_before_effects() {
    let (_temporary, root) = fixture();
    for path in [
        ".env",
        ".ENV.local",
        ".ssh/config",
        ".aws/credentials",
        ".config/gcloud/state",
        ".codex/state",
        "private/worker-material",
    ] {
        fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        fs::write(root.join(path), b"fixture").unwrap();
    }
    let all = [Rule::Tree(".")];
    let guard = scoped(&root, &all, &all);
    let mut tools = Tools::new(Proof::default());
    for path in [
        ".env",
        ".ENV.local",
        ".ssh/config",
        ".aws/credentials",
        ".config/gcloud/state",
        ".codex/state",
        "private/worker-material",
    ] {
        assert_eq!(
            tools.run(&guard, path, Tool::Read),
            Err(FileToolError::Guard(GuardRefusal::CredentialPath))
        );
        assert_eq!(
            tools.run(
                &guard,
                path,
                Tool::Write {
                    bytes: b"after".to_vec()
                }
            ),
            Err(FileToolError::Guard(GuardRefusal::CredentialPath))
        );
        assert_eq!(fs::read(root.join(path)).unwrap(), b"fixture");
    }
    for path in [
        "../other",
        "/other",
        "./relative",
        "one//two",
        "one/../../other",
        "a\\b",
    ] {
        assert_eq!(
            tools.run(&guard, path, Tool::Read),
            Err(FileToolError::Guard(GuardRefusal::PathEscape))
        );
    }
    let read_only = scoped(&root, &all, &[]);
    assert_eq!(
        tools.run(&read_only, "new", Tool::Write { bytes: vec![1] }),
        Err(FileToolError::Guard(GuardRefusal::PathOutOfScope))
    );
    assert!(!root.join("new").exists());
    let proof = tools.into_evidence();
    assert_eq!(
        (
            proof.paths,
            proof.admissions,
            proof.intents,
            proof.confirmations
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn root_list_hides_protected_and_unverifiable_children() {
    let (temporary, root) = fixture();
    fs::write(temporary.path().join("outside"), b"canary").unwrap();
    fs::write(root.join(".env"), b"fixture").unwrap();
    fs::write(root.join("visible"), b"story").unwrap();
    symlink(temporary.path().join("outside"), root.join("link")).unwrap();
    fs::hard_link(temporary.path().join("outside"), root.join("alias")).unwrap();
    let all = [Rule::Tree(".")];
    let guard = scoped(&root, &all, &all);
    let mut tools = Tools::new(Proof::default());
    assert!(
        matches!(tools.run(&guard, ".", Tool::List), Ok(Output::List(entries))
        if entries.len() == 1 && entries[0].name == "visible")
    );
    assert_eq!(
        tools.run(&guard, "alias", Tool::Read),
        Err(FileToolError::Guard(GuardRefusal::GuardDenied))
    );
}

#[test]
fn final_symlink_inserted_after_authorization_is_refused() {
    let (temporary, root) = fixture();
    fs::write(root.join("article"), b"inside").unwrap();
    let outside = temporary.path().join("outside");
    fs::write(&outside, b"outside").unwrap();
    let all = [Rule::Tree(".")];
    let guard = scoped(&root, &all, &all);
    let mut tools = Tools::new(Proof::default());
    let call = Tool::Read.authorize(&guard, "article").unwrap();
    fs::rename(root.join("article"), root.join("saved")).unwrap();
    symlink(&outside, root.join("article")).unwrap();
    assert!(matches!(
        tools.invoke_authorized(call),
        Err(FileToolError::Guard(GuardRefusal::PathEscape))
    ));
    assert_eq!(tools.into_evidence().admissions, 0);
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
}

#[test]
fn parent_swap_during_effect_admission_leaves_both_targets_intact() {
    let (temporary, root) = fixture();
    let inside = root.join("docs");
    let outside = temporary.path().join("outside");
    fs::create_dir(&inside).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(inside.join("article"), b"inside").unwrap();
    fs::write(outside.join("article"), b"outside").unwrap();
    let all = [Rule::Tree(".")];
    let guard = scoped(&root, &all, &all);
    let mut tools = Tools::new(Proof {
        swap: Some((inside.clone(), outside.clone())),
        ..Proof::default()
    });

    assert!(matches!(
        tools.run(
            &guard,
            "docs/article",
            Tool::Write {
                bytes: b"after".to_vec()
            }
        ),
        Err(FileToolError::Guard(GuardRefusal::PathChanged))
    ));
    assert_eq!(
        fs::read(inside.with_extension("original").join("article")).unwrap(),
        b"inside"
    );
    assert_eq!(fs::read(outside.join("article")).unwrap(), b"outside");
    let proof = tools.into_evidence();
    assert_eq!((proof.intents, proof.confirmations), (1, 0));
}

#[test]
fn mutation_requires_unchanged_filtered_preimage_and_durable_intent() {
    let (_temporary, root) = fixture();
    fs::write(root.join("article"), b"original").unwrap();
    let all = [Rule::Tree(".")];
    let guard = scoped(&root, &all, &all);
    for proof in [
        Proof {
            replace_input: true,
            ..Proof::default()
        },
        Proof {
            omit_input: true,
            ..Proof::default()
        },
    ] {
        let mut tools = Tools::new(proof);
        assert_eq!(
            tools.run(
                &guard,
                "article",
                Tool::Edit {
                    old: "original".into(),
                    new: "changed".into()
                }
            ),
            Err(FileToolError::Evidence)
        );
        assert_eq!(tools.into_evidence().intents, 0);
    }
    let mut tools = Tools::new(Proof {
        refuse_intent: true,
        ..Proof::default()
    });
    assert_eq!(
        tools.run(
            &guard,
            "article",
            Tool::Write {
                bytes: b"after".to_vec()
            }
        ),
        Err(FileToolError::Guard(GuardRefusal::EffectNotAuthorized))
    );
    assert_eq!(fs::read(root.join("article")).unwrap(), b"original");
    assert_eq!(tools.into_evidence().confirmations, 0);
}

#[test]
fn scope_matches_components_and_edit_requires_both_grants() {
    let (_temporary, root) = fixture();
    fs::create_dir(root.join("docs")).unwrap();
    fs::create_dir(root.join("docs-extra")).unwrap();
    fs::write(root.join("docs/article"), b"original").unwrap();
    fs::write(root.join("docs-extra/article"), b"outside scope").unwrap();
    let scoped_writes = scoped(&root, &[], &[Rule::Tree("docs")]);
    let mut tools = Tools::new(Proof::default());
    assert_eq!(
        tools.run(
            &scoped_writes,
            "docs-extra/article",
            Tool::Write { bytes: vec![1] }
        ),
        Err(FileToolError::Guard(GuardRefusal::PathOutOfScope))
    );
    assert_eq!(
        tools.run(
            &scoped_writes,
            "docs/article",
            Tool::Edit {
                old: "original".into(),
                new: "after".into()
            }
        ),
        Err(FileToolError::Guard(GuardRefusal::PathOutOfScope))
    );
    let empty_scope = scoped(&root, &[], &[]);
    assert_eq!(
        tools.run(&empty_scope, "new", Tool::Write { bytes: vec![1] }),
        Err(FileToolError::Guard(GuardRefusal::PathOutOfScope))
    );
    assert_eq!(tools.into_evidence().intents, 0);
    assert_eq!(fs::read(root.join("docs/article")).unwrap(), b"original");
    assert!(!root.join("new").exists());
}

#[test]
fn writing_identical_bytes_does_not_claim_a_new_effect() {
    let (_temporary, root) = fixture();
    fs::write(root.join("one"), b"same").unwrap();
    let guard = scoped(&root, &[], &[Rule::File("one")]);
    let mut tools = Tools::new(Proof::default());
    assert!(matches!(
        tools.run(&guard, "one", Tool::Write { bytes: b"same".to_vec() }),
        Ok(Output::Write(effect)) if !effect.changed()
    ));
    let proof = tools.into_evidence();
    assert_eq!((proof.intents, proof.confirmations), (0, 0));
}
