// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;

use super::*;

const MAX_FILES: usize = 512;
const MAX_BYTES: usize = 32 * 1024 * 1024;

pub struct BundleFile {
    pub executable: bool,
    pub bytes: Vec<u8>,
}

pub struct BundleSnapshot {
    root: String,
    directory: File,
    files: BTreeMap<String, BundleFile>,
}

impl BundleSnapshot {
    pub fn files(&self) -> &BTreeMap<String, BundleFile> {
        &self.files
    }

    pub(super) fn live_directory<'a>(
        &self,
        workspace: &Workspace,
        parts: impl IntoIterator<Item = &'a str>,
    ) -> Result<File> {
        let managed = Object::from_file(&self.directory)?;
        let mut directory = workspace.checked_root()?;
        let device = Object::from_file(&directory)?.device;
        for name in parts {
            let next = descend(&directory, name, device, &workspace.private)?;
            if Object::from_file(&next)? == managed {
                return Err(GuardRefusal::GuardDenied);
            }
            // A name accepted by the filesystem may differ from the stored
            // spelling. Do not fall through to live IO for an alias, even
            // if the original managed directory has been replaced.
            require_exact_name(&directory, name)?;
            directory = next;
        }
        Ok(directory)
    }

    pub(super) fn children(
        &self,
        workspace: &Workspace,
        full: &RelativePath,
        relative: &str,
    ) -> Result<Vec<DirectoryEntry>> {
        let prefix = if relative.is_empty() {
            String::new()
        } else {
            format!("{relative}/")
        };
        let mut entries = BTreeMap::new();
        for file in self
            .files
            .keys()
            .filter_map(|name| name.strip_prefix(&prefix))
        {
            let (name, directory) = match file.split_once('/') {
                Some((name, _)) => (name, true),
                None => (file, false),
            };
            let path = full.child(name)?;
            let op = if directory {
                FileOperation::List
            } else {
                FileOperation::Read
            };
            if workspace.scope.authorize(&path, op).is_ok() {
                entries.entry(name).or_insert_with(|| DirectoryEntry {
                    name: name.to_owned(),
                    directory,
                    path: path.as_str().to_owned(),
                });
            }
        }
        if entries.is_empty() {
            return Err(GuardRefusal::NotFound);
        }
        Ok(entries.into_values().collect())
    }
}

impl AuthorizedCall {
    pub(super) fn bundle_path(&self) -> Option<(&BundleSnapshot, &str)> {
        let bundle = self.bundle.as_deref()?;
        let suffix = self.path.as_str().strip_prefix(&bundle.root)?;
        let path = if suffix.is_empty() {
            ""
        } else {
            suffix.strip_prefix('/')?
        };
        Some((bundle, path))
    }
}

