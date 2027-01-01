// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

#![allow(
    clippy::disallowed_methods,
    reason = "integration tests start fixture programs"
)]

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

#[test]
fn binary_dispatches_version_acp_run_and_update() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let version = Command::new(binary).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        version.stdout,
        format!("nuvo {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );

    let home = tempfile::tempdir().unwrap();
    let mut acp = Command::new(binary)
        .arg("acp")
        .env_clear()
        .env("NUVO_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    acp.stdin
        .take()
        .unwrap()
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n")
        .unwrap();
    let acp = acp.wait_with_output().unwrap();
    assert!(acp.status.success());
    let frame: serde_json::Value = serde_json::from_slice(&acp.stdout).unwrap();
    assert_eq!(frame["result"]["protocolVersion"], 1);

    let run = Command::new(binary)
        .args(["run", "--help"])
        .output()
        .unwrap();
    assert!(run.status.success());
    assert!(run.stdout.starts_with(b"Usage: nuvo run --order "));
    assert!(run.stderr.is_empty());

    let (_root, program) = private_install();
    let update = Command::new(program)
        .args(["update", "--check", "--back", "--json"])
        .output()
        .unwrap();
    assert_eq!(update.status.code(), Some(1));
    assert!(update.stderr.is_empty());
    let reply: serde_json::Value = serde_json::from_slice(&update.stdout).unwrap();
    assert_eq!(
        reply["output"],
        "Use either --check, --back or --file with nuvo update."
    );
}

#[test]
fn old_commands_get_the_usage_text() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let folder = tempfile::tempdir().unwrap();
    let invoke = |args: &[&str]| {
        Command::new(binary)
            .args(args)
            .current_dir(folder.path())
            .output()
            .unwrap()
    };
    let usage = invoke(&[]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stderr.starts_with(b"Usage: nuvo "));
    let text = String::from_utf8_lossy(&usage.stderr);
    for removed in ["rpc", "stop", "doctor", "--task", "--row", "--config"] {
        assert!(!text.split_ascii_whitespace().any(|word| word == removed));
    }
    for args in [
        &["rpc"][..],
        &["stop", "--run", "x"],
        &["doctor", "--config", "x"],
        &["run", "--task", "x"],
        &["run", "--row", "x", "--once"],
        &["run", "--config", "x"],
    ] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        // A wrong `nuvo run` line says first what is wrong; the usage stays readable behind it.
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.ends_with(&*text), "{args:?}: {stderr}");
        assert!(
            stderr.starts_with("Usage: nuvo ") || stderr.lines().count() == 2,
            "{args:?}: {stderr}"
        );
    }
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
}

