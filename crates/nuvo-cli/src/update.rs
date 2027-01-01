// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Hand KOS installations back to KOS and keep the versions of public installations in one place.

mod github;

use std::{
    env,
    ffi::{OsStr, OsString},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::ExitCode,
};

use nuvo_chat::process::SpawnLocked;

use super::Refused;

pub(super) const HELP: &str = "\
Usage: nuvo update [--check] [--back] [--file <package.tar.gz>] [--by-itself | --ask] [--json]

Installs the newest release of NUVO from GitHub after it has checked the signature of the release.
--check only looks whether one exists; --back returns to the version before the last update, and a
second --back goes forward again. --file installs a package you already have, with SHA256SUMS and
SHA256SUMS.sig beside it, and no network. --json gives the answer in JSON. If KOS installed NUVO,
the request goes to KOS.

A NUVO that runs from its own place checks at every start of a chat or a run that its version
still passes the signed list, and starts the version before if it does not. It also looks for a
new version once a day, at a start, without delaying it. --by-itself, the default, installs it,
and the next start says which version runs and that it is new. --ask only says at the next start
that a new version is there, and how to get it. The choice lies in NUVO's own place.";

/// The command of KOS, and where its installer puts it.
#[cfg(target_os = "macos")]
const KOS: (&str, &str) = ("kos", "/Applications/KOS.app/Contents/Resources/bin/kos");
#[cfg(not(target_os = "macos"))]
const KOS: (&str, &str) = ("kos-ide", "/opt/KOS/resources/bin/kos-ide");
const WITHOUT_KOS: &str = "NUVO is updated by KOS. Open KOS, Settings, Harnesses.";

/// Before a chat or a run: a version in NUVO's own place checks itself and looks for a new one.
pub(crate) fn start() {
    if let Ok(program) = env::current_exe().and_then(|program| program.canonicalize()) {
        github::start(&program);
    }
}

/// `Err`: a word `update` does not know.
pub(crate) fn run(words: Vec<OsString>, path: Option<OsString>) -> Result<ExitCode, Refused> {
    let json = words.iter().any(|word| word == "--json");
    let mut file: Option<PathBuf> = None;
    let mut mode: Option<github::Mode> = None;
    let mut index = 0;
    while index < words.len() {
        let word = &words[index];
        if word == "--file" {
            let Some(value) = words.get(index + 1) else {
                return Ok(github::Error::NoFile.answer().print(json));
            };
            file = Some(PathBuf::from(value));
            index += 2;
            continue;
        }
        if word == "--ask" || word == "--by-itself" {
            mode = Some(if word == "--ask" {
                github::Mode::Ask
            } else {
                github::Mode::ByItself
            });
            index += 1;
            continue;
        }
        if !["--check", "--back", "--json"]
            .iter()
            .any(|own| word == own)
        {
            return Err(Refused::word(word, index + 1));
        }
        index += 1;
    }
    let Ok(program) = env::current_exe().and_then(|program| program.canonicalize()) else {
        return Ok(github::Error::Locate.answer().print(json));
    };
    let Some(folder) = program.parent() else {
        return Ok(github::Error::Locate.answer().print(json));
    };
    #[cfg(target_os = "macos")]
    if folder.file_name() == Some(OsStr::new("MacOS"))
        && folder.parent().and_then(Path::file_name) == Some(OsStr::new("Contents"))
    {
        return Ok(hand_over(words, None, bundled_kos(folder)));
    }
    // A version in NUVO's own place is NUVO's to change; any other install belongs to KOS.
    let ours = github::in_store(&program);
    // The choice how NUVO updates itself belongs to NUVO's own place, not to KOS and not to a
    // package that came with a project.
    if let Some(mode) = mode {
        let with_action = file.is_some()
            || ["--check", "--back"]
                .iter()
                .any(|own| words.iter().any(|word| word == own));
        if with_action {
            return Ok(github::Error::ChooseAction.answer().print(json));
        }
        return Ok(github::set_mode_for(&program, mode).print(json));
    }
    let sibling = neighbour(&program, folder);
    if !ours && (sibling.is_some() || folder.join(".lease").is_file()) {
        return Ok(hand_over(words, path, sibling));
    }
    let action = match (
        words.iter().any(|word| word == "--check"),
        words.iter().any(|word| word == "--back"),
        &file,
    ) {
        (true, true, _) | (true, false, Some(_)) | (false, true, Some(_)) => {
            return Ok(github::Error::ChooseAction.answer().print(json));
        }
        (true, false, None) => github::Action::Check,
        (false, true, None) => github::Action::Back,
        (false, false, Some(file)) => github::Action::File(file),
        (false, false, None) => github::Action::Install,
    };
    Ok(github::update(&program, action).print(json))
}

