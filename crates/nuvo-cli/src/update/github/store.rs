// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The place where each version of NUVO lies, in the layout that KOS reads.

use std::{
    collections::HashSet,
    env,
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use rustix::fs as unix;
use sha2::{Digest, Sha256};

use super::{Answer, Error, Version, identity, probe, release, write_error};

/// What the lease of a version says. KOS reads the same word in `nuvo_environment()`.
pub(super) const ENVIRONMENT: &str = "production";
const PROGRAM: &str = "nuvo";
const LICENCES: &str = "licenses";
const LEASE: &str = ".lease";
const LOCK: &str = ".update.lock";
const BACK: &str = ".back";
/// The program that the first update replaced, when a person had put it there by hand.
const KEPT: &str = ".before";
const KEPT_VERSION: &str = "version";
const STAGE: &str = ".stage";
const NEW_LINK: &str = ".nuvo.new";
const UNPACK_LIMIT: u64 = 256 * 1024 * 1024;

/// Where the versions lie and where the command that leads to the version in use is.
pub(super) fn places() -> Result<(PathBuf, PathBuf), Error> {
    let some = |name| {
        env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = some("HOME").ok_or(Error::Locate)?;
    // A home that is reached through a link is the same home; links below it are not followed.
    let home = home.canonicalize().unwrap_or(home);
    let root = some("NUVO_HOME").unwrap_or_else(|| default_root(&home));
    Ok((root, home.join(".local/bin").join(PROGRAM)))
}

fn default_root(home: &Path) -> PathBuf {
    if cfg!(target_os = "macos") {
        home.join("Library/Application Support/nuvo")
    } else {
        home.join(".local/share/nuvo")
    }
}

/// Whether this program is one of the versions in the place, which NUVO then updates itself.
pub(crate) fn in_store(program: &Path) -> bool {
    places().is_ok_and(|(root, _)| program.starts_with(root))
}

/// NUVO's default folder also holds chats and the fault log, and one of them could make it open to
/// others, which no update accepts. It is the person's own folder, so NUVO closes it. A folder named
/// by NUVO_HOME is left as it is.
pub(super) fn tighten(root: &Path) {
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let home = home.canonicalize().unwrap_or(home);
        close_own(root, &default_root(&home));
    }
}

fn close_own(root: &Path, default: &Path) {
    let ours = unsafe { libc::geteuid() };
    let open = root
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && meta.uid() == ours && meta.mode() & 0o077 != 0);
    if root == default && open && !linked(root) {
        let _ = fs::set_permissions(root, fs::Permissions::from_mode(0o700));
    }
}

/// Whether the folder is NUVO's own place: the person's own, no link, and nobody else may write.
pub(super) fn own_place(root: &Path) -> bool {
    let Ok(meta) = root.symlink_metadata() else {
        return false;
    };
    let ours = unsafe { libc::geteuid() };
    let project = env::current_dir()
        .ok()
        .and_then(|dir| dir.canonicalize().ok());
    meta.is_dir()
        && meta.uid() == ours
        && meta.mode() & 0o077 == 0
        && !linked(root)
        && !below_project(root, project.as_deref())
}

/// Whether a version in the place passes its own signed list: the signature, the row of this
/// system and its number, the sum of the package that the row gives, and a program that is the
/// one inside that package, byte for byte.
pub(super) fn passes(root: &Path, platform: &str, version: Version, key: &str) -> bool {
    let folder = root.join(version.to_string());
    if !folder.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let (Ok(list), Ok(signature)) = (
        fs::read(folder.join(release::CHECKSUMS)),
        fs::read(folder.join(release::SIGNATURE)),
    ) else {
        return false;
    };
    if list.len() > release::INDEX_LIMIT || signature.len() > release::INDEX_LIMIT {
        return false;
    }
    if release::verify(&list, &signature, key).is_none() {
        return false;
    }
    let Ok(row) = release::Asset::parse(&list, platform) else {
        return false;
    };
    let program = folder.join(PROGRAM);
    if row.version != version || !program.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let package = folder.join(&row.file);
    let Ok(meta) = package.symlink_metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() > release::PACKAGE_LIMIT as u64 {
        return false;
    }
    let Ok(bytes) = fs::read(&package) else {
        return false;
    };
    if !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(&row.checksum) {
        return false;
    }
    // The sum is the one in the signed row; the program must be the one in that package.
    // A program that was changed is not run, not even to ask its version.
    same_as_packaged(&bytes, version, &program) && probe(&program) == Some(version)
}

