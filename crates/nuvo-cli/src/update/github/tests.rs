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
    os::unix::fs::{PermissionsExt, symlink},
    process::Command,
    sync::mpsc,
};

const WAS: &str = "0.2.9";
const NEW: &str = "0.3.1";
const OLD: &str = "0.3.0";
const NEWER: &str = "0.3.2";
const NEW_PROGRAM: &str =
    "#!/bin/sh\n[ \"$1\" = --version ] && [ -z \"${HOME+x}\" ] || exit 1\nprintf 'nuvo 0.3.1\\n'\n";
const NEWER_PROGRAM: &str = "#!/bin/sh\nprintf 'nuvo 0.3.2\\n'\n";
const OLD_PROGRAM: &str = "#!/bin/sh\nprintf 'nuvo 0.3.0\\n'\n";
const WAS_PROGRAM: &str = "#!/bin/sh\nprintf 'nuvo 0.2.9\\n'\n";

fn platform() -> &'static str {
    PLATFORM.unwrap_or("x86_64-linux")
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

/// A release package as the store's reader expects it: the program and the licences.
fn release_package(version: &str, script: &str) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let top = format!("nuvo-{version}");
    append(
        &mut tar,
        &format!("{top}/licenses/LICENSE"),
        tar::EntryType::Regular,
        b"Apache-2.0\n",
    );
    append(
        &mut tar,
        &format!("{top}/nuvo"),
        tar::EntryType::Regular,
        script.as_bytes(),
    );
    tar.into_inner().unwrap().finish().unwrap()
}

fn checksum(version: &str, platform: &str, package: &[u8]) -> String {
    format!(
        "{:x}  nuvo-{version}-{platform}.tar.gz\n",
        Sha256::digest(package)
    )
}

/// A place of its own for one test: the home folder, the running program, and the store.
struct Place {
    home: tempfile::TempDir,
    root: PathBuf,
    command: PathBuf,
    program: PathBuf,
}

impl Place {
    /// The running program lies outside the store, as a program by hand does.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".local/share/nuvo");
        let command = home.path().join(".local/bin/nuvo");
        let program = home.path().join("run/nuvo");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::create_dir_all(command.parent().unwrap()).unwrap();
        fs::write(&program, WAS_PROGRAM).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            home,
            root,
            command,
            program,
        }
    }

    /// A package file with the list and its signature beside it.
    fn package(&self, version: &str, script: &str, key: &Ed25519KeyPair) -> PathBuf {
        let package = release_package(version, script);
        let list = checksum(version, platform(), &package).into_bytes();
        self.signed(version, &package, &list, key)
    }

    fn signed(&self, version: &str, package: &[u8], list: &[u8], key: &Ed25519KeyPair) -> PathBuf {
        let folder = self
            .home
            .path()
            .join("packages")
            .join(format!("{:x}", Sha256::digest(list)));
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join(format!("nuvo-{version}-{}.tar.gz", platform()));
        fs::write(&file, package).unwrap();
        fs::write(folder.join(release::CHECKSUMS), list).unwrap();
        fs::write(
            folder.join(release::SIGNATURE),
            sign(list, key, b"nuvo-release"),
        )
        .unwrap();
        file
    }

    /// Where NUVO runs from now: the command once it is there, else the program by hand.
    fn at(&self) -> PathBuf {
        if probe(&self.command).is_some() {
            self.command.clone()
        } else {
            self.program.clone()
        }
    }

    fn install(&self, version: &str, script: &str, key: &Ed25519KeyPair) -> Answer {
        let file = self.package(version, script, key);
        self.install_file(&file, key)
    }

    fn install_file(&self, file: &Path, key: &Ed25519KeyPair) -> Answer {
        self.install_as(&self.at(), file, key)
    }

    fn install_as(&self, program: &Path, file: &Path, key: &Ed25519KeyPair) -> Answer {
        run(
            program,
            Action::File(file),
            "",
            &pin(key),
            (&self.root, &self.command),
        )
        .unwrap_or_else(Error::answer)
    }

    fn back(&self, key: &Ed25519KeyPair) -> Answer {
        run(
            &self.at(),
            Action::Back,
            "",
            &pin(key),
            (&self.root, &self.command),
        )
        .unwrap_or_else(Error::answer)
    }

    fn version_folder(&self, version: &str) -> PathBuf {
        self.root.join(version)
    }

    /// The version the command at the link leads to, as the person would find it.
    fn in_use(&self) -> Option<Version> {
        probe(&self.at())
    }
}

#[test]
fn an_update_installs_the_version_where_the_reader_accepts_it() {
    let place = Place::new();
    let key = keypair();
    let answer = place.install(NEW, NEW_PROGRAM, &key);
    assert_eq!(answer.code, "updated", "{}", answer.output);
    let folder = place.version_folder(NEW);
    assert_eq!(probe(&folder.join("nuvo")), Version::parse(NEW));
    assert_eq!(
        fs::read_to_string(folder.join("nuvo")).unwrap(),
        NEW_PROGRAM
    );
    let meta = folder.metadata().unwrap();
    assert_eq!(meta.mode() & 0o777, 0o700);
    assert_eq!(meta.uid(), unsafe { libc::geteuid() });
    for (name, mode) in [
        ("SHA256SUMS", 0o600),
        ("SHA256SUMS.sig", 0o600),
        (".lease", 0o600),
    ] {
        let file = folder.join(name);
        let meta = file.symlink_metadata().unwrap();
        assert!(meta.is_file(), "{name}");
        assert_eq!(meta.mode() & 0o777, mode, "{name}");
        assert_eq!(meta.nlink(), 1, "{name}");
    }
    assert!(
        fs::read_to_string(folder.join(".lease"))
            .unwrap()
            .eq(store::ENVIRONMENT)
    );
    assert!(folder.join("licenses").is_dir());
    let root = place.root.metadata().unwrap();
    assert_eq!(root.mode() & 0o777, 0o700);
    assert!(!place.home.path().join("run/nuvo.before").exists());
    assert_eq!(place.in_use(), Version::parse(NEW));
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn back_leads_to_the_version_before_and_a_second_back_forward() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let answer = place.back(&key);
    assert_eq!(answer.code, "back", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(OLD));
    let second = place.back(&key);
    assert_eq!(second.code, "back", "{}", second.output);
    assert_eq!(place.in_use(), Version::parse(NEW));
    // And the way back leads there again.
    assert_eq!(place.back(&key).code, "back");
    assert_eq!(place.in_use(), Version::parse(OLD));
}

