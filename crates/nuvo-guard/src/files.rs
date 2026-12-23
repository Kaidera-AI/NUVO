// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod bundle;

use std::{
    fs::{File, Metadata},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    sync::Arc,
};

use rustix::{
    fs::{self, Dir, Mode, OFlags},
    io::Errno,
    process::geteuid,
};
use sha2::{Digest, Sha256};

use crate::{
    AuthorizedCall, FileOperation, GuardRefusal, Workspace, WorkspaceGuard, policy::RelativePath,
};
pub use bundle::{BundleFile, BundleSnapshot};

pub const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 1024;
type Result<T> = std::result::Result<T, GuardRefusal>;

#[derive(Debug, Eq, PartialEq)]
pub struct DirectoryEntry {
    pub name: String,
    pub directory: bool,
    path: String,
}

impl DirectoryEntry {
    pub fn path(&self) -> &str {
        &self.path
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Effect {
    pub path: String,
    pub operation: FileOperation,
    pub previous: Option<[u8; 32]>,
    pub intended: [u8; 32],
}

impl Effect {
    pub fn changed(&self) -> bool {
        self.previous != Some(self.intended)
    }
}

/// The engine binds these calls to its current lease, turn and effect key.
/// A successful commitment precedes every operation that can change bytes.
pub trait EffectGate {
    /// Recheck the authority immediately before a workspace mutation.
    fn effect_allowed(&self) -> bool {
        true
    }

    /// Screen private bytes without admitting them as a read or writing evidence.
    fn screen_write(&mut self, previous: Option<&[u8]>, next: &[u8]) -> bool;
    fn commit_effect(&mut self, effect: &Effect) -> bool;
    fn confirm_effect(&mut self, effect: &Effect) -> bool;
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Object {
    device: u64,
    inode: u64,
}

impl Object {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    fn from_file(file: &File) -> Result<Self> {
        Ok(Self::from_metadata(&metadata(file)?))
    }
}

fn metadata(file: &File) -> Result<Metadata> {
    file.metadata().map_err(|_| GuardRefusal::InputUnavailable)
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn file_flags(access: OFlags) -> OFlags {
    access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOCTTY
}

fn map_open(error: Errno) -> GuardRefusal {
    match error {
        Errno::LOOP | Errno::NOTDIR => GuardRefusal::PathEscape,
        Errno::NOENT => GuardRefusal::NotFound,
        Errno::ACCESS | Errno::PERM => GuardRefusal::GuardDenied,
        _ => GuardRefusal::InputUnavailable,
    }
}

fn validate(file: &File, device: u64, directory_ok: bool) -> Result<Metadata> {
    let info = metadata(file)?;
    if info.dev() != device {
        return Err(GuardRefusal::PathEscape);
    }
    if (directory_ok && info.is_dir()) || (info.is_file() && info.nlink() == 1) {
        return Ok(info);
    }
    Err(GuardRefusal::GuardDenied)
}

fn exclude_private(file: &File, private: &[File]) -> Result<()> {
    let object = Object::from_file(file)?;
    for forbidden in private {
        if object == Object::from_file(forbidden)? {
            return Err(GuardRefusal::CredentialPath);
        }
    }
    Ok(())
}

fn check_directory_owner_mode(owner: u32, mode: u32, worker: u32) -> Result<()> {
    if (owner != 0 && owner != worker) || mode & 0o022 != 0 {
        return Err(GuardRefusal::GuardDenied);
    }
    Ok(())
}

pub(crate) fn open_root(path: &Path, private: &[File]) -> Result<File> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(GuardRefusal::PathEscape);
    }
    let worker = geteuid().as_raw();
    let mut directory = File::from(fs::open("/", dir_flags(), Mode::empty()).map_err(map_open)?);
    let info = metadata(&directory)?;
    check_directory_owner_mode(info.uid(), info.mode(), worker)?;
    exclude_private(&directory, private)?;
    for part in components {
        let Component::Normal(name) = part else {
            return Err(GuardRefusal::PathEscape);
        };
        directory = open_directory(&directory, Path::new(name))?;
        let info = metadata(&directory)?;
        check_directory_owner_mode(info.uid(), info.mode(), worker)?;
        exclude_private(&directory, private)?;
    }
    Ok(directory)
}

fn open_directory(parent: &File, name: &Path) -> Result<File> {
    let directory =
        File::from(fs::openat(parent, name, dir_flags(), Mode::empty()).map_err(map_open)?);
    if !metadata(&directory)?.is_dir() {
        return Err(GuardRefusal::PathEscape);
    }
    Ok(directory)
}

impl Workspace {
    fn checked_root(&self) -> Result<File> {
        let root = open_root(&self.root_path, &self.private)?;
        let identity = Object::from_file(&self.root)?;
        if Object::from_file(&root)? != identity {
            return Err(GuardRefusal::PathChanged);
        }
        Ok(root)
    }

    pub(crate) fn directory<'a>(&self, parts: impl IntoIterator<Item = &'a str>) -> Result<File> {
        directory_from(self.checked_root()?, parts, &self.private)
    }
}

fn descend(directory: &File, name: &str, device: u64, private: &[File]) -> Result<File> {
    let next = open_directory(directory, Path::new(name))?;
    exclude_private(&next, private)?;
    if Object::from_file(&next)?.device != device {
        return Err(GuardRefusal::PathEscape);
    }
    Ok(next)
}

fn directory_from<'a>(
    mut directory: File,
    parts: impl IntoIterator<Item = &'a str>,
    private: &[File],
) -> Result<File> {
    let device = Object::from_file(&directory)?.device;
    exclude_private(&directory, private)?;
    for name in parts {
        directory = descend(&directory, name, device, private)?;
    }
    Ok(directory)
}

