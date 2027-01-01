// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Read, Seek},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

use rustix::{
    io::Errno,
    process::{
        Pid, PidfdFlags, Signal, getpid, kill_process, pidfd_open, pidfd_send_signal,
        test_kill_process,
    },
};

use super::{Process, Table};

pub(super) type Stamp = u64;

pub(super) fn boot_id() -> Option<String> {
    const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
    let id = fs::read_to_string(BOOT_ID).ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_owned())
}

pub(super) fn now() -> Option<Stamp> {
    let clock = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    let ticks = rustix::param::clock_ticks_per_second();
    let seconds = u64::try_from(clock.tv_sec).ok()?;
    let nanos = u64::try_from(clock.tv_nsec).ok()?;
    Some(seconds * ticks + nanos * ticks / 1_000_000_000)
}

pub(super) fn started(stat: &str) -> Option<Stamp> {
    stat.parse().ok()
}

#[cfg(test)]
thread_local! {
    pub(super) static OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static DIR_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static NO_CHILDREN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn read(path: impl AsRef<Path>) -> io::Result<String> {
    #[cfg(test)]
    OPENS.set(OPENS.get() + 1);
    fs::read_to_string(path)
}

fn entries(path: impl AsRef<Path>) -> io::Result<fs::ReadDir> {
    #[cfg(test)]
    {
        OPENS.set(OPENS.get() + 1);
        DIR_OPENS.set(DIR_OPENS.get() + 1);
    }
    fs::read_dir(path)
}

fn stat(id: Pid) -> Option<Process> {
    read_stat(format!("/proc/{id}/stat")).ok()
}

fn read_stat(path: impl AsRef<Path>) -> io::Result<Process> {
    #[cfg(test)]
    OPENS.set(OPENS.get() + 1);
    let data = fs::read(path)?;
    parse_stat(&String::from_utf8_lossy(&data)).ok_or(io::ErrorKind::InvalidData.into())
}

pub(super) fn parse_stat(data: &str) -> Option<Process> {
    let (name, fields) = data.rsplit_once(") ")?;
    let name = name.split_once('(')?.1.to_owned();
    let mut fields = fields.split_whitespace();
    let state = fields.next()?;
    let parent = super::number(fields.next()?)?;
    let group = super::number(fields.next()?)?;
    let session = super::number(fields.next()?)?;
    let threads: usize = fields.nth(13)?.parse().ok()?;
    let started = fields.nth(1)?.to_owned();
    Some(Process {
        parent,
        group,
        session,
        multithreaded: threads > 1,
        started,
        zombie: threads <= 1 && matches!(state, "Z" | "X"),
        stopped: matches!(state, "T" | "t"),
        name,
    })
}

pub(super) fn matches(table: &Table, id: Pid) -> bool {
    stat(id).zip(table.get(&id)).is_some_and(|(live, old)| {
        !live.zombie && live.parent == old.parent && live.started == old.started
    })
}

pub(super) fn command(id: Pid) -> Option<Vec<u8>> {
    #[cfg(test)]
    OPENS.set(OPENS.get() + 1);
    let bytes = fs::read(format!("/proc/{id}/cmdline")).ok()?;
    (!bytes.is_empty()).then_some(bytes)
}

fn all(mut table: Table, end: Instant, cancel: &AtomicBool, full: bool) -> Option<Table> {
    for entry in entries("/proc").ok()? {
        if Instant::now() >= end || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) if !full => continue,
            Err(_) => return None,
        };
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
            .and_then(Pid::from_raw)
        else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = table.entry(id)
            && let Some(process) = read_entry(read_stat(format!("/proc/{id}/stat")), full)?
        {
            entry.insert(process);
        }
    }
    Some(table)
}

fn read_entry(result: io::Result<Process>, full: bool) -> Option<Option<Process>> {
    match result {
        Ok(process) => Some(Some(process)),
        Err(error)
            if !full
                || matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                )
                || error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) =>
        {
            Some(None)
        }
        Err(_) => None,
    }
}

