// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};

#[test]
fn binary_dispatches_version_run_rpc_and_doctor() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let version = Command::new(binary).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        version.stdout,
        format!("nuvo {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );

    let run = Command::new(binary)
        .args(["run", "--bad-option"])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(2));
    assert_eq!(run.stderr, b"invalid_arguments\n");

    let mut rpc = Command::new(binary)
        .arg("rpc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    rpc.stdin.take().unwrap().write_all(b"{\n").unwrap();
    let rpc = rpc.wait_with_output().unwrap();
    assert_eq!(rpc.status.code(), Some(1));
    let frame: serde_json::Value = serde_json::from_slice(&rpc.stdout).unwrap();
    assert_eq!(frame["error"]["code"], -32700);

    let private = tempfile::tempdir().unwrap();
    let doctor = Command::new(binary)
        .args(["doctor", "--config"])
        .arg(private.path().join("missing-profile.json"))
        .output()
        .unwrap();
    assert_eq!(doctor.status.code(), Some(1));
    assert!(
        String::from_utf8(doctor.stdout)
            .unwrap()
            .contains("config=refused\n")
    );
}

#[test]
fn update_hands_the_words_to_kos_and_gives_back_its_answer_and_exit_code() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let place = tempfile::tempdir().unwrap();
    let name = if cfg!(target_os = "macos") {
        "kos"
    } else {
        "kos-ide"
    };
    let kos = place.path().join(name);
    fs::write(&kos, "#!/bin/sh\necho \"kos: $*\"\nexit 7\n").unwrap();
    fs::set_permissions(&kos, fs::Permissions::from_mode(0o755)).unwrap();
    let update = |words: &[&str]| {
        Command::new(binary)
            .arg("update")
            .args(words)
            .env("PATH", place.path())
            .output()
            .unwrap()
    };

    let back = update(&["--back", "--json"]);
    assert_eq!(back.stdout, b"kos: nuvo update --back --json\n");
    assert_eq!(back.status.code(), Some(7));
    assert_eq!(update(&[]).stdout, b"kos: nuvo update\n");

    let unknown = update(&["--from", "elsewhere"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(unknown.stdout.is_empty());
}
