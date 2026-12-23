// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Read, write and edit. The tool shapes follow pi's.

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::fd::{AsFd, OwnedFd},
    path::{Component, Path, PathBuf},
};

use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};

const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;

pub fn resolve(folder: &Path, path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return Path::new(&home).join(rest);
    }
    folder.join(path)
}

/// Where a write lands in the project after following links, seen from the project, whose own
/// path has none. `None` when that is outside of it or in its git data.
pub fn inside(folder: &Path, path: &Path) -> Option<PathBuf> {
    if path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    // A link whose target is missing would be followed by the write.
    if path.is_symlink() && !path.exists() {
        return None;
    }
    let real = path.ancestors().find_map(|part| {
        let rest = path.strip_prefix(part).ok()?;
        Some(part.canonicalize().ok()?.join(rest))
    })?;
    let rest = real.strip_prefix(folder).ok()?;
    let git = |part: Component<'_>| part.as_os_str().eq_ignore_ascii_case(".git");
    (!rest.components().any(git)).then(|| rest.to_owned())
}

/// Hold a folder, so it stays the same one whatever its name leads to later. The path is a
/// canonical one: a link that somebody puts on the way meanwhile is not followed.
pub fn folder(path: &Path) -> io::Result<OwnedFd> {
    let mut names = path.components();
    if names.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    names.try_fold(enter(CWD, OsStr::new("/"))?, |place, name| enter(place, name.as_os_str()))
}

/// One that may be entered but not listed is good enough.
fn enter(place: impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    let place = place.as_fd();
    let as_folder = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let open = |flags| Ok(openat(place, name, flags | as_folder, Mode::empty())?);
    #[cfg(target_os = "linux")]
    return open(OFlags::PATH);
    #[cfg(not(target_os = "linux"))]
    open(OFlags::RDONLY).or_else(|error: io::Error| {
        // O_EXEC, which is O_SEARCH for a folder.
        let search = OFlags::from_bits_retain(0x4000_0000);
        if error.kind() == io::ErrorKind::PermissionDenied { open(search) } else { Err(error) }
    })
}

/// Open a file below a folder without following any link on the way, so nobody can put another
/// file in its place after it was checked. A file with a second name may be one elsewhere.
pub fn open_below(folder: &OwnedFd, relative: &Path, flags: OFlags, mode: Mode) -> io::Result<File> {
    let mut place = folder.try_clone()?;
    let mut names = relative.components().peekable();
    while let Some(name) = names.next() {
        let Component::Normal(name) = name else { break };
        if names.peek().is_none() {
            let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = File::from(openat(&place, name, flags, mode)?);
            return alone(&file.metadata()?).map(|()| file);
        }
        if flags.contains(OFlags::CREATE) {
            match mkdirat(&place, name, Mode::from_bits_truncate(0o777)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        place = enter(&place, name)?;
    }
    Err(io::ErrorKind::InvalidInput.into())
}

fn alone(info: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if !info.is_file() {
        return Err(io::Error::other("Not a file."));
    }
    if info.nlink() > 1 {
        return Err(io::Error::other("This file has a second name (a hard link)."));
    }
    Ok(())
}

/// Open the file the person agreed to, wherever it is.
pub fn open_agreed(path: &Path, flags: OFlags, mode: Mode) -> io::Result<File> {
    if flags.contains(OFlags::CREATE)
        && let Some(parent) = path.parent()
    {
        fs::create_dir_all(parent)?;
    }
    let flags = flags | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(openat(CWD, path, flags, mode)?);
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("Not a file."));
    }
    Ok(file)
}

/// Put another text into an open file.
pub fn replace(mut file: File, text: &str) -> io::Result<()> {
    file.rewind()?;
    file.set_len(0)?;
    file.write_all(text.as_bytes())
}

pub fn read(path: &Path, offset: Option<u64>, limit: Option<u64>) -> Result<String, String> {
    let kind = fs::metadata(path).map_err(|error| error.to_string())?;
    read_text(kind, || fs::read(path), offset, limit)
}