/// Whether the program there is, byte for byte, the program inside the package that the row
/// names. The package is read, never unpacked beside the program.
fn same_as_packaged(package: &[u8], version: Version, program: &Path) -> bool {
    let Ok(installed) = fs::read(program) else {
        return false;
    };
    if installed.len() as u64 > UNPACK_LIMIT {
        return false;
    }
    let wanted = format!("nuvo-{version}/{PROGRAM}");
    let mut archive = tar::Archive::new(GzDecoder::new(package));
    let Ok(entries) = archive.entries() else {
        return false;
    };
    let mut total = 0u64;
    for entry in entries {
        let Ok(mut entry) = entry else {
            return false;
        };
        let kind = entry.header().entry_type();
        if !(kind.is_dir() || kind.is_file()) {
            return false;
        }
        total = total.saturating_add(entry.size());
        if total > UNPACK_LIMIT {
            return false;
        }
        if !kind.is_file() {
            continue;
        }
        let Ok(path) = entry.path() else {
            return false;
        };
        let name = path.to_string_lossy();
        if name.strip_prefix("./").unwrap_or(&name) != wanted {
            continue;
        }
        let mut bytes = Vec::with_capacity(installed.len().min(1 << 20));
        let read = (&mut entry)
            .take(installed.len() as u64 + 1)
            .read_to_end(&mut bytes);
        return read.is_ok() && bytes == installed;
    }
    false
}

/// The newest version below `current` that still passes, not the one in use.
pub(super) fn previous_passing(
    root: &Path,
    platform: &str,
    current: Version,
    key: &str,
) -> Option<Version> {
    installed(root)
        .into_iter()
        .filter(|version| *version < current)
        .filter(|version| passes(root, platform, *version, key))
        .max()
}

fn installed(root: &Path) -> Vec<Version> {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().to_str().and_then(Version::parse))
        .collect()
}

/// A version folder below the folder in which NUVO was run belongs to a project, not to NUVO.
pub(super) fn below_project(root: &Path, project: Option<&Path>) -> bool {
    let Some(project) = project else {
        return false;
    };
    let home = env::var_os("HOME").map(PathBuf::from);
    if project.parent().is_none() || home.is_some_and(|home| home == project) {
        return false;
    }
    root.canonicalize()
        .is_ok_and(|root| root.starts_with(project))
}

pub(super) struct Store {
    root: PathBuf,
    platform: &'static str,
    directory: File,
    held: Option<File>,
}

impl Store {
    /// The place is made when it is missing; it is NUVO's own and nobody else can write in it.
    pub(super) fn open(root: &Path, platform: &'static str) -> Result<Self, Error> {
        if !root.is_absolute() || linked(root) {
            return Err(Error::NotWritable(root.to_owned()));
        }
        if let Err(err) = DirBuilder::new().recursive(true).mode(0o700).create(root) {
            return Err(write_error(root, &err));
        }
        tighten(root);
        if !own_place(root) {
            return Err(Error::NotWritable(root.to_owned()));
        }
        let directory = File::open(root).map_err(|err| write_error(root, &err))?;
        Ok(Self {
            root: root.to_owned(),
            platform,
            directory,
            held: None,
        })
    }

    /// Two updates at once: the second one says busy instead of waiting.
    pub(super) fn lock(&mut self) -> Result<(), Error> {
        let file = self.private(&self.root.join(LOCK), true)?;
        match unix::flock(&file, unix::FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {
                self.held = Some(file);
                Ok(())
            }
            Err(err) if err == rustix::io::Errno::WOULDBLOCK => Err(Error::Busy),
            Err(err) => Err(write_error(&self.root, &err.into())),
        }
    }