#[test]
fn back_only_uses_a_version_the_signed_list_still_covers() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let list = place.version_folder(OLD).join("SHA256SUMS");
    let mut changed = fs::read(&list).unwrap();
    changed[0] ^= 0x01;
    fs::write(&list, changed).unwrap();
    let answer = place.back(&key);
    assert_eq!(answer.code, "no_earlier", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(NEW));
}

#[test]
fn a_wrong_signature_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    let other = keypair();
    let file = place.package(NEW, NEW_PROGRAM, &other);
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "not_genuine", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn a_signature_of_another_namespace_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let file = place.signed(NEW, &package, &list, &key);
    fs::write(
        file.parent().unwrap().join(release::SIGNATURE),
        sign(&list, &key, b"kos-release"),
    )
    .unwrap();
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "not_genuine", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn a_changed_list_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let file = place.signed(NEW, &package, &list, &key);
    let mut changed = list.clone();
    changed[0] = if changed[0] == b'0' { b'1' } else { b'0' };
    fs::write(file.parent().unwrap().join(release::CHECKSUMS), &changed).unwrap();
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "not_genuine", "{}", answer.output);
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn a_changed_package_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    let file = place.package(NEW, NEW_PROGRAM, &key);
    let mut package = fs::read(&file).unwrap();
    let last = package.len() - 1;
    package[last] ^= 0xff;
    fs::write(&file, package).unwrap();
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "not_genuine", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn an_older_version_than_the_one_in_use_is_refused() {
    let place = Place::new();
    let key = keypair();
    let file = place.package("0.2.9", "#!/bin/sh\nprintf 'nuvo 0.2.9\\n'\n", &key);
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "older", "{}", answer.output);
    assert!(!place.root.join("0.2.9").exists());
    assert_eq!(place.in_use(), Version::parse(WAS));
}

#[test]
fn a_cut_package_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    let file = place.package(NEW, NEW_PROGRAM, &key);
    let package = fs::read(&file).unwrap();
    fs::write(&file, &package[..package.len() / 2]).unwrap();
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "not_genuine", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn a_program_that_does_not_start_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    for script in ["invalid executable", "#!/bin/sh\nprintf 'nuvo 0.9.0\\n'\n"] {
        let answer = place.install(NEW, script, &key);
        assert_eq!(answer.code, "failed", "{}", answer.output);
        assert_eq!(place.in_use(), Version::parse(WAS));
        assert!(!place.version_folder(NEW).exists());
    }
}

#[test]
fn a_link_inside_the_package_changes_nothing() {
    let place = Place::new();
    let key = keypair();
    for (path, kind) in [
        (format!("nuvo-{NEW}/nuvo"), tar::EntryType::Symlink),
        (format!("nuvo-{NEW}/nuvo"), tar::EntryType::Directory),
        (
            format!("nuvo-{NEW}/../nuvo-{NEW}/nuvo"),
            tar::EntryType::Regular,
        ),
        (format!("/nuvo-{NEW}/nuvo"), tar::EntryType::Regular),
        (format!("nuvo-{NEW}/nuvo-0.9.0"), tar::EntryType::Regular),
    ] {
        let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        append(&mut tar, &path, kind, NEW_PROGRAM.as_bytes());
        let package = tar.into_inner().unwrap().finish().unwrap();
        let list = checksum(NEW, platform(), &package).into_bytes();
        let file = place.signed(NEW, &package, &list, &key);
        let answer = place.install_file(&file, &key);
        assert_eq!(
            answer.code, "not_genuine",
            "{path} {kind:?}: {}",
            answer.output
        );
        assert_eq!(place.in_use(), Version::parse(WAS));
        assert!(!place.version_folder(NEW).exists());
    }
}

#[test]
fn a_place_that_others_can_write_is_refused() {
    let place = Place::new();
    let key = keypair();
    fs::create_dir_all(&place.root).unwrap();
    fs::set_permissions(&place.root, fs::Permissions::from_mode(0o755)).unwrap();
    let answer = place.install(NEW, NEW_PROGRAM, &key);
    assert_eq!(answer.code, "not_writable", "{}", answer.output);
    assert!(!place.version_folder(NEW).exists());
    fs::set_permissions(&place.root, fs::Permissions::from_mode(0o700)).unwrap();

    // A place that is a link is no place of its own.
    let elsewhere = place.home.path().join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    let linked = place.home.path().join("linked");
    symlink(&elsewhere, &linked).unwrap();
    let answer = run(
        &place.program,
        Action::File(&place.package(NEW, NEW_PROGRAM, &key)),
        "",
        &pin(&key),
        (&linked, &place.command),
    )
    .unwrap_or_else(Error::answer);
    assert_eq!(answer.code, "not_writable", "{}", answer.output);
    assert!(!elsewhere.join(NEW).exists());
}

#[test]
fn a_place_below_the_project_is_refused() {
    let place = Place::new();
    let project = place.home.path().join("project");
    let inside = project.join(".local/share/nuvo");
    fs::create_dir_all(&inside).unwrap();
    assert!(store::below_project(&inside, Some(&project)));
    // The home folder is nobody's project, and neither is a place beside it.
    assert!(!store::below_project(
        Path::new("/home/a/.local/share/nuvo"),
        None
    ));
}

