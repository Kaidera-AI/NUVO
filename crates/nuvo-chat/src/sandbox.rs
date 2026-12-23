// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::Command,
};

use rustix::fs::{Access, Mode, OFlags, access};
#[cfg(target_os = "linux")]
use rustix::fs::MemfdFlags;

use crate::{files, tools::ToolError};

const SYSTEM: &[&str] = &[
    "/usr",
    "/bin",
    "/lib",
    "/lib64",
    "/etc/ld.so.cache",
    "/etc/alternatives",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/cert.pem",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/pki/tls/certs/ca-bundle.trust.crt",
];
/// Each one is held open for the box.
const MAX_PROJECTS: usize = 200;
const PRIVATE_MOUNTS: &[&str] = &["/tmp", "/proc", "/dev", "/sys"];

pub struct Sandbox {
    pub folder: PathBuf,
    /// Empty and private in the box, so that programs find their own places in it.
    home: PathBuf,
    mounts: Vec<Mount>,
    env: Vec<(String, String)>,
}

struct Mount {
    at: PathBuf,
    source: PathBuf,
    writable: bool,
    /// Held open from the start: a command cannot put another folder in its place.
    #[cfg(target_os = "linux")]
    held: File,
}

impl Mount {
    fn new(at: &Path, source: PathBuf, writable: bool) -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        let held = {
            use rustix::fs::{CWD, Mode, ResolveFlags, openat2};
            let flags = OFlags::PATH | OFlags::CLOEXEC;
            openat2(
                CWD,
                &source,
                flags,
                Mode::empty(),
                ResolveFlags::NO_SYMLINKS,
            )
            .map_err(|err| format!("Cannot open {}: {err}", source.display()))?
            .into()
        };
        Ok(Self {
            at: at.into(),
            source,
            writable,
            #[cfg(target_os = "linux")]
            held,
        })
    }
}

impl Sandbox {
    /// `stop` says that the time is over or a Stop came.
    pub fn new(
        folder: &Path,
        read: &[PathBuf],
        env: Vec<(String, String)>,
        stop: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let folder = folder
            .canonicalize()
            .map_err(|err| format!("Cannot resolve the working copy: {err}"))?;
        if reserved(&folder)
            || SYSTEM
                .iter()
                .any(|path| Path::new(path).starts_with(&folder) || folder.starts_with(path))
        {
            return Err("The working copy overlaps a system mount.".into());
        }

        let mut mounts = Vec::new();
        for path in SYSTEM.iter().map(Path::new) {
            match path.canonicalize() {
                Ok(source) => mounts.push(Mount::new(path, source, false)?),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(format!("Cannot resolve {}: {err}", path.display())),
            }
        }
        for path in read {
            let source = path
                .canonicalize()
                .map_err(|err| format!("Cannot resolve --read {}: {err}", path.display()))?;
            if source == folder || reserved(&source) {
                return Err(format!(
                    "--read {} overlaps a sandbox mount.",
                    path.display()
                ));
            }
            let info = source.metadata().map_err(|err| err.to_string())?;
            if !info.is_dir() && !info.is_file() {
                return Err(format!(
                    "--read {} must name a file or directory.",
                    path.display()
                ));
            }
            if !mounts.iter().any(|mount| mount.at == source) {
                mounts.push(Mount::new(&source.clone(), source, false)?);
            }
        }
        mounts.push(Mount::new(&folder, folder.clone(), true)?);

        let mut fixed = BTreeSet::new();
        let git = folder.join(".git");
        match git.symlink_metadata() {
            Ok(info) if info.is_file() || info.is_dir() => protect(&git, &folder, &mut fixed)?,
            Ok(_) => return Err("The working copy's .git must be a file or directory.".into()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Cannot inspect the working copy's .git: {err}")),
        }
        projects_inside(&folder, stop, &mut fixed)?;
        for place in fixed {
            mounts.retain(|mount| !mount.at.starts_with(&place));
            mounts.push(Mount::new(&place, place.clone(), false)?);
        }
        mounts.sort_by_key(|mount| mount.at.components().count());
        let home = env::var_os("HOME")
            .and_then(|home| Path::new(&home).canonicalize().ok())
            .filter(|home| home.parent().is_some() && !reserved(home))
            .unwrap_or_else(|| "/tmp".into());
        Ok(Self {
            folder,
            home,
            mounts,
            env,
        })
    }

    pub fn bwrap(&self) -> Result<PathBuf, String> {
        use std::os::unix::fs::PermissionsExt;

        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter(|folder| folder.is_absolute())
            .filter_map(|folder| folder.join("bwrap").canonicalize().ok())
            .find(|path| {
                !path.starts_with(&self.folder)
                    && path
                        .metadata()
                        .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
            })
            .ok_or_else(|| "Cannot start the order sandbox: bwrap is missing from PATH.".into())
    }

    /// Give the owner's guard the same environment as an order command.
    pub(crate) fn guard_environment(&self, command: &mut Command) {
        command.env_clear().env("HOME", &self.home)
            .env("PATH", self.programs())
            .env("TMPDIR", "/tmp")
            .env("TERM", "dumb")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "safe.bareRepository")
            .env("GIT_CONFIG_VALUE_0", "explicit")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat");
    }

