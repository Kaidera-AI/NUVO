// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use ring::{
    rand::SystemRandom,
    signature::{Ed25519KeyPair, KeyPair},
};
use sha2::{Digest, Sha256};
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::mpsc,
};

const LIST: &str = "/latest/download/SHA256SUMS";
const SIG: &str = "/latest/download/SHA256SUMS.sig";
const NEW: &str = "0.3.1";
const OLD: &str = "0.3.0";
const NEW_PROGRAM: &str = "#!/bin/sh\n[ \"$1\" = --version ] && [ -z \"${HOME+x}\" ] || exit 1\nprintf 'nuvo 0.3.1 (abcdef1)\\n'\n";
const OLD_PROGRAM: &str = "#!/bin/sh\nprintf 'nuvo 0.3.0\\n'\n";

fn platform() -> &'static str {
    PLATFORM.unwrap_or("x86_64-linux")
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("my-nuvo");
    fs::write(&program, OLD_PROGRAM).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o751)).unwrap();
    (folder, program)
}

fn keypair() -> Ed25519KeyPair {
    let key = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap()
}

fn key_blob(key: &Ed25519KeyPair) -> Vec<u8> {
    let mut blob = Vec::new();
    release::ssh_string(&mut blob, b"ssh-ed25519");
    release::ssh_string(&mut blob, key.public_key().as_ref());
    blob
}

fn pin(key: &Ed25519KeyPair) -> String {
    format!("ssh-ed25519 {}", STANDARD.encode(key_blob(key)))
}

fn sign(list: &[u8], key: &Ed25519KeyPair, namespace: &[u8]) -> Vec<u8> {
    let mut envelope = b"SSHSIG\0\0\0\x01".to_vec();
    let mut signature = Vec::new();
    let signed = key.sign(&release::signed_bytes(list, namespace));
    release::ssh_string(&mut signature, b"ssh-ed25519");
    release::ssh_string(&mut signature, signed.as_ref());
    for part in [
        key_blob(key).as_slice(),
        namespace,
        b"",
        b"sha512",
        &signature,
    ] {
        release::ssh_string(&mut envelope, part);
    }
    let mut armor = b"-----BEGIN SSH SIGNATURE-----\n".to_vec();
    for line in STANDARD.encode(envelope).as_bytes().chunks(70) {
        armor.extend(line);
        armor.push(b'\n');
    }
    armor.extend(b"-----END SSH SIGNATURE-----\n");
    armor
}

fn append(
    tar: &mut tar::Builder<GzEncoder<Vec<u8>>>,
    path: &str,
    kind: tar::EntryType,
    bytes: &[u8],
) {
    let mut header = tar::Header::new_ustar();
    // Set the raw name to exercise paths the tar builder would reject.
    header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
    header.set_entry_type(kind);
    if kind.is_symlink() {
        header.set_link_name("/somewhere/else").unwrap();
    }
    header.set_size(bytes.len() as u64);
    header.set_cksum();
    tar.append(&header, bytes).unwrap();
}

fn package(path: &str, kind: tar::EntryType, bytes: &[u8]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    append(&mut tar, "irrelevant", tar::EntryType::Symlink, b"");
    append(&mut tar, path, kind, bytes);
    tar.into_inner().unwrap().finish().unwrap()
}

fn release_package(script: &str) -> Vec<u8> {
    package(
        "nuvo-0.3.1/nuvo",
        tar::EntryType::Regular,
        script.as_bytes(),
    )
}

fn checksum(version: &str, platform: &str, package: &[u8]) -> String {
    format!(
        "{:x}  nuvo-{version}-{platform}.tar.gz\n",
        Sha256::digest(package)
    )
}

fn listener() -> Option<TcpListener> {
    match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => {
            listener.set_nonblocking(true).unwrap();
            Some(listener)
        }
        Err(err) if err.raw_os_error() == Some(libc::EPERM) => {
            eprintln!(
                "This box denies local TCP sockets (EPERM). Run this test in the start tool."
            );
            None
        }
        Err(err) => panic!("cannot open local release server: {err}"),
    }
}

