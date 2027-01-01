// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashSet,
    ffi::{c_int, c_void},
    os::unix::process::CommandExt,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use rustix::process::{Pid, Signal, kill_process};

use super::super::git_output;
pub(super) use super::ps::started;
use super::{Origin, Process, Table};
#[cfg(test)]
use super::{PS_CALLS, PS_FAIL};

const PS: &str = "/bin/ps";

unsafe extern "C" {
    fn proc_listchildpids(parent: c_int, buffer: *mut c_void, size: c_int) -> c_int;
    fn proc_pidinfo(id: c_int, flavor: c_int, arg: u64, buffer: *mut c_void, size: c_int) -> c_int;
    fn __error() -> *mut c_int;
}

const PROC_PIDUNIQIDENTIFIERINFO: c_int = 17;

/// `struct proc_uniqidentifierinfo` of the system.
#[repr(C)]
#[derive(Default)]
struct UniqueInfo {
    program: [u8; 16],
    own: u64,
    parent: u64,
    version: i32,
    parent_version: i32,
    reserved: [u64; 2],
}

/// Nothing for a process that has ended.
pub(super) fn origin(id: Pid) -> Option<Origin> {
    let mut info = UniqueInfo::default();
    let size = c_int::try_from(std::mem::size_of_val(&info)).ok()?;
    // SAFETY: the buffer has `size` writable bytes, and every value of them is valid.
    let written = unsafe {
        proc_pidinfo(
            id.as_raw_nonzero().get(),
            PROC_PIDUNIQIDENTIFIERINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    (written == size).then_some(Origin {
        own: info.own,
        parent: info.parent,
        version: info.version,
        parent_version: info.parent_version,
    })
}

/// The caller also checks each ancestor, so only Bash's direct children are needed here.
pub(super) fn children(root: Pid, end: Instant, cancel: &AtomicBool) -> Option<HashSet<Pid>> {
    let mut ids = vec![0; 32];
    while Instant::now() < end && !cancel.load(Ordering::Relaxed) {
        let size = c_int::try_from(std::mem::size_of_val(ids.as_slice())).ok()?;
        // SAFETY: errno belongs to this thread and the buffer has `size` writable bytes.
        let count = unsafe {
            let errno = __error();
            *errno = 0;
            let count =
                proc_listchildpids(root.as_raw_nonzero().get(), ids.as_mut_ptr().cast(), size);
            if count == 0 && *errno != 0 {
                return None;
            }
            usize::try_from(count).ok()?
        };
        if count < ids.len() {
            return Some(
                ids[..count]
                    .iter()
                    .copied()
                    .filter_map(Pid::from_raw)
                    .collect(),
            );
        }
        ids.resize(ids.len().checked_mul(2)?, 0);
    }
    None
}

pub(super) type Stamp = String;

pub(super) fn now() -> Option<Stamp> {
    Some(crate::client::utc(
        SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs(),
    ))
}

pub(super) fn ps(known: Option<&Table>, end: Instant, cancel: &AtomicBool) -> Option<Table> {
    #[cfg(test)]
    if PS_FAIL.get() {
        return None;
    }
    let mut command = crate::command(PS);
    if let Some(known) = known {
        let ids = known
            .keys()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        command.args(["-o", "pid=,state=,lstart=", "-p", &ids]);
    } else {
        command.args([
            "-A", "-o", "pid=", "-o", "ppid=", "-o", "pgid=", "-o", "state=", "-o", "lstart=",
            "-o", "ucomm=",
        ]);
    }
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("TZ", "UTC0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    #[cfg(test)]
    PS_CALLS.with(|calls| calls.set(calls.get() + 1));
    let (ok, bytes) = git_output(command, end, cancel)?;
    if !ok {
        return None;
    }
    super::ps::parse(&String::from_utf8_lossy(&bytes), known)
}

pub(super) fn full(end: Instant, cancel: &AtomicBool) -> Option<Table> {
    ps(None, end, cancel).filter(|table| table.contains_key(&rustix::process::getpid()))
}

pub(super) fn aim(
    id: Pid,
    _started: &str,
) -> Option<impl Fn(Signal) -> rustix::io::Result<()> + use<>> {
    // The caller just checked the process numbers and start times together with ps.
    Some(move |signal| kill_process(id, signal))
}

/// These processes as they are now.
pub(super) fn these(ids: impl Iterator<Item = Pid>) -> Option<Table> {
    // `ps` fails when it finds none of them. It always finds NUVO.
    let known = ids
        .chain([rustix::process::getpid()])
        .map(|id| (id, Process::default()))
        .collect();
    ps(
        Some(&known),
        Instant::now() + super::super::GIT_LIMIT,
        &AtomicBool::new(false),
    )
}

/// The command of a process, for one that Bash no longer names.
pub(super) fn called(id: Pid) -> String {
    let mut command = crate::command(PS);
    command
        .args(["-ww", "-o", "command=", "-p", &id.to_string()])
        .env_clear()
        .env("LC_ALL", "C")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let end = Instant::now() + super::super::GIT_LIMIT;
    git_output(command, end, &AtomicBool::new(false))
        .filter(|(ok, _)| *ok)
        .map_or_else(String::new, |(_, said)| {
            String::from_utf8_lossy(&said).trim().to_owned()
        })
}