    /// The caller's program folders that may be read here, then the system's.
    fn programs(&self) -> std::ffi::OsString {
        let mut found: Vec<PathBuf> = Vec::new();
        for path in env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .filter_map(|path| path.canonicalize().ok())
            .filter(|path| self.mount(path).is_some_and(|mount| !mount.writable))
            .chain(["/usr/local/bin", "/usr/bin", "/bin"].map(PathBuf::from))
        {
            if !found.contains(&path) {
                found.push(path);
            }
        }
        env::join_paths(found).unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into())
    }

    #[cfg(target_os = "linux")]
    pub fn command(&self, program: &Path) -> io::Result<Command> {
        use std::os::fd::AsRawFd;

        let mut command = Command::new(program);
        self.guard_environment(&mut command);
        // The variables that were handed on count only in the box, not for bubblewrap itself. As
        // plain arguments, everybody on this computer could read their values.
        let mut values = File::from(rustix::fs::memfd_create("nuvo", MemfdFlags::CLOEXEC)?);
        for (name, value) in &self.env {
            write!(values, "--setenv\0{name}\0{value}\0")?;
        }
        values.rewind()?;
        command.arg("--args").arg(values.as_raw_fd().to_string());
        pass(&mut command, values);
        command.args([
            "--unshare-user",
            "--disable-userns",
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--new-session",
            "--die-with-parent",
            "--proc",
            "/proc",
            "--dev",
            "/dev",
            "--tmpfs",
            "/tmp",
        ]);
        if self.home != Path::new("/tmp") {
            command.arg("--tmpfs").arg(&self.home);
        }
        for mount in &self.mounts {
            let held = mount.held.try_clone()?;
            command
                .arg(if mount.writable {
                    "--bind-fd"
                } else {
                    "--ro-bind-fd"
                })
                .arg(held.as_raw_fd().to_string())
                .arg(&mount.at);
            pass(&mut command, held);
        }
        command
            .args(["--remount-ro", "/proc", "--remount-ro", "/", "--chdir"])
            .arg(&self.folder);
        sockets::deny(&mut command)?;
        command.args(["--", "/bin/bash", "--noprofile", "--norc"]);
        Ok(command)
    }

    #[cfg(not(target_os = "linux"))]
    pub fn command(&self, _program: &Path) -> io::Result<Command> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "bubblewrap requires Linux",
        ))
    }

    fn mount(&self, path: &Path) -> Option<&Mount> {
        self.mounts
            .iter()
            .rev()
            .find(|mount| path.starts_with(&mount.at))
    }

    fn path(&self, path: &Path, write: bool) -> Result<ScopedPath<'_>, ToolError> {
        let original = self.mount(path).ok_or(ToolError::Refused)?;
        if crate::lanes::private_path(path)
            || (write && (!original.writable || git_path(&self.folder, path)))
        {
            return Err(ToolError::Refused);
        }
        let real = if path == original.at {
            original.source.clone()
        } else {
            resolve_target(path)?
        };
        let target = self
            .mount(&real)
            .or_else(|| real.starts_with(&original.source).then_some(original))
            .ok_or(ToolError::Refused)?;
        if crate::lanes::private_path(&real)
            || (write && (!target.writable || git_path(&self.folder, &real)))
        {
            return Err(ToolError::Refused);
        }
        let relative = real
            .strip_prefix(&target.source)
            .map_err(|_| ToolError::Refused)?
            .to_owned();
        Ok(ScopedPath {
            root: &target.source,
            relative,
            write,
        })
    }

    pub fn read(&self, path: &Path) -> Result<File, ToolError> {
        self.path(path, false)?
            .open(OFlags::RDONLY)
            .map_err(|err| err.to_string().into())
    }

    pub fn change(
        &self,
        path: &Path,
        make: impl FnOnce(Option<&str>) -> Result<String, String>,
        begin: impl FnOnce(),
    ) -> Result<(Option<String>, String), ToolError> {
        let target = self.path(path, true)?;
        let mut file = match target.open(OFlags::RDWR) {
            Ok(file) => Some(file),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.to_string().into()),
        };
        let mut old = None;
        if let Some(file) = &mut file {
            let mut text = String::new();
            file.read_to_string(&mut text)
                .map_err(|err| err.to_string())?;
            old = Some(text);
        }
        let new = make(old.as_deref())?;
        begin();
        file.map_or_else(|| target.create(), Ok)
            .and_then(|file| crate::files::replace(file, &new))
            .map_err(|err| err.to_string())?;
        Ok((old, new))
    }
}