    /// Puts one version in the place and leads the command to it. `false`: the command is not
    /// NUVO's, so it was left as it is.
    #[allow(
        clippy::too_many_arguments,
        reason = "one call says everything an install needs"
    )]
    pub(super) fn install(
        &mut self,
        version: Version,
        package: &[u8],
        list: &[u8],
        signature: &[u8],
        current: Version,
        program: &Path,
        command: &Path,
        key: &str,
    ) -> Result<bool, Error> {
        let stage = self.root.join(STAGE);
        let _ = remove_tree(&stage);
        self.write(DirBuilder::new().mode(0o700).create(&stage))?;
        let payload = stage.join(version.to_string());
        let staged = (|| {
            self.write(DirBuilder::new().mode(0o700).create(&payload))?;
            unpack(package, version, &payload).map_err(|_| Error::NotGenuine)?;
            for (name, bytes) in [(release::CHECKSUMS, list), (release::SIGNATURE, signature)] {
                let mut file = self.private(&payload.join(name), true)?;
                self.write(file.write_all(bytes))?;
                self.write(file.sync_all())?;
            }
            if payload.join(LICENCES).symlink_metadata().is_err() {
                self.write(DirBuilder::new().mode(0o700).create(payload.join(LICENCES)))?;
            }
            let mut lease = self.private(&payload.join(LEASE), true)?;
            self.write(lease.write_all(ENVIRONMENT.as_bytes()))?;
            self.write(lease.sync_all())?;
            if probe(&payload.join(PROGRAM)) != Some(version) {
                return Err(Error::Failed);
            }
            // The package stays in the version folder, under the name the signed list gives it:
            // the check at a start takes the sum and the program from it.
            let row = release::Asset::parse(list, self.platform).map_err(|_| Error::NotGenuine)?;
            if row.version != version {
                return Err(Error::NotGenuine);
            }
            let mut package_file = self.private(&payload.join(&row.file), true)?;
            self.write(package_file.write_all(package))?;
            self.write(package_file.sync_all())?;
            for folder in [&payload, &stage] {
                self.write(
                    File::open(folder).and_then(|dir| unix::fsync(&dir).map_err(Into::into)),
                )?;
            }
            Ok(())
        })();
        let result = staged.and_then(|()| self.publish(&stage, &payload, version));
        let switched = result.and_then(|()| {
            // The program the first update replaces was put there by hand: keep it for --back.
            self.keep_hand_put(current, program)?;
            self.switch(command, program, &self.folder(version))
        });
        // A version installed over itself keeps the way back it had.
        if matches!(switched, Ok(true)) && version != current {
            let back = self.way_back(current, key).then_some(current);
            self.write_back(back)?;
        }
        let _ = remove_tree(&stage);
        switched
    }

    pub(super) fn back(
        &mut self,
        command: &Path,
        program: &Path,
        current: Version,
        key: &str,
    ) -> Result<Answer, Error> {
        let (earlier, target) = self.previous(current, key)?;
        if !self.switch(command, program, &target)? {
            return Err(Error::NotWritable(command.to_owned()));
        }
        let back = self.way_back(current, key).then_some(current);
        self.write_back(back)?;
        Ok(Answer::success(
            "back",
            format!("NUVO {earlier} runs again. `nuvo update --back` leads back to {current}."),
        ))
    }

    /// One rename of a new link; the version in use changes at that moment and not before.
    fn switch(&self, command: &Path, program: &Path, target: &Path) -> Result<bool, Error> {
        let present = command.symlink_metadata().is_ok();
        let ours = present
            && command
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink())
            && command
                .canonicalize()
                .is_ok_and(|real| real.starts_with(&self.root));
        if present && !ours && !same(command, program) {
            return Ok(false);
        }
        let folder = command.parent().ok_or(Error::Locate)?;
        let published = (|| {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder)?;
            let temporary = folder.join(NEW_LINK);
            match fs::remove_file(&temporary) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
                _ => {}
            }
            symlink(target, &temporary)?;
            fs::rename(&temporary, command)
        })();
        self.write(published)?;
        self.write(File::open(folder).and_then(|dir| unix::fsync(&dir).map_err(Into::into)))?;
        Ok(true)
    }

    fn publish(&self, stage: &Path, payload: &Path, version: Version) -> Result<(), Error> {
        let destination = self.root.join(version.to_string());
        let displaced = stage.join("displaced");
        let existed = destination.symlink_metadata().is_ok();
        if existed {
            self.write(fs::rename(&destination, &displaced))?;
        }
        let published = self
            .write(fs::rename(payload, &destination))
            .and_then(|()| {
                self.write(
                    File::open(&self.root).and_then(|dir| unix::fsync(&dir).map_err(Into::into)),
                )
            });
        match published {
            Ok(()) => {
                if existed {
                    let _ = remove_tree(&displaced);
                }
                Ok(())
            }
            Err(error) => {
                if existed {
                    let _ = fs::rename(&displaced, &destination);
                }
                Err(error)
            }
        }
    }

    /// The version before, when the signed list still covers it; otherwise the newest older one,
    /// or the program that the first update kept when the person had put it there by hand.
    fn previous(&self, current: Version, key: &str) -> Result<(Version, PathBuf), Error> {
        if let Some(version) = self.read_back()
            && version != current
        {
            if self.checks(version, key).is_ok() {
                return Ok((version, self.folder(version)));
            }
            if let Some((kept, program)) = self.kept()
                && kept == version
            {
                return Ok((kept, program));
            }
        }
        self.installed()
            .into_iter()
            .filter(|version| *version < current)
            .filter(|version| self.checks(*version, key).is_ok())
            .max()
            .map(|version| (version, self.folder(version)))
            .ok_or(Error::NoEarlier)
    }

    fn folder(&self, version: Version) -> PathBuf {
        self.root.join(version.to_string()).join(PROGRAM)
    }

    /// The program that the first update replaced, when the person had put it there by hand.
    /// `--back` leads to it, and to nothing else that has no signed list.
    fn kept(&self) -> Option<(Version, PathBuf)> {
        let folder = self.root.join(KEPT);
        let program = folder.join(PROGRAM);
        let version = Version::parse(fs::read_to_string(folder.join(KEPT_VERSION)).ok()?.trim())?;
        (program.symlink_metadata().is_ok_and(|meta| meta.is_file())
            && probe(&program) == Some(version))
        .then_some((version, program))
    }

    /// Keeps the program being replaced when no version folder of the place holds it, so that
    /// the first update over a NUVO put there by hand leaves a way back.
    fn keep_hand_put(&self, current: Version, program: &Path) -> Result<(), Error> {
        if self
            .root
            .join(current.to_string())
            .symlink_metadata()
            .is_ok()
            || self.kept().is_some_and(|(kept, _)| kept == current)
        {
            return Ok(());
        }
        let bytes = fs::read(program).map_err(|err| write_error(&self.root, &err))?;
        if bytes.len() as u64 > UNPACK_LIMIT {
            return Err(Error::Failed);
        }
        let folder = self.root.join(KEPT);
        self.write(remove_tree(&folder))?;
        self.write(DirBuilder::new().mode(0o700).create(&folder))?;
        let mut file = self.own_file(&folder.join(PROGRAM), true, 0o700)?;
        self.write(file.write_all(&bytes))?;
        self.write(file.sync_all())?;
        let mut version = self.private(&folder.join(KEPT_VERSION), true)?;
        self.write(version.write_all(format!("{current}\n").as_bytes()))?;
        self.write(version.sync_all())?;
        self.write(File::open(&folder).and_then(|dir| unix::fsync(&dir).map_err(Into::into)))
    }

    /// Whether `--back` can lead back to this version: it passes its signed list, or it is the
    /// program that the first update kept.
    fn way_back(&self, current: Version, key: &str) -> bool {
        self.checks(current, key).is_ok() || self.kept().is_some_and(|(kept, _)| kept == current)
    }

    fn installed(&self) -> Vec<Version> {
        installed(&self.root)
    }

    /// A version in the place passes only when its own signed list covers the program there.
    fn checks(&self, version: Version, key: &str) -> Result<(), Error> {
        passes(&self.root, self.platform, version, key)
            .then_some(())
            .ok_or(Error::NoEarlier)
    }

    /// A small sentence in the place, written whole or not at all.
    pub(super) fn record(&self, name: &str, text: &str) -> Result<(), Error> {
        let path = self.root.join(name);
        let temporary = self.root.join(format!("{name}.new"));
        let _ = fs::remove_file(&temporary);
        let mut file = self.private(&temporary, true)?;
        self.write(file.write_all(text.as_bytes()))?;
        self.write(file.write_all(b"\n"))?;
        self.write(file.sync_all())?;
        self.write(fs::rename(&temporary, &path))?;
        self.write(File::open(&self.root).and_then(|dir| unix::fsync(&dir).map_err(Into::into)))
    }

    fn read_back(&self) -> Option<Version> {
        let text = fs::read_to_string(self.root.join(BACK)).ok()?;
        Version::parse(text.trim_end_matches(['\r', '\n']))
    }

    /// The version the person left with `--back`, which a look of its own does not put back.
    pub(super) fn left(&self) -> Option<Version> {
        self.read_back()
    }

    fn write_back(&self, version: Option<Version>) -> Result<(), Error> {
        let path = self.root.join(BACK);
        let Some(version) = version else {
            return match fs::remove_file(&path) {
                Err(err) if err.kind() != io::ErrorKind::NotFound => {
                    Err(write_error(&self.root, &err))
                }
                _ => Ok(()),
            };
        };
        self.record(BACK, &version.to_string())
    }

    /// A file in the place that only its owner can read and write, through no link.
    fn private(&self, path: &Path, create: bool) -> Result<File, Error> {
        self.own_file(path, create, 0o600)
    }

    /// The same, with a mode the program kept for `--back` needs to be run.
    fn own_file(&self, path: &Path, create: bool, mode: u32) -> Result<File, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|err| write_error(&self.root, &err))?;
        let meta = file
            .metadata()
            .map_err(|err| write_error(&self.root, &err))?;
        let ours = unsafe { libc::geteuid() };
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != ours || meta.mode() & 0o077 != 0 {
            return Err(Error::NotWritable(self.root.clone()));
        }
        Ok(file)
    }

    fn write<T>(&self, result: io::Result<T>) -> Result<T, Error> {
        result.map_err(|err| write_error(&self.root, &err))
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Some(file) = self.held.take() {
            let _ = unix::flock(&file, unix::FlockOperation::Unlock);
        }
        let _ = &self.directory;
    }
}