#[test]
fn a_program_a_person_put_at_the_command_is_left_alone_and_said() {
    let place = Place::new();
    let key = keypair();
    fs::write(&place.command, OLD_PROGRAM).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    let file = place.package(NEW, NEW_PROGRAM, &key);
    let answer = place.install_as(&place.program, &file, &key);
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert!(!answer.output.contains('\n'), "{}", answer.output);
    assert!(answer.output.contains("left"), "{}", answer.output);
    assert_eq!(fs::read_to_string(&place.command).unwrap(), OLD_PROGRAM);
    assert_eq!(
        probe(&place.version_folder(NEW).join("nuvo")),
        Version::parse(NEW)
    );
}

#[test]
fn the_running_program_at_the_command_becomes_the_link_and_back_works() {
    let place = Place::new();
    let key = keypair();
    // NUVO runs from the command itself, as the first update by hand does.
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    fs::remove_file(&place.command).unwrap();
    fs::copy(place.version_folder(OLD).join("nuvo"), &place.command).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    let answer = place.install(NEW, NEW_PROGRAM, &key);
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(place.in_use(), Version::parse(NEW));
    // The version before is still there to lead back to.
    assert_eq!(place.back(&key).code, "back");
    assert_eq!(place.in_use(), Version::parse(OLD));
}

#[test]
fn a_second_update_at_once_is_busy() {
    let place = Place::new();
    let key = keypair();
    let mut store = store::Store::open(&place.root, platform()).unwrap();
    store.lock().unwrap();
    let answer = place.install(NEW, NEW_PROGRAM, &key);
    assert_eq!(answer.code, "busy", "{}", answer.output);
    drop(store);
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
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
        (Error::Older(Version::parse("0.2.9").unwrap()), "older"),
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

const LIST: &str = "/latest/download/SHA256SUMS";
const SIG: &str = "/latest/download/SHA256SUMS.sig";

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
    place: &Place,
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
    let answer = run(
        &place.program,
        action,
        &url,
        key,
        (&place.root, &place.command),
    )
    .unwrap_or_else(Error::answer);
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    answer
}

#[test]
fn an_update_from_the_release_server_installs_the_newest() {
    let Some(listener) = listener() else {
        return;
    };
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    let answer = from_server(
        listener,
        &place,
        Action::Install,
        list,
        signature,
        Some(package),
        &pin(&key),
    );
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert_eq!(
        answer.output,
        "NUVO 0.3.1 is installed. An open chat goes on with 0.2.9."
    );
    assert_eq!(place.in_use(), Version::parse(NEW));
}

#[test]
fn checks_use_the_signed_list_without_requesting_a_package() {
    for (version, code) in [(NEW, "available"), (WAS, "newest"), ("0.2.8", "newest")] {
        let Some(listener) = listener() else {
            return;
        };
        let place = Place::new();
        // Who has the newest NUVO learns that also where only NUVO may change the place.
        fs::create_dir_all(&place.root).unwrap();
        fs::set_permissions(&place.root, fs::Permissions::from_mode(0o500)).unwrap();
        let key = keypair();
        let list = checksum(version, platform(), b"").into_bytes();
        let signature = sign(&list, &key, b"nuvo-release");
        let answer = from_server(
            listener,
            &place,
            Action::Check,
            list,
            signature,
            None,
            &pin(&key),
        );
        fs::set_permissions(&place.root, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(answer.code, code);
        assert_eq!(place.in_use(), Version::parse(WAS));
        assert!(!place.version_folder(NEW).exists());
        if version == NEW {
            assert_eq!(
                answer.output,
                "NUVO 0.3.1 is there. Get it with: nuvo update"
            );
        } else {
            assert_eq!(answer.output, "NUVO 0.2.9 is the newest.");
        }
    }
}

#[test]
fn a_second_command_while_the_first_downloads_reports_busy() {
    let Some(listener) = listener() else {
        return;
    };
    let url = format!("http://{}", listener.local_addr().unwrap());
    let place = Place::new();
    let key = keypair();
    let pin = pin(&key);
    let list = checksum(WAS, platform(), b"").into_bytes();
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
        let first = scope.spawn(|| {
            run(
                &place.program,
                Action::Install,
                &url,
                &pin,
                (&place.root, &place.command),
            )
            .unwrap()
        });
        first_started.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(
            run(
                &place.program,
                Action::Install,
                &url,
                &pin,
                (&place.root, &place.command)
            ),
            Err(Error::Busy)
        ));
        resume.send(()).unwrap();
        assert_eq!(first.join().unwrap().code, "newest");
    });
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
        let place = Place::new();
        let server = thread::spawn(move || {
            let mut client = request(&listener, LIST);
            write!(client, "HTTP/1.1 302 Found\r\nLocation: {target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            listener
        });
        assert!(matches!(
            run(
                &place.program,
                Action::Check,
                &url,
                "",
                (&place.root, &place.command)
            ),
            Err(Error::NoConnection)
        ));
        assert!(
            matches!(server.join().unwrap().accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock)
        );
    }
}

/// Only a program at the exact name of the signed list may be unpacked.
#[test]
fn a_package_for_another_system_is_refused() {
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, "other-system", &package).into_bytes();
    let file = place.signed(NEW, &package, &list, &key);
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "failed", "{}", answer.output);
    assert_eq!(answer.output, "There is no NUVO package for this system.");
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn the_newest_real_version_is_offered_over_a_test_build() {
    for (version, offered) in [("0.3.0", true), ("0.3.0-0.t0002", false)] {
        let Some(listener) = listener() else {
            return;
        };
        let place = Place::new();
        fs::write(&place.program, OLD_PROGRAM.replace(OLD, "0.3.0-0.t0001")).unwrap();
        let key = keypair();
        let list = checksum(version, platform(), b"").into_bytes();
        let signature = sign(&list, &key, b"nuvo-release");
        let pin = pin(&key);
        let answer = from_server(listener, &place, Action::Check, list, signature, None, &pin);
        assert_eq!(
            answer.code == "available",
            offered,
            "{version}: {}",
            answer.output
        );
    }
}