fn request(listener: &TcpListener, path: &str) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut client = loop {
        match listener.accept() {
            Ok((client, _)) => break client,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => panic!("expected {path}: {err}"),
        }
    };
    client.set_nonblocking(false).unwrap(); // A Mac hands it down from the listener.
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut request = BufReader::new(&mut client);
    let mut line = String::new();
    request.read_line(&mut line).unwrap();
    assert_eq!(line, format!("GET {path} HTTP/1.1\r\n"));
    let mut user_agent = false;
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        assert!(
            !["authorization", "cookie", "referer"].contains(&name.to_ascii_lowercase().as_str())
        );
        if name.eq_ignore_ascii_case("user-agent") {
            assert_eq!(value.trim(), "nuvo");
            user_agent = true;
        }
    }
    assert!(user_agent);
    client
}

fn respond(mut client: TcpStream, bytes: &[u8]) {
    write!(
        client,
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
        bytes.len()
    )
    .unwrap();
    client.write_all(bytes).unwrap();
}

fn from_server(
    listener: TcpListener,
    program: &Path,
    action: Action,
    list: Vec<u8>,
    signature: Vec<u8>,
    package: Option<Vec<u8>>,
    key: &str,
) -> Answer {
    let url = format!("http://{}", listener.local_addr().unwrap());
    // A pair that does not fit is fetched a second time.
    let rounds = 2 - usize::from(release::verify(&list, &signature, key).is_some());
    let server = thread::spawn(move || {
        for _ in 0..rounds {
            respond(request(&listener, LIST), &list);
            respond(request(&listener, SIG), &signature);
        }
        if let Some(package) = package {
            let platform = platform();
            let path = format!("/download/v{NEW}/nuvo-{NEW}-{platform}.tar.gz");
            respond(request(&listener, &path), &package);
        }
        listener
    });
    let answer = run(program, action, &url, key).unwrap_or_else(Error::answer);
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    answer
}