fn linked(path: &Path) -> bool {
    path.ancestors().any(|part| {
        part.symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink())
    })
}

pub(super) fn same(one: &Path, other: &Path) -> bool {
    identity(one)
        .ok()
        .is_some_and(|one| identity(other).ok() == Some(one))
}

/// What the reader keeps of a package: the program and the licences, and nothing else.
fn unpack(package: &[u8], version: Version, stage: &Path) -> Result<(), io::Error> {
    let invalid = || io::ErrorKind::InvalidData.into();
    let top = format!("nuvo-{version}");
    let mut archive = tar::Archive::new(GzDecoder::new(package));
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if !(kind.is_dir() || kind.is_file()) {
            return Err(invalid());
        }
        let path = entry.path_bytes().into_owned();
        let name = std::str::from_utf8(&path).map_err(|_| invalid())?;
        let name = if kind.is_dir() {
            name.strip_suffix('/').unwrap_or(name)
        } else {
            name
        };
        let mut parts = name.split('/');
        if parts.next() != Some(top.as_str()) {
            return Err(invalid());
        }
        let parts: Vec<_> = parts.collect();
        if parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
        {
            return Err(invalid());
        }
        let program = parts == [PROGRAM] && kind.is_file();
        let licences = parts.first() == Some(&LICENCES) && (parts.len() > 1 || kind.is_dir());
        let folder = parts.is_empty() && kind.is_dir();
        if !(program || licences || folder) {
            return Err(invalid());
        }
        let destination = stage.join(parts.join("/"));
        if !seen.insert(destination.clone()) {
            return Err(invalid());
        }
        if kind.is_dir() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&destination)?;
            continue;
        }
        total += entry.size();
        if total > UNPACK_LIMIT {
            return Err(invalid());
        }
        let mut parent = DirBuilder::new();
        parent.recursive(true).mode(0o700);
        parent.create(destination.parent().ok_or_else(invalid)?)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(if program { 0o700 } else { 0o600 })
            .open(&destination)?;
        io::copy(&mut entry, &mut file)?;
        file.sync_all()?;
    }
    if !seen.contains(&stage.join(PROGRAM)) {
        return Err(invalid());
    }
    Ok(())
}