fn hand_over(words: Vec<OsString>, path: Option<OsString>, sibling: Option<PathBuf>) -> ExitCode {
    // A program that lies in the open project is not KOS, also when the project put itself on the
    // PATH. The home folder is no project.
    let project = std::env::current_dir()
        .ok()
        .and_then(|folder| folder.canonicalize().ok())
        .filter(|folder| folder.parent().is_some())
        .filter(|folder| std::env::var_os("HOME").is_none_or(|home| *folder != home));
    let kos = sibling
        .filter(|place| executable(place) && !within(place, project.as_deref()))
        .or_else(|| find(path.as_deref(), Path::new(KOS.1), project.as_deref()));
    let Some(kos) = kos else {
        eprintln!("{WITHOUT_KOS}");
        return ExitCode::from(1);
    };
    // This handoff runs on the main thread before NUVO starts its workers.
    let failed = nuvo_chat::command(&kos)
        .args(["nuvo", "update"])
        .args(words)
        .exec_locked();
    eprintln!("KOS did not start for the update of NUVO: {failed}");
    ExitCode::from(1)
}

/// A link to KOS elsewhere does not make this NUVO part of that installation.
fn neighbour(program: &Path, folder: &Path) -> Option<PathBuf> {
    let sibling = folder.join(KOS.0);
    (sibling != program && sibling.is_file())
        .then(|| sibling.canonicalize().ok())
        .flatten()
        .filter(|real| real.parent() == Some(folder))
}

/// The command inside the app, rather than the case-insensitively named app beside NUVO.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn bundled_kos(folder: &Path) -> Option<PathBuf> {
    let kos = folder.join("../Resources/bin/kos");
    kos.is_file().then_some(kos)
}

fn executable(file: &Path) -> bool {
    file.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn within(file: &Path, project: Option<&Path>) -> bool {
    let theirs = |file: PathBuf| project.is_some_and(|project| file.starts_with(project));
    file.canonicalize().is_ok_and(theirs)
}

/// Only whole addresses count.
fn find(path: Option<&OsStr>, installed: &Path, project: Option<&Path>) -> Option<PathBuf> {
    std::env::split_paths(path.unwrap_or_default())
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(KOS.0))
        .chain([installed.to_owned()])
        .find(|file| executable(file) && !within(file, project))
}