fn local_proc(link: io::Result<std::path::PathBuf>, pid: Pid) -> bool {
    link.is_ok_and(|link| link == Path::new(&pid.to_string()))
}

pub(super) fn full(end: Instant, cancel: &AtomicBool) -> Option<Table> {
    #[cfg(test)]
    if super::PS_FAIL.get() {
        return None;
    }
    let pid = getpid();
    if !local_proc(fs::read_link("/proc/self"), pid) {
        return None;
    }
    let mut table = all(Table::new(), end, cancel, true)?;
    for (&id, process) in &mut table {
        if Instant::now() >= end || cancel.load(Ordering::Relaxed) {
            return None;
        }
        if process.stopped && process.multithreaded {
            // The main thread can stop while another thread is still running.
            process.stopped = entries(format!("/proc/{id}/task")).is_ok_and(|mut tasks| {
                tasks.all(|task| {
                    Instant::now() < end
                        && task
                            .ok()
                            .and_then(|task| read_stat(task.path().join("stat")).ok())
                            .is_some_and(|thread| thread.stopped || thread.zombie)
                })
            });
        }
    }
    (Instant::now() < end && table.contains_key(&pid)).then_some(table)
}

/// Linux tells the first parent of a process only as long as that one runs.
pub(super) fn origin(_id: Pid) -> Option<super::Origin> {
    None
}

pub(super) fn accounts_for(
    table: &Table,
    known: &HashMap<Pid, String>,
    mut probe: impl FnMut(Pid) -> rustix::io::Result<()>,
    end: Instant,
) -> bool {
    known.iter().all(|(&id, started)| {
        Instant::now() < end
            && (table.contains_key(&id)
                || probe(id) == Err(Errno::SRCH)
                // A thread can reuse the number without appearing in the directory listing.
                || stat(id).is_some_and(|process| process.started != *started))
    })
}

pub(super) fn aim(
    id: Pid,
    started: &str,
) -> Option<impl Fn(Signal) -> rustix::io::Result<()> + use<>> {
    if !local_proc(fs::read_link("/proc/self"), getpid()) {
        return None;
    }
    // A process descriptor keeps the signal aimed at the same process if its number is reused.
    let handle = match pidfd_open(id, PidfdFlags::empty()) {
        Ok(handle) => Some(handle),
        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => None,
        Err(_) => return None,
    };
    let legacy = if handle.is_some() {
        stat(id).filter(|process| !process.zombie && process.started == started)?;
        None
    } else {
        // Older kernels can keep the original stat file open to check before a numeric signal.
        Some((
            File::open(format!("/proc/{id}/stat")).ok()?,
            started.to_owned(),
        ))
    };
    Some(move |signal| {
        if let Some(handle) = &handle {
            return pidfd_send_signal(handle, signal);
        }
        let (file, started) = legacy.as_ref().ok_or(Errno::SRCH)?;
        legacy_stat(file, started)?;
        kill_process(id, signal)
    })
}

fn legacy_stat(mut file: &File, started: &str) -> rustix::io::Result<()> {
    let mut data = Vec::new();
    file.rewind()
        .and_then(|()| file.read_to_end(&mut data))
        .map_err(|error| {
            error
                .raw_os_error()
                .map_or(Errno::IO, Errno::from_raw_os_error)
        })?;
    match parse_stat(&String::from_utf8_lossy(&data)) {
        Some(process) if process.zombie || process.started != started => Err(Errno::SRCH),
        Some(_) => Ok(()),
        None => Err(Errno::IO),
    }
}