/// A profile-selected subdirectory held across related reads. Each relative read
/// still requires authorization against the workspace-wide scope and deny floor.
/// Inputs used as trusted configuration must be outside the workspace write set.
pub struct ReadRoot<'a> {
    workspace: &'a Arc<Workspace>,
    path: RelativePath,
    directory: File,
}

impl WorkspaceGuard {
    pub fn pin_read_root(&self, root: &str) -> Result<ReadRoot<'_>> {
        let path = RelativePath::parse(root, true)?;
        self.workspace.scope.check_floor(&path)?;
        let directory = self.workspace.directory(path.parts())?;
        Ok(ReadRoot {
            workspace: &self.workspace,
            path,
            directory,
        })
    }
}

impl ReadRoot<'_> {
    pub fn snapshot(&self, path: &str) -> Result<Vec<u8>> {
        let relative = RelativePath::parse(path, false)?;
        let full = if self.path.as_str() == "." {
            relative.as_str().to_owned()
        } else {
            format!("{}/{}", self.path.as_str(), relative.as_str())
        };
        let full = RelativePath::parse(&full, false)?;
        self.workspace.scope.authorize(&full, FileOperation::Read)?;
        if self
            .workspace
            .scope
            .authorize(&full, FileOperation::Write)
            .is_ok()
        {
            return Err(GuardRefusal::GuardDenied);
        }
        let call = AuthorizedCall {
            workspace: Arc::clone(self.workspace),
            operation: FileOperation::Read,
            path: full,
            bundle: None,
        };
        let mut parts = relative.parts().collect::<Vec<_>>();
        let name = parts.pop().ok_or(GuardRefusal::PathEscape)?;
        let start = self
            .directory
            .try_clone()
            .map_err(|_| GuardRefusal::InputUnavailable)?;
        let parent = directory_from(start, parts, &self.workspace.private)?;
        let target = PinnedFile::open_at(&call, parent, name, OFlags::RDONLY, false)?;
        let content = target.read()?;
        let latest = self.workspace.directory(self.path.parts())?;
        if Object::from_file(&latest)? != Object::from_file(&self.directory)? {
            return Err(GuardRefusal::PathChanged);
        }
        Ok(content)
    }
}

