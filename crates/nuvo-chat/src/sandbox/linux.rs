// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The closed box on Linux: bubblewrap, with a view of the files of its own.

use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::{self, Seek, Write},
    os::fd::AsRawFd,
    os::unix::{ffi::OsStrExt, fs::FileExt},
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

use rustix::fs::{CWD, MemfdFlags, Mode, OFlags, ResolveFlags, openat2};

use super::{Mount, ReviewMask, Sandbox, SecretPaths};

/// Everything that builds here lies in the folders of `SYSTEM`.
pub(super) fn tools() -> Option<PathBuf> {
    None
}

pub(super) const SYSTEM: &[&str] = &[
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
/// Whatever lies in these folders can be seen in the box too.
pub(super) const HIDDEN: &[&str] = &[];
const TMP: &str = "/tmp";
const PRIVATE_MOUNTS: &[&str] = &[TMP, "/proc", "/dev", "/sys"];
const FRAME_PATH: &str = "/dev/nuvo-frame";
const SHARED: &str = "/dev/shm";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MIN_TMPFS_SIZE: u64 = 256 << 20;
const MAX_TMPFS_SIZE: u64 = 8 << 30;
const DEFAULT_TMPFS_SIZE: u64 = 1 << 30;

#[cfg(test)]
thread_local! {
    pub(super) static TEST_TMPFS_SIZE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn tmpfs_size(meminfo: &str, cgroup: Option<(&str, &str)>) -> u64 {
    let available = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|value| value.trim().strip_suffix(" kB"))
        .and_then(|value| value.trim_end().parse::<u64>().ok())
        .map_or(DEFAULT_TMPFS_SIZE, |kb| kb.saturating_mul(1024) / 4);
    let group = match cgroup {
        None => u64::MAX,
        Some((limit, _)) if limit.trim() == "max" => u64::MAX,
        Some((limit, current)) => {
            match (limit.trim().parse::<u64>(), current.trim().parse::<u64>()) {
                (Ok(limit), Ok(current)) => limit.saturating_sub(current) / 4,
                _ => DEFAULT_TMPFS_SIZE,
            }
        }
    };
    available.min(group).clamp(MIN_TMPFS_SIZE, MAX_TMPFS_SIZE)
}

fn cgroup_memory() -> io::Result<Option<(String, String)>> {
    let groups = fs::read_to_string("/proc/self/cgroup")?;
    let Some(group) = groups.lines().find_map(|line| line.strip_prefix("0::/")) else {
        return Ok(None);
    };
    let group = Path::new(CGROUP_ROOT).join(group);
    let limit = match fs::read_to_string(group.join("memory.max")) {
        Ok(limit) => limit,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && group.join("cgroup.controllers").is_file() =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let current = fs::read_to_string(group.join("memory.current")).unwrap_or_default();
    Ok(Some((limit, current)))
}

fn private_size() -> u64 {
    #[cfg(test)]
    if let Some(size) = TEST_TMPFS_SIZE.get() {
        return size;
    }
    let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let cgroup = cgroup_memory();
    let cgroup = match &cgroup {
        Ok(Some((limit, current))) => Some((limit.as_str(), current.as_str())),
        Ok(None) => None,
        Err(_) => Some(("", "")),
    };
    tmpfs_size(&meminfo, cgroup)
}

#[cfg(test)]
#[test]
fn tmpfs_size_uses_available_memory_with_limits() {
    const MIB: u64 = 1 << 20;
    let meminfo = "MemTotal: 16777216 kB\nMemAvailable: 8388608 kB\n";
    for (meminfo, cgroup, expected_mib) in [
        (meminfo, None, 2048),
        (meminfo, Some(("max\n", "nonsense")), 2048),
        (meminfo, Some(("6442450944\n", "2147483648\n")), 1024),
        (meminfo, Some(("17179869184", "0")), 2048),
        (meminfo, Some(("234881024", "16777216")), 256),
        (meminfo, Some(("16777216", "234881024")), 256),
        (meminfo, Some(("6442450944", "nonsense")), 1024),
        (meminfo, Some(("nonsense", "0")), 1024),
        ("MemAvailable: 131072 kB\n", None, 256),
        ("MemAvailable: 67108864 kB\n", None, 8192),
        ("MemAvailable: nonsense kB\n", None, 1024),
        ("MemTotal: 16777216 kB\n", None, 1024),
    ] {
        assert_eq!(
            tmpfs_size(meminfo, cgroup),
            expected_mib * MIB,
            "{meminfo:?} {cgroup:?}"
        );
    }
}

/// Held open from the start: a command cannot put another folder in its place.
pub(super) type Held = File;

pub(super) fn hold(path: &Path) -> io::Result<Held> {
    let flags = OFlags::PATH | OFlags::CLOEXEC;
    Ok(openat2(CWD, path, flags, Mode::empty(), ResolveFlags::NO_SYMLINKS)?.into())
}

/// The one path of a file, without links.
pub(super) fn real(path: &Path) -> io::Result<PathBuf> {
    path.canonicalize()
}

/// The path as the box knows it.
pub(super) fn known(path: &Path) -> PathBuf {
    path.to_owned()
}

/// Whether this place cannot be shown, as the box has one of its own there.
pub(super) fn reserved(path: &Path) -> bool {
    PRIVATE_MOUNTS.iter().map(Path::new).any(|mount| {
        mount.starts_with(path) || (mount != Path::new(TMP) && path.starts_with(mount))
    })
}

/// What belongs to one box alone: an empty home folder and an empty /tmp, only in memory.
pub(super) struct Private {
    home: PathBuf,
}

impl Private {
    pub(super) fn new(
        _folder: &Path,
        _mounts: &[Mount],
        copied: bool,
        home: Option<&Path>,
        _review_masks: Option<&[ReviewMask]>,
    ) -> Result<Self, String> {
        if copied {
            return Ok(Self {
                home: home.unwrap_or_else(|| Path::new(TMP)).into(),
            });
        }
        let home = env::var_os("HOME")
            .and_then(|home| Path::new(&home).canonicalize().ok())
            .filter(|home| home.parent().is_some() && !reserved(home))
            .unwrap_or_else(|| TMP.into());
        Ok(Self { home })
    }

    pub(super) fn home(&self) -> &Path {
        &self.home
    }

    pub(super) fn tmp(&self) -> &Path {
        Path::new(TMP)
    }
}

impl Sandbox {
    /// Bash can read its command frame even when /tmp is full.
    pub(crate) fn frame(&self) -> Option<PathBuf> {
        Some(FRAME_PATH.into())
    }

    pub fn launcher(&self) -> Result<PathBuf, String> {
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

    pub fn command(&self, program: &Path) -> io::Result<Command> {
        self.command_with_secrets(program)
            .map(|(command, _)| command)
    }

    pub(crate) fn command_with_secrets(
        &self,
        program: &Path,
    ) -> io::Result<(Command, SecretPaths)> {
        self.command_that_notes_its_end(program, None)
    }

    /// A box for one command, and the note of its end.
    pub(crate) fn command_with_end(
        &self,
        program: &Path,
    ) -> io::Result<(Command, SecretPaths, Option<EndNote>)> {
        let note = File::from(rustix::fs::memfd_create("nuvo-end", MemfdFlags::CLOEXEC)?);
        let (command, private_files) =
            self.command_that_notes_its_end(program, Some(note.try_clone()?))?;
        Ok((command, private_files, Some(EndNote(note))))
    }

    fn command_that_notes_its_end(
        &self,
        program: &Path,
        note: Option<File>,
    ) -> io::Result<(Command, SecretPaths)> {
        let masks = self.bash_masks()?;
        let (private_files, order_masks, allowed) = self.order_masks()?;
        let mut command = crate::command(program);
        self.environment(&mut command);
        // The variables that were handed on count only in the box, not for bubblewrap itself. As
        // plain arguments, everybody on this computer could read their values.
        let mut values = File::from(rustix::fs::memfd_create("nuvo", MemfdFlags::CLOEXEC)?);
        for (name, value) in &self.env {
            write!(values, "--setenv\0{name}\0{value}\0")?;
        }
        values.rewind()?;
        command.arg("--args").arg(values.as_raw_fd().to_string());
        pass(&mut command, values);
        let size = private_size().to_string();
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
            // Programs share memory here, so it stays open when /dev is closed below.
            "--size",
            &size,
            "--tmpfs",
            SHARED,
            "--size",
            &size,
            "--tmpfs",
            TMP,
        ]);
        if self.private.home != Path::new(TMP) {
            command
                .args(["--size", &size, "--tmpfs"])
                .arg(&self.private.home);
        }
        let mut above = BTreeSet::new();
        for mount in self.mounts.iter() {
            if mount.installed && mount.at != mount.source {
                command.arg("--symlink").args([&mount.source, &mount.at]);
                continue;
            }
            // A folder that is a mount cannot get another name. So what may only be read stays where
            // it is, for the file tools and for the next box too.
            let ways: Vec<_> = mount.at.ancestors().skip(1).collect();
            for way in ways.into_iter().rev() {
                let writable = self.mount(way).is_some_and(|mount| mount.writable);
                if writable && way != self.folder && above.insert(way) {
                    command.arg("--bind").args([way, way]);
                }
            }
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
        if !masks.is_empty() || !order_masks.is_empty() {
            let mut args = File::from(rustix::fs::memfd_create("nuvo", MemfdFlags::CLOEXEC)?);
            for mask in masks.iter().chain(&order_masks) {
                let path = mask.path.as_os_str().as_bytes();
                if mask.directory {
                    args.write_all(b"--tmpfs\0")?;
                    args.write_all(path)?;
                    args.write_all(b"\0")?;
                    if allowed
                        .iter()
                        .any(|allowed| allowed.starts_with(&mask.path))
                    {
                        continue;
                    }
                    args.write_all(b"--remount-ro\0")?;
                } else {
                    args.write_all(b"--ro-bind\0/dev/null\0")?;
                }
                args.write_all(path)?;
                args.write_all(b"\0")?;
            }
            args.rewind()?;
            command.arg("--args").arg(args.as_raw_fd().to_string());
            pass(&mut command, args);
        }
        for path in &allowed {
            let held = hold(path)?;
            command
                .arg("--ro-bind-fd")
                .arg(held.as_raw_fd().to_string())
                .arg(path);
            pass(&mut command, held);
        }
        // Close masks that had to stay open while their readable files were mounted.
        for mask in masks.iter().chain(&order_masks) {
            if mask.directory && allowed.iter().any(|path| path.starts_with(&mask.path)) {
                command.arg("--remount-ro").arg(&mask.path);
            }
        }
        let mut frame = File::from(rustix::fs::memfd_create("nuvo-frame", MemfdFlags::CLOEXEC)?);
        frame.write_all(crate::shell::FRAME.as_bytes())?;
        frame.rewind()?;
        command
            .args(["--perms", "0444", "--file"])
            .arg(frame.as_raw_fd().to_string())
            .arg(FRAME_PATH);
        pass(&mut command, frame);
        command
            .args([
                "--remount-ro",
                "/dev",
                "--remount-ro",
                "/proc",
                "--remount-ro",
                "/",
                "--chdir",
            ])
            .arg(&self.folder);
        calls::deny(&mut command)?;
        if let Some(note) = note {
            command
                .arg("--json-status-fd")
                .arg(note.as_raw_fd().to_string());
            pass(&mut command, note);
        }
        command.args(["--", "/bin/bash", "--noprofile", "--norc"]);
        Ok((command, private_files))
    }

    /// The box ends with its first process, and nothing can leave it.
    pub fn end(&self) {}
}

/// What bubblewrap writes when the first program of a box has ended. Its process outside the box
/// writes it, and closes it for the box, so nothing in there can write it or say another time.
pub(crate) struct EndNote(File);

impl EndNote {
    /// The time that the system put on it, if the end stands there.
    pub(crate) fn time(&self) -> Option<SystemTime> {
        let mut said = [0; 1024];
        let size = self.0.read_at(&mut said, 0).ok()?;
        let said = std::str::from_utf8(&said[..size]).ok()?;
        said.contains("\"exit-code\"")
            .then(|| self.0.metadata().and_then(|info| info.modified()).ok())?
    }
}

/// Leave a file open for bubblewrap, and for no other program NUVO starts.
pub(super) fn pass(command: &mut Command, file: File) {
    use rustix::io::{FdFlags, fcntl_setfd};
    use std::os::unix::process::CommandExt;
    // After the sweep, fcntl clears the flag on the file held by this hook.
    unsafe {
        command.pre_exec(move || Ok(fcntl_setfd(&file, FdFlags::empty())?));
    }
}

mod calls {
    use std::{
        fs::File,
        io::{self, Seek, Write},
        os::fd::AsRawFd,
        process::Command,
    };

    use rustix::fs::{MemfdFlags, memfd_create};

    const LD_WORD: u16 = 0x20;
    const AND: u16 = 0x54;
    const JEQ: u16 = 0x15;
    const JGE: u16 = 0x35;
    const RET: u16 = 0x06;
    const EPERM: u32 = 0x0005_0001;
    const ALLOW: u32 = 0x7fff_0000;

    /// What the walls alone let through. A network namespace still permits connecting to pathname
    /// Unix sockets on bind mounts, so no such socket is made, neither by a syscall nor by io_uring.
    /// Plain TCP and UDP are allowed: the box has a loopback of its own and no other way, so a test
    /// can start its server, and nobody outside hears of it. A pair of Unix sockets is local, but
    /// one for datagrams can still send to any socket file. The key service of the kernel starts a
    /// program outside the box, which asks for names on the network, and holds the keys of the
    /// person's session. And who may write into the first process of the box, or take over its
    /// open files, can keep the box alive after its end or say for a check how it ended.
    pub fn deny(command: &mut Command) -> io::Result<()> {
        // io_uring_setup, add_key, request_key, keyctl, ptrace, process_vm_writev, pidfd_getfd.
        let (arch, denied, socket, socketpair) = match std::env::consts::ARCH {
            "x86_64" => (0xc000_003e, [425, 248, 249, 250, 101, 311, 438], 41, 53),
            "aarch64" => (0xc000_00b7, [425, 217, 218, 219, 117, 271, 438], 198, 199),
            _ => {
                return Err(io::Error::other(
                    "Unsupported architecture for the sandbox socket filter.",
                ));
            }
        };
        let mut filter = vec![
            (LD_WORD, 0u8, 0u8, 4u32), // seccomp_data.arch
            (JEQ, 1, 0, arch),
            (RET, 0, 0, EPERM),       // Reject alternate syscall ABIs.
            (LD_WORD, 0, 0, 0),       // seccomp_data.nr
            (JGE, 0, 1, 0x4000_0000), // Reject x32 syscalls.
            (RET, 0, 0, EPERM),
        ];
        for call in denied {
            filter.extend([(JEQ, 0, 1, call), (RET, 0, 0, EPERM)]);
        }
        filter.extend([
            (JEQ, 0, 13, socket),
            (LD_WORD, 0, 0, 16), // Its first argument, the family.
            (JEQ, 1, 0, 2),      // AF_INET
            (JEQ, 0, 8, 10),     // AF_INET6
            (LD_WORD, 0, 0, 24), // The kind,
            (AND, 0, 0, 0xf),    // without its flags.
            (JEQ, 1, 0, 1),      // SOCK_STREAM
            (JEQ, 0, 4, 2),      // SOCK_DGRAM
            (LD_WORD, 0, 0, 32), // The protocol.
            (JEQ, 3, 0, 0),      // The usual one of its kind,
            (JEQ, 2, 0, 6),      // TCP
            (JEQ, 1, 0, 17),     // or UDP.
            (RET, 0, 0, EPERM),
            (RET, 0, 0, ALLOW),
            (JEQ, 0, 5, socketpair),
            (LD_WORD, 0, 0, 24), // Its second argument, the kind of socket.
            (AND, 0, 0, 0xf),    // Without its flags.
            (JEQ, 2, 0, 1),      // SOCK_STREAM
            (JEQ, 1, 0, 5),      // SOCK_SEQPACKET
            (RET, 0, 0, EPERM),
            (RET, 0, 0, ALLOW),
        ]);
        let mut file = File::from(memfd_create("nuvo-seccomp", MemfdFlags::CLOEXEC)?);
        for (op, yes, no, value) in filter {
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