/// Leave a file open for bubblewrap, and for no other program NUVO starts.
#[cfg(target_os = "linux")]
fn pass(command: &mut Command, file: File) {
    use rustix::io::{FdFlags, fcntl_setfd};
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(move || Ok(fcntl_setfd(&file, FdFlags::empty())?));
    }
}

/// What a command must not change in the working copy: the git data of projects inside it, such as
/// submodules, whose settings and hooks start programs later, outside the box, just as those of
/// the working copy itself; and folders nobody can look into, as such data may lie there.
fn projects_inside(
    folder: &Path,
    stop: &dyn Fn() -> bool,
    fixed: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let mut open = vec![folder.to_owned()];
    let too_long = || "The working copy could not be looked through in time.".to_owned();
    while let Some(place) = open.pop() {
        if stop() {
            return Err(too_long());
        }
        few(fixed)?;
        let mut inside = Vec::new();
        let mut parts = 0;
        let entries = match fs::read_dir(&place) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied && place != folder => {
                fixed.insert(place);
                continue;
            }
            Err(error) if gone(&error) => continue,
            Err(error) => return Err(unseen(&place, &error)),
        };
        for entry in entries {
            if stop() {
                return Err(too_long());
            }
            let entry = entry.map_err(|error| unseen(&place, &error))?;
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(unseen(&entry.path(), &error)),
            };
            let name = entry.file_name();
            parts += usize::from(["HEAD", "objects", "refs"].iter().any(|part| name == *part));
            if name.eq_ignore_ascii_case(".git") {
                if place != folder {
                    protect(&entry.path(), folder, fixed)?;
                }
            } else if kind.is_dir() {
                inside.push(entry.path());
            }
        }
        // Git data without a working copy of its own, such as a mirror.
        if parts < 3 || !git_data(&place) {
            open.extend(inside);
        } else if place == folder {
            return Err("This folder is git data itself. Start the order in a working copy of it.".into());
        } else {
            keep(&place, folder, &place, fixed)?;
        }
    }
    few(fixed)
}

fn few(fixed: &BTreeSet<PathBuf>) -> Result<(), String> {
    if fixed.len() > MAX_PROJECTS {
        return Err(format!(
            "The working copy holds more than {MAX_PROJECTS} other projects. Choose a smaller folder."
        ));
    }
    Ok(())
}

/// Whether git takes this folder for its data. One that cannot be looked into counts as such.
fn git_data(place: &Path) -> bool {
    let folder = |name| match fs::metadata(place.join(name)) {
        Ok(info) => info.is_dir(),
        Err(error) => !gone(&error),
    };
    let head = place.join("HEAD");
    let mut start = Vec::new();
    let read = files::open_agreed(&head, OFlags::RDONLY, Mode::empty())
        .and_then(|head| head.take(40).read_to_end(&mut start));
    let names = match read {
        Ok(_) => start.starts_with(b"ref:") || start.len() == 40 && start.iter().all(u8::is_ascii_hexdigit),
        Err(error) => head.is_symlink() || error.kind() == io::ErrorKind::PermissionDenied,
    };
    names && folder("objects") && folder("refs")
}

fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

fn unseen(path: &Path, error: &io::Error) -> String {
    format!("Cannot look through {}: {error}", path.display())
}

/// Keep a `.git` as it is, and what it leads to as far as that lies in the working copy: as a
/// file it names the folder with the data, which may share those of another.
fn protect(git: &Path, folder: &Path, fixed: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let info = git.symlink_metadata().map_err(|error| unseen(git, &error))?;
    if !info.is_file() && !info.is_dir() {
        return Err(format!(
            "{} is no file or folder of its own, so it cannot be protected. Choose a smaller folder.",
            git.display()
        ));
    }
    let data = if info.is_file() { named(git, b"gitdir: ")? } else { Some(git.to_owned()) };
    let shared = match &data {
        Some(data) if access(data, Access::EXEC_OK).is_ok() => named(&data.join("commondir"), b"")?,
        _ => None,
    };
    for place in [Some(git.to_owned()), shared, data].into_iter().flatten() {
        keep(&place, folder, git.parent().unwrap_or(git), fixed)?;
    }
    Ok(())
}

/// Keep git data as it is, with what the links in it lead to, as far as that lies in the working
/// copy.
fn keep(place: &Path, folder: &Path, owner: &Path, fixed: &mut BTreeSet<PathBuf>) -> Result<(), String> {
    let links = fs::read_dir(place).into_iter().flatten().flatten().map(|entry| entry.path());
    let targets = links.filter(|path| path.is_symlink()).filter_map(|path| path.canonicalize().ok());
    for place in [place.to_owned()].into_iter().chain(targets) {
        if folder.starts_with(&place) {
            return Err(format!(
                "This folder holds the git data of {}. Start the order there.",
                owner.display()
            ));
        }
        if place.starts_with(folder) && !fixed.iter().any(|known| place.starts_with(known)) {
            fixed.insert(place);
        }
    }
    Ok(())
}

/// The folder that a small file of git names behind `start`, seen from where that file is.
fn named(file: &Path, start: &[u8]) -> Result<Option<PathBuf>, String> {
    let mut text = Vec::new();
    match files::open_agreed(file, OFlags::RDONLY, Mode::empty())
        .and_then(|file| file.take(16 * 1024).read_to_end(&mut text))
    {
        Ok(_) => {}
        Err(error) if gone(&error) => return Ok(None),
        Err(error) => return Err(unseen(file, &error)),
    }
    while text.pop_if(|last| matches!(last, b'\n' | b'\r')).is_some() {}
    let name = text.strip_prefix(start).filter(|name| !name.is_empty());
    let Some((name, parent)) = name.zip(file.parent()) else { return Ok(None) };
    match parent.join(OsStr::from_bytes(name)).canonicalize() {
        Ok(place) => Ok(Some(place)),
        // Nothing is there, or nobody can look: then a folder on the way is kept as it is.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory | io::ErrorKind::PermissionDenied
            ) =>
        {
            Ok(None)
        }
        // A name that git may read in another way.
        Err(error) => Err(unseen(file, &error)),
    }
}

fn reserved(path: &Path) -> bool {
    PRIVATE_MOUNTS.iter().map(Path::new).any(|mount| {
        mount.starts_with(path) || (mount != Path::new("/tmp") && path.starts_with(mount))
    })
}

fn git_path(folder: &Path, path: &Path) -> bool {
    path.strip_prefix(folder).is_ok_and(|relative| {
        relative
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(".git"))
    })
}

// Preserve the suffix for new files. A missing path cannot resolve a parent
// step, and the descriptor-based open below rejects any links in that suffix.
fn resolve_target(path: &Path) -> Result<PathBuf, ToolError> {
    for parent in path.ancestors() {
        match parent.canonicalize() {
            Ok(real) => {
                let rest = path.strip_prefix(parent).map_err(|_| ToolError::Refused)?;
                if rest
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                {
                    return Err(ToolError::Refused);
                }
                return Ok(real.join(rest));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string().into()),
        }
    }
    Err(ToolError::Refused)
}

struct ScopedPath<'a> {
    root: &'a Path,
    relative: PathBuf,
    write: bool,
}