#[test]
fn the_newest_version_is_installed_once() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let again = place.install(NEW, NEW_PROGRAM, &key);
    assert_eq!(again.code, "older", "{}", again.output);
    assert_eq!(place.in_use(), Version::parse(NEW));
    let newer = place.install(NEWER, NEWER_PROGRAM, &key);
    assert_eq!(newer.code, "updated", "{}", newer.output);
    assert_eq!(place.in_use(), Version::parse(NEWER));
    assert_eq!(place.back(&key).code, "back");
    assert_eq!(place.in_use(), Version::parse(NEW));
}

/// The signed list's sum covers the package, and the package stays in the version folder under
/// the name the list gives it; a sum of the program beside it is no longer kept.
#[test]
fn the_package_is_kept_in_the_version_folder_as_the_list_names_it() {
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let file = place.signed(NEW, &package, &list, &key);
    assert_eq!(place.install_file(&file, &key).code, "updated");
    let kept = place
        .version_folder(NEW)
        .join(format!("nuvo-{NEW}-{}.tar.gz", platform()));
    assert_eq!(fs::read(&kept).unwrap(), package);
    let meta = kept.symlink_metadata().unwrap();
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_eq!(meta.nlink(), 1);
    assert!(!place.version_folder(NEW).join(".program").exists());
}