#[test]
fn a_wrong_run_command_line_says_what_is_wrong_before_the_usage() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let folder = tempfile::tempdir().unwrap();
    const RUN_USAGE: &str = "Usage: nuvo run --order FILE --result FILE --minutes N";
    const NUVO_USAGE: &str = "Usage: nuvo --help | --version | acp | run ";
    // The sentence comes first, the usage stays readable behind it. A line that begins with an
    // option of the run ends as an order that did not start (exit 3, one JSON line); a line that
    // does not is a wrong call of nuvo (exit 2, nothing on standard output).
    for (args, code, sentence, usage, json) in [
        (
            &["run", "--order"][..],
            3,
            "The option --order needs a value.",
            RUN_USAGE,
            true,
        ),
        (
            &["run", "--order", "--result", "r", "--minutes", "1"],
            3,
            "The option --order needs a value.",
            RUN_USAGE,
            true,
        ),
        (
            &[
                "run",
                "--order",
                "o",
                "--foo",
                "x",
                "--result",
                "r",
                "--minutes",
                "1",
            ],
            3,
            "NUVO does not know the option --foo.",
            RUN_USAGE,
            true,
        ),
        (
            &["run", "--foo", "x"],
            2,
            "NUVO does not know the option --foo.",
            NUVO_USAGE,
            false,
        ),
        (
            &[
                "run",
                "--order",
                "o",
                "--order",
                "p",
                "--result",
                "r",
                "--minutes",
                "1",
            ],
            3,
            "The option --order is given twice.",
            RUN_USAGE,
            true,
        ),
        (
            &["run", "--order", "o", "--result", "r", "--minutes", "soon"],
            3,
            "The option --minutes needs a number of minutes",
            RUN_USAGE,
            true,
        ),
        (
            &["run", "--order", "o", "--result", "r", "--minutes", "-1"],
            3,
            "The option --minutes needs a number of minutes",
            RUN_USAGE,
            true,
        ),
        (
            &["run", "--order", "o", "--result", "r"],
            3,
            "The option --minutes is missing.",
            RUN_USAGE,
            true,
        ),
        (
            &[
                "run",
                "--account",
                "file.json",
                "--order",
                "o",
                "--result",
                "r",
                "--minutes",
                "1",
            ],
            3,
            "The option --account takes only -",
            RUN_USAGE,
            true,
        ),
        (
            &["run"][..],
            2,
            "The option --order is missing.",
            NUVO_USAGE,
            false,
        ),
        (
            &["run", "--help", "extra"],
            2,
            "Nothing may stand behind --help.",
            NUVO_USAGE,
            false,
        ),
    ] {
        let output = Command::new(binary)
            .args(args)
            .current_dir(folder.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim_end();
        assert!(stderr.starts_with(sentence), "{args:?}: {stderr}");
        assert!(stderr.contains(usage), "{args:?}: {stderr}");
        if json {
            let stdout = String::from_utf8(output.stdout).unwrap();
            let end: serde_json::Value = serde_json::from_str(stdout.trim_end())
                .unwrap_or_else(|_| panic!("{args:?}: {stdout}"));
            assert_eq!(end["type"], "end", "{args:?}");
            assert_eq!(end["reason"], "not_started", "{args:?}");
            assert_eq!(end["message"], stderr, "{args:?}");
            assert_eq!(stdout.lines().count(), 1, "{args:?}");
        } else {
            assert!(output.stdout.is_empty(), "{args:?}");
            let (first, rest) = stderr
                .split_once('\n')
                .unwrap_or_else(|| panic!("{args:?}: {stderr}"));
            assert_eq!(first, sentence, "{args:?}");
            assert!(rest.starts_with(usage), "{args:?}: {rest}");
        }
    }
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
}