impl ScopedPath<'_> {
    fn open(&self, flags: OFlags) -> io::Result<File> {
        let file = self.open_relative(&self.relative, flags | OFlags::NONBLOCK)?;
        let info = file.metadata()?;
        if !info.is_file() || (self.write && info.nlink() != 1) {
            return Err(io::Error::other(
                "Expected a regular file without other links.",
            ));
        }
        Ok(file)
    }

    #[cfg(target_os = "linux")]
    fn open_relative(&self, path: &Path, flags: OFlags) -> io::Result<File> {
        use rustix::fs::{CWD, Mode, ResolveFlags, openat2};

        // A command can leave background jobs running. Reject symlink
        // substitutions at open time as well as checking the resolved path.
        let flags = flags | OFlags::CLOEXEC;
        let mut resolve = ResolveFlags::NO_SYMLINKS;
        if path.as_os_str().is_empty() {
            return Ok(openat2(CWD, self.root, flags, Mode::empty(), resolve)?.into());
        }
        let root = openat2(
            CWD,
            self.root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            resolve,
        )?;
        resolve |= ResolveFlags::BENEATH;
        if self.write {
            resolve |= ResolveFlags::NO_XDEV;
        }
        let mode = if flags.contains(OFlags::CREATE) {
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
        } else {
            Mode::empty()
        };
        Ok(openat2(root, path, flags, mode, resolve)?.into())
    }

    #[cfg(not(target_os = "linux"))]
    fn open_relative(&self, _path: &Path, _flags: OFlags) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }

    #[cfg(target_os = "linux")]
    fn create(&self) -> io::Result<File> {
        let mut parent = PathBuf::new();
        for name in self.relative.parent().unwrap_or(Path::new("")).components() {
            let directory = self.open_relative(&parent, OFlags::PATH | OFlags::DIRECTORY)?;
            match rustix::fs::mkdirat(
                directory,
                name.as_os_str(),
                rustix::fs::Mode::from_bits_truncate(0o755),
            ) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(err) => return Err(err.into()),
            }
            parent.push(name);
        }
        self.open(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL)
    }

    #[cfg(not(target_os = "linux"))]
    fn create(&self) -> io::Result<File> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "linux")]
mod sockets {
    use std::{
        fs::File,
        io::{self, Seek, Write},
        os::fd::AsRawFd,
        process::Command,
    };

    use rustix::fs::{MemfdFlags, memfd_create};