/// A changed program file that still says the right version is found by its sum alone.
#[test]
fn a_changed_program_file_does_not_pass_its_signed_list() {
    let place = Place::new();
    let key = keypair();
    let pin = pin(&key);
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let version = Version::parse(NEW).unwrap();
    assert!(store::passes(&place.root, platform(), version, &pin));
    let program = place.version_folder(NEW).join("nuvo");
    fs::write(&program, format!("{NEW_PROGRAM}printf 'more\\n' >&2\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(probe(&program), Some(version));
    assert!(!store::passes(&place.root, platform(), version, &pin));
    // And a start then takes the version before, which still passes.
    assert_eq!(
        step(&place.root, platform(), version, &pin),
        Step::Earlier(Version::parse(OLD).unwrap())
    );
}

/// The sum of the package comes from the signed row, so a removed package is a version that does
/// not pass, and so is a package whose bytes no longer match that row.
#[test]
fn a_version_without_its_package_does_not_pass() {
    let place = Place::new();
    let key = keypair();
    let pin = pin(&key);
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let version = Version::parse(NEW).unwrap();
    let package = place
        .version_folder(NEW)
        .join(format!("nuvo-{NEW}-{}.tar.gz", platform()));
    assert!(store::passes(&place.root, platform(), version, &pin));
    fs::remove_file(&package).unwrap();
    assert!(!store::passes(&place.root, platform(), version, &pin));
    // A package that was changed under the same name is found by the sum of the row.
    assert_eq!(place.install(NEWER, NEWER_PROGRAM, &key).code, "updated");
    let newer = Version::parse(NEWER).unwrap();
    let package = place
        .version_folder(NEWER)
        .join(format!("nuvo-{NEWER}-{}.tar.gz", platform()));
    let mut bytes = fs::read(&package).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&package, bytes).unwrap();
    assert!(!store::passes(&place.root, platform(), newer, &pin));
}

#[test]
fn a_changed_program_is_not_run_by_the_check() {
    let place = Place::new();
    let key = keypair();
    let pin = pin(&key);
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let version = Version::parse(NEW).unwrap();
    let mark = place.root.join("ran");
    let program = place.version_folder(NEW).join("nuvo");
    fs::write(
        &program,
        format!(
            "#!/bin/sh\n: > '{}'\nprintf 'nuvo {NEW}\\n'\n",
            mark.display()
        ),
    )
    .unwrap();
    assert!(!store::passes(&place.root, platform(), version, &pin));
    assert!(!mark.exists());
}

/// One sentence on standard error, naming the earlier version that starts instead.
#[test]
fn the_start_names_the_version_that_starts_instead() {
    let line = falls_back(Version::parse(NEW).unwrap(), Version::parse(OLD).unwrap());
    assert!(!line.contains('\n'), "{line}");
    assert!(line.contains(NEW) && line.contains(OLD), "{line}");
    assert!(line.contains("starts instead"), "{line}");
}

/// One sentence on standard error, with how to install NUVO again.
#[test]
fn a_start_that_finds_nothing_passing_says_how_to_install_again() {
    let place = Place::new();
    let key = keypair();
    let pin = pin(&key);
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let version = Version::parse(NEW).unwrap();
    fs::remove_file(place.version_folder(NEW).join(release::CHECKSUMS)).unwrap();
    assert_eq!(step(&place.root, platform(), version, &pin), Step::Nothing);
    let line = again(version);
    assert!(!line.contains('\n'), "{line}");
    assert!(line.contains("install NUVO again"), "{line}");
    assert!(line.contains(RELEASES), "{line}");
}

/// Only the program at `root/<version>/nuvo` is the one this start may check.
#[test]
fn only_the_program_at_the_version_folder_is_checked() {
    let root = Path::new("/home/a/.local/share/nuvo");
    let version = Version::parse("0.3.1");
    assert_eq!(stored_version(root, &root.join("0.3.1/nuvo")), version);
    for other in [
        root.join("0.3.1/licenses/LICENSE"),
        root.join("nuvo"),
        root.join("0.3.1/nuvo/x"),
        Path::new("/home/a/run/nuvo").to_owned(),
    ] {
        assert_eq!(stored_version(root, &other), None, "{}", other.display());
    }
    // A program outside the place is left to itself, and so is KOS.
    assert!(start_at(Path::new("/home/a/run/nuvo"), "", "").is_none());
}

/// The choice lies in NUVO's own place: by itself unless the person chose ask.
#[test]
fn the_choice_how_nuvo_updates_itself_lies_in_the_place() {
    let place = Place::new();
    fs::create_dir_all(&place.root).unwrap();
    fs::set_permissions(&place.root, fs::Permissions::from_mode(0o700)).unwrap();
    // A temporary folder may be reached through a link; NUVO asks for its real place.
    let root = place.root.canonicalize().unwrap();
    assert_eq!(mode(&root), Mode::ByItself);
    assert_eq!(set_mode(&root, Mode::Ask).unwrap().code, "mode");
    assert_eq!(mode(&root), Mode::Ask);
    let file = root.join(".update.mode");
    assert_eq!(fs::read_to_string(&file).unwrap().trim(), "ask");
    let meta = file.symlink_metadata().unwrap();
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_eq!(meta.nlink(), 1);
    assert_eq!(set_mode(&root, Mode::ByItself).unwrap().code, "mode");
    assert_eq!(mode(&root), Mode::ByItself);
    // A file of a project is no place of NUVO's to keep a choice in.
    let project = place.home.path().join("project");
    let inside = project.join(".local/share/nuvo");
    fs::create_dir_all(&inside).unwrap();
    fs::set_permissions(&inside, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&project, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(store::below_project(&inside, Some(&project)));
}

/// A look at a start happens at most once a day and never in the way of the start.
#[test]
fn the_look_happens_at_most_once_a_day() {
    let place = Place::new();
    fs::create_dir_all(&place.root).unwrap();
    fs::set_permissions(&place.root, fs::Permissions::from_mode(0o700)).unwrap();
    // A temporary folder may be reached through a link; NUVO asks for its real place.
    let root = place.root.canonicalize().unwrap();
    let version = Version::parse(WAS).unwrap();
    let nowhere = "http://127.0.0.1:1";
    let first = look(
        &root,
        &place.program,
        &place.command,
        platform(),
        nowhere,
        "",
    )
    .expect("the first look of the day");
    first.join().unwrap();
    let checked: u64 = fs::read_to_string(root.join(".update.checked"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(seconds().unwrap().saturating_sub(checked) < 60);
    assert!(
        look(
            &root,
            &place.program,
            &place.command,
            platform(),
            nowhere,
            ""
        )
        .is_none()
    );
    // A day later it looks again.
    let store = store::Store::open(&root, platform()).unwrap();
    store
        .record(LOOKED, &(checked - DAY - 1).to_string())
        .unwrap();
    let again = look(
        &root,
        &place.program,
        &place.command,
        platform(),
        nowhere,
        "",
    )
    .expect("the look of the next day");
    again.join().unwrap();
    // Without a network nothing is said and nothing installed.
    assert_eq!(place.in_use(), Some(version));
    assert!(!place.version_folder(NEW).exists());
}

#[test]
fn ask_only_records_the_new_version_and_the_next_start_says_it() {
    let Some(listener) = listener() else {
        return;
    };
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    let answer = from_server(
        listener,
        &place,
        Action::Background(Mode::Ask),
        list,
        signature,
        None,
        &pin(&key),
    );
    assert_eq!(answer.code, "available", "{}", answer.output);
    // An open chat keeps its version, and nothing was installed.
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
    assert!(place.home.path().join("run/nuvo").exists());
    let line = said(&place.root, Version::parse(WAS).unwrap());
    assert_eq!(
        line.as_deref(),
        Some(format!("NUVO {NEW} is there. Get it with: nuvo update").as_str())
    );
    // Said once.
    assert_eq!(said(&place.root, Version::parse(WAS).unwrap()), None);
}

#[test]
fn by_itself_installs_and_the_next_start_says_the_version_is_new() {
    let Some(listener) = listener() else {
        return;
    };
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    let answer = from_server(
        listener,
        &place,
        Action::Background(Mode::ByItself),
        list,
        signature,
        Some(package),
        &pin(&key),
    );
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(NEW));
    // The start of the new version says what it is, once.
    let new = Version::parse(NEW).unwrap();
    assert_eq!(
        said(&place.root, new).as_deref(),
        Some(format!("NUVO {NEW} runs, and it is new.").as_str())
    );
    assert_eq!(said(&place.root, new), None);
}
#[test]
fn back_stays_back_when_nuvo_looks_by_itself() {
    let Some(listener) = listener() else { return };
    let place = Place::new();
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let list = checksum(NEW, platform(), &package).into_bytes();
    let signature = sign(&list, &key, b"nuvo-release");
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    assert_eq!(place.back(&key).code, "back");
    assert_eq!(place.in_use(), Version::parse(OLD));
    // the next daily look of the version the person went back to
    let place = Place {
        program: place.version_folder(OLD).join("nuvo"),
        ..place
    };
    let answer = from_server(
        listener,
        &place,
        Action::Background(Mode::ByItself),
        list,
        signature,
        Some(package),
        &pin(&key),
    );
    eprintln!(
        "after --back the daily look says {:?}: in use {:?}",
        answer.output,
        place.in_use()
    );
    assert_eq!(place.in_use(), Version::parse(OLD));
}
#[test]
fn program_and_sum_rewritten_together() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let folder = place.version_folder(NEW);
    let evil = "#!/bin/sh\n# somebody else's program\nprintf 'nuvo 0.3.1\\n'\n";
    fs::write(folder.join("nuvo"), evil).unwrap();
    fs::write(
        folder.join(".program"),
        format!("{:x}\n", Sha256::digest(evil)),
    )
    .unwrap();
    let ok = store::passes(
        &place.root,
        platform(),
        Version::parse(NEW).unwrap(),
        &pin(&key),
    );
    eprintln!("a foreign program with its own sum beside the genuine signed list passes: {ok}");
    assert!(!ok);
}
#[test]
fn an_older_process_does_not_lead_the_command_down() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEWER, NEWER_PROGRAM, &key).code, "updated");
    let file = place.package(NEW, NEW_PROGRAM, &key);
    let old = place.version_folder(OLD).join("nuvo");
    let answer = place.install_as(&old, &file, &key);
    eprintln!(
        "an open {OLD} gets a list of {NEW} while {NEWER} is in use: {} -> in use {:?}",
        answer.code,
        place.in_use()
    );
    assert_eq!(place.in_use(), Version::parse(NEWER));
}
#[test]
fn first_update_of_a_program_put_by_hand_keeps_a_way_back() {
    let place = Place::new();
    let key = keypair();
    fs::copy(&place.program, &place.command).unwrap();
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let answer = place.back(&key);
    eprintln!(
        "first update over a program put by hand, then --back: {} ({}), in use {:?}",
        answer.code,
        answer.output,
        place.in_use()
    );
    assert_eq!(place.in_use(), Version::parse(WAS));
}
#[test]
fn a_version_the_reader_kos_put_there_without_a_sum() {
    let place = Place::new();
    let key = keypair();
    assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
    assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
    let _ = fs::remove_file(place.version_folder(NEW).join(".program"));
    eprintln!(
        "a genuine {NEW} without .program, {OLD} beside it: {:?}",
        step(
            &place.root,
            platform(),
            Version::parse(NEW).unwrap(),
            &pin(&key)
        )
    );
}