fn open_file(parent: &File, name: &str, access: OFlags) -> Result<File> {
    let file =
        File::from(fs::openat(parent, name, file_flags(access), Mode::empty()).map_err(map_open)?);
    validate(&file, Object::from_file(parent)?.device, false)?;
    Ok(file)
}

fn stamp(info: &Metadata) -> (Object, u64, i64, i64, i64, i64, u64) {
    (
        Object::from_metadata(info),
        info.len(),
        info.mtime(),
        info.mtime_nsec(),
        info.ctime(),
        info.ctime_nsec(),
        info.nlink(),
    )
}

fn snapshot(file: &File) -> Result<Vec<u8>> {
    bounded_snapshot(file, MAX_FILE_BYTES).map(|(bytes, _)| bytes)
}

fn bounded_snapshot(file: &File, limit: usize) -> Result<(Vec<u8>, u32)> {
    let previous = metadata(file)?;
    if !previous.is_file() || previous.nlink() != 1 {
        return Err(GuardRefusal::GuardDenied);
    }
    if previous.len() > limit as u64 {
        return Err(GuardRefusal::LimitExceeded);
    }
    let mut cursor = file;
    cursor
        .seek(SeekFrom::Start(0))
        .map_err(|_| GuardRefusal::InputUnavailable)?;
    let mut bytes = Vec::new();
    cursor
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| GuardRefusal::InputUnavailable)?;
    if bytes.len() > limit {
        return Err(GuardRefusal::LimitExceeded);
    }
    if stamp(&metadata(file)?) != stamp(&previous) || bytes.len() as u64 != previous.len() {
        return Err(GuardRefusal::PathChanged);
    }
    Ok((bytes, previous.mode()))
}

struct PinnedFile<'a> {
    call: &'a AuthorizedCall,
    parent: File,
    file: Option<File>,
}

impl<'a> PinnedFile<'a> {
    fn open(call: &'a AuthorizedCall, access: OFlags, allow_missing: bool) -> Result<Self> {
        let (parent, name) = call.parent()?;
        Self::open_at(call, parent, name, access, allow_missing)
    }

    fn open_at(
        call: &'a AuthorizedCall,
        parent: File,
        name: &str,
        access: OFlags,
        allow_missing: bool,
    ) -> Result<Self> {
        let file = match open_file(&parent, name, access) {
            Ok(file) => {
                exclude_private(&file, &call.workspace.private)?;
                Some(file)
            }
            Err(GuardRefusal::NotFound) if allow_missing => None,
            Err(error) => return Err(error),
        };
        Ok(Self { call, parent, file })
    }