#[test]
fn update_and_back_use_the_release_and_the_programs_own_name() {
    let Some(listener) = listener() else {
        return;
    };
    let (folder, program) = fixture();
    fs::write(folder.path().join("my-nuvo.update-new"), b"interrupted").unwrap();
    fs::write(folder.path().join("my-nuvo.update-old"), b"interrupted").unwrap();
    fs::write(folder.path().join("my-nuvo.before"), b"outdated backup").unwrap();
    let key = keypair();
    let package = release_package(NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    let answer = from_server(
        listener,
        &program,
        Action::Install,
        list,
        signature,
        Some(package),
        &pin(&key),
    );
    assert_eq!(answer.code, "updated");
    assert_eq!(
        answer.output,
        "NUVO 0.3.1 is installed. An open chat goes on with 0.3.0."
    );
    assert_eq!(fs::read_to_string(&program).unwrap(), NEW_PROGRAM);
    assert_eq!(
        program.metadata().unwrap().permissions().mode() & 0o777,
        0o751
    );
    let before = folder.path().join("my-nuvo.before");
    assert_eq!(fs::read_to_string(&before).unwrap(), OLD_PROGRAM);
    for suffix in ["my-nuvo.update-new", "my-nuvo.update-old", "irrelevant"] {
        assert!(!folder.path().join(suffix).exists());
    }

    let answer = run(&program, Action::Back, "", "").unwrap();
    assert_eq!(answer.code, "back");
    assert_eq!(
        answer.output,
        "NUVO 0.3.0 runs again. `nuvo update --back` leads back to 0.3.1."
    );
    assert_eq!(fs::read_to_string(&program).unwrap(), OLD_PROGRAM);
    assert_eq!(fs::read_to_string(before).unwrap(), NEW_PROGRAM);
    assert_eq!(run(&program, Action::Back, "", "").unwrap().code, "back");
    assert_eq!(fs::read_to_string(&program).unwrap(), NEW_PROGRAM);
}

#[test]
fn checks_use_the_signed_list_without_requesting_a_package() {
    for (version, code) in [(NEW, "available"), (OLD, "newest"), ("0.2.9", "newest")] {
        let Some(listener) = listener() else {
            return;
        };
        let (folder, program) = fixture();
        // Who has the newest NUVO learns that also where only an administrator may change it.
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let key = keypair();
        let list = checksum(version, platform(), b"").into_bytes();
        let signature = sign(&list, &key, b"nuvo-release");
        let action = if version == NEW {
            Action::Check
        } else {
            Action::Install
        };
        let answer = from_server(
            listener,
            &program,
            action,
            list,
            signature,
            None,
            &pin(&key),
        );
        fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(answer.code, code);
        if version == NEW {
            assert_eq!(
                answer.output,
                "NUVO 0.3.1 is there. Get it with: nuvo update"
            );
        } else {
            assert_eq!(answer.output, "NUVO 0.3.0 is the newest.");
        }
        assert_eq!(fs::read_to_string(program).unwrap(), OLD_PROGRAM);
    }
}

#[test]
fn authenticated_release_errors_and_bad_packages_are_distinct() {
    let key = keypair();
    let other = keypair();
    let good = checksum(NEW, platform(), b"right package");
    let version_conflict = format!("{good}{}", checksum(OLD, "other-system", b""));
    let other_system = checksum(NEW, "other-system", b"");
    let duplicate = format!("{good}{good}");
    for (list, signed, signer, namespace, package, code) in [
        (
            &good,
            &good,
            &other,
            b"nuvo-release".as_slice(),
            None,
            "not_genuine",
        ),
        (
            &good,
            &good,
            &key,
            b"another-namespace".as_slice(),
            None,
            "not_genuine",
        ),
        (
            &other_system,
            &good,
            &key,
            b"nuvo-release",
            None,
            "not_genuine",
        ),
        (
            &version_conflict,
            &version_conflict,
            &key,
            b"nuvo-release",
            None,
            "not_genuine",
        ),
        (
            &other_system,
            &other_system,
            &key,
            b"nuvo-release",
            None,
            "failed",
        ),
        (
            &duplicate,
            &duplicate,
            &key,
            b"nuvo-release",
            None,
            "not_genuine",
        ),
        (
            &good,
            &good,
            &key,
            b"nuvo-release",
            Some(b"changed package".to_vec()),
            "not_genuine",
        ),
    ] {
        let Some(listener) = listener() else {
            return;
        };
        let (_folder, program) = fixture();
        let signature = sign(signed.as_bytes(), signer, namespace);
        let answer = from_server(
            listener,
            &program,
            Action::Install,
            list.as_bytes().to_vec(),
            signature,
            package,
            &pin(&key),
        );
        assert_eq!(answer.code, code);
        if code == "failed" {
            assert_eq!(answer.output, "There is no NUVO package for this system.");
        }
        assert_eq!(fs::read_to_string(program).unwrap(), OLD_PROGRAM);
    }
}

#[test]
fn authenticates_the_raw_list_with_the_pinned_key_and_namespace() {
    let key = keypair();
    let pin = pin(&key);
    let list = b"raw list\n";
    let good = sign(list, &key, b"nuvo-release");
    assert_eq!(release::verify(list, &good, &pin), Some(()));
    assert_eq!(release::verify(b"raw list\r\n", &good, &pin), None);
    assert_eq!(
        release::verify(list, &sign(list, &keypair(), b"nuvo-release"), &pin),
        None
    );
    assert_eq!(
        release::verify(list, &sign(list, &key, b"other"), &pin),
        None
    );
}

#[test]
fn accepts_ssh_keygen_signatures() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("SHA256SUMS");
    let key = folder.path().join("signing");
    let data = b"arbitrary raw bytes\n";
    fs::write(&file, data).unwrap();
    let output = match Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(&key)
        .output()
    {
        Ok(output) => output,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => panic!("{err}"),
    };
    assert!(output.status.success(), "{:?}", output.stderr);
    let public = fs::read_to_string(key.with_extension("pub")).unwrap();
    let signed = |purpose: &str| {
        let _ = fs::remove_file(file.with_extension("sig"));
        let output = Command::new("ssh-keygen")
            .args(["-Y", "sign", "-n", purpose, "-f"])
            .arg(&key)
            .arg(&file)
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        fs::read(file.with_extension("sig")).unwrap()
    };
    let signature = signed("nuvo-release");
    assert_eq!(release::verify(data, &signature, &public), Some(()));
    assert_eq!(
        release::verify(b"another list\n", &signature, &public),
        None
    );
    // Another key than the one in the program does not count.
    assert_eq!(release::verify(data, &signature, SIGNING_KEY), None);
    // A list signed for another product is none of NUVO.
    assert_eq!(release::verify(data, &signed("kos-release"), &public), None);
}

