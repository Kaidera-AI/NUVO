// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! NUVO does not fetch or replace itself. KOS on the same computer asks for the new version,
//! checks its signature, installs it and keeps the one before; `nuvo update` hands over to it.

use std::{
    ffi::{OsStr, OsString},
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// The command of KOS, and where its installer puts it.
#[cfg(target_os = "macos")]
const KOS: (&str, &str) = ("kos", "/Applications/KOS.app/Contents/Resources/bin/kos");
#[cfg(not(target_os = "macos"))]
const KOS: (&str, &str) = ("kos-ide", "/opt/KOS/resources/bin/kos-ide");
const WITHOUT_KOS: &str = "NUVO is updated by KOS. Open KOS, Settings, Harnesses.";

/// `None` when the words are not ones of this command. Otherwise KOS takes the place of this
/// process, so its answer and its exit code are what the person gets.
pub(crate) fn hand_over(words: Vec<OsString>, path: Option<OsString>) -> Option<ExitCode> {
    let known = |word: &OsString| {
        ["--check", "--back", "--json"]
            .iter()
            .any(|own| word == own)
    };
    if !words.iter().all(known) {
        return None;
    }
    // A program that lies in the open project is not KOS, also when the project put itself on the
    // PATH. The home folder is no project.
    let project = std::env::current_dir()
        .ok()
        .and_then(|folder| folder.canonicalize().ok())
        .filter(|folder| folder.parent().is_some())
        .filter(|folder| std::env::var_os("HOME").is_none_or(|home| *folder != home));
    let Some(kos) = find(path.as_deref(), Path::new(KOS.1), project.as_deref()) else {
        eprintln!("{WITHOUT_KOS}");
        return Some(ExitCode::from(1));
    };
    let failed = Command::new(&kos)
        .args(["nuvo", "update"])
        .args(words)
        .exec();
    eprintln!("KOS did not start for the update of NUVO: {failed}");
    Some(ExitCode::from(1))
}

/// Only whole addresses count.
fn find(path: Option<&OsStr>, installed: &Path, project: Option<&Path>) -> Option<PathBuf> {
    std::env::split_paths(path.unwrap_or_default())
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(KOS.0))
        .chain([installed.to_owned()])
        .find(|file| {
            let theirs = |file: PathBuf| project.is_some_and(|project| file.starts_with(project));
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
                && !file.canonicalize().is_ok_and(theirs)
        })
}

#[cfg(test)]
mod tests {
    use super::{KOS, find};
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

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
    fn a_file_that_cannot_start_and_a_relative_folder_are_passed_over() {
        let home = tempfile::tempdir().unwrap();
        program(home.path(), 0o644);
        assert_eq!(
            find(Some(home.path().as_os_str()), Path::new("/nowhere"), None),
            None
        );
        assert_eq!(find(Some(".:bin:".as_ref()), Path::new("/nowhere"), None), None);
    }
}