    // A network namespace alone still permits connecting to pathname Unix
    // sockets on bind mounts. Deny socket creation (socketpair is local) and
    // io_uring, which can otherwise create sockets without a socket syscall.
    pub fn deny(command: &mut Command) -> io::Result<()> {
        let (arch, socket) = match std::env::consts::ARCH {
            "x86_64" => (0xc000_003e, 41),
            "aarch64" => (0xc000_00b7, 198),
            _ => {
                return Err(io::Error::other(
                    "Unsupported architecture for the sandbox socket filter.",
                ));
            }
        };
        const LD_WORD: u16 = 0x20;
        const JEQ: u16 = 0x15;
        const JGE: u16 = 0x35;
        const RET: u16 = 0x06;
        const EPERM: u32 = 0x0005_0001;
        const ALLOW: u32 = 0x7fff_0000;
        let mut file = File::from(memfd_create("nuvo-seccomp", MemfdFlags::CLOEXEC)?);
        for (op, yes, no, value) in [
            (LD_WORD, 0u8, 0u8, 4u32), // seccomp_data.arch
            (JEQ, 1, 0, arch),
            (RET, 0, 0, EPERM),       // Reject alternate syscall ABIs.
            (LD_WORD, 0, 0, 0),       // seccomp_data.nr
            (JGE, 2, 0, 0x4000_0000), // Reject x32 syscalls.
            (JEQ, 1, 0, socket),
            (JEQ, 0, 1, 425), // io_uring_setup
            (RET, 0, 0, EPERM),
            (RET, 0, 0, ALLOW),
        ] {
            file.write_all(&op.to_ne_bytes())?;
            file.write_all(&[yes, no])?;
            file.write_all(&value.to_ne_bytes())?;
        }
        file.rewind()?;
        command.arg("--seccomp").arg(file.as_raw_fd().to_string());
        super::pass(command, file);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn a_value_for_the_box_is_no_argument_and_does_not_reach_bubblewrap() {
        let temp = tempfile::tempdir().unwrap();
        let env = vec![("LOCPATH".to_owned(), "value 7".to_owned())];
        let sandbox = Sandbox::new(temp.path(), &[], env, &|| false).unwrap();
        let mut command = sandbox.command(&sandbox.bwrap().unwrap()).unwrap();
        let has = |text: &std::ffi::OsStr| text.to_string_lossy().contains("value 7");
        assert!(!command.get_args().any(has));
        assert!(!command.get_envs().any(|(_, value)| value.is_some_and(has)));
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(b"echo $LOCPATH; ls /proc/self/fd | wc -l").unwrap();
        let said = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        // Its three streams and the folder `ls` reads: nothing of ours is left open.
        assert_eq!(said, "value 7\n4\n");
    }

    #[test]
    fn what_holds_git_settings_or_cannot_be_looked_into_stays_as_it_is() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        for name in [".git", "a/.git", "b", "store/b ", "dark/x", "d", "e", ".bare/worktrees/e", "f", "m/refs", "m/objects", "m/x/.git"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        fs::write(folder.join("b/.git"), "gitdir: ../store/b \n").unwrap();
        // A file that names the folder with the data, as `git worktree` and submodules make it.
        fs::write(folder.join("d/.git"), format!("gitdir: {}\n", outside.path().display())).unwrap();
        fs::write(folder.join("e/.git"), "gitdir: ../.bare/worktrees/e\n").unwrap();
        fs::write(folder.join(".bare/worktrees/e/commondir"), "../..\n").unwrap();
        fs::write(folder.join("f/.git"), "no file of git").unwrap();
        fs::write(folder.join("m/HEAD"), "ref: refs/heads/main\n").unwrap();
        // Its objects lie beside it. And three names that say nothing yet.
        for name in ["o", "n/HEAD", "n/objects", "n/refs"] {
            fs::create_dir_all(folder.join(name)).unwrap();
        }
        fs::remove_dir(folder.join("m/objects")).unwrap();
        symlink("../o", folder.join("m/objects")).unwrap();
        let look = |folder: &Path, stop: bool| {
            let mut fixed = BTreeSet::new();
            projects_inside(folder, &|| stop, &mut fixed).map(|()| fixed)
        };
        let all = |more: &[&str]| -> BTreeSet<PathBuf> {
            let git = ["a/.git", "b/.git", "store/b ", "d/.git", "e/.git", ".bare", "f/.git", "m", "o"];
            git.iter().chain(more).map(|name| folder.join(name)).collect()
        };
        assert_eq!(look(&folder, false).unwrap(), all(&[]));
        assert!(look(&folder, true).is_err());
        if rustix::process::geteuid().is_root() {
            return; // The first user may look into everything.
        }
        let mode = |mode| fs::set_permissions(folder.join("dark"), fs::Permissions::from_mode(mode)).unwrap();
        for dark in [0o000, 0o100, 0o300] {
            mode(dark);
            assert_eq!(look(&folder, false).unwrap(), all(&["dark"]), "{dark:o}");
        }
        // The owner of a folder can open it for itself, but not in the box.
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        let mut command = sandbox.command(&sandbox.bwrap().unwrap()).unwrap();
        let mut child = command.stdin(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn().unwrap();
        let tries = "chmod 700 dark; echo x > .bare/config; echo x > e/.git; echo x > e/new";
        child.stdin.take().unwrap().write_all(tries.as_bytes()).unwrap();
        child.wait().unwrap();
        assert!(fs::read_dir(folder.join("dark")).is_err());
        mode(0o700);
        assert!(!folder.join(".bare/config").exists() && folder.join("e/new").exists());
        assert!(fs::read_to_string(folder.join("e/.git")).unwrap().starts_with("gitdir"));
        // The data of the working copy itself, beside it.
        fs::remove_dir(folder.join(".git")).unwrap();
        fs::write(folder.join(".git"), "gitdir: ./.bare\n").unwrap();
        fs::remove_file(folder.join("e/.git")).unwrap();
        let sandbox = Sandbox::new(&folder, &[], Vec::new(), &|| false).unwrap();
        assert!(sandbox.change(&folder.join(".bare/config"), |_| Ok("x".into()), || {}).is_err());
        // What cannot be protected: git data around its own working copies, and a link.
        let refused = |folder: &Path| match Sandbox::new(folder, &[], Vec::new(), &|| false) {
            Ok(_) => panic!("started in {}", folder.display()),
            Err(why) => why,
        };
        fs::create_dir(folder.join(".bare/tree")).unwrap();
        fs::write(folder.join(".bare/tree/.git"), "gitdir: ../worktrees/e\n").unwrap();
        assert!(refused(&folder.join(".bare")).contains("holds the git data of"));
        assert!(refused(&folder.join("m")).contains("is git data itself"));
        // Git reads only up to the zero.
        fs::write(folder.join("f/.git"), "gitdir: ../store\0x\n").unwrap();
        assert!(refused(&folder).contains("f/.git"));
        fs::remove_file(folder.join("f/.git")).unwrap();
        symlink("../a/.git", folder.join("f/.git")).unwrap();
        assert!(refused(&folder).contains("f/.git is no file or folder of its own"));
        // Nobody writes into this pipe: it must not hold the start.
        fs::remove_file(folder.join("f/.git")).unwrap();
        let pipe = folder.join("a/.git/commondir");
        assert!(std::process::Command::new("mkfifo").arg(pipe).status().unwrap().success());
        assert!(refused(&folder).contains("commondir"));
    }

    #[test]
    fn file_tools_confine_reads_and_writes_through_links_and_parent_steps() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().canonicalize().unwrap();
        let work = folder.join("work");
        let outside = folder.join("outside");
        let read = folder.join("read");
        for directory in [
            &work,
            &outside,
            &read,
            &work.join(".git"),
            &work.join("sub"),
        ] {
            fs::create_dir(directory).unwrap();
            fs::write(directory.join("file.txt"), "original").unwrap();
        }
        fs::create_dir(work.join("readonly")).unwrap();
        fs::write(work.join("readonly/file.txt"), "original").unwrap();
        symlink(outside.join("file.txt"), work.join("outside.txt")).unwrap();
        symlink(outside.join("missing.txt"), work.join("dangling.txt")).unwrap();
        symlink(".git/file.txt", work.join("git.txt")).unwrap();
        symlink("readonly/file.txt", work.join("readonly.txt")).unwrap();
        symlink("file.txt", work.join("inside.txt")).unwrap();

        let sandbox = Sandbox::new(&work, &[read.clone(), work.join("readonly")], Vec::new(), &|| false).unwrap();
        let edit = |path: &Path| {
            sandbox.change(
                path,
                |old| {
                    assert!(old.is_none_or(|text| text == "original"));
                    Ok("changed".into())
                },
                || {},
            )
        };

        for name in [
            "../outside/file.txt",
            "../outside/new.txt",
            "outside.txt",
            "dangling.txt",
            ".git/file.txt",
            ".git/new.txt",
            "sub/../.git/file.txt",
            "git.txt",
            "../read/file.txt",
            "readonly/file.txt",
            "readonly.txt",
        ] {
            assert!(edit(&work.join(name)).is_err(), "wrote {name}");
        }
        for name in [
            "outside.txt",
            "../outside/file.txt",
            "../outside",
            "dangling.txt",
        ] {
            assert!(sandbox.read(&work.join(name)).is_err(), "read {name}");
        }
        assert!(sandbox.read(&outside.join("file.txt")).is_err());
        for path in [
            read.join("file.txt"),
            work.join(".git/file.txt"),
            "/etc/passwd".into(),
        ] {
            assert!(
                sandbox.read(&path).is_ok(),
                "could not read {}",
                path.display()
            );
        }
        assert_eq!(
            edit(&work.join("sub/../inside.txt")).unwrap().0.as_deref(),
            Some("original")
        );
        assert_eq!(edit(&work.join("new/nested/file.txt")).unwrap().0, None);
        assert_eq!(
            fs::read_to_string(work.join("file.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(work.join("new/nested/file.txt")).unwrap(),
            "changed"
        );
        assert_eq!(
            fs::read_to_string(outside.join("file.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(work.join(".git/file.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(read.join("file.txt")).unwrap(),
            "original"
        );
        assert!(!outside.join("new.txt").exists());
        assert!(!outside.join("missing.txt").exists());
        assert!(!work.join(".git/new.txt").exists());
    }
}