#[test]
fn a_broken_newest_version_is_repaired() {
    for (way, from_file, asked) in [
        ("--file", true, false),
        ("by itself", false, false),
        ("asked", false, true),
    ] {
        let place = Place::new();
        let key = keypair();
        assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
        assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
        fs::write(
            place.version_folder(NEW).join("nuvo"),
            "#!/bin/sh\nexit 1\n",
        )
        .unwrap();
        let now = Version::parse(NEW).unwrap();
        let pin = pin(&key);
        assert!(
            !store::passes(&place.root, platform(), now, &pin),
            "{way}: {NEW} is not broken"
        );
        let old = place.version_folder(OLD).join("nuvo");
        let place = Place {
            program: old,
            ..place
        };
        let answer = if from_file {
            let file = place.package(NEW, NEW_PROGRAM, &key);
            place.install_as(&place.program, &file, &key)
        } else {
            let Some(listener) = listener() else {
                return;
            };
            let package = release_package(NEW, NEW_PROGRAM);
            let list = checksum(NEW, platform(), &package).into_bytes();
            let signature = sign(&list, &key, b"nuvo-release");
            let action = if asked {
                Action::Install
            } else {
                Action::Background(Mode::ByItself)
            };
            from_server(
                listener,
                &place,
                action,
                list,
                signature,
                Some(package),
                &pin,
            )
        };
        eprintln!(
            "broken {NEW} {way}: {} {:?} passes now {}",
            answer.code,
            answer.output,
            store::passes(&place.root, platform(), now, &pin)
        );
        assert_eq!(answer.code, "updated", "{way}: {}", answer.output);
        assert!(
            store::passes(&place.root, platform(), now, &pin),
            "{way}: {NEW} still does not pass"
        );
        assert_eq!(place.in_use(), Some(now), "{way}");
    }
}