#[test]
fn the_readme_names_the_key_that_the_program_trusts() {
    let readme = include_str!("../../../../../README.md");
    assert!(readme.contains(&format!("echo 'kaidera {SIGNING_KEY}' > kaidera.key")));
}

#[test]
fn only_a_regular_program_at_the_exact_archive_path_is_accepted() {
    let (folder, program) = fixture();
    let files = Installation::lock(&program).unwrap();
    let version = Version::parse(NEW).unwrap();
    for (path, kind) in [
        ("nuvo-0.3.1/nuvo", tar::EntryType::Symlink),
        ("nuvo-0.3.1/nuvo", tar::EntryType::Directory),
        ("nuvo-0.3.1/../nuvo-0.3.1/nuvo", tar::EntryType::Regular),
        ("/nuvo-0.3.1/nuvo", tar::EntryType::Regular),
    ] {
        let package = package(path, kind, b"");
        assert!(matches!(
            files.install(version, &package),
            Err(Error::NotGenuine)
        ));
        assert_eq!(fs::read_to_string(&program).unwrap(), OLD_PROGRAM);
        assert!(!folder.path().join("my-nuvo.before").exists());
    }
}

#[test]
fn refuses_a_bad_program_and_restores_the_old_one_after_a_failed_final_probe() {
    let (folder, program) = fixture();
    let files = Installation::lock(&program).unwrap();
    let version = Version::parse(NEW).unwrap();
    for script in ["invalid executable", "#!/bin/sh\nprintf 'nuvo 0.9.0\\n'\n"] {
        let package = release_package(script);
        assert!(matches!(
            files.install(version, &package),
            Err(Error::Failed)
        ));
        assert_eq!(fs::read_to_string(&program).unwrap(), OLD_PROGRAM);
        assert!(!folder.path().join("my-nuvo.before").exists());
    }
    let script =
        "#!/bin/sh\ncase \"$0\" in *.update-new) printf 'nuvo 0.3.1\\n';; *) exit 1;; esac\n";
    let outcome = files.install(version, &release_package(script));
    assert!(matches!(outcome, Err(Error::Restored)), "{outcome:?}");
    assert_eq!(probe(&program), Version::parse(OLD));

    // The way back from before the failed update is still there.
    let before = folder.path().join("my-nuvo.before");
    fs::write(&before, "the one before").unwrap();
    // A name that is taken stands for a folder that allows no second name: the two change places.
    for second_name in [true, false] {
        if !second_name {
            fs::write(&files.backup, "in the way").unwrap();
        }
        let outcome = files.install(version, &release_package(script));
        assert!(matches!(outcome, Err(Error::Restored)), "{outcome:?}");
        assert_eq!(fs::read_to_string(&program).unwrap(), OLD_PROGRAM);
        assert_eq!(fs::read_to_string(&before).unwrap(), "the one before");
    }
    fs::write(&files.backup, "in the way").unwrap();
    files
        .install(version, &release_package(NEW_PROGRAM))
        .unwrap();
    assert_eq!(fs::read_to_string(&program).unwrap(), NEW_PROGRAM);
    assert_eq!(fs::read_to_string(&before).unwrap(), OLD_PROGRAM);
}

