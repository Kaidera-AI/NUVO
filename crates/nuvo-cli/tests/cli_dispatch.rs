// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::Write,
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