#[test]
fn every_command_prints_its_own_help_and_names_a_word_it_does_not_know() {
    let binary = env!("CARGO_BIN_EXE_nuvo");
    let invoke = |args: &[&str]| Command::new(binary).args(args).output().unwrap();
    for (command, usage) in [
        ("acp", "Usage: nuvo acp\n"),
        ("answer", "Usage: nuvo answer [--account -]\n"),
        (
            "plan",
            "Usage: nuvo plan sign-in chatgpt | models chatgpt | status chatgpt | sign-out chatgpt\n",
        ),
        (
            "update",
            "Usage: nuvo update [--check] [--back] [--file <package.tar.gz>] [--by-itself | --ask] [--json]\n",
        ),
        ("choose", "Usage: nuvo choose\n"),
    ] {
        let help = invoke(&[command, "--help"]);
        assert_eq!(help.status.code(), Some(0), "{command}");
        assert!(help.stderr.is_empty(), "{command}");
        let text = String::from_utf8(help.stdout).unwrap();
        assert!(text.starts_with(usage), "{text}");
        assert!(text.lines().all(|line| line.len() <= 100), "{text}");
    }
    for (command, word) in [
        ("acp", "--port"),
        ("answer", "--acount"),
        ("plan", "--jsn"),
        ("update", "--chek"),
        ("choose", "--table"),
    ] {
        let output = invoke(&[command, word]);
        assert_eq!(output.status.code(), Some(2), "{command} {word}");
        assert!(output.stdout.is_empty(), "{command} {word}");
        let text = String::from_utf8(output.stderr).unwrap();
        assert!(
            text.contains(&format!("nuvo {command} does not know the word `{word}`.")),
            "{text}"
        );
        assert!(text.contains(&format!("Usage: nuvo {command}")), "{text}");
    }
    // A word that is missing, or a value that does not fit.
    for (args, sentence) in [
        (&["plan"][..], "nuvo plan is missing a word."),
        (&["plan", "sign-in"], "nuvo plan is missing a word."),
        (&["answer", "--account"], "nuvo answer is missing a word."),
        (
            &["answer", "--account", "x"],
            "nuvo answer takes only - behind --account.",
        ),
        (
            &["plan", "sign-in", "openai"],
            "nuvo plan does not know word 2 after plan.",
        ),
    ] {
        let output = invoke(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(sentence),
            "{args:?}"
        );
    }
    // A port is a value and no word: this one is taken, and NUVO says so instead of refusing it.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(binary)
        .args(["plan", "sign-in", "chatgpt", "--port", &port])
        .env("HOME", home.path())
        .output()
        .unwrap();
    let text = String::from_utf8(output.stderr).unwrap();
    assert!(text.contains("could not listen for the browser"), "{text}");
    // Beside other words too, `--help` only explains.
    let mixed = invoke(&["update", "--back", "--help"]);
    assert_eq!(mixed.status.code(), Some(0));
    assert!(mixed.stderr.is_empty());
    assert!(mixed.stdout.starts_with(b"Usage: nuvo update"));
}

#[test]
fn a_key_in_the_wrong_place_is_never_repeated() {
    let long = "made-up-key-0123456789abcdef0123";
    for args in [
        &["answer", "--account", "short-key"][..],
        &["answer", "--account", long],
        &["answer", long],
        &["answer", "short-key"],
        &["plan", "sign-in", "chatgpt", "--port", long],
        &["plan", "sign-in", long],
        &["update", long],
        &["choose", long],
        &["acp", long],
        &["run", long],
        &["run", "--order", "o", long],
        &["run", "--order", "o", "short-key"],
        &["run", "--order", "o", "--account", "short-key"],
        &["run", "--order", "o", "--minutes", long],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nuvo"))
            .args(args)
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(0), "{args:?}");
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        assert!(
            !said.contains(long) && !said.contains("short-key"),
            "{said}"
        );
        assert!(said.contains("Usage: nuvo"), "{said}");
    }
}

#[cfg(target_os = "macos")]
const KOS: &str = "kos";
#[cfg(not(target_os = "macos"))]
const KOS: &str = "kos-ide";

