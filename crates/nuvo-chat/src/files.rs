// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Read, write and edit. The tool shapes follow pi's.

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, Read, Seek, Write},
    os::fd::{AsFd, OwnedFd},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};

use rustix::fs::{AtFlags, CWD, Mode, OFlags, mkdirat, open, openat, statat};

pub use nuvo_answers::{edit_preview, shorten_to};

use crate::{disk, pictures::Picture};

pub(crate) mod linked;

const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;
const NOT_A_FILE: &str = "Not a file. Use bash with ls for a folder.";
pub(crate) const SECOND_NAME: &str = "this file has a second name, maybe outside the project";
pub(crate) const MAY_HOLD_SECRETS: &str = "it may hold secrets, so the change is not shown";

pub(crate) fn link_target(real: &Path) -> String {
    format!("this is the file {}", real.display())
}

pub(crate) fn has_second_name(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_file() && info.nlink() > 1)
}

/// The file's identity, size, modification time and change time.
pub(crate) type State = (u64, u64, u64, [(i64, i64); 2]);

pub(crate) fn state(info: &Metadata) -> State {
    let times = [
        (info.mtime(), info.mtime_nsec()),
        (info.ctime(), info.ctime_nsec()),
    ];
    (info.dev(), info.ino(), info.len(), times)
}

#[allow(clippy::unnecessary_cast)]
pub(crate) fn state_at(folder: &OwnedFd, name: &OsStr) -> io::Result<State> {
    let info = statat(folder, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let (dev, ino) = (info.st_dev as u64, info.st_ino as u64);
    let times = [
        (info.st_mtime as i64, info.st_mtime_nsec as i64),
        (info.st_ctime as i64, info.st_ctime_nsec as i64),
    ];
    Ok((dev, ino, info.st_size as u64, times))
}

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
    (!git_path(rest)).then(|| rest.to_owned())
}

pub(crate) fn git_path(relative: &Path) -> bool {
    relative
        .components()
        .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
}

/// Hold a folder, so it stays the same one whatever its name leads to later. The path is a
/// canonical one: a link that somebody puts on the way meanwhile is not followed.
pub fn folder(path: &Path) -> io::Result<OwnedFd> {
    // One call that follows no link anywhere on the way does the same as the walk below, and a
    // walk of a large project opens thousands of folders. Whatever it refuses, the walk judges.
    #[cfg(target_os = "linux")]
    if path.is_absolute()
        && let Ok(held) = rustix::fs::openat2(
            CWD,
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            rustix::fs::ResolveFlags::NO_SYMLINKS,
        )
    {
        return Ok(held);
    }
    let mut names = path.components();
    if names.next() != Some(Component::RootDir) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    names.try_fold(enter(CWD, OsStr::new("/"))?, |place, name| {
        enter(place, name.as_os_str())
    })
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
        if error.kind() == io::ErrorKind::PermissionDenied {
            open(search)
        } else {
            Err(error)
        }
    })
}

/// Open a file below a folder without following any link on the way, so nobody can put another
/// file in its place after it was checked. A file with a second name may be one elsewhere.
pub fn open_below(
    folder: &OwnedFd,
    relative: &Path,
    flags: OFlags,
    mode: Mode,
) -> io::Result<File> {
    let file = open_in(folder, relative, flags, mode)?;
    alone(&file.metadata()?).map(|()| file)
}