pub(super) fn table(root: Pid, end: Instant, cancel: &AtomicBool) -> Option<Table> {
    let mut table = Table::from([(root, stat(root)?)]);
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        if Instant::now() >= end || cancel.load(Ordering::Relaxed) {
            return None;
        }
        let tasks = match entries(format!("/proc/{id}/task")) {
            Ok(tasks) => tasks,
            Err(_) if !matches(&table, id) => continue,
            Err(_) => return None,
        };
        for task in tasks {
            let task = task.ok()?;
            let path = task.path().join("children");
            #[cfg(test)]
            if NO_CHILDREN.get() {
                return all(table, end, cancel, false);
            }
            let children = match read(&path) {
                Ok(children) => children,
                Err(error) if error.kind() == io::ErrorKind::NotFound && task.path().exists() => {
                    return all(table, end, cancel, false);
                }
                Err(_) if !task.path().exists() => continue,
                Err(_) => return None,
            };
            for child in children.split_whitespace() {
                let child = Pid::from_raw(child.parse().ok()?)?;
                if table.contains_key(&child) {
                    continue;
                }
                if let Some(process) = stat(child).filter(|process| process.parent == Some(id)) {
                    table.insert(child, process);
                    pending.push(child);
                }
            }
        }
    }
    Some(table)
}

/// These processes as they are now.
pub(super) fn these(ids: impl Iterator<Item = Pid>) -> Option<Table> {
    if !local_proc(fs::read_link("/proc/self"), getpid()) {
        return None;
    }
    Some(
        ids.filter_map(|id| {
            // Keep reporting a recorded process until we can tell that it is gone.
            let current = stat(id)
                .or_else(|| (test_kill_process(id) != Err(Errno::SRCH)).then(Process::default))?;
            Some((id, current))
        })
        .collect(),
    )
}

/// The command of a process, for one that Bash no longer names.
pub(super) fn called(id: Pid) -> String {
    command(id).map_or_else(String::new, |command| super::shown(&command))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::Errno;

    #[test]
    fn a_full_look_skips_entries_it_has_no_permission_to_read() {
        for error in [Errno::ACCESS, Errno::PERM] {
            assert!(matches!(
                read_entry(
                    Err(io::Error::from_raw_os_error(error.raw_os_error())),
                    true
                ),
                Some(None)
            ));
        }
        assert!(read_entry(Err(io::ErrorKind::InvalidData.into()), true).is_none());
    }

    #[test]
    fn a_full_look_needs_proc_from_its_pid_namespace() {
        let pid = Pid::from_raw(42).unwrap();
        assert!(local_proc(Ok("42".into()), pid));
        assert!(!local_proc(Ok("43".into()), pid));
        assert!(!local_proc(Err(io::ErrorKind::NotFound.into()), pid));
    }

    #[test]
    fn a_missing_recorded_process_with_the_same_start_needs_signal_zero() {
        let pid = getpid();
        let known = HashMap::from([(pid, stat(pid).unwrap().started)]);
        let end = Instant::now() + super::super::STOP_LIMIT;
        let check = |result| accounts_for(&Table::new(), &known, |_| result, end);
        assert!(check(Err(Errno::SRCH)));
        assert!(!check(Err(Errno::PERM)));
        assert!(!check(Ok(())));
        assert!(accounts_for(
            &Table::from([(pid, Process::default())]),
            &known,
            |_| panic!("the process was visible"),
            end,
        ));
    }

    #[test]
    fn a_number_reused_by_a_thread_counts_as_gone() {
        std::thread::spawn(|| {
            let path = fs::read_link("/proc/thread-self").unwrap();
            let tid = path.file_name().unwrap().to_str().unwrap().parse().unwrap();
            let id = Pid::from_raw(tid).unwrap();
            assert_eq!(test_kill_process(id), Ok(()));
            let mut left = super::super::Left {
                name: "fixture".into(),
                pid: tid,
                started: format!("{}0", stat(id).unwrap().started),
                boot_id: None,
                known: HashMap::new(),
            };
            assert_eq!(left.stop(), Ok(false));
        })
        .join()
        .unwrap();
    }
}