#[cfg(test)]
mod tests {
    use super::{KOS, bundled_kos, find, neighbour};
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, fs::symlink},
        path::Path,
    };

    fn program(folder: &Path, mode: u32) {
        fs::create_dir_all(folder).unwrap();
        fs::write(folder.join(KOS.0), "").unwrap();
        fs::set_permissions(folder.join(KOS.0), fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn the_path_comes_first_and_the_installed_place_second() {
        let home = tempfile::tempdir().unwrap();
        let (first, installed) = (home.path().join("bin"), home.path().join("opt"));
        program(&first, 0o755);
        program(&installed, 0o755);
        let place = installed.join(KOS.0);
        assert_eq!(
            find(Some(first.as_os_str()), &place, None),
            Some(first.join(KOS.0))
        );
        assert_eq!(find(None, &place, Some(&first)), Some(place.clone()));
        assert_eq!(find(None, Path::new("/nowhere"), None), None);
        // The project cannot pass its own program off as KOS, not even by a link from elsewhere.
        let project = first.canonicalize().unwrap();
        let find = || find(Some(first.as_os_str()), &place, Some(&project));
        assert_eq!(find(), Some(place.clone()));
    }

    #[test]
    fn only_a_real_neighbour_or_the_bundled_command_counts_as_kos() {
        let folder = tempfile::tempdir().unwrap();
        // On a Mac the way to it leads over a link; NUVO asks with its real place.
        let home = folder.path().canonicalize().unwrap();
        let nuvo = home.join("nuvo");
        fs::write(&nuvo, "").unwrap();
        program(&home, 0o755);
        assert_eq!(neighbour(&nuvo, &home), Some(home.join(KOS.0)));

        let elsewhere = home.join("elsewhere");
        program(&elsewhere, 0o755);
        fs::remove_file(home.join(KOS.0)).unwrap();
        symlink(elsewhere.join(KOS.0), home.join(KOS.0)).unwrap();
        assert_eq!(neighbour(&nuvo, &home), None);

        let contents = home.join("KOS.app/Contents");
        let macos = contents.join("MacOS");
        let command = contents.join("Resources/bin");
        fs::create_dir_all(&macos).unwrap();
        fs::create_dir_all(&command).unwrap();
        fs::write(command.join("kos"), "").unwrap();
        assert_eq!(
            bundled_kos(&macos),
            Some(macos.join("../Resources/bin/kos"))
        );
    }

    #[test]
    fn a_file_that_cannot_start_and_a_relative_folder_are_passed_over() {
        let home = tempfile::tempdir().unwrap();
        program(home.path(), 0o644);
        assert_eq!(
            find(Some(home.path().as_os_str()), Path::new("/nowhere"), None),
            None
        );
        assert_eq!(
            find(Some(".:bin:".as_ref()), Path::new("/nowhere"), None),
            None
        );
    }

    #[test]
    fn a_folder_named_like_kos_is_not_a_program() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("bin");
        fs::create_dir_all(bin.join(KOS.0)).unwrap();
        fs::set_permissions(bin.join(KOS.0), fs::Permissions::from_mode(0o755)).unwrap();
        // Alone the folder counts for nothing.
        assert_eq!(
            find(Some(bin.as_os_str()), Path::new("/nowhere"), None),
            None
        );
        // And the search still goes on to a real program after it.
        let installed = home.path().join("opt");
        program(&installed, 0o755);
        let place = installed.join(KOS.0);
        assert_eq!(
            find(Some(bin.as_os_str()), &place, None),
            Some(place.clone())
        );
    }

    #[test]
    fn a_bundle_without_its_command_has_no_kos() {
        let home = tempfile::tempdir().unwrap();
        let macos = home.path().join("KOS.app/Contents/MacOS");
        fs::create_dir_all(&macos).unwrap();
        assert_eq!(bundled_kos(&macos), None);
    }

    #[test]
    fn the_version_output_limit_is_256_bytes() {
        // "nuvo 0.3.0 (" plus ")" plus "\n" is 14 bytes; the rest is a hex commit tag.
        let version_line = |total: usize| {
            let commit = "a".repeat(total - 14);
            format!("#!/bin/sh\nprintf 'nuvo 0.3.0 ({commit})\\n'\n")
        };
        for (total, known) in [(255, true), (256, true), (257, false)] {
            let home = tempfile::tempdir().unwrap();
            let program = home.path().join("nuvo");
            fs::write(&program, version_line(total)).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(
                super::github::probe(&program).is_some(),
                known,
                "a version line of {total} bytes"
            );
        }
    }

    #[test]
    fn a_refused_word_is_numbered_from_one_after_update() {
        use std::ffi::OsString;
        // main.rs calls run with the words after "update", and hand_over starts
        // "kos nuvo update" with the same words: both rely on the place counting those.
        for (words, place) in [
            (vec![OsString::from("--bogus")], 1),
            (
                vec![OsString::from("--check"), OsString::from("--bogus")],
                2,
            ),
        ] {
            match super::run(words, None) {
                Err(crate::Refused::Word(word, at)) => {
                    assert_eq!(word, "--bogus");
                    assert_eq!(at, place);
                }
                _ => panic!("a word update does not know must be refused"),
            }
        }
    }

    #[test]
    fn words_outside_ascii_empty_and_huge_are_refused_and_never_repeated() {
        use std::{
            ffi::{OsStr, OsString},
            os::unix::ffi::OsStringExt,
        };
        // Not valid UTF-8, as a key in the wrong place would be.
        let word = OsString::from_vec(b"--key-\xff".to_vec());
        match super::run(vec![word.clone()], None) {
            Err(crate::Refused::Word(got, place)) => {
                assert_eq!(got, word);
                assert_eq!(place, 1);
            }
            _ => panic!("a word update does not know must be refused"),
        }
        // main.rs does not put such a word into its message, and neither an empty nor a
        // megabyte-long one.
        assert_eq!(crate::shown(OsStr::new(&word)), None);
        let empty = OsString::new();
        assert!(matches!(
            super::run(vec![empty.clone()], None),
            Err(crate::Refused::Word(_, 1))
        ));
        assert_eq!(crate::shown(OsStr::new(&empty)), None);
        let huge = OsString::from("x".repeat(1_000_000));
        assert!(matches!(
            super::run(vec![huge.clone()], None),
            Err(crate::Refused::Word(_, 1))
        ));
        assert_eq!(crate::shown(OsStr::new(&huge)), None);
    }

    #[test]
    fn only_a_clean_option_word_is_repeated_in_a_refusal() {
        use std::ffi::OsStr;
        // main.rs's shown() decides whether a refused word is named in the message, so a
        // key in the wrong place never lands in an error: only "--" plus lowercase
        // letters and dashes, at most 24 bytes, may be repeated.
        let shown = |word: &str| crate::shown(OsStr::new(word));
        let at_the_limit = format!("--{}", "a".repeat(22));
        let over_the_limit = format!("--{}", "a".repeat(23));
        for (word, expected) in [
            ("--check", Some("--check")),
            ("--with-dash", Some("--with-dash")),
            (at_the_limit.as_str(), Some(at_the_limit.as_str())),
            ("--", None),
            ("--ABC", None),
            ("--1a", None),
            ("--a_b", None),
            ("--café", None),
            (over_the_limit.as_str(), None),
        ] {
            assert_eq!(shown(word).as_deref(), expected, "shown({word:?})");
        }
    }

    mod main {
        use std::ffi::OsString;

        #[test]
        fn no_words_names_only_the_first_word_even_when_more_follow() {
            let words = ["a", "b", "c"].map(OsString::from).to_vec();
            let shown = words.clone();
            let Err(crate::Refused::Word(word, place)) = crate::no_words(words) else {
                panic!("{shown:?} after a command that takes no word must be refused");
            };
            assert_eq!(
                (word, place),
                (OsString::from("a"), 1),
                "only the first word is named, at place 1"
            );
        }
    }
}

#[cfg(test)]
mod mode_tests {
    use std::ffi::OsString;

    #[test]
    fn the_choice_how_nuvo_updates_itself_is_a_word_of_update() {
        // A program that does not run from NUVO's own place refuses the choice. It never hands it
        // to KOS, which does not know the word, and never writes it anywhere.
        for word in ["--ask", "--by-itself"] {
            let Ok(code) = super::run(vec![OsString::from(word)], None) else {
                panic!("{word} is a word of update");
            };
            assert_eq!(code, std::process::ExitCode::from(1), "{word}");
        }
        // The choice stands alone: another action beside it is refused.
        let Ok(code) = super::run(
            vec![OsString::from("--ask"), OsString::from("--check")],
            None,
        ) else {
            panic!("--check is a word of update");
        };
        assert_eq!(code, std::process::ExitCode::from(1));
    }
}