/// It would also say the provider key, if it had been given it.
fn kos(folder: &Path, name: &str) {
    let file = folder.join(KOS);
    fs::write(
        &file,
        format!("#!/bin/sh\nprintf '{name}: %s\\n' \"$*${{NUVO_PROVIDER_KEY-}}\"\nexit 7\n"),
    )
    .unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn only_the_resolved_program_folder_decides_who_updates() {
    let (root, program) = private_install();
    let install = program.parent().unwrap();
    let link = root.path().join("nuvo");
    symlink(&program, &link).unwrap();
    kos(root.path(), "from PATH");

    let invoke_in = |folder: &Path, args: &[&str]| {
        Command::new(&link)
            .current_dir(folder)
            .env("HOME", root.path())
            .env("PATH", root.path())
            .env("NUVO_PROVIDER_KEY", " with the key")
            .arg("update")
            .args(args)
            .output()
            .unwrap()
    };
    let invoke = |args: &[&str]| invoke_in(Path::new(env!("CARGO_MANIFEST_DIR")), args);
    let output = invoke(&["--back", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let (code, sentence) = if cfg!(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
    )) {
        ("no_earlier", "There is no earlier NUVO on this computer.")
    } else {
        ("failed", "There is no NUVO package for this system.")
    };
    assert_eq!(
        reply,
        serde_json::json!({"ok": false, "output": sentence, "code": code})
    );
    assert_eq!(output.stdout.split(|&byte| byte == b'\n').count(), 2);

    kos(install, "beside NUVO");
    let output = invoke(&["--check", "--json"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"beside NUVO: nuvo update --check --json\n");

    assert_eq!(invoke(&[]).stdout, b"beside NUVO: nuvo update\n");
    // A project that brings its own "KOS" and lies open does not get it started.
    assert_eq!(invoke_in(install, &[]).stdout, b"from PATH: nuvo update\n");

    fs::remove_file(install.join(KOS)).unwrap();
    fs::write(install.join(".lease"), "").unwrap();
    let output = invoke(&["--back", "--json"]);
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(output.stdout, b"from PATH: nuvo update --back --json\n");

    let unknown = invoke(&["--from", "elsewhere"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(unknown.stdout.is_empty());
}

fn private_install() -> (tempfile::TempDir, PathBuf) {
    let binary = Path::new(env!("CARGO_BIN_EXE_nuvo"));
    let root = tempfile::tempdir_in(binary.parent().unwrap()).unwrap();
    let install = root.path().join("install");
    fs::create_dir(&install).unwrap();
    let program = install.join("renamed-nuvo");
    fs::hard_link(binary, &program).unwrap();
    (root, program)
}

#[test]
fn a_package_whose_list_does_not_hold_up_changes_nothing() {
    let (root, program) = private_install();
    let packages = root.path().join("packages");
    fs::create_dir(&packages).unwrap();
    fs::write(
        packages.join("SHA256SUMS"),
        "0  nuvo-0.1.0-x86_64-linux.tar.gz\n",
    )
    .unwrap();
    fs::write(packages.join("SHA256SUMS.sig"), "not a signature\n").unwrap();
    let file = packages.join("nuvo-0.1.0-x86_64-linux.tar.gz");
    fs::write(&file, b"nothing").unwrap();
    let inode = program.metadata().unwrap().ino();
    let output = Command::new(&program)
        .args(["update", "--file"])
        .arg(&file)
        .args(["--json"])
        .env("HOME", root.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["code"], "not_genuine", "{reply}");
    assert_eq!(program.metadata().unwrap().ino(), inode);
    assert!(!root.path().join(".local/share/nuvo/0.1.0").exists());

    // --file says what it needs when no path follows it.
    let output = Command::new(&program)
        .args(["update", "--file"])
        .env("HOME", root.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let said = String::from_utf8(output.stdout).unwrap();
    assert!(said.contains("Use --file with the path"), "{said}");
}

/// The signature of the release is checked after the download, so any way there will do.
#[test]
fn an_update_goes_through_the_proxy_of_the_computer() {
    use std::io::{BufRead, BufReader};

    let (root, program) = private_install();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", proxy.local_addr().unwrap());
    let (note, asked) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for stream in proxy.incoming() {
            let mut stream = stream.unwrap();
            let mut first = String::new();
            BufReader::new(&stream).read_line(&mut first).unwrap();
            let _ = note.send(first);
            let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n");
        }
    });
    let output = Command::new(&program)
        .args(["update", "--check", "--json"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root.path())
        .env("HTTPS_PROXY", &address)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(said.contains("no_connection"), "{said}");
    let first = asked.try_recv();
    assert_eq!(first.as_deref(), Ok("CONNECT github.com:443 HTTP/1.1\r\n"));
}

#[test]
fn a_home_that_is_reached_through_a_link_has_its_place() {
    let (root, program) = private_install();
    let real = root.path().join("real-home");
    fs::create_dir(&real).unwrap();
    let home = root.path().join("home");
    symlink(&real, &home).unwrap();
    let output = Command::new(&program)
        .args(["update", "--back", "--json"])
        .env("HOME", &home)
        .env_remove("NUVO_HOME")
        .output()
        .unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(reply["code"], "not_writable", "{reply}");
}
