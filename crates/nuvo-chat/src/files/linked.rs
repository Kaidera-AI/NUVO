// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Replace one name of a file without writing to its other names.

use std::{
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::MetadataExt,
    },
    path::{Component, Path},
};

use rustix::fs::{self, AtFlags, Mode, OFlags};

use super::{SECOND_NAME, state};
use crate::{disk, model::unique, tools::ToolError};

const CHANGED: &str = "The file changed before it could be replaced. Read it again.";
const NOFOLLOW: OFlags = OFlags::NOFOLLOW.union(OFlags::CLOEXEC);

pub(crate) fn change(
    root: impl AsFd,
    relative: &Path,
    check: impl FnOnce(&Metadata) -> Result<(), ToolError>,
    make: impl FnOnce(Option<&str>) -> Result<String, String>,
    begin: impl FnOnce(),
) -> Result<(Option<String>, String), ToolError> {
    let root = root.as_fd();
    let parent_path = relative.parent().ok_or(CHANGED)?;
    let name = relative.file_name().ok_or(CHANGED)?;
    let parent = open_parent(root, parent_path).map_err(refused)?;
    let mut file =
        File::from(open_at(&parent, name, OFlags::RDWR | OFlags::NONBLOCK).map_err(refused)?);
    let before = file.metadata().map_err(failed)?;
    if !before.is_file() || before.nlink() <= 1 {
        return Err(CHANGED.into());
    }
    check(&before)?;
    plain(&file).map_err(refused)?;
    let old = super::text(&mut file)?;
    let new = make(Some(&old))?;
    replace(
        &parent,
        name,
        &before,
        |file| file.write_all(new.as_bytes()),
        || {
            begin();
            open_parent(root, parent_path).is_ok_and(|live| same_folder(&parent, &live))
        },
    )?;
    Ok((Some(old), new))
}

fn open_parent(root: impl AsFd, relative: &Path) -> io::Result<OwnedFd> {
    if relative
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "use a path inside the project without `..`",
        ));
    }
    #[cfg(target_os = "linux")]
    return open_at(
        root,
        if relative.as_os_str().is_empty() {
            OsStr::new(".")
        } else {
            relative.as_os_str()
        },
        OFlags::PATH | OFlags::DIRECTORY,
    );
    #[cfg(target_os = "macos")]
    relative
        .components()
        .try_fold(root.as_fd().try_clone_to_owned()?, |parent, name| {
            let next = super::enter(&parent, name.as_os_str())?;
            if fs::fstat(&parent)?.st_dev != fs::fstat(&next)?.st_dev {
                return Err(rustix::io::Errno::XDEV.into());
            }
            Ok(next)
        })
}

fn open_at(parent: impl AsFd, name: &OsStr, flags: OFlags) -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    return Ok(fs::openat2(
        parent,
        name,
        flags | NOFOLLOW,
        Mode::empty(),
        fs::ResolveFlags::NO_SYMLINKS | fs::ResolveFlags::NO_XDEV,
    )?);
    #[cfg(target_os = "macos")]
    {
        let file = fs::openat(&parent, name, flags | NOFOLLOW, Mode::empty())?;
        if fs::fstat(&parent)?.st_dev != fs::fstat(&file)?.st_dev {
            return Err(rustix::io::Errno::XDEV.into());
        }
        Ok(file)
    }
}

fn same_folder(left: &OwnedFd, right: &OwnedFd) -> bool {
    match (fs::fstat(left), fs::fstat(right)) {
        (Ok(left), Ok(right)) => (left.st_dev, left.st_ino) == (right.st_dev, right.st_ino),
        _ => false,
    }
}

fn failed(error: io::Error) -> ToolError {
    disk::words(&error).into()
}

fn refused(error: io::Error) -> ToolError {
    use rustix::io::Errno;
    let why = match Errno::from_io_error(&error) {
        Some(Errno::XDEV) => "there is a mount on the way to it",
        Some(Errno::LOOP | Errno::NOTDIR) => {
            "its path goes through a link or is no longer a folder"
        }
        _ => {
            let error = disk::words(&error);
            return ToolError::Refused(format!(
                "{SECOND_NAME}. NUVO could not replace it safely ({error})"
            ));
        }
    };
    ToolError::Refused(format!("{SECOND_NAME}, and {why}"))
}

fn replace(
    parent: &OwnedFd,
    name: &OsStr,
    before: &Metadata,
    write: impl FnOnce(&mut File) -> io::Result<()>,
    parent_is_current: impl FnOnce() -> bool,
) -> Result<(), ToolError> {
    let temporary = format!(".{}", unique());
    let mut staged = File::from(
        fs::openat(
            parent,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|error| refused(error.into()))?,
    );
    let result = (|| {
        write(&mut staged).map_err(failed)?;
        keep_rights(&staged, before).map_err(refused)?;
        staged.sync_all().map_err(failed)?;
        let prepared = staged.metadata().map_err(failed)?;
        let unchanged = |name, want| {
            #[cfg(target_os = "linux")]
            let flags = OFlags::PATH;
            #[cfg(target_os = "macos")]
            let flags = OFlags::RDONLY | OFlags::NONBLOCK;
            open_at(parent, name, flags)
                .and_then(|fd| File::from(fd).metadata())
                .is_ok_and(|info| state(&info) == state(want))
        };
        if !parent_is_current()
            || !unchanged(OsStr::new(&temporary), &prepared)
            || !unchanged(name, before)
        {
            return Err(CHANGED.into());
        }
        fs::renameat(parent, temporary.as_str(), parent, name)
            .map_err(|error| refused(error.into()))
    })();
    if result.is_err() {
        let _ = fs::unlinkat(parent, temporary.as_str(), AtFlags::empty());
    }
    result
}