    fn create(&mut self, effect_allowed: &dyn Fn() -> bool) -> Result<()> {
        let name = self
            .call
            .path
            .parts()
            .last()
            .ok_or(GuardRefusal::PathEscape)?;
        if !effect_allowed() {
            return Err(GuardRefusal::EffectNotAuthorized);
        }
        let file = self.exclusive_create(name)?;
        self.file = Some(file);
        let valid = self.revalidate().is_ok();
        let still_allowed = effect_allowed();
        if !valid || !still_allowed {
            // The admitted exclusive creation authorizes compensating unlink of
            // only this unchanged empty inode, even after the window closes.
            self.rollback_empty_creation(name)?;
            return Err(if still_allowed {
                GuardRefusal::PathChanged
            } else {
                GuardRefusal::EffectNotAuthorized
            });
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn exclusive_create(&self, name: &str) -> Result<File> {
        let resolve =
            fs::ResolveFlags::BENEATH | fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV;
        // Managed turns must create through the already checked parent.
        let (directory, path) = if self.call.bundle.is_some() {
            (&self.parent, name)
        } else {
            (&self.call.workspace.root, self.call.path.as_str())
        };
        fs::openat2(
            directory,
            path,
            file_flags(OFlags::RDWR) | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
            resolve,
        )
        .map(File::from)
        .map_err(|error| match error {
            Errno::EXIST | Errno::AGAIN => GuardRefusal::PathChanged,
            Errno::XDEV => GuardRefusal::PathEscape,
            Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP => GuardRefusal::GuardDenied,
            _ => map_open(error),
        })
    }

    #[cfg(target_os = "macos")]
    fn exclusive_create(&self, name: &str) -> Result<File> {
        fs::openat(
            &self.parent,
            name,
            file_flags(OFlags::RDWR) | OFlags::CREATE | OFlags::EXCL,
            Mode::RUSR | Mode::WUSR,
        )
        .map(File::from)
        .map_err(|error| match error {
            Errno::EXIST => GuardRefusal::PathChanged,
            _ => map_open(error),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn exclusive_create(&self, _name: &str) -> Result<File> {
        Err(GuardRefusal::GuardDenied)
    }

    fn rollback_empty_creation(&self, name: &str) -> Result<()> {
        let file = self.file.as_ref().ok_or(GuardRefusal::EffectUncertain)?;
        if unlink_empty_creation(&self.parent, name, file)? {
            return Ok(());
        }
        // Linux creation resolves from the workspace root. A replacement
        // parent may contain the new inode, so check that descriptor as well.
        #[cfg(target_os = "linux")]
        if self.call.bundle.is_none()
            && let Ok((parent, _)) = self.call.parent()
            && unlink_empty_creation(&parent, name, file)?
        {
            return Ok(());
        }
        Err(GuardRefusal::EffectUncertain)
    }

    fn snapshot(&self) -> Result<Option<Vec<u8>>> {
        self.file.as_ref().map(snapshot).transpose()
    }

    fn read(&self) -> Result<Vec<u8>> {
        self.revalidate()?;
        let content = self.snapshot()?.ok_or(GuardRefusal::NotFound)?;
        self.revalidate()?;
        Ok(content)
    }

    // Check the present path against the descriptors we actually selected.
    // Data IO uses the selected descriptor, never the opened verifier.
    fn revalidate(&self) -> Result<()> {
        let changed = |_| GuardRefusal::PathChanged;
        let (parent, name) = self.call.parent().map_err(changed)?;
        if Object::from_file(&parent)? != Object::from_file(&self.parent)? {
            return Err(GuardRefusal::PathChanged);
        }
        match (open_file(&parent, name, OFlags::RDONLY), &self.file) {
            (Err(GuardRefusal::NotFound), None) => Ok(()),
            (Ok(observed), Some(expected))
                if Object::from_file(&observed)? == Object::from_file(expected)? =>
            {
                exclude_private(expected, &self.call.workspace.private)?;
                validate(expected, Object::from_file(&parent)?.device, false)?;
                Ok(())
            }
            _ => Err(GuardRefusal::PathChanged),
        }
    }
}

fn unlink_empty_creation(parent: &File, name: &str, created: &File) -> Result<bool> {
    let uncertain = |_| GuardRefusal::EffectUncertain;
    let original = created.metadata().map_err(uncertain)?;
    if original.nlink() == 0 {
        // The inode is already unlinked. Sync the descriptor we can prove
        // contained it before treating the namespace rollback as durable.
        return Err(GuardRefusal::EffectUncertain);
    }
    if !original.is_file() || original.nlink() != 1 || original.len() != 0 {
        return Err(GuardRefusal::EffectUncertain);
    }
    let observed = match open_file(parent, name, OFlags::RDONLY) {
        Ok(file) => file,
        Err(GuardRefusal::NotFound) => return Ok(false),
        Err(_) => return Err(GuardRefusal::EffectUncertain),
    };
    if Object::from_file(&observed).map_err(|_| GuardRefusal::EffectUncertain)?
        != Object::from_metadata(&original)
    {
        return Ok(false);
    }
    if stamp(&created.metadata().map_err(uncertain)?) != stamp(&original) {
        return Err(GuardRefusal::EffectUncertain);
    }
    fs::unlinkat(parent, name, fs::AtFlags::empty()).map_err(|_| GuardRefusal::EffectUncertain)?;
    if created.metadata().map_err(uncertain)?.nlink() != 0 {
        return Err(GuardRefusal::EffectUncertain);
    }
    parent.sync_all().map_err(uncertain)?;
    Ok(true)
}

impl AuthorizedCall {
    fn directory<'a>(&self, parts: impl IntoIterator<Item = &'a str>) -> Result<File> {
        match &self.bundle {
            Some(bundle) => bundle.live_directory(&self.workspace, parts),
            None => self.workspace.directory(parts),
        }
    }

    fn parent(&self) -> Result<(File, &str)> {
        let mut parts: Vec<_> = self.path.parts().collect();
        let name = parts.pop().ok_or(GuardRefusal::PathEscape)?;
        Ok((self.directory(parts)?, name))
    }

    pub fn snapshot(&self) -> Result<Vec<u8>> {
        if !matches!(self.operation, FileOperation::Read | FileOperation::Grep) {
            return Err(GuardRefusal::GuardDenied);
        }
        if let Some((bundle, path)) = self.bundle_path() {
            let bytes = &bundle
                .files()
                .get(path)
                .ok_or(GuardRefusal::NotFound)?
                .bytes;
            if bytes.len() > MAX_FILE_BYTES {
                return Err(GuardRefusal::LimitExceeded);
            }
            return Ok(bytes.clone());
        }
        PinnedFile::open(self, OFlags::RDONLY, false)?.read()
    }

    pub fn children(&self) -> Result<Vec<DirectoryEntry>> {
        if self.operation != FileOperation::List {
            return Err(GuardRefusal::GuardDenied);
        }
        if let Some((bundle, path)) = self.bundle_path() {
            return bundle.children(&self.workspace, &self.path, path);
        }
        let directory = self.directory(self.path.parts())?;
        let identity = Object::from_file(&directory)?;
        let entries = Dir::read_from(&directory).map_err(map_open)?;
        let mut visible = Vec::new();
        for (index, entry) in entries.enumerate() {
            if index >= MAX_DIRECTORY_ENTRIES + 2 {
                return Err(GuardRefusal::LimitExceeded);
            }
            let entry = entry.map_err(map_open)?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let Ok(path) = self.path.child(name) else {
                continue;
            };
            if self
                .workspace
                .scope
                .authorize(&path, FileOperation::Read)
                .is_err()
            {
                continue;
            }
            let Ok(fd) = fs::openat(&directory, name, file_flags(OFlags::RDONLY), Mode::empty())
            else {
                continue;
            };
            let file = File::from(fd);
            if exclude_private(&file, &self.workspace.private).is_err() {
                continue;
            }
            let Ok(info) = validate(&file, identity.device, true) else {
                continue;
            };
            if info.is_dir()
                && self
                    .workspace
                    .scope
                    .authorize(&path, FileOperation::List)
                    .is_err()
            {
                continue;
            }
            visible.push(DirectoryEntry {
                name: name.to_owned(),
                directory: info.is_dir(),
                path: path.as_str().to_owned(),
            });
        }
        let current = self
            .directory(self.path.parts())
            .map_err(|_| GuardRefusal::PathChanged)?;
        if Object::from_file(&current)? != identity {
            return Err(GuardRefusal::PathChanged);
        }
        visible.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        Ok(visible)
    }

    pub fn prepare_write(&self) -> Result<PreparedWrite<'_>> {
        if !matches!(self.operation, FileOperation::Write | FileOperation::Edit) {
            return Err(GuardRefusal::GuardDenied);
        }
        if self.bundle_path().is_some() {
            return Err(GuardRefusal::GuardDenied);
        }
        let target = PinnedFile::open(self, OFlags::RDWR, self.operation == FileOperation::Write)?;
        target.revalidate()?;
        let previous = target.snapshot()?;
        target.revalidate()?;
        Ok(PreparedWrite { target, previous })
    }
}

pub struct PreparedWrite<'a> {
    target: PinnedFile<'a>,
    previous: Option<Vec<u8>>,
}

impl PreparedWrite<'_> {
    /// Private snapshot for the authorized edit. Filter and admit it before use.
    pub fn edit_preimage(&self) -> Result<&[u8]> {
        if self.target.call.operation != FileOperation::Edit {
            return Err(GuardRefusal::GuardDenied);
        }
        self.previous.as_deref().ok_or(GuardRefusal::NotFound)
    }

    pub fn apply(mut self, bytes: &[u8], journal: &mut impl EffectGate) -> Result<Effect> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err(GuardRefusal::LimitExceeded);
        }
        if !journal.screen_write(self.previous.as_deref(), bytes) {
            return Err(GuardRefusal::GuardDenied);
        }
        let effect = Effect {
            path: self.target.call.path().to_owned(),
            operation: self.target.call.operation,
            previous: self
                .previous
                .as_ref()
                .map(|input| Sha256::digest(input).into()),
            intended: Sha256::digest(bytes).into(),
        };
        self.target.revalidate()?;
        if self.previous.as_deref() == Some(bytes) {
            if self.target.snapshot()? != self.previous {
                return Err(GuardRefusal::PathChanged);
            }
            self.target.revalidate()?;
            return Ok(effect);
        }
        if !journal.effect_allowed() || !journal.commit_effect(&effect) {
            return Err(GuardRefusal::EffectNotAuthorized);
        }
        self.target.revalidate()?;
        if self.target.snapshot()? != self.previous {
            return Err(GuardRefusal::PathChanged);
        }
        self.target.revalidate()?;