/// The same, also for a file with a second name.
fn open_in(folder: &OwnedFd, relative: &Path, flags: OFlags, mode: Mode) -> io::Result<File> {
    let mut place = folder.try_clone()?;
    let mut names = relative.components().peekable();
    while let Some(name) = names.next() {
        let Component::Normal(name) = name else { break };
        if names.peek().is_none() {
            let flags = flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = File::from(openat(&place, name, flags, mode)?);
            return if file.metadata()?.is_file() {
                Ok(file)
            } else {
                Err(io::Error::other("Not a file."))
            };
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

/// Open a file by its canonical path. One to be changed must not have a second name.
pub fn open_real(path: &Path, flags: OFlags) -> io::Result<File> {
    let top = enter(CWD, OsStr::new("/"))?;
    let below = path
        .strip_prefix("/")
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    let open = if flags.contains(OFlags::RDWR) {
        open_below
    } else {
        open_in
    };
    open(&top, below, flags, Mode::from_bits_truncate(0o666))
}

fn alone(info: &Metadata) -> io::Result<()> {
    if info.nlink() > 1 {
        return Err(io::Error::other(
            "This file has a second name (a hard link).",
        ));
    }
    Ok(())
}

/// Where the name of a file leads to in the end, also when there is no file yet.
pub fn real(path: &Path) -> PathBuf {
    let mut path = path.to_owned();
    // `canonicalize` says nothing about a link whose target is missing.
    for _ in 0..40 {
        let Ok(target) = fs::read_link(&path) else {
            break;
        };
        path = path.parent().unwrap_or(Path::new("/")).join(target);
    }
    let found = path.ancestors().find_map(|part| {
        let rest = path.strip_prefix(part).ok()?;
        let part = part.canonicalize().ok()?;
        Some(if rest.as_os_str().is_empty() {
            part
        } else {
            part.join(rest)
        })
    });
    found.unwrap_or(path)
}

/// Open the file that the person agreed to, by the path that [`real`] gave: no link is followed.
/// It may have a second name.
pub fn open_shown(real: &Path, flags: OFlags, mode: Mode) -> io::Result<File> {
    let below = real
        .strip_prefix("/")
        .map_err(|_| io::ErrorKind::InvalidInput)?;
    open_in(&enter(CWD, OsStr::new("/"))?, below, flags, mode)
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

/// All of a text file that is to be changed.
pub fn text(file: &mut File) -> Result<String, String> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Larger than 64 MB. Use bash to change it.".into());
    }
    utf8(bytes)
}

/// Put another text into an open file. When it does not fit on the disk, the old one stays, and
/// a new file holds nothing instead of a part.
pub fn replace(mut file: File, old: Option<&str>, new: &str) -> io::Result<()> {
    let (error, back) = match room(&file, new.len() as u64) {
        Err(error) => (error, Ok(())),
        // The end is set last: until then the file keeps the room it has.
        Ok(()) => match over(&mut file, new) {
            Err(error) => (
                error,
                // Nothing is cut in a file that has no beginning to go back to.
                file.rewind()
                    .and_then(|()| file.set_len(0))
                    .and_then(|()| over(&mut file, old.unwrap_or_default())),
            ),
            Ok(()) => return Ok(()),
        },
    };
    let error = disk::words(&error);
    let error = error.trim_end_matches('.');
    Err(io::Error::other(match (back, old) {
        (Ok(()), Some(_)) => format!("{error}. The file is as it was."),
        (Ok(()), None) => format!("{error}. The new file is there, but empty."),
        (Err(_), _) => {
            format!("{error}. The file is damaged now, and its old text could not be put back.")
        }
    }))
}

fn over(file: &mut File, text: &str) -> io::Result<()> {
    file.rewind()?;
    file.write_all(text.as_bytes())?;
    file.set_len(text.len() as u64)
}

/// Ask for the room before anything is written: somebody else could take what the old text frees.
/// Without room the file stays as it is.
#[cfg(target_os = "linux")]
fn room(file: &File, length: u64) -> io::Result<()> {
    use rustix::{
        fs::{FallocateFlags, fallocate},
        io::Errno,
    };
    let before = file.metadata()?.blocks();
    match fallocate(file, FallocateFlags::KEEP_SIZE, 0, length) {
        Err(error @ (Errno::NOSPC | Errno::DQUOT)) => {
            let info = file.metadata()?;
            // Some file systems keep the part they found.
            if info.blocks() > before {
                file.set_len(info.len())?;
            }
            Err(error.into())
        }
        // Not every file system can tell.
        _ => Ok(()),
    }
}

#[cfg(not(target_os = "linux"))]
fn room(_file: &File, _length: u64) -> io::Result<()> {
    Ok(())
}

/// A file with the line ends of Windows keeps them when it is written anew.
pub fn with_line_ends_of(old: Option<&str>, new: &str) -> String {
    let count = |text: &str, end| text.matches(end).count();
    let windows =
        old.is_some_and(|old| old.contains('\n') && count(old, "\r\n") == count(old, "\n"));
    if windows && !new.contains("\r\n") {
        new.replace('\n', "\r\n")
    } else {
        new.to_owned()
    }
}

/// The part of a file that the model asks for, and how many bytes of it the model can take.
#[derive(Clone, Copy)]
pub struct Part {
    pub offset: Option<u64>,
    pub limit: Option<u64>,
    pub most: usize,
}

#[cfg(test)]
impl Part {
    pub const WHOLE: Self = Self {
        offset: None,
        limit: None,
        most: MAX_BYTES,
    };
}

pub fn read(path: &Path, part: Part) -> Result<(String, Option<Picture>), String> {
    if !fs::metadata(path)
        .map_err(|error| error.to_string())?
        .is_file()
    {
        return Err(NOT_A_FILE.into());
    }
    // If a pipe is put in place of the file, opening it must not wait.
    let file = open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| io::Error::from(error).to_string())?;
    read_file(file.into(), part)
}

pub fn read_file(mut file: File, part: Part) -> Result<(String, Option<Picture>), String> {
    let kind = file.metadata().map_err(|error| error.to_string())?;
    if !kind.is_file() {
        return Err(NOT_A_FILE.into());
    }
    let mut bytes = Vec::new();
    const SIGNATURE_BYTES: u64 = 12;
    (&mut file)
        .take(SIGNATURE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if let Some(picture) = Picture::read(&mut bytes, &mut file) {
        return picture.map(|(picture, label)| (label, Some(picture)));
    }
    let too_large = || "Larger than 64 MB. Use bash to read a part of it.".to_owned();
    if kind.len() > MAX_FILE_BYTES {
        return Err(too_large());
    }
    file.take(MAX_FILE_BYTES + 1 - bytes.len() as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(too_large());
    }
    read_text(bytes, part).map(|text| (text, None))
}

fn utf8(bytes: Vec<u8>) -> Result<String, String> {
    String::from_utf8(bytes).map_err(|error| {
        let start = error.as_bytes();
        if start.starts_with(b"\xff\xfe") || start.starts_with(b"\xfe\xff") {
            "This text is in UTF-16. Use bash: iconv -f UTF-16 -t UTF-8 FILE".into()
        } else {
            "Not a text file.".into()
        }
    })
}

fn read_text(bytes: Vec<u8>, part: Part) -> Result<String, String> {
    let text = utf8(bytes)?;
    let offset = part.offset.unwrap_or(1).max(1);
    let start = usize::try_from(offset - 1).unwrap_or(usize::MAX);
    // One line at least: whoever asks for none would be sent on to the same line for ever.
    let limit = part.limit.map_or(MAX_LINES, |limit| {
        usize::try_from(limit)
            .unwrap_or(MAX_LINES)
            .clamp(1, MAX_LINES)
    });
    let total = text.lines().count();
    // An empty answer would leave the model to guess. Say why there is nothing to show.
    if total == 0 {
        return Ok("The file is empty.".into());
    }
    if start >= total {
        let lines = if total == 1 { "line" } else { "lines" };
        return Ok(format!(
            "The file has {total} {lines} and no line {offset}, so read it again with offset \
             {total} or less."
        ));
    }
    let (mut out, mut shown) = (String::new(), 0);
    for line in text.lines().skip(start).take(limit) {
        let last = start.saturating_add(shown) + 1 == total;
        // A line that alone is too long for a small model is shortened in its middle later. Lines
        // that do not fit behind it, together with the note at the end, come with the next part.
        let most = if shown == 0 { MAX_BYTES } else { part.most };
        let note = if last { 0 } else { 100 };
        if out.len() + line.len() + note >= most {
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

/// The place that is most like a text that is not in the file, and the line where it begins. Models
/// write `\\n` for `\n`, or one line a little different, and do it again when they only hear that
/// the text is not there.
fn closest(plain: &str, old: &str) -> Option<String> {
    const MOST: usize = 40;
    // Larger ones are hardly written by a person, and looking would take long.
    if plain.len() > 1024 * 1024 || old.len() > MAX_BYTES {
        return None;
    }
    let signs = |line: &str| -> Vec<char> {
        let counts = |c: &char| !c.is_whitespace() && *c != '\\';
        line.chars().filter(counts).collect()
    };
    let alike = |a: &[char], b: &[char]| {
        let (least, most) = (a.len().min(b.len()), a.len().max(b.len()));
        let front = a.iter().zip(b).take_while(|(a, b)| a == b).count();
        let back = a.iter().rev().zip(b.iter().rev()).take(least - front);
        let same = front + back.take_while(|(a, b)| a == b).count();
        // A whole line says more than parts of others: the name of a function, for example.
        match same {
            same if same == most => same * 3,
            same if same * 2 > most => same * 2,
            _ => 0,
        }
    };
    let wanted: Vec<_> = old.lines().take(MOST).map(signs).collect();
    let lines: Vec<_> = plain.lines().map(signs).collect();
    let least = wanted.iter().map(Vec::len).sum();
    // A first look at every line of the file, as if no line was missing.
    let mut looked: Vec<(usize, usize)> = (0..lines.len())
        .map(|at| {
            let pairs = wanted.iter().zip(&lines[at..]);
            let score: usize = pairs.map(|(a, b)| alike(a, b)).sum();
            let begins = !lines[at].is_empty() && wanted.first() == Some(&lines[at]);
            (score + if begins { least } else { 0 }, at)
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    looked.sort_unstable_by_key(|&(score, at)| (std::cmp::Reverse(score), at));
    let mut places: Vec<usize> = Vec::new();
    for (_, at) in looked {
        if places.len() < 8 && places.iter().all(|&p| p.abs_diff(at) >= wanted.len()) {
            places.push(at);
        }
    }
    // Then the best ones once more: the model may have forgotten a line, or made one up. How much
    // of the lines is there in their order, and how many lines it takes. A line between them costs
    // about what it is long, so that no place reaches into the next function.
    let reach = |wanted: &[&Vec<char>], here: &[&Vec<char>]| {
        let mut best = vec![0; here.len() + 1];
        for line in wanted {
            let mut before = 0;
            for (n, other) in here.iter().enumerate() {
                let both = before + alike(line, other);
                before = best[n + 1];
                let without = usize::saturating_sub(best[n], other.len().min(24));
                best[n + 1] = both.max(before).max(without);
            }
        }
        let score = best.iter().copied().max().unwrap_or(0);
        let end = best.iter().position(|sum| *sum == score).unwrap_or(0);
        (score, end)
    };
    let (mut there, more) = (wanted.iter().collect::<Vec<_>>(), wanted.len() / 2 + 2);
    let mut places: Vec<_> = places
        .into_iter()
        .map(|at| {
            let from = at.saturating_sub(more);
            let to = lines.len().min(at + wanted.len() + more);
            let mut here: Vec<_> = lines[from..to].iter().collect();
            let (score, end) = reach(&there, &here);
            // The same from the end back says where it begins.
            here.truncate(end);
            here.reverse();
            there.reverse();
            let (_, length) = reach(&there, &here);
            there.reverse();
            (std::cmp::Reverse(score), from + end - length, from + end)
        })
        .filter(|(score, ..)| score.0 > least)
        .collect();
    places.sort_unstable();
    places.dedup_by_key(|&mut (_, at, _)| at);
    let &(_, at, end) = places.first()?;
    // Two functions can be almost the same, and the model may mean the other one.
    let others: Vec<_> = places[1..].iter().take(3).map(|p| p.1 + 1).collect();
    let others = if others.is_empty() {
        String::new()
    } else {
        format!(", others like it at the lines {others:?}")
    };
    let text: Vec<_> = plain.lines().take(end).skip(at).collect();
    let (line, text) = (at + 1, shorten_to(text.join("\n"), 4_000));
    Some(format!(
        "The closest place begins at line {line}{others}. If it is the one you mean, copy it \
         exactly:\n{text}"
    ))
}

/// Every old text is matched against the original file and must be there
/// exactly once. All of the edits apply, or none. Line ends count as the same in the search, and
/// a new text gets those of its place. An error shows a part of the file only if it is `readable`.
#[cfg(test)]
pub fn edit(original: &str, edits: &[(String, String)], readable: bool) -> Result<String, String> {
    edit_with_places(original, edits, readable, true).map(|(text, _)| text)
}

pub fn edit_with_places(
    original: &str,
    edits: &[(String, String)],
    readable: bool,
    show_closest: bool,
) -> Result<(String, Vec<(usize, usize)>), String> {
    let plain = original.replace("\r\n", "\n");
    // Where a line end of `plain` has two signs in the original.
    let two: Vec<_> = original
        .match_indices("\r\n")
        .enumerate()
        .map(|(before, (at, _))| at - before)
        .collect();
    let place = |at: usize| at + two.partition_point(|end| *end < at);
    let mut found = Vec::new();
    for (index, (old, new)) in edits.iter().enumerate() {
        let (mut old, mut new) = (&*old.replace("\r\n", "\n"), new.replace("\r\n", "\n"));
        let number = index + 1;
        if old.is_empty() {
            return Err(format!("Edit {number}: oldText is empty."));
        }
        // `read` ends every line, also a last one that has no line end in the file.
        let twice = || {
            let line = |(at, _)| 1 + plain[..at].matches('\n').count();
            let lines: Vec<_> = plain.match_indices(old).map(line).take(9).collect();
            let lines = format!(", for example at the lines {lines:?}");
            let lines = if readable { &lines } else { "" };
            Err(format!(
                "Edit {number}: oldText is there more than once{lines}. Give more of the lines \
                 around it."
            ))
        };
        let mut found_at = plain.rfind(old);
        if let Some(last) = old.strip_suffix('\n')
            && !last.is_empty()
            && plain.ends_with(last)
        {
            if found_at.is_some() {
                return twice();
            }
            old = last;
            new.truncate(new.strip_suffix('\n').unwrap_or(&new).len());
            found_at = Some(plain.len() - last.len());
        } else if plain.find(old) != found_at {
            return twice();
        }
        let Some(at) = found_at else {
            let help = (readable && show_closest)
                .then(|| closest(&plain, old))
                .flatten();
            let help = help.unwrap_or_else(|| "Read it again.".into());
            return Err(format!("Edit {number}: oldText is not in the file. {help}"));
        };
        let line_end = plain[at..].find('\n').map(|end| at + end);
        let line_end = line_end.or_else(|| plain.rfind('\n'));
        if line_end.is_some_and(|end| two.binary_search(&end).is_ok()) {
            new = new.replace('\n', "\r\n");
        }
        found.push((place(at), place(at + old.len()), new));
    }
    found.sort_by_key(|(at, ..)| *at);
    if found.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("Two edits touch the same text. Join them into one.".into());
    }
    let (mut out, mut from, mut line) = (String::with_capacity(original.len()), 0, 1);
    let mut places = Vec::new();
    for (at, end, new) in found {
        let before = &original[from..at];
        out.push_str(before);
        line += before.bytes().filter(|&byte| byte == b'\n').count();
        let ends = new.bytes().filter(|&byte| byte == b'\n').count();
        places.push((
            line,
            line + ends.saturating_sub(usize::from(new.ends_with('\n'))),
        ));
        line += ends;
        out.push_str(&new);
        from = end;
    }
    out.push_str(&original[from..]);
    if out == original {
        return Err("The edit changes nothing.".into());
    }
    Ok((out, places))
}

/// Keep both ends of a long output.
pub fn shorten(text: String) -> String {
    shorten_to(text, MAX_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from(offset: u64, most: usize) -> Part {
        Part {
            offset: Some(offset),
            limit: None,
            most,
        }
    }

    fn pair(old: &str, new: &str) -> (String, String) {
        (old.into(), new.into())
    }

    #[test]
    fn edits_apply_together_or_not_at_all() {
        let text = "one\ntwo\nthree\n";
        let done = edit(text, &[pair("three", "3"), pair("one", "1")], true).unwrap();
        assert_eq!(done, "1\ntwo\n3\n");
        assert!(edit(text, &[pair("one", "1"), pair("four", "4")], true).is_err());
        assert!(edit("a a", &[pair("a", "b")], true).is_err());
        assert!(edit("aaa", &[pair("aa", "b")], true).is_err());
        assert!(edit(text, &[pair("one\ntwo", "x"), pair("two\n", "y")], true).is_err());
        assert_eq!(
            edit("a\r\nb\r\n", &[pair("a\nb", "a\nc")], true).unwrap(),
            "a\r\nc\r\n"
        );
    }

    #[test]
    fn an_edit_that_does_not_fit_shows_the_closest_place() {
        let text =
            "fn a() {\n    say(\"a\\n\");\n}\n\nfn b() {\n    say(\"b\\n\");\n    end();\n}\n";
        let why = |old: &str| edit(text, &[pair(old, "x")], true).unwrap_err();
        let copy = "If it is the one you mean, copy it exactly:\n";
        let b = format!(
            "The closest place begins at line 6, others like it at the lines [2]. {copy}    say(\"b\\n\");"
        );
        let whole = format!("begins at line 5. {copy}fn b() {{\n    say(\"b\\n\");\n    end();");
        for (old, wanted) in [
            // Models double a backslash, or forget the blanks before a line.
            ("    say(\"b\\\\n\");", &b),
            ("\tsay(\\\"b\\n\\\");\n", &b),
            ("fn b() {\n    say(\"b\");\n    end();\n", &whole),
        ] {
            assert!(why(old).ends_with(wanted), "{old}: {}", why(old));
        }
        // Two functions that are almost the same: the one with the right name, and a word of the
        // other. The model forgot a line.
        let two = "fn on_test() {\n    build();\n    tell();\n}\n\nfn on_live() {\n    build();\n    audit();\n    tell();\n}\n";
        let old = "fn on_live() {\n    build();\n    tell();\n}";
        let why_two = edit(two, &[pair(old, "x")], true).unwrap_err();
        assert!(
            why_two.contains("begins at line 6, others like it at the lines [1]. If")
                && why_two.ends_with(&two[two.find("fn on_live").unwrap()..].trim_end()),
            "{why_two}"
        );
        // The model mixed two neighbours up: the place stays in one of them.
        let next = "fn start() {\n    log_start();\n    run();\n}\n\nfn stop() {\n    log_stop();\n    run();\n}\n";
        let why_next = edit(
            next,
            &[pair("fn start() {\n    log_stop();\n    run();\n}", "x")],
            true,
        );
        let why_next = why_next.unwrap_err();
        assert!(
            why_next.contains("begins at line 1")
                && why_next.ends_with("    log_start();\n    run();\n}"),
            "{why_next}"
        );
        // Nothing here is like it.
        for old in [
            "fn other(x: u8) -> u8 {",
            "\n\n\n",
            "}\nlet y = 2;\nlet z = 3;",
        ] {
            assert!(why(old).ends_with("Read it again."), "{old}: {}", why(old));
        }
        assert!(why("}\n").contains("for example at the lines [3, 8]"));
        let hidden = edit(text, &[pair("    say(\"b\\\\n\");", "x")], false);
        assert!(hidden.unwrap_err().ends_with("Read it again."));
        assert_eq!(
            edit(text, &[pair("}\n", "x")], false).unwrap_err(),
            "Edit 1: oldText is there more than once. Give more of the lines around it."
        );
        // It takes no long time, whatever the lines are like, and leaves very large files alone.
        let start = std::time::Instant::now();
        for lines in [20, 200_000] {
            let long = format!("{}\n", "ä c ".repeat(200_000 / lines)).repeat(lines);
            for old in ["ä d ".repeat(3000), "ä c ä d\n".repeat(200)] {
                assert!(edit(&long, &[pair(&old, "x")], true).is_err());
            }
        }
        assert!(start.elapsed().as_secs() < 5);
        let huge = format!("{text}{}", "x\n".repeat(600_000));
        let why = edit(&huge, &[pair("    say(\"b\\\\n\");", "x")], true);
        assert!(why.unwrap_err().ends_with("Read it again."));
    }

    #[test]
    fn an_edit_keeps_the_line_ends_of_its_place() {
        // As after a merge of two people with different computers.
        let mixed = "a\r\nb\r\nc\nd\nlast";
        for (old, new, done) in [
            ("a\nb", "a\nx\nb", "a\r\nx\r\nb\r\nc\nd\nlast"),
            ("c\nd\n", "c\nx\nd\n", "a\r\nb\r\nc\nx\nd\nlast"),
            ("b\nc", "x\ny", "a\r\nx\r\ny\nd\nlast"),
            // As `read` shows the last line.
            ("last\n", "last\nmore\n", "a\r\nb\r\nc\nd\nlast\nmore"),
            ("d\nlast\n", "end\n", "a\r\nb\r\nc\nend"),
        ] {
            assert_eq!(edit(mixed, &[pair(old, new)], true).unwrap(), done);
        }
        assert!(edit("lasting\nlast", &[pair("last", "x")], true).is_err());
        assert!(edit("last\nlast", &[pair("last\n", "x\n")], true).is_err());
        assert_eq!(
            edit("b last\na\nlast", &[pair("a\nlast\n", "")], true).unwrap(),
            "b last\n"
        );
        assert!(edit(mixed, &[pair("a\n\nb", "x")], true).is_err());

        let write = |old| with_line_ends_of(Some(old), "x\ny\n");
        assert_eq!(write("a\r\nb"), "x\r\ny\r\n");
        assert_eq!(write("a\r\nb\n"), "x\ny\n");
        assert_eq!(write("a"), "x\ny\n");
    }

    /// Two edits, each of a whole line with its line end, meet where the first ends. That is no
    /// overlap, and the model writes such edits all the time.
    #[test]
    fn edits_to_neighbouring_lines_apply_together() {
        let done = edit(
            "one\ntwo\nthree\n",
            &[pair("one\n", "1\n"), pair("two\n", "2\n")],
            true,
        )
        .unwrap();
        assert_eq!(done, "1\n2\nthree\n");
        let done = edit(
            "one\r\ntwo\r\nthree\r\n",
            &[pair("one\n", "1\n"), pair("two\n", "2\n")],
            true,
        )
        .unwrap();
        assert_eq!(done, "1\r\n2\r\nthree\r\n");
    }

    /// A model that sends an empty old text gets a clear refusal; it writes nothing, also not
    /// into an empty file, and no other edit of the call is applied.
    #[test]
    fn an_empty_old_text_is_refused_and_nothing_is_added() {
        let why = edit("a\nb\n", &[pair("", "x")], true).unwrap_err();
        assert_eq!(why, "Edit 1: oldText is empty.");
        assert_eq!(edit("", &[pair("", "x")], true).unwrap_err(), why);
        let why = edit("a\nb\n", &[pair("a", "1"), pair("", "x")], true).unwrap_err();
        assert_eq!(why, "Edit 2: oldText is empty.");
    }

    /// The line ends of a new text are those of its place, whatever the model wrote.
    #[test]
    fn windows_line_ends_in_a_new_text_follow_the_file() {
        let done = edit("a\nb\n", &[pair("a", "x\r\ny")], true).unwrap();
        assert_eq!(done, "x\ny\nb\n");
        let done = edit("a\r\nb\r\n", &[pair("a", "x\r\ny")], true).unwrap();
        assert_eq!(done, "x\r\ny\r\nb\r\n");
    }

    /// The lines a change touches, for the preview the model reads: a new text that ends with a
    /// line end does not take the line after it along.
    #[test]
    fn the_changed_lines_are_named_right() {
        let text = "a\nb\nc\n";
        let lines = |new: &str| {
            edit_with_places(text, &[pair("b", new)], true, true)
                .unwrap()
                .1
        };
        assert_eq!(lines("x"), [(2, 2)]);
        assert_eq!(lines("x\n"), [(2, 2)]);
        assert_eq!(lines("x\ny"), [(2, 3)]);
        assert_eq!(lines("x\ny\n"), [(2, 3)]);
    }

    #[test]
    fn a_text_without_room_leaves_the_file_untouched() {
        use std::{
            os::unix::fs::MetadataExt,
            time::{Duration, SystemTime},
        };

        crate::small_disk::mounted(
            "files::tests::a_text_without_room_leaves_the_file_untouched",
            |disk| {
                let path = disk.join("file");
                let open = || File::options().read(true).write(true).open(&path).unwrap();
                let (old, new) = ("old\n".repeat(50_000), "new\n".repeat(100_000));
                fs::write(&path, &old).unwrap();
                let long_ago = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
                open().set_modified(long_ago).unwrap();
                let filler = crate::small_disk::fill(disk);
                let why = replace(open(), Some(&old), &new).unwrap_err();
                assert!(why.to_string().ends_with("The file is as it was."), "{why}");
                assert_eq!(fs::read_to_string(&path).unwrap(), old);
                // It was never cut, not even for a moment.
                assert_eq!(open().metadata().unwrap().modified().unwrap(), long_ago);

                fs::remove_file(filler).unwrap();
                replace(open(), Some(&old), &new).unwrap();
                assert_eq!(fs::read_to_string(&path).unwrap(), new);
                replace(open(), Some(&new), "short").unwrap();
                assert_eq!(fs::read_to_string(&path).unwrap(), "short");
                assert!(open().metadata().unwrap().blocks() <= 8);
            },
        );
    }

    #[test]
    fn a_full_disk_leaves_the_file_as_it_was() {
        const NAME: &str = "files::tests::a_full_disk_leaves_the_file_as_it_was";
        const FILE: &str = "NUVO_TEST_SMALL_DISK";
        let old = "old\n".repeat(1000);
        if let Some(path) = std::env::var_os(FILE) {
            let long = "new\n".repeat(100_000);
            let mut file = File::options().read(true).write(true).open(&path).unwrap();
            let read = text(&mut file).unwrap();
            let why = replace(file, Some(&read), &long).unwrap_err();
            assert!(why.to_string().ends_with("The file is as it was."), "{why}");
            let new = File::create_new(Path::new(&path).with_extension("new")).unwrap();
            let why = replace(new, None, &long).unwrap_err();
            assert!(why.to_string().ends_with("there, but empty."), "{why}");
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("file");
        fs::write(&file, &old).unwrap();
        // The same test once more, where no file may be larger than a few KB.
        let done = std::process::Command::new("bash")
            .args([
                "-c",
                "ulimit -f 32; trap '' XFSZ; exec \"$0\" --exact \"$1\" 2>&1",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg(NAME)
            .env(FILE, &file)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&done.stdout);
        assert!(done.status.success() && said.contains("1 passed"), "{said}");
        assert_eq!(fs::read_to_string(&file).unwrap(), old);
        let new = file.with_extension("new");
        assert_eq!(new.metadata().unwrap().len(), 0);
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
        // On a Mac the way to it leads over a link, and `folder` wants the real one.
        let top = project.path().canonicalize().unwrap();
        let dark = top.join("dark");
        fs::create_dir(&dark).unwrap();
        fs::write(dark.join("file"), "old").unwrap();
        let mode = |mode| fs::set_permissions(&dark, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o300);
        let top = folder(&top).unwrap();
        let open =
            |name: &str, flags| open_below(&top, Path::new(name), flags, Mode::RUSR | Mode::WUSR);
        replace(open("dark/file", OFlags::RDWR).unwrap(), None, "new").unwrap();
        replace(
            open("dark/more/file", OFlags::RDWR | OFlags::CREATE).unwrap(),
            None,
            "new",
        )
        .unwrap();
        mode(0o700);
        assert_eq!(fs::read_to_string(dark.join("file")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dark.join("more/file")).unwrap(), "new");
    }

    #[test]
    fn a_link_put_there_after_the_check_is_not_followed() {
        let (project, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (top, kept) = (
            project.path().canonicalize().unwrap(),
            other.path().join("kept"),
        );
        fs::write(&kept, "kept").unwrap();
        fs::write(top.join("file"), "old").unwrap();
        let change = OFlags::RDWR;
        let held = folder(&top).unwrap();
        let open =
            |name: &str, flags| open_below(&held, Path::new(name), flags, Mode::RUSR | Mode::WUSR);
        replace(open("file", change).unwrap(), Some("old"), "new").unwrap();
        assert_eq!(fs::read_to_string(top.join("file")).unwrap(), "new");
        replace(
            open("a/b/file", change | OFlags::CREATE).unwrap(),
            None,
            "deep",
        )
        .unwrap();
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
        let first = read(file.path(), from(1, MAX_BYTES)).unwrap().0;
        assert!(first.ends_with("[3000 lines in all. Continue with offset=2001]"));
        let rest = read(file.path(), from(2001, MAX_BYTES)).unwrap().0;
        assert!(!rest.contains('['));
        assert!(shorten("é".repeat(MAX_BYTES)).contains("bytes left out"));
    }

    #[test]
    fn the_parts_of_a_long_file_are_the_whole_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let lines: Vec<_> = (0..1600).map(|line| format!("{line:040}")).collect();
        fs::write(file.path(), lines.join("\n")).unwrap();
        for most in [MAX_BYTES, 10_000] {
            let (mut seen, mut at) = (Vec::new(), 1);
            loop {
                // As the model gets it.
                let part = shorten_to(read(file.path(), from(at, most)).unwrap().0, most);
                let (part, more) = part.split_once("[1600 lines").unwrap_or((&part, ""));
                seen.extend(part.lines().map(str::to_owned));
                let Some((_, next)) = more.trim_end_matches(']').split_once('=') else {
                    break;
                };
                at = next.parse().unwrap();
            }
            assert!(at > 1);
            assert_eq!(seen, lines);
        }

        // One line is given whole, also when it is longer than a small model takes at once.
        fs::write(file.path(), format!("{}\nshort\n", "x".repeat(20_000))).unwrap();
        let long = read(file.path(), from(1, 10_000)).unwrap().0;
        assert!(long.len() > 20_000 && long.ends_with("offset=2]"));

        // No line comes after the last one, so it has all of the room.
        let last = "x".repeat(MAX_BYTES - 1);
        fs::write(file.path(), format!("short\n{last}\n")).unwrap();
        let first = read(file.path(), from(1, MAX_BYTES)).unwrap().0;
        assert!(first.ends_with("offset=2]"), "{first}");
        let second = shorten(read(file.path(), from(2, MAX_BYTES)).unwrap().0);
        assert_eq!(second.trim_end(), last);
    }

    #[test]
    fn a_read_behind_the_end_or_of_an_empty_file_says_why() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "").unwrap();
        for part in [Part::WHOLE, from(5, MAX_BYTES)] {
            assert_eq!(read(file.path(), part).unwrap().0, "The file is empty.");
        }

        let text = "one\ntwo\nthree\n";
        fs::write(file.path(), text).unwrap();
        // A file that has the lines asked for is answered exactly as before.
        assert_eq!(read(file.path(), Part::WHOLE).unwrap().0, text);
        assert_eq!(read(file.path(), from(3, MAX_BYTES)).unwrap().0, "three\n");
        let two = Part {
            limit: Some(2),
            ..from(1, MAX_BYTES)
        };
        assert_eq!(
            read(file.path(), two).unwrap().0,
            "one\ntwo\n[3 lines in all. Continue with offset=3]"
        );
        for offset in [4, 5, u64::MAX] {
            let said = format!(
                "The file has 3 lines and no line {offset}, so read it again with offset 3 or \
                 less."
            );
            assert_eq!(read(file.path(), from(offset, MAX_BYTES)).unwrap().0, said);
        }

        // A last line without a line end counts, and one line is not "1 lines".
        fs::write(file.path(), "one\ntwo").unwrap();
        assert_eq!(read(file.path(), from(2, MAX_BYTES)).unwrap().0, "two\n");
        assert_eq!(
            read(file.path(), from(3, MAX_BYTES)).unwrap().0,
            "The file has 2 lines and no line 3, so read it again with offset 2 or less."
        );
        fs::write(file.path(), "one").unwrap();
        assert_eq!(
            read(file.path(), from(2, MAX_BYTES)).unwrap().0,
            "The file has 1 line and no line 2, so read it again with offset 1 or less."
        );
    }

    #[test]
    fn a_reader_who_asks_for_no_line_gets_on_all_the_same() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "a\nb\n").unwrap();
        let part = Part {
            limit: Some(0),
            ..from(1, MAX_BYTES)
        };
        let answer = read(file.path(), part).unwrap().0;
        assert_eq!(answer, "a\n[2 lines in all. Continue with offset=2]");
    }

    #[test]
    fn a_text_in_utf_16_names_the_way_to_read_it() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (bytes, said) in [
            (&b"\xff\xfen\0a\0"[..], "iconv -f UTF-16"),
            (&b"\xfe\xff\0n\0a"[..], "iconv -f UTF-16"),
            (&b"\x7fELF\xff"[..], "Not a text file."),
        ] {
            fs::write(file.path(), bytes).unwrap();
            let why = read(file.path(), from(1, MAX_BYTES)).err().unwrap();
            assert!(why.contains(said), "{why}");
        }
    }
}
