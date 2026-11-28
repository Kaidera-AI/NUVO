// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    fs::{File, Metadata},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    sync::Arc,
};

use rustix::{
    fs::{self, Dir, Mode, OFlags},
    io::Errno,
};
use sha2::{Digest, Sha256};

use crate::{
    AuthorizedCall, FileOperation, GuardRefusal, Workspace, WorkspaceGuard, policy::RelativePath,
};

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

pub(crate) fn open_root(path: &Path, private: &[File]) -> Result<File> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir) {
        return Err(GuardRefusal::PathEscape);
    }
    let mut directory = File::from(fs::open("/", dir_flags(), Mode::empty()).map_err(map_open)?);
    exclude_private(&directory, private)?;
    for part in components {
        let Component::Normal(name) = part else {
            return Err(GuardRefusal::PathEscape);
        };
        directory = open_directory(&directory, Path::new(name))?;
        exclude_private(&directory, private)?;
    }
    if !metadata(&directory)?.is_dir() {
        return Err(GuardRefusal::PathEscape);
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
    pub(crate) fn directory<'a>(&self, parts: impl IntoIterator<Item = &'a str>) -> Result<File> {
        let root = open_root(&self.root_path, &self.private)?;
        let identity = Object::from_file(&self.root)?;
        if Object::from_file(&root)? != identity {
            return Err(GuardRefusal::PathChanged);
        }
        directory_from(root, parts, &self.private)
    }

    fn parent<'a>(&self, path: &'a RelativePath) -> Result<(File, &'a str)> {
        let mut parts: Vec<_> = path.parts().collect();
        let name = parts.pop().ok_or(GuardRefusal::PathEscape)?;
        Ok((self.directory(parts)?, name))
    }
}

fn directory_from<'a>(
    mut directory: File,
    parts: impl IntoIterator<Item = &'a str>,
    private: &[File],
) -> Result<File> {
    let device = Object::from_file(&directory)?.device;
    exclude_private(&directory, private)?;
    for name in parts {
        directory = open_directory(&directory, Path::new(name))?;
        exclude_private(&directory, private)?;
        if Object::from_file(&directory)?.device != device {
            return Err(GuardRefusal::PathEscape);
        }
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
    let previous = metadata(file)?;
    if !previous.is_file() || previous.nlink() != 1 {
        return Err(GuardRefusal::GuardDenied);
    }
    if previous.len() > MAX_FILE_BYTES as u64 {
        return Err(GuardRefusal::LimitExceeded);
    }
    let mut cursor = file;
    cursor
        .seek(SeekFrom::Start(0))
        .map_err(|_| GuardRefusal::InputUnavailable)?;
    let mut bytes = Vec::new();
    cursor
        .take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| GuardRefusal::InputUnavailable)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(GuardRefusal::LimitExceeded);
    }
    if stamp(&metadata(file)?) != stamp(&previous) || bytes.len() as u64 != previous.len() {
        return Err(GuardRefusal::PathChanged);
    }
    Ok(bytes)
}

struct PinnedFile<'a> {
    call: &'a AuthorizedCall,
    parent: File,
    file: Option<File>,
}

impl<'a> PinnedFile<'a> {
    fn open(call: &'a AuthorizedCall, access: OFlags, allow_missing: bool) -> Result<Self> {
        let (parent, name) = call.workspace.parent(&call.path)?;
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
        let (parent, name) = self
            .call
            .workspace
            .parent(&self.call.path)
            .map_err(changed)?;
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

impl AuthorizedCall {
    pub fn snapshot(&self) -> Result<Vec<u8>> {
        if !matches!(self.operation, FileOperation::Read | FileOperation::Grep) {
            return Err(GuardRefusal::GuardDenied);
        }
        PinnedFile::open(self, OFlags::RDONLY, false)?.read()
    }

    pub fn children(&self) -> Result<Vec<DirectoryEntry>> {
        if self.operation != FileOperation::List {
            return Err(GuardRefusal::GuardDenied);
        }
        let directory = self.workspace.directory(self.path.parts())?;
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
            .workspace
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
        if !journal.commit_effect(&effect) {
            return Err(GuardRefusal::EffectNotAuthorized);
        }
        self.target.revalidate()?;
        if self.target.snapshot()? != self.previous {
            return Err(GuardRefusal::PathChanged);
        }
        self.target.revalidate()?;

        let created = self.target.file.is_none();
        if created {
            let name = self
                .target
                .call
                .path
                .parts()
                .last()
                .ok_or(GuardRefusal::PathEscape)?;
            let file = File::from(
                fs::openat(
                    &self.target.parent,
                    name,
                    file_flags(OFlags::RDWR) | OFlags::CREATE | OFlags::EXCL,
                    Mode::RUSR | Mode::WUSR,
                )
                .map_err(|error| {
                    if error == Errno::EXIST {
                        GuardRefusal::PathChanged
                    } else {
                        map_open(error)
                    }
                })?,
            );
            self.target.file = Some(file);
        }
        let file = self
            .target
            .file
            .as_ref()
            .ok_or(GuardRefusal::EffectUncertain)?;
        self.target
            .revalidate()
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        let mut writer = file;
        writer
            .seek(SeekFrom::Start(0))
            .map_err(|_| GuardRefusal::EffectUncertain)?;
        writer
            .write_all(bytes)
            .map_err(|_| GuardRefusal::EffectUncertain)?;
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
        if !journal.confirm_effect(&effect) {
            return Err(GuardRefusal::EffectUncertain);
        }
        Ok(effect)
    }
}