        let created = self.target.file.is_none();
        if created {
            self.target.create(&|| journal.effect_allowed())?;
        } else {
            self.target
                .revalidate()
                .map_err(|_| GuardRefusal::EffectUncertain)?;
        }
        let file = self
            .target
            .file
            .as_ref()
            .ok_or(GuardRefusal::EffectUncertain)?;
        let mut writer = file;
        writer
            .seek(SeekFrom::Start(0))
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        if !journal.effect_allowed() {
            return Err(if created {
                GuardRefusal::EffectUncertain
            } else {
                GuardRefusal::EffectNotAuthorized
            });
        }
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if !journal.effect_allowed() {
                return Err(GuardRefusal::EffectUncertain);
            }
            match writer.write(remaining) {
                Ok(0) => return Err(GuardRefusal::EffectUncertain),
                Ok(written) => remaining = &remaining[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Err(GuardRefusal::EffectUncertain),
            }
        }
        if !journal.effect_allowed() {
            return Err(GuardRefusal::EffectUncertain);
        }
        file.set_len(bytes.len() as u64)
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        file.sync_all().map_err(|_| GuardRefusal::EffectUncertain)?;
        if created {
            self.target
                .parent
                .sync_all()
                .map_err(|_| GuardRefusal::EffectUncertain)?;
        }
        self.target
            .revalidate()
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        if snapshot(file).map_err(|_| GuardRefusal::EffectUncertain)? != bytes {
            return Err(GuardRefusal::EffectUncertain);
        }
        self.target
            .revalidate()
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        if !journal.effect_allowed() || !journal.confirm_effect(&effect) {
            return Err(GuardRefusal::EffectUncertain);
        }
        Ok(effect)
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use crate::{Guard, Request, Rule};
    use std::{fs as std_fs, os::unix::fs::PermissionsExt};