pub fn read_file(file: File, offset: Option<u64>, limit: Option<u64>) -> Result<String, String> {
    let kind = file.metadata().map_err(|error| error.to_string())?;
    read_text(
        kind,
        || {
            let mut bytes = Vec::new();
            file.take(64 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
            Ok(bytes)
        },
        offset,
        limit,
    )
}

fn read_text(
    kind: Metadata,
    bytes: impl FnOnce() -> io::Result<Vec<u8>>,
    offset: Option<u64>,
    limit: Option<u64>,
) -> Result<String, String> {
    if !kind.is_file() {
        return Err("Not a file. Use bash with ls for a folder.".into());
    }
    if kind.len() > 64 * 1024 * 1024 {
        return Err("Larger than 64 MB. Use bash to read a part of it.".into());
    }
    let bytes = bytes().map_err(|error| error.to_string())?;
    let text = String::from_utf8(bytes).map_err(|_| "Not a text file.")?;
    let start = usize::try_from(offset.unwrap_or(1).max(1) - 1).unwrap_or(usize::MAX);
    let limit = limit.map_or(MAX_LINES, |limit| {
        usize::try_from(limit).unwrap_or(MAX_LINES).min(MAX_LINES)
    });
    let total = text.lines().count();
    let (mut out, mut shown) = (String::new(), 0);
    for line in text.lines().skip(start).take(limit) {
        if out.len() + line.len() > MAX_BYTES {
            if shown == 0 {
                return Err(format!(
                    "Line {} is too long. Use bash to cut it.",
                    start + 1
                ));
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    if start.saturating_add(shown) < total {
        out.push_str(&format!(
            "[{total} lines in all. Continue with offset={}]",
            start + shown + 1
        ));
    }
    Ok(out)
}

/// Every old text is matched against the original file and must be there
/// exactly once. All of the edits apply, or none.
pub fn edit(original: &str, edits: &[(String, String)]) -> Result<String, String> {
    let windows = original.contains("\r\n");
    let native = |text: &str| {
        let text = text.replace("\r\n", "\n");
        if windows {
            text.replace('\n', "\r\n")
        } else {
            text
        }
    };
    let mut found = Vec::new();
    for (index, (old, new)) in edits.iter().enumerate() {
        let (old, new) = (native(old), native(new));
        let number = index + 1;
        if old.is_empty() {
            return Err(format!("Edit {number}: oldText is empty."));
        }
        let Some(at) = original.find(&old) else {
            return Err(format!(
                "Edit {number}: oldText is not in the file. Read it again."
            ));
        };
        let next = at + original[at..].chars().next().map_or(1, char::len_utf8);
        if original[next..].contains(&old) {
            return Err(format!(
                "Edit {number}: oldText is there more than once. Give more of the lines around it."
            ));
        }
        found.push((at, at + old.len(), new));
    }
    found.sort_by_key(|(at, ..)| *at);
    if found.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("Two edits touch the same text. Join them into one.".into());
    }
    let (mut out, mut from) = (String::with_capacity(original.len()), 0);
    for (at, end, new) in found {
        out.push_str(&original[from..at]);
        out.push_str(&new);
        from = end;
    }
    out.push_str(&original[from..]);
    if out == original {
        return Err("The edit changes nothing.".into());
    }
    Ok(out)
}

/// Keep both ends of a long output.
pub fn shorten(text: String) -> String {
    shorten_to(text, MAX_BYTES)
}

pub fn shorten_to(text: String, most: usize) -> String {
    if text.len() <= most {
        return text;
    }
    let (mut head, mut tail) = (most / 4, text.len() - most * 3 / 4);
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[{} bytes left out]\n{}",
        &text[..head],
        tail - head,
        &text[tail..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(old: &str, new: &str) -> (String, String) {
        (old.into(), new.into())
    }

    #[test]
    fn edits_apply_together_or_not_at_all() {
        let text = "one\ntwo\nthree\n";
        let done = edit(text, &[pair("three", "3"), pair("one", "1")]).unwrap();
        assert_eq!(done, "1\ntwo\n3\n");
        assert!(edit(text, &[pair("one", "1"), pair("four", "4")]).is_err());
        assert!(edit("a a", &[pair("a", "b")]).is_err());
        assert!(edit("aaa", &[pair("aa", "b")]).is_err());
        assert!(edit(text, &[pair("one\ntwo", "x"), pair("two\n", "y")]).is_err());
        assert_eq!(
            edit("a\r\nb\r\n", &[pair("a\nb", "a\nc")]).unwrap(),
            "a\r\nc\r\n"
        );
    }

    #[test]
    fn a_link_or_a_dotdot_does_not_count_as_inside() {
        let project = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let link = |name: &str, to: &Path| {
            std::os::unix::fs::symlink(to, project.path().join(name)).unwrap();
        };
        link("out", other.path());
        link("dangling", &other.path().join("new"));
        let project = project.path().canonicalize().unwrap();
        let inside = |path: &str| inside(&project, &resolve(&project, path));
        assert_eq!(inside("new/folder/file"), Some("new/folder/file".into()));
        assert_eq!(inside("out/file"), None);
        assert_eq!(inside("dangling"), None);
        assert_eq!(inside("../file"), None);
        assert_eq!(inside("new/../../file"), None);
        assert_eq!(inside(".git/hooks/pre-commit"), None);
        assert_eq!(inside(".GIT/config"), None);
        assert_eq!(inside("/etc/passwd"), None);
    }

    #[test]
    fn a_folder_that_cannot_be_listed_is_no_obstacle() {
        use std::os::unix::fs::PermissionsExt;
        let project = tempfile::tempdir().unwrap();
        let dark = project.path().join("dark");
        fs::create_dir(&dark).unwrap();
        fs::write(dark.join("file"), "old").unwrap();
        let mode = |mode| fs::set_permissions(&dark, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o300);
        let top = folder(project.path()).unwrap();
        let open = |name: &str, flags| open_below(&top, Path::new(name), flags, Mode::RUSR | Mode::WUSR);
        replace(open("dark/file", OFlags::RDWR).unwrap(), "new").unwrap();
        replace(open("dark/more/file", OFlags::RDWR | OFlags::CREATE).unwrap(), "new").unwrap();
        mode(0o700);
        assert_eq!(fs::read_to_string(dark.join("file")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dark.join("more/file")).unwrap(), "new");
    }

    #[test]
    fn a_link_put_there_after_the_check_is_not_followed() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (top, kept) = (project.path().canonicalize().unwrap(), other.path().join("kept"));
        fs::write(&kept, "kept").unwrap();
        fs::write(top.join("file"), "old").unwrap();
        let change = OFlags::RDWR;
        let held = folder(&top).unwrap();
        let open = |name: &str, flags| open_below(&held, Path::new(name), flags, Mode::RUSR | Mode::WUSR);
        replace(open("file", change).unwrap(), "new").unwrap();
        assert_eq!(fs::read_to_string(top.join("file")).unwrap(), "new");
        replace(open("a/b/file", change | OFlags::CREATE).unwrap(), "deep").unwrap();
        assert_eq!(fs::read_to_string(top.join("a/b/file")).unwrap(), "deep");
        std::os::unix::fs::symlink(&kept, top.join("link")).unwrap();
        std::os::unix::fs::symlink(other.path(), top.join("out")).unwrap();
        fs::hard_link(&kept, top.join("second")).unwrap();
        for name in ["link", "out/kept", "out/new", "second", "a", "../file", ""] {
            assert!(open(name, change | OFlags::CREATE).is_err(), "{name}");
        }
        assert_eq!(fs::read_to_string(&kept).unwrap(), "kept");
        assert!(!other.path().join("new").exists());
    }

    #[test]
    fn a_long_file_says_where_to_continue() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "x\n".repeat(3000)).unwrap();
        let first = read(file.path(), None, None).unwrap();
        assert!(first.ends_with("[3000 lines in all. Continue with offset=2001]"));
        assert!(!read(file.path(), Some(2001), None).unwrap().contains('['));
        assert!(shorten("é".repeat(MAX_BYTES)).contains("bytes left out"));
    }
}