#[test]
fn an_interrupted_swap_keeps_the_immediately_previous_version() {
    for temporary in ["my-nuvo.update-old", "my-nuvo.update-new"] {
        let (folder, program) = fixture();
        fs::write(&program, NEW_PROGRAM).unwrap();
        fs::write(folder.path().join(temporary), OLD_PROGRAM).unwrap();
        fs::set_permissions(
            folder.path().join(temporary),
            fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        fs::write(
            folder.path().join("my-nuvo.before"),
            "#!/bin/sh\nprintf 'nuvo 0.2.9\\n'\n",
        )
        .unwrap();
        fs::set_permissions(
            folder.path().join("my-nuvo.before"),
            fs::Permissions::from_mode(0o751),
        )
        .unwrap();
        let answer = run(&program, Action::Back, "", "").unwrap();
        assert_eq!(answer.code, "back");
        assert_eq!(probe(&program), Version::parse(OLD));
        assert_eq!(
            fs::read_to_string(folder.path().join("my-nuvo.before")).unwrap(),
            NEW_PROGRAM
        );
    }
}

#[test]
fn the_new_program_keeps_the_owner_group_and_mode() {
    let (_folder, program) = fixture();
    if process::geteuid().is_root() {
        let file = File::open(&program).unwrap();
        assert_eq!(unsafe { libc::fchown(file.as_raw_fd(), 65534, 65534) }, 0);
    }
    let before = program.metadata().unwrap();
    let files = Installation::lock(&program).unwrap();
    files
        .install(Version::parse(NEW).unwrap(), &release_package(NEW_PROGRAM))
        .unwrap();
    let after = program.metadata().unwrap();
    assert_eq!((after.uid(), after.gid()), (before.uid(), before.gid()));
    assert_eq!(after.permissions().mode() & 0o777, 0o751);
}

#[test]
fn a_failed_restore_keeps_and_names_the_working_program() {
    let (folder, program) = fixture();
    let files = Installation::lock(&program).unwrap();
    let script = "#!/bin/sh\ncase \"$0\" in *.update-new) printf 'nuvo 0.3.1\\n';; *) rm \"$0\"; mkdir \"$0\";; esac\n";
    let outcome = files
        .install(Version::parse(NEW).unwrap(), &release_package(script))
        .unwrap_err();
    let working = folder.path().join("my-nuvo.update-old");
    assert!(matches!(outcome, Error::RestoreFailed(ref path) if path == &working));
    assert_eq!(fs::read_to_string(&working).unwrap(), OLD_PROGRAM);
    let answer = outcome.answer();
    assert!(answer.output.contains(working.to_str().unwrap()));
}

#[test]
fn a_full_disk_is_named() {
    let answer = write_error(
        Path::new("/tmp"),
        &io::Error::from_raw_os_error(libc::ENOSPC),
    )
    .answer();
    assert_eq!(answer.code, "no_space");
    assert!(answer.output.contains("disk is full"));
}

#[test]
fn the_first_start_can_take_sixty_seconds() {
    assert_eq!(START_TIMEOUT, Duration::from_secs(60));
}

#[test]
fn back_needs_a_previous_program_and_a_writable_folder() {
    let (folder, program) = fixture();
    assert!(matches!(
        run(&program, Action::Back, "", ""),
        Err(Error::NoEarlier)
    ));
    fs::copy(&program, folder.path().join("my-nuvo.before")).unwrap();
    fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let result = run(&program, Action::Back, "", "");
    fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
    if rustix::process::geteuid().is_root() {
        return;
    }
    assert!(matches!(result, Err(Error::NotWritable(path)) if path == folder.path()));
}

#[test]
fn a_second_update_cannot_take_the_lock() {
    let (_folder, program) = fixture();
    let first = Installation::lock(&program).unwrap();
    assert!(matches!(
        run(&program, Action::Install, "", ""),
        Err(Error::Busy)
    ));
    drop(first);
    assert!(matches!(
        run(&program, Action::Back, "", ""),
        Err(Error::NoEarlier)
    ));
}

#[test]
fn a_second_command_while_the_first_downloads_reports_busy() {
    let Some(listener) = listener() else {
        return;
    };
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (_folder, program) = fixture();
    let key = keypair();
    let pin = pin(&key);
    let list = checksum(OLD, platform(), b"").into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    let (ready, first_started) = mpsc::channel();
    let (resume, second_finished) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(move || {
            let request_list = request(&listener, LIST);
            ready.send(()).unwrap();
            second_finished
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            respond(request_list, &list);
            respond(request(&listener, SIG), &signature);
        });
        let first = scope.spawn(|| run(&program, Action::Install, &url, &pin).unwrap());
        first_started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            run(&program, Action::Install, &url, &pin),
            Err(Error::Busy)
        ));
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap().code, "newest");
    });
}

#[test]
fn back_uses_the_ordinary_update_path_without_a_two_name_swap() {
    let (folder, program) = fixture();
    let files = Installation::lock(&program).unwrap();
    fs::write(&files.candidate, "interrupted program").unwrap();
    fs::write(&files.backup, "interrupted backup").unwrap();
    files.clean().unwrap();
    files
        .install(Version::parse(NEW).unwrap(), &release_package(NEW_PROGRAM))
        .unwrap();
    assert_eq!(fs::read_to_string(&program).unwrap(), NEW_PROGRAM);
    assert_eq!(
        fs::read_to_string(folder.path().join("my-nuvo.before")).unwrap(),
        OLD_PROGRAM
    );
    drop(files);
    assert_eq!(run(&program, Action::Back, "", "").unwrap().code, "back");
    assert_eq!(fs::read_to_string(&program).unwrap(), OLD_PROGRAM);
    assert_eq!(
        fs::read_to_string(folder.path().join("my-nuvo.before")).unwrap(),
        NEW_PROGRAM
    );
}