    #[test]
    fn refuses_writable_workspace_ancestors_including_sticky_parents() {
        for mode in [0o770, 0o707, 0o1777] {
            let scratch = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let parent = scratch.path().canonicalize().unwrap().join("parent");
            let root = parent.join("workspace");
            std_fs::create_dir(&parent).unwrap();
            std_fs::create_dir(&root).unwrap();
            std_fs::set_permissions(&parent, std_fs::Permissions::from_mode(mode)).unwrap();
            assert!(
                matches!(
                    WorkspaceGuard::open(&root, &[], &[Rule::Tree(".")], &[]),
                    Err(GuardRefusal::GuardDenied)
                ),
                "mode {mode:o}"
            );
            assert_eq!(std_fs::read_dir(&root).unwrap().count(), 0);
        }
    }

    #[test]
    fn permits_root_and_worker_ownership_and_refuses_another_users_parent() {
        assert_eq!(check_directory_owner_mode(1000, 0o755, 1000), Ok(()));
        assert_eq!(check_directory_owner_mode(0, 0o755, 1000), Ok(()));
        assert_eq!(
            check_directory_owner_mode(1001, 0o755, 1000),
            Err(GuardRefusal::GuardDenied),
        );
    }

    #[test]
    fn trusted_workspace_ancestry_passes_the_descriptor_walk() {
        let scratch = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = scratch.path().canonicalize().unwrap().join("workspace");
        std_fs::create_dir(&root).unwrap();
        assert!(WorkspaceGuard::open(&root, &[], &[Rule::Tree(".")], &[]).is_ok());
    }