fn keep_rights(file: &File, before: &Metadata) -> io::Result<()> {
    let created = file.metadata()?;
    let owner =
        (created.uid() != before.uid()).then(|| rustix::process::Uid::from_raw(before.uid()));
    let group =
        (created.gid() != before.gid()).then(|| rustix::process::Gid::from_raw(before.gid()));
    if owner.is_some() || group.is_some() {
        fs::fchown(file, owner, group)?;
    }
    let mode = before.mode() & 0o7777;
    fs::fchmod(file, Mode::from_bits_truncate(mode as rustix::fs::RawMode))?;
    let after = file.metadata()?;
    if (after.uid(), after.gid(), after.mode() & 0o7777) != (before.uid(), before.gid(), mode) {
        return Err(io::Error::other(
            "could not keep the owner, group and permissions",
        ));
    }
    plain(file)
}

fn plain(file: &File) -> io::Result<()> {
    // Linux lists access lists as extended attributes. A SELinux label is set by the system.
    let mut names = [0; b"security.selinux\0".len()];
    #[cfg(target_os = "linux")]
    let listed = fs::flistxattr(file, &mut names[..]);
    #[cfg(target_os = "macos")]
    let listed = list_mac_attributes(file, &mut names);
    match listed {
        Ok(0) | Err(rustix::io::Errno::NOTSUP) => {}
        Ok(n) if &names[..n] == b"security.selinux\0" => {}
        Ok(_) | Err(rustix::io::Errno::RANGE) => {
            return Err(io::Error::other(
                "it has an access list or extended attributes",
            ));
        }
        Err(error) => return Err(error.into()),
    }
    #[cfg(target_os = "macos")]
    check_access_list(file)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn list_mac_attributes(file: &File, names: &mut [u8]) -> rustix::io::Result<usize> {
    use std::{ffi::c_char, os::fd::AsRawFd};

    unsafe extern "C" {
        fn flistxattr(fd: i32, names: *mut c_char, size: usize, flags: i32) -> isize;
    }
    // Include attributes that macOS normally hides on compressed files.
    const XATTR_SHOWCOMPRESSION: i32 = 0x0020;
    let size = unsafe {
        flistxattr(
            file.as_raw_fd(),
            names.as_mut_ptr().cast(),
            names.len(),
            XATTR_SHOWCOMPRESSION,
        )
    };
    if size < 0 {
        Err(
            rustix::io::Errno::from_io_error(&io::Error::last_os_error())
                .unwrap_or(rustix::io::Errno::IO),
        )
    } else {
        Ok(size as usize)
    }
}

#[cfg(target_os = "macos")]
fn check_access_list(file: &File) -> io::Result<()> {
    use std::{ffi::c_void, os::fd::AsRawFd, ptr};

    unsafe extern "C" {
        fn acl_get_fd(fd: i32) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, id: i32, entry: *mut *mut c_void) -> i32;
        fn acl_free(acl: *mut c_void) -> i32;
    }

    // The ACL belongs to this open descriptor. Its first entry, if any, is owned by the ACL.
    let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        return match rustix::io::Errno::from_io_error(&error) {
            Some(rustix::io::Errno::NOENT | rustix::io::Errno::NOTSUP) => Ok(()),
            _ => Err(error),
        };
    }
    const ACL_FIRST_ENTRY: i32 = 0;
    let result = unsafe { acl_get_entry(acl, ACL_FIRST_ENTRY, &mut ptr::null_mut()) };
    let error = io::Error::last_os_error();
    unsafe { acl_free(acl) };
    if result == 0 {
        Err(io::Error::other("it has an access list"))
    } else if matches!(
        rustix::io::Errno::from_io_error(&error),
        Some(rustix::io::Errno::NOENT | rustix::io::Errno::INVAL)
    ) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_full_disk_leaves_both_names_and_no_temporary_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("file");
        let other = folder.path().join("other");
        fs::write(&path, "before").unwrap();
        fs::hard_link(&path, &other).unwrap();
        let before = fs::metadata(&path).unwrap();
        let parent = super::super::folder(&folder.path().canonicalize().unwrap()).unwrap();
        let full = rustix::io::Errno::NOSPC;
        let result = replace(
            &parent,
            OsStr::new("file"),
            &before,
            |file| {
                file.write_all(b"partial")?;
                assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 3);
                Err(full.into())
            },
            || panic!("reached the rename after running out of space"),
        );
        assert!(matches!(
            result,
            Err(ToolError::Failed(why)) if why == "the disk is full. Make room, then go on."
        ));
        assert_eq!(state(&fs::metadata(&path).unwrap()), state(&before));
        assert_eq!(fs::read(path).unwrap(), b"before");
        assert_eq!(fs::read(other).unwrap(), b"before");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }
}