#[test]
fn release_requests_refuse_redirects_to_another_host_or_http() {
    for origin in ["https://localhost", "http://127.0.0.1"] {
        let Some(listener) = listener() else {
            return;
        };
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}");
        let target = format!("{origin}:{}/download", address.port());
        let (_folder, program) = fixture();
        let server = thread::spawn(move || {
            let mut client = request(&listener, LIST);
            write!(client, "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            listener
        });
        assert!(matches!(
            run(&program, Action::Check, &url, ""),
            Err(Error::NoConnection)
        ));
        assert!(
            matches!(server.join().unwrap().accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
        );
    }
}

#[test]
fn every_answer_has_the_json_fields_and_status() {
    use serde_json::json;
    for code in ["updated", "available", "newest", "back"] {
        let answer = Answer::success(code, "A sentence.".to_owned());
        assert_eq!(
            json!(answer),
            json!({"ok": true, "output": "A sentence.", "code": code})
        );
    }
    for (error, code) in [
        (Error::NoEarlier, "no_earlier"),
        (Error::Busy, "busy"),
        (Error::NoConnection, "no_connection"),
        (Error::NotGenuine, "not_genuine"),
        (Error::NotWritable("/bin".into()), "not_writable"),
        (Error::Failed, "failed"),
    ] {
        let answer = error.answer();
        assert_eq!(
            json!(answer),
            json!({"ok": false, "output": answer.output, "code": code})
        );
        assert!(!answer.output.contains('\n'));
    }
}

/// Counted as numbers, not as letters: with letters 0.2.100 would come before 0.2.99.
#[test]
fn a_version_with_three_digits_is_newer_than_one_with_two() {
    let version = |text| Version::parse(text).unwrap();
    let order = ["0.2.9", "0.2.10", "0.2.99", "0.2.100", "0.2.101", "0.3.0"].map(version);
    assert!(order.is_sorted_by(|older, newer| older < newer));

    assert_eq!(
        reported_version(b"nuvo 0.2.100\n"),
        Some(version("0.2.100"))
    );
}

/// A test build comes before the version it leads to, so the real one is offered over it.
#[test]
fn a_test_build_is_older_than_its_version() {
    let version = |text| Version::parse(text).unwrap();
    let order = [
        "0.2.29",
        "0.2.30-0.t0001",
        "0.2.30-0.t0002",
        "0.2.30-0.t0010",
        "0.2.30",
        "0.2.100-0.t0001",
    ];
    assert!(
        order
            .map(version)
            .is_sorted_by(|older, newer| older < newer)
    );
    for text in order {
        assert_eq!(version(text).to_string(), text);
        let said = format!("nuvo {text} (0a1b2c3)\n");
        assert_eq!(reported_version(said.as_bytes()), Some(version(text)));
    }
    for wrong in [
        "-0.t",
        "-0.t0000",
        "-0.t1",
        "-0.t00001",
        "-0.t000x",
        "-0.t+001",
        "-0.t0001.2",
        "-1.t0001",
        "-test.1",
        "~0.t0001",
    ] {
        assert_eq!(Version::parse(&format!("0.2.30{wrong}")), None, "{wrong}");
    }
}

/// Test builds never come as a release, not even in a signed list.
#[test]
fn a_test_build_gets_the_real_version_and_is_never_offered() {
    for (version, offered) in [("0.3.0", true), ("0.3.0-0.t0002", false)] {
        let Some(listener) = listener() else {
            return;
        };
        let (_folder, program) = fixture();
        fs::write(&program, OLD_PROGRAM.replace(OLD, "0.3.0-0.t0001")).unwrap();
        let key = keypair();
        let list = checksum(version, platform(), b"").into_bytes();
        let signature = sign(&list, &key, b"nuvo-release");
        let pin = pin(&key);
        let answer = from_server(
            listener,
            &program,
            Action::Check,
            list,
            signature,
            None,
            &pin,
        );
        assert_eq!(
            answer.code == "available",
            offered,
            "{version}: {}",
            answer.output
        );
    }
}