    #[test]
    fn creation_with_a_different_parent_is_refused_and_empty_entry_is_rolled_back() {
        let scratch = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = scratch.path().canonicalize().unwrap();
        std_fs::create_dir(root.join("admitted")).unwrap();
        std_fs::create_dir(root.join("spare")).unwrap();
        let guard = WorkspaceGuard::open(&root, &[], &[Rule::Tree("admitted")], &[]).unwrap();
        let call = guard
            .authorize(Request {
                operation: FileOperation::Write,
                path: "admitted/fixture.txt".into(),
            })
            .unwrap();
        // Supply two ordinary fixture directories to make the identity mismatch
        // deterministic without depending on how the OS schedules a rename.
        for (expire_during_create, refusal) in [
            (false, GuardRefusal::PathChanged),
            (true, GuardRefusal::EffectNotAuthorized),
        ] {
            let mut target = PinnedFile {
                call: &call,
                parent: open_root(&root.join("spare"), &[]).unwrap(),
                file: None,
            };
            let first_check = std::cell::Cell::new(true);
            assert_eq!(
                target.create(&|| first_check.replace(false) || !expire_during_create),
                Err(refusal)
            );
            assert!(!root.join("admitted/fixture.txt").exists());
            assert!(!root.join("spare/fixture.txt").exists());
        }
    }

    #[test]
    fn rollback_refuses_unrelated_or_modified_entries() {
        let scratch = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let root = scratch.path().canonicalize().unwrap();
        let parent = open_root(&root, &[]).unwrap();
        let created = File::create(root.join("created")).unwrap();
        std_fs::write(root.join("unrelated"), b"unrelated fixture").unwrap();
        assert_eq!(
            unlink_empty_creation(&parent, "unrelated", &created),
            Ok(false)
        );
        assert_eq!(
            std_fs::read(root.join("unrelated")).unwrap(),
            b"unrelated fixture"
        );

        std_fs::write(root.join("created"), b"changed fixture").unwrap();
        assert_eq!(
            unlink_empty_creation(&parent, "created", &created),
            Err(GuardRefusal::EffectUncertain),
        );
        assert_eq!(
            std_fs::read(root.join("created")).unwrap(),
            b"changed fixture"
        );
    }
}