impl ReadRoot<'_> {
    /// Unlike a user-facing listing, a bundle walk refuses inaccessible entries
    /// so the caller cannot mistake a partial inventory for a verified bundle.
    pub fn snapshot_bundle(&self) -> Result<BundleSnapshot> {
        if self.path.as_str() == "." {
            return Err(GuardRefusal::GuardDenied);
        }
        self.check_bundle_scope()?;
        let mut directories = vec![RelativePath::parse(".", true)?];
        let mut files = BTreeMap::new();
        let mut remaining = MAX_BYTES;
        while let Some(relative) = directories.pop() {
            let full = self.bundle_path(&relative)?;
            self.workspace.scope.authorize(&full, FileOperation::List)?;
            let directory = directory_from(
                self.directory
                    .try_clone()
                    .map_err(|_| GuardRefusal::InputUnavailable)?,
                relative.parts(),
                &self.workspace.private,
            )?;
            let before = metadata(&directory)?;
            if before.mode() & 0o222 != 0 {
                return Err(GuardRefusal::GuardDenied);
            }
            let mut populated = false;
            for entry in Dir::read_from(&directory).map_err(map_open)? {
                let entry = entry.map_err(map_open)?;
                let name = entry
                    .file_name()
                    .to_str()
                    .map_err(|_| GuardRefusal::PathEscape)?;
                if matches!(name, "." | "..") {
                    continue;
                }
                if name.eq_ignore_ascii_case(".git") {
                    return Err(GuardRefusal::PathEscape);
                }
                populated = true;
                let child = relative.child(name)?;
                let path = self.bundle_path(&child)?;
                self.workspace.scope.check_floor(&path)?;
                let stat = fs::statat(&directory, name, fs::AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(map_open)?;
                match fs::FileType::from_raw_mode(stat.st_mode) {
                    fs::FileType::Directory => {
                        if directories.len() == MAX_FILES {
                            return Err(GuardRefusal::LimitExceeded);
                        }
                        directories.push(child);
                    }
                    fs::FileType::RegularFile => {
                        if files.len() == MAX_FILES {
                            return Err(GuardRefusal::LimitExceeded);
                        }
                        let file = self.bundle_file(&directory, name, path, remaining)?;
                        remaining -= file.bytes.len();
                        files.insert(child.as_str().to_owned(), file);
                    }
                    _ => return Err(GuardRefusal::PathEscape),
                }
            }
            if !populated {
                return Err(GuardRefusal::PathEscape);
            }
            let latest = self.workspace.directory(full.parts())?;
            if stamp(&before) != stamp(&metadata(&latest)?) {
                return Err(GuardRefusal::PathChanged);
            }
        }
        let latest = self.workspace.directory(self.path.parts())?;
        if Object::from_file(&latest)? != Object::from_file(&self.directory)? {
            return Err(GuardRefusal::PathChanged);
        }
        Ok(BundleSnapshot {
            root: self.path.as_str().to_owned(),
            directory: self
                .directory
                .try_clone()
                .map_err(|_| GuardRefusal::InputUnavailable)?,
            files,
        })
    }

    fn check_bundle_scope(&self) -> Result<()> {
        let managed = Object::from_file(&self.directory)?;
        let mut directory = self.workspace.checked_root()?;
        let workspace = Object::from_file(&directory)?;
        let mut ancestors = vec![workspace];
        for name in self.path.parts() {
            let next = descend(&directory, name, workspace.device, &self.workspace.private)?;
            require_exact_name(&directory, name)?;
            ancestors.push(Object::from_file(&next)?);
            directory = next;
        }
        if ancestors.last() != Some(&managed) {
            return Err(GuardRefusal::PathChanged);
        }
        for (path, tree) in self.workspace.scope.write_paths() {
            let mut directory = self.workspace.checked_root()?;
            let mut exists = true;
            for name in path.parts() {
                match descend(&directory, name, workspace.device, &self.workspace.private) {
                    Ok(next) => directory = next,
                    // A missing entry, file or symlink cannot be traversed.
                    // Live IO checks any directory that later appears here.
                    Err(GuardRefusal::NotFound | GuardRefusal::PathEscape) => {
                        exists = false;
                        break;
                    }
                    Err(error) => return Err(error),
                }
                if Object::from_file(&directory)? == managed {
                    return Err(GuardRefusal::GuardDenied);
                }
            }
            if tree && exists && ancestors.contains(&Object::from_file(&directory)?) {
                return Err(GuardRefusal::GuardDenied);
            }
        }
        Ok(())
    }

    fn bundle_path(&self, relative: &RelativePath) -> Result<RelativePath> {
        if relative.as_str() == "." {
            return RelativePath::parse(self.path.as_str(), true);
        }
        RelativePath::parse(
            &format!("{}/{}", self.path.as_str(), relative.as_str()),
            false,
        )
    }

    fn bundle_file(
        &self,
        directory: &File,
        name: &str,
        path: RelativePath,
        limit: usize,
    ) -> Result<BundleFile> {
        self.workspace.scope.authorize(&path, FileOperation::Read)?;
        let call = AuthorizedCall {
            workspace: Arc::clone(self.workspace),
            operation: FileOperation::Read,
            path,
            bundle: None,
        };
        let parent = directory
            .try_clone()
            .map_err(|_| GuardRefusal::InputUnavailable)?;
        let target = PinnedFile::open_at(&call, parent, name, OFlags::RDONLY, false)?;
        target.revalidate()?;
        let file = target.file.as_ref().ok_or(GuardRefusal::NotFound)?;
        let (bytes, mode) = bounded_snapshot(file, limit)?;
        target.revalidate()?;
        if mode & 0o222 != 0 {
            return Err(GuardRefusal::GuardDenied);
        }
        Ok(BundleFile {
            executable: mode & 0o111 != 0,
            bytes,
        })
    }
}

fn require_exact_name(parent: &File, name: &str) -> Result<()> {
    for entry in Dir::read_from(parent).map_err(map_open)? {
        if entry.map_err(map_open)?.file_name().to_bytes() == name.as_bytes() {
            return Ok(());
        }
    }
    Err(GuardRefusal::GuardDenied)
}
