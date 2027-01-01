// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{ffi::OsStr, io, os::unix::process::CommandExt, process::Command};

use rustix::io::Errno;

const FIRST_PRIVATE: i32 = 3;
const F_SETFD: i32 = 2;
const FD_CLOEXEC: i32 = 1;

unsafe extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
}

/// Set up a command without changing its environment. Add any files it needs after this.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    let mut files = system::Files::prepare();
    // The child only uses system calls and memory already reserved by the parent.
    unsafe { command.pre_exec(move || files.mark()) };
    command
}

fn mark(fd: i32) -> io::Result<()> {
    // F_SETFD takes an integer flag and reports EBADF for a closed number.
    if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } == -1 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(Errno::BADF.raw_os_error()) {
            return Err(error);
        }
    }
    Ok(())
}

/// Mark the files of this process the way a child does it on a system without `close_range`.
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn mark_listed() -> io::Result<()> {
    system::mark_listed()
}

#[cfg(target_os = "linux")]
mod system {
    use std::{ffi::c_long, io, mem::MaybeUninit};

    use rustix::fs::{Mode, OFlags, RawDir, open};

    use super::{FIRST_PRIVATE, mark};

    const SYS_CLOSE_RANGE: c_long = 436;
    const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;

    unsafe extern "C" {
        fn syscall(number: c_long, ...) -> c_long;
    }

    pub(super) struct Files;

    impl Files {
        pub(super) fn prepare() -> Self {
            Self
        }

        pub(super) fn mark(&mut self) -> io::Result<()> {
            // Both Rocky architectures use this number and the arguments are unsigned ints.
            let first = FIRST_PRIVATE as u32;
            if unsafe { syscall(SYS_CLOSE_RANGE, first, u32::MAX, CLOSE_RANGE_CLOEXEC) } == 0 {
                return Ok(());
            }
            mark_listed()
        }
    }

    /// An older kernel or a box around NUVO refuses `close_range`. This reads the list of the open
    /// files with system calls only and asks for no memory.
    pub(super) fn mark_listed() -> io::Result<()> {
        let list = open(
            c"/proc/self/fd",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut space = [MaybeUninit::uninit(); 4096];
        let mut entries = RawDir::new(&list, &mut space);
        while let Some(entry) = entries.next() {
            let number = entry?
                .file_name()
                .to_str()
                .ok()
                .and_then(|name| name.parse().ok());
            if let Some(number) = number.filter(|&number| number >= FIRST_PRIVATE) {
                mark(number)?;
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod system {
    use std::{
        ffi::{c_char, c_int, c_void},
        io, ptr, slice,
    };

    use rustix::{io::Errno, process::getpid};

    use super::{FIRST_PRIVATE, mark};

    const PROC_PIDLISTFDS: c_int = 1;

    #[repr(C)]
    struct FdInfo {
        number: c_int,
        kind: u32,
    }

    unsafe extern "C" {
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            size: c_int,
        ) -> c_int;
        fn sysctlbyname(
            name: *const c_char,
            value: *mut c_void,
            len: *mut usize,
            new_value: *mut c_void,
            new_len: usize,
        ) -> c_int;
    }

    pub(super) struct Files(Result<Vec<FdInfo>, Errno>);

    impl Files {
        pub(super) fn prepare() -> Self {
            Self(prepare_buffer())
        }

        pub(super) fn mark(&mut self) -> io::Result<()> {
            let buffer = self.0.as_mut().map_err(|error| *error)?;
            let spare = buffer.spare_capacity_mut();
            let size =
                c_int::try_from(std::mem::size_of_val(spare)).map_err(|_| Errno::OVERFLOW)?;
            let pid = getpid().as_raw_nonzero().get();
            // This syscall writes at most size bytes into the parent's reserved buffer.
            let used =
                unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, spare.as_mut_ptr().cast(), size) };
            // Without the list nobody knows what is open. Then the program does not start.
            if used <= 0 {
                return Err(last_error().into());
            }
            if used >= size {
                return Err(Errno::MFILE.into());
            }
            // The syscall initialized this many complete FdInfo entries.
            let files = unsafe {
                slice::from_raw_parts(
                    spare.as_ptr().cast::<FdInfo>(),
                    used as usize / size_of::<FdInfo>(),
                )
            };
            for file in files {
                if file.number >= FIRST_PRIVATE {
                    mark(file.number)?;
                }
            }
            Ok(())
        }
    }

    fn prepare_buffer() -> Result<Vec<FdInfo>, Errno> {
        let mut limit = 0i32;
        let mut len = size_of::<c_int>();
        // The setting is a C int and len gives the writable size of limit.
        if unsafe {
            sysctlbyname(
                c"kern.maxfilesperproc".as_ptr(),
                (&mut limit as *mut c_int).cast(),
                &mut len,
                ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(last_error());
        }
        let limit = usize::try_from(limit).map_err(|_| Errno::IO)?;
        let pid = getpid().as_raw_nonzero().get();
        // A null buffer asks the kernel how much space the existing table needs.
        let estimate = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
        if estimate <= 0 {
            return Err(last_error());
        }
        // The table may already be larger than a limit that was lowered.
        let count = (estimate as usize / size_of::<FdInfo>()).max(limit);
        let mut buffer = Vec::new();
        buffer
            .try_reserve_exact(count + 1)
            .map_err(|_| Errno::NOMEM)?;
        Ok(buffer)
    }

    fn last_error() -> Errno {
        io::Error::last_os_error()
            .raw_os_error()
            .filter(|&code| code != 0)
            .map_or(Errno::IO, Errno::from_raw_os_error)
    }
}