/// A folder that an interrupted update left behind, and nothing that is mounted in it.
fn remove_tree(path: &Path) -> io::Result<()> {
    let meta = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if !meta.is_dir() {
        return fs::remove_file(path);
    }
    for entry in fs::read_dir(path)? {
        remove_tree(&entry?.path())?;
    }
    fs::remove_dir(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_default_folder_of_nuvo_is_closed_to_others() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let (default, other) = (home.join("nuvo"), home.join("named"));
        for folder in [&default, &other] {
            fs::create_dir(folder).unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
        }
        close_own(&default, &default);
        close_own(&other, &default);
        assert_eq!(fs::metadata(&default).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&other).unwrap().mode() & 0o777, 0o755);
    }

    #[test]
    fn only_the_folder_itself_and_never_a_link_leads_into_the_place() {
        let home = tempfile::tempdir().unwrap();
        let real = home.path().join("real");
        fs::create_dir(&real).unwrap();
        let link = home.path().join("link");
        symlink(&real, &link).unwrap();
        assert!(!linked(&real));
        assert!(linked(&link));
        assert!(linked(&link.join("nuvo")));
        // The home folder is nobody's project.
        let project = home.path().join("project");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!below_project(&real, Some(&project)));
        let expected = if cfg!(target_os = "macos") {
            "/home/a/Library/Application Support/nuvo"
        } else {
            "/home/a/.local/share/nuvo"
        };
        assert_eq!(default_root(Path::new("/home/a")), PathBuf::from(expected));
    }
}