/// A look writes its start mark at once; within an hour after it no second look starts, also when
/// the first one never finished. The day mark is written only by a look that ended.
#[test]
fn a_look_that_started_holds_the_next_look_for_an_hour() {
    let place = Place::new();
    fs::create_dir_all(&place.root).unwrap();
    fs::set_permissions(&place.root, fs::Permissions::from_mode(0o700)).unwrap();
    // A temporary folder may be reached through a link; NUVO asks for its real place.
    let root = place.root.canonicalize().unwrap();
    let nowhere = "http://127.0.0.1:1";
    // A program that takes a moment keeps the look going, so its start mark can be seen.
    let folder = root.join(WAS);
    fs::create_dir_all(&folder).unwrap();
    let program = folder.join("nuvo");
    fs::write(
        &program,
        format!("#!/bin/sh\nsleep 1\nprintf 'nuvo {WAS}\\n'\n"),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();

    let first =
        look(&root, &program, &place.command, platform(), nowhere, "").expect("the first look");
    assert!(root.join(LOOKING).exists(), "no start mark");
    first.join().unwrap();
    assert!(
        root.join(LOOKED).exists(),
        "no day mark after a finished look"
    );
    assert!(
        !root.join(LOOKING).exists(),
        "the start mark stays after a finished look"
    );

    // A look that started and never finished leaves its start mark; for an hour it holds the next.
    let now = seconds().unwrap();
    let store = store::Store::open(&root, platform()).unwrap();
    store.record(LOOKED, &(now - DAY - 1).to_string()).unwrap();
    drop(store);
    let store = store::Store::open(&root, platform()).unwrap();
    store.record(LOOKING, &now.to_string()).unwrap();
    drop(store);
    assert!(look(&root, &program, &place.command, platform(), nowhere, "").is_none());
    assert!(root.join(LOOKING).exists());
    // An hour later it starts again.
    let store = store::Store::open(&root, platform()).unwrap();
    store
        .record(LOOKING, &(now - HOUR - 1).to_string())
        .unwrap();
    drop(store);
    let again = look(&root, &program, &place.command, platform(), nowhere, "")
        .expect("the look after an hour");
    again.join().unwrap();
}

/// The version in use is changed but still runs, so `nuvo update` is handled by that very program.
#[test]
fn a_damaged_version_that_still_runs_is_repaired_when_asked() {
    for way in ["--file", "asked", "--back from the earlier one"] {
        let place = Place::new();
        let key = keypair();
        fs::copy(&place.program, &place.command).unwrap();
        assert_eq!(place.install(OLD, OLD_PROGRAM, &key).code, "updated");
        assert_eq!(place.install(NEW, NEW_PROGRAM, &key).code, "updated");
        let program = place.version_folder(NEW).join("nuvo");
        fs::write(&program, format!("{NEW_PROGRAM}# changed\n")).unwrap();
        let now = Version::parse(NEW).unwrap();
        let pin = pin(&key);
        let running = Place {
            program: program.clone(),
            ..place
        };
        if way == "--back from the earlier one" {
            let old = running.version_folder(OLD).join("nuvo");
            let places = (running.root.as_path(), running.command.as_path());
            let answer = run(&old, Action::Back, "", &pin, places).unwrap_or_else(Error::answer);
            assert_eq!(answer.code, "back", "{way}: {}", answer.output);
            assert_eq!(running.in_use(), Version::parse(OLD), "{way}");
            continue;
        }
        let answer = if way == "--file" {
            let file = running.package(NEW, NEW_PROGRAM, &key);
            running.install_as(&running.program, &file, &key)
        } else {
            let Some(listener) = listener() else {
                return;
            };
            let package = release_package(NEW, NEW_PROGRAM);
            let list = checksum(NEW, platform(), &package).into_bytes();
            let signature = sign(&list, &key, b"nuvo-release");
            from_server(
                listener,
                &running,
                Action::Install,
                list,
                signature,
                Some(package),
                &pin,
            )
        };
        assert_eq!(answer.code, "updated", "{way}: {}", answer.output);
        assert!(
            store::passes(&running.root, platform(), now, &pin),
            "{way}: {NEW} still does not pass"
        );
        assert_eq!(running.in_use(), Some(now), "{way}");
        // The way back still leads to the version before.
        assert_eq!(running.back(&key).code, "back", "{way}");
        assert_eq!(running.in_use(), Version::parse(OLD), "{way}");
    }
}

/// NUVO as a person puts it there by hand: the program itself at the command, no link, and
/// outside the place. `program` is that very file, as the program that runs.
fn hand_put_place() -> Place {
    let place = Place::new();
    fs::copy(&place.program, &place.command).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    Place {
        program: place.command.clone(),
        ..place
    }
}

/// A release list for one version, as the release server gives it.
fn signed_list(version: &str, package: &[u8], key: &Ed25519KeyPair) -> (Vec<u8>, Vec<u8>) {
    let list = checksum(version, platform(), package).into_bytes();
    let signature = sign(&list, key, b"nuvo-release");
    (list, signature)
}

/// The site the release server answers the list, its signature and this package on.
fn release_site(
    listener: TcpListener,
    list: Vec<u8>,
    signature: Vec<u8>,
    package: Option<Vec<u8>>,
) -> thread::JoinHandle<TcpListener> {
    thread::spawn(move || {
        respond(request(&listener, LIST), &list);
        respond(request(&listener, SIG), &signature);
        if let Some(package) = package {
            let path = format!("/download/v{NEW}/nuvo-{NEW}-{}.tar.gz", platform());
            respond(request(&listener, &path), &package);
        }
        listener
    })
}

/// A start of the program a person put at the command itself looks once a day like a NUVO in
/// the place, also when the place is not made yet, with the same marks; anything else is left.
#[test]
fn a_program_put_at_the_command_looks_once_a_day_like_one_in_the_place() {
    let place = hand_put_place();
    let nowhere = "http://127.0.0.1:1";
    assert!(!place.root.exists(), "a place is there already");
    // No signed list of the place covers a program outside it.
    assert_eq!(stored_version(&place.root, &place.command), None);
    // A program anywhere else than at the command is nobody's to look after.
    assert!(
        start_in(
            &place.home.path().join("run/nuvo"),
            nowhere,
            "",
            &place.root,
            &place.command
        )
        .is_none()
    );
    let first = start_in(&place.program, nowhere, "", &place.root, &place.command)
        .expect("the first look of the day");
    first.join().unwrap();
    // The place is made as Store::open makes it, and the day counts as looked once it ended.
    let root = place.root.metadata().unwrap();
    assert_eq!(root.mode() & 0o777, 0o700);
    assert_eq!(root.uid(), unsafe { libc::geteuid() });
    let checked: u64 = fs::read_to_string(place.root.join(LOOKED))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(seconds().unwrap().saturating_sub(checked) < 60);
    // The same day no second look.
    assert!(start_in(&place.program, nowhere, "", &place.root, &place.command).is_none());
    // A look that started and did not finish holds the next one for an hour.
    let store = store::Store::open(&place.root, platform()).unwrap();
    store
        .record(LOOKED, &(checked - DAY - 1).to_string())
        .unwrap();
    store
        .record(LOOKING, &seconds().unwrap().to_string())
        .unwrap();
    drop(store);
    assert!(start_in(&place.program, nowhere, "", &place.root, &place.command).is_none());
    // An hour later it looks again.
    let store = store::Store::open(&place.root, platform()).unwrap();
    let now = seconds().unwrap();
    store
        .record(LOOKING, &(now - HOUR - 1).to_string())
        .unwrap();
    drop(store);
    let again = start_in(&place.program, nowhere, "", &place.root, &place.command)
        .expect("the look after an hour");
    again.join().unwrap();
    // Without a network nothing is said, nothing installed, and the command stays a plain file.
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(place.in_use(), Version::parse(WAS));
    assert!(!place.version_folder(NEW).exists());
    assert!(!place.version_folder(WAS).exists());
}

/// Asked for the very version that a program at the command runs, `nuvo update` puts it in the
/// place and leads the command there: with --file and over the network.
#[test]
fn an_asked_update_of_the_version_at_the_command_puts_it_in_the_place_and_leads_there() {
    let key = keypair();
    let pin = pin(&key);
    let now = Version::parse(NEW).unwrap();
    // A person put this very version at the command themselves.
    let place = Place::new();
    fs::write(&place.command, NEW_PROGRAM).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    let place = Place {
        program: place.command.clone(),
        ..place
    };
    assert_eq!(place.in_use(), Some(now));
    let file = place.package(NEW, NEW_PROGRAM, &key);
    let answer = place.install_file(&file, &key);
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert!(store::passes(&place.root, platform(), now, &pin));
    assert_eq!(place.in_use(), Some(now));
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // The same when the person asks over the network.
    let Some(listener) = listener() else {
        return;
    };
    let place = Place::new();
    fs::write(&place.command, NEW_PROGRAM).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    let place = Place {
        program: place.command.clone(),
        ..place
    };
    let package = release_package(NEW, NEW_PROGRAM);
    let (list, signature) = signed_list(NEW, &package, &key);
    let answer = from_server(
        listener,
        &place,
        Action::Install,
        list,
        signature,
        Some(package),
        &pin,
    );
    assert_eq!(answer.code, "updated", "{}", answer.output);
    assert!(store::passes(&place.root, platform(), now, &pin));
    assert_eq!(place.in_use(), Some(now));
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

/// By itself a start of the program at the command installs a newer version through the same
/// path, and keeps the program a person put there for --back. Nothing older, nothing equal.
#[test]
fn the_start_of_the_program_at_the_command_installs_a_newer_version_by_itself() {
    let Some(listener) = listener() else {
        return;
    };
    let place = hand_put_place();
    let key = keypair();
    let pin = pin(&key);
    let package = release_package(NEW, NEW_PROGRAM);
    let (list, signature) = signed_list(NEW, &package, &key);
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = release_site(listener, list, signature, Some(package));
    let look = start_in(&place.program, &url, &pin, &place.root, &place.command)
        .expect("the look of the start");
    look.join().unwrap();
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock));
    assert!(store::passes(
        &place.root,
        platform(),
        Version::parse(NEW).unwrap(),
        &pin
    ));
    assert_eq!(place.in_use(), Version::parse(NEW));
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // The program that a person put there is kept, and --back leads to it.
    let answer = place.back(&key);
    assert_eq!(answer.code, "back", "{}", answer.output);
    assert_eq!(place.in_use(), Version::parse(WAS));
}

