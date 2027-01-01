// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::File,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

#[cfg(not(target_os = "linux"))]
pub fn mounted(_test: &str, _run: impl FnOnce(&Path)) {
    eprintln!("Skipping the full-disk test because it needs Linux mount namespaces.");
}

#[cfg(target_os = "linux")]
pub fn mounted(test: &str, run: impl FnOnce(&Path)) {
    use std::{env, process::Command};

    const DISK: &str = "NUVO_TEST_FULL_DISK";
    if let Some(path) = env::var_os(DISK) {
        let path = Path::new(&path);
        let mounted = Command::new("mount")
            .env("LC_ALL", "C")
            .args(["-t", "tmpfs", "-o", "size=1m,mode=0700", "tmpfs"])
            .arg(path)
            .output();
        let mounted = match mounted {
            Err(why)
                if matches!(
                    why.kind(),
                    ErrorKind::NotFound | ErrorKind::PermissionDenied
                ) =>
            {
                eprintln!("Skipping the full-disk test because this system cannot run mount.");
                return;
            }
            other => other.unwrap(),
        };
        let why = String::from_utf8_lossy(&mounted.stderr);
        if !mounted.status.success() && permission_denied(&why) {
            eprintln!(
                "Skipping the full-disk test because this system does not allow mounting a temporary filesystem."
            );
            return;
        }
        assert!(mounted.status.success(), "{why}");
        run(path);
        return;
    }
    let path = tempfile::tempdir().unwrap();
    let child = Command::new("unshare")
        .env("LC_ALL", "C")
        .args(["--user", "--map-root-user", "--mount", "--"])
        .arg(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(DISK, path.path().canonicalize().unwrap())
        .output();
    let child = match child {
        Err(why)
            if matches!(
                why.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied
            ) =>
        {
            eprintln!("Skipping the full-disk test because this system cannot run unshare.");
            return;
        }
        other => other.unwrap(),
    };
    let output = String::from_utf8_lossy(&child.stdout);
    let errors = String::from_utf8_lossy(&child.stderr);
    if !child.status.success() && errors.starts_with("unshare:") && permission_denied(&errors) {
        eprintln!(
            "Skipping the full-disk test because this system does not allow a user mount namespace."
        );
        return;
    }
    assert!(
        child.status.success() && output.contains("1 passed"),
        "{output}{errors}"
    );
    eprint!("{errors}");
}

#[cfg(target_os = "linux")]
fn permission_denied(why: &str) -> bool {
    why.contains("Operation not permitted")
        || why.to_ascii_lowercase().contains("permission denied")
}

pub fn fill(path: &Path) -> PathBuf {
    let filler = path.join("fill");
    let mut disk = File::create(&filler).unwrap();
    loop {
        if let Err(why) = disk.write_all(&[1; 4096]) {
            assert_eq!(why.kind(), ErrorKind::StorageFull);
            return filler;
        }
    }
}
