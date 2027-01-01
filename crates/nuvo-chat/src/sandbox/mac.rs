// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The closed box on a Mac: Apple's sandbox-exec with rules of our own. Nothing is allowed but what
//! is named here. The rules hold for every program that starts in the box, whatever it does, and
//! the system knows a file by its real path, so a link leads nowhere else.

use std::{
    env,
    ffi::{c_char, c_int, c_void},
    fs::{self, DirBuilder, File},
    io,
    os::unix::{ffi::OsStrExt, fs::DirBuilderExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    fs::{CWD, Mode, OFlags, openat},
    io::Errno,
    process::{Pid, Signal, kill_process},
};

pub(super) use super::rules::{HIDDEN, SYSTEM};
use super::{Mount, ReviewMask, Sandbox, SecretPaths, private, rules};
use crate::model::unique;
use crate::process::SpawnLocked;

const TEMPORARY: &[&str] = &["/private/tmp", "/private/var/folders"];
const PROGRAM: &str = "/usr/bin/sandbox-exec";

fn temporary() -> impl Iterator<Item = PathBuf> {
    [env::temp_dir(), "/tmp".into()]
        .into_iter()
        .filter_map(|place| real(&place).ok())
}

pub(crate) fn clean_leftovers() {
    for temp in temporary() {
        private::sweep(&temp, end);
    }
}

/// The folder with Apple's compiler and git that was chosen on this Mac: Xcode, or its small part.
fn developer() -> Option<PathBuf> {
    fs::read_link("/private/var/db/xcode_select_link")
        .into_iter()
        .chain([
            "/Applications/Xcode.app/Contents/Developer".into(),
            "/Library/Developer/CommandLineTools".into(),
        ])
        .find_map(|place| real(&place).ok().filter(|place| place.is_dir()))
}

/// What may be read for building beside `SYSTEM`: the whole Xcode, as its programs need each other.
pub(super) fn tools() -> Option<PathBuf> {
    let place = developer()?;
    let app = place
        .ancestors()
        .find(|place| place.extension().is_some_and(|end| end == "app"));
    Some(app.map_or(place.clone(), Path::to_owned))
}

/// The rules go by the path, so nothing has to be held open.
pub(super) struct Held;

pub(super) fn hold(_path: &Path) -> io::Result<Held> {
    Ok(Held)
}

/// The one path of a file, as the system itself and so the box writes it: without links, with
/// the letters large and small as they are on the disk.
pub(super) fn real(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(CWD, &path, flags, Mode::empty()).and_then(rustix::fs::getpath) {
        Ok(real) => Ok(PathBuf::from(std::ffi::OsStr::from_bytes(real.as_bytes()))),
        // It cannot be opened, so nothing in the box can either.
        Err(_) => Ok(path),
    }
}

/// The path as the box knows it.
pub(super) fn known(path: &Path) -> PathBuf {
    if rules::LINKS.iter().any(|link| path.starts_with(link)) {
        Path::new("/private").join(path.strip_prefix("/").unwrap_or(path))
    } else {
        path.to_owned()
    }
}

/// Whether this place cannot be shown, as it is a part of the system or holds the private places
/// of all programs.
pub(super) fn reserved(path: &Path) -> bool {
    ["/dev", "/System"]
        .iter()
        .any(|place| Path::new(place).starts_with(path) || path.starts_with(place))
        || HIDDEN.iter().any(|place| path.starts_with(place))
        || TEMPORARY
            .iter()
            .any(|place| Path::new(place).starts_with(path))
}

/// What belongs to one box alone, in a folder that is gone with it. In the box only `home` and
/// `tmp` can be seen: the rules beside them stay as they are.
pub(super) struct Private {
    place: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
    /// The next start of a NUVO removes a box that nobody holds.
    held: Option<File>,
    /// Ends the box when NUVO is gone without a word.
    keeper: Option<Child>,
}

impl Private {
    pub(super) fn new(
        folder: &Path,
        mounts: &[Mount],
        _copied: bool,
        _home: Option<&Path>,
        review_masks: Option<&[ReviewMask]>,
    ) -> Result<Self, String> {
        let place = temporary()
            .find(|place| {
                !place.starts_with(folder)
                    && !mounts
                        .iter()
                        .any(|mount| mount.installed && place.starts_with(&mount.source))
            })
            .ok_or("The working copy holds the folder for temporary files.")?
            .join(format!("{}{}", private::PREFIX, unique()));
        let mut private = Self {
            home: place.join("home"),
            tmp: place.join("tmp"),
            place,
            held: None,
            keeper: None,
        };
        let failed =
            |error: io::Error| format!("The private place of the box could not be made: {error}");
        DirBuilder::new()
            .mode(0o700)
            .create(&private.place)
            .map_err(failed)?;
        private.held = Some(private::lock(&private.place).map_err(failed)?);
        rules::empty(&private.place).map_err(failed)?;
        DirBuilder::new()
            .mode(0o700)
            .create(private.place.join(rules::CLOSED))
            .map_err(failed)?;
        let rules = rules::rules(
            folder,
            mounts,
            &private.place,
            review_masks.unwrap_or_default(),
        )?;
        fs::write(private.rules(), rules).map_err(failed)?;
        fs::write(private.place.join(rules::FRAME), crate::shell::FRAME).map_err(failed)?;
        rules::put_programs(&private.place).map_err(failed)?;
        let keeper = crate::mcp::start_myself().and_then(|mut command| {
            command
                .arg("__end-box")
                .arg(&private.place)
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn_locked()
        });
        private.keeper = Some(keeper.map_err(failed)?);
        Ok(private)
    }

    pub(super) fn home(&self) -> &Path {
        &self.home
    }

    pub(super) fn tmp(&self) -> &Path {
        &self.tmp
    }

    fn rules(&self) -> PathBuf {
        self.place.join(rules::FILE)
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        end(&self.place);
        match &self.held {
            Some(held) => private::remove(&self.place, held),
            None => drop(crate::fusion::copy::remove_folder(&self.place)),
        }
        if let Some(keeper) = &mut self.keeper {
            let _ = keeper.kill();
            let _ = keeper.wait();
        }
    }
}

/// Wait until NUVO, which holds the other end of `input`, is gone. Then end what it left running
/// in the box of this place, and remove the box.
pub fn end_box_when_left(place: &Path, mut input: impl io::Read) {
    let _ = io::copy(&mut input, &mut io::sink());
    end(place);
    if let Some(held) = private::left(place) {
        private::remove(place, &held);
    }
}

impl Sandbox {
    pub fn launcher(&self) -> Result<PathBuf, String> {
        let program = Path::new(PROGRAM);
        if !program.is_file() {
            return Err(format!(
                "Cannot start the order sandbox: {PROGRAM} is missing."
            ));
        }
        Ok(program.into())
    }

    /// The bash of a Mac keeps a here-string in a file, in the folder it works in when the system's
    /// own are closed. A reviewer may write nowhere there, so its commands run inside this file.
    pub(crate) fn frame(&self) -> Option<PathBuf> {
        Some(self.private.place.join(rules::FRAME))
    }

    pub fn command(&self, program: &Path) -> io::Result<Command> {
        self.command_with_secrets(program)
            .map(|(command, _)| command)
    }

    pub(crate) fn command_with_secrets(
        &self,
        program: &Path,
    ) -> io::Result<(Command, SecretPaths)> {
        let review = self.bash_masks()?;
        let (private_files, masks, allowed) = self.order_masks()?;
        if !masks.is_empty() || !allowed.is_empty() {
            let rules = rules::rules_with_order(
                &self.folder,
                &self.mounts,
                &self.private.place,
                review,
                &masks,
                &allowed,
            )
            .map_err(io::Error::other)?;
            fs::write(self.private.rules(), rules)?;
        }
        // A new box finds nothing that an earlier one prepared.
        rules::empty(&self.private.place)?;
        if self.copied {
            rules::home_tools(self.private.home(), &self.mounts)?;
        }
        let mut command = crate::command(program);
        self.environment(&mut command);
        // Before /usr/bin only: a mktemp that the person installed knows TMPDIR.
        let mut first = vec![self.private.place.join(rules::PROGRAMS)];
        let developer = developer();
        // The `cc` and `git` of /usr/bin only look for the real ones, with the help of services that
        // the box does not reach. So the real ones come first.
        first.extend(developer.iter().flat_map(|place| {
            ["Toolchains/XcodeDefault.xctoolchain/usr/bin", "usr/bin"]
                .map(|programs| place.join(programs))
                .into_iter()
                .filter(|programs| programs.is_dir())
        }));
        let path = env::split_paths(&self.programs())
            .flat_map(|one| {
                let before = if one == Path::new("/usr/bin") {
                    first.clone()
                } else {
                    Vec::new()
                };
                before.into_iter().chain([one])
            })
            .collect::<Vec<_>>();
        if let Ok(path) = env::join_paths(path) {
            command.env("PATH", path);
        }
        if let Some(place) = developer {
            let kit = [
                "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk",
                "SDKs/MacOSX.sdk",
            ];
            if let Some(kit) = kit
                .iter()
                .map(|kit| place.join(kit))
                .find(|kit| kit.is_dir())
            {
                command.env("SDKROOT", kit);
            }
        }
        command
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .current_dir(&self.folder)
            .arg("-f")
            .arg(self.private.rules())
            .args(["/bin/bash", "--noprofile", "--norc"]);
        Ok((command, private_files))
    }

    /// Nothing outside the box notes the end of a command here.
    pub(crate) fn command_with_end(
        &self,
        program: &Path,
    ) -> io::Result<(Command, SecretPaths, Option<EndNote>)> {
        let (command, private_files) = self.command_with_secrets(program)?;
        Ok((command, private_files, None))
    }

    /// End every program that is still in the box, also one that left its group.
    pub fn end(&self) {
        end(&self.private.place);
    }
}

/// NUVO sees the end of a command itself, a moment later.
pub(crate) enum EndNote {}

impl EndNote {
    pub(crate) fn time(&self) -> Option<std::time::SystemTime> {
        match *self {}
    }
}

unsafe extern "C" {
    fn proc_listallpids(buffer: *mut c_void, size: c_int) -> c_int;
    fn sandbox_check(pid: c_int, operation: *const c_char, kind: c_int, ...) -> c_int;
}
const SANDBOX_FILTER_PATH: c_int = 1;
const SANDBOX_CHECK_NO_REPORT: c_int = 0x4000_0000;

/// End what is in the box that this place belongs to. It cannot leave its rules, so the system is
/// asked for each program: one that may read `home` there, but not `CLOSED` beside it, is ours.
/// The rules of a program of the Mac itself may open every folder and close every file, so a folder
/// is asked against a folder.
fn end(place: &Path) {
    let name = |path: PathBuf| std::ffi::CString::new(path.into_os_string().into_encoded_bytes());
    let (Ok(inside), Ok(beside)) = (name(place.join("home")), name(place.join(rules::CLOSED)))
    else {
        return;
    };
    let may_read = |pid: c_int, path: &std::ffi::CStr| unsafe {
        let kind = SANDBOX_FILTER_PATH | SANDBOX_CHECK_NO_REPORT;
        sandbox_check(pid, c"file-read-data".as_ptr(), kind, path.as_ptr())
    };
    let over = Instant::now() + Duration::from_secs(2);
    rules::until_nothing_is_left(over, || {
        let mut left = false;
        for pid in programs() {
            if rules::is_ours(
                || may_read(pid, &beside) == 1,
                || may_read(pid, &inside) == 0,
            ) && let Some(program) = Pid::from_raw(pid)
            {
                // What NUVO may not end belongs to somebody else.
                left |= kill_process(program, Signal::KILL) != Err(Errno::PERM);
            }
        }
        left
    });
}

/// The numbers of all programs on this computer.
fn programs() -> Vec<c_int> {
    let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
    let mut found = vec![0; usize::try_from(count).unwrap_or(0) + 512];
    let size = c_int::try_from(size_of_val(found.as_slice())).unwrap_or(0);
    let count = unsafe { proc_listallpids(found.as_mut_ptr().cast(), size) };
    found.truncate(usize::try_from(count).unwrap_or(0));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_of_the_mac_with_rules_of_its_own_is_not_ended_with_the_box() {
        let folder = tempfile::tempdir().unwrap();
        let folder = folder.path().canonicalize().unwrap();
        let mounts = [Mount::new(&folder, folder.clone(), true).unwrap()];
        let private = Private::new(&folder, &mounts, false, None, None).unwrap();
        // Folders are open to it, and files are not.
        let place = private.place.display();
        let rules = format!(
            r#"(version 1)(allow default)
            (deny file-read-data (require-all (subpath "{place}") (vnode-type REGULAR-FILE)))"#
        );
        let mut other = Command::new(PROGRAM)
            .args(["-p", &rules, "/bin/sleep", "30"])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let start = Instant::now();
        end(&private.place);
        let time = start.elapsed();
        let ended = other.try_wait().unwrap();
        let _ = other.kill();
        let _ = other.wait();
        assert!(ended.is_none(), "{ended:?}");
        assert!(time < Duration::from_secs(1), "{time:?}");
    }
}