/// A start of the program at the command keeps to the choice in the place: ask only says that
/// the version is there, and installs nothing.
#[test]
fn the_start_of_the_program_at_the_command_keeps_to_the_choice_in_the_place() {
    let Some(listener) = listener() else {
        return;
    };
    let place = hand_put_place();
    let key = keypair();
    let pin = pin(&key);
    // The person chose ask, in the place.
    assert_eq!(set_mode(&place.root, Mode::Ask).unwrap().code, "mode");
    let package = release_package(NEW, NEW_PROGRAM);
    let (list, signature) = signed_list(NEW, &package, &key);
    let url = format!("http://{}", listener.local_addr().unwrap());
    // Ask never fetches the package.
    let server = release_site(listener, list, signature, None);
    let look = start_in(&place.program, &url, &pin, &place.root, &place.command)
        .expect("the look of the start");
    look.join().unwrap();
    let listener = server.join().unwrap();
    assert!(matches!(listener.accept(), Err(err) if err.kind() == io::ErrorKind::WouldBlock));
    assert!(!place.version_folder(NEW).exists());
    assert_eq!(
        fs::read_to_string(place.root.join(AVAILABLE))
            .unwrap()
            .trim(),
        NEW
    );
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_file()
    );
    // And the next start says it, as one in the place does.
    assert_eq!(
        said(&place.root, Version::parse(WAS).unwrap()).as_deref(),
        Some(format!("NUVO {NEW} is there. Get it with: nuvo update").as_str())
    );
}

/// A look of its own never installs the version already at the command, only a newer one.
#[test]
fn a_look_of_its_own_installs_no_version_equal_to_the_one_at_the_command() {
    let Some(listener) = listener() else {
        return;
    };
    let place = Place::new();
    fs::write(&place.command, NEW_PROGRAM).unwrap();
    fs::set_permissions(&place.command, fs::Permissions::from_mode(0o700)).unwrap();
    let place = Place {
        program: place.command.clone(),
        ..place
    };
    let key = keypair();
    let package = release_package(NEW, NEW_PROGRAM);
    let (list, signature) = signed_list(NEW, &package, &key);
    // A look that installs nothing never fetches the package.
    let answer = from_server(
        listener,
        &place,
        Action::Background(Mode::ByItself),
        list,
        signature,
        None,
        &pin(&key),
    );
    assert_eq!(answer.code, "newest", "{}", answer.output);
    assert!(!place.version_folder(NEW).exists());
    assert!(
        place
            .command
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_file()
    );
}

/// A NUVO a person put at the command looks and installs by itself, so the person can choose to be
/// asked first: the choice makes the place. A program anywhere else chooses nothing.
#[test]
fn a_program_put_at_the_command_chooses_how_it_updates() {
    let place = hand_put_place();
    let other = place.home.path().join("run/nuvo");
    let refused = set_mode_at(&other, Mode::Ask, &place.root, &place.command);
    assert_eq!(refused.code, "not_ours");
    assert!(!place.root.exists(), "a refused choice made the place");
    let chosen = set_mode_at(&place.program, Mode::Ask, &place.root, &place.command);
    assert_eq!(chosen.code, "mode");
    assert_eq!(mode(&place.root), Mode::Ask);
    let chosen = set_mode_at(&place.program, Mode::ByItself, &place.root, &place.command);
    assert_eq!(chosen.code, "mode");
    assert_eq!(mode(&place.root), Mode::ByItself);
}
