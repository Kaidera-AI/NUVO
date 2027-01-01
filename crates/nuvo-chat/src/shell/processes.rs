// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet, hash_map::Entry},
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

use super::Jobs;
use rustix::{
    io::{Errno, Result as SignalResult},
    process::{Pid, Signal, kill_process},
};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(not(target_os = "linux"))]
mod mac;
#[cfg(not(target_os = "linux"))]
use mac as platform;
#[cfg(any(not(target_os = "linux"), test))]
mod ps;

#[cfg(test)]
thread_local! {
    pub(super) static PS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static PS_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[derive(Clone, Default)]
struct Process {
    parent: Option<Pid>,
    group: Option<Pid>,
    #[cfg(target_os = "linux")]
    session: Option<Pid>,
    #[cfg(target_os = "linux")]
    multithreaded: bool,
    started: String,
    zombie: bool,
    stopped: bool,
    name: String,
}

type Table = HashMap<Pid, Process>;
type Frozen<H> = HashMap<Pid, (Process, Option<H>)>;

/// A process that is just ending can have the group -1: it has none any more.
fn number(word: &str) -> Option<Option<Pid>> {
    let number = word.parse::<i32>().ok()?;
    Some(if number > 0 {
        Pid::from_raw(number)
    } else {
        None
    })
}

/// How long a program that the person stops has to end by itself.
const TERM_TIME: Duration = Duration::from_secs(2);
/// Only a program that starts many others on a busy computer needs more than about three seconds.
const STOP_LIMIT: Duration = Duration::from_secs(10);
/// Leave time for a fresh look after the last signal.
const VERIFY_TIME: Duration = Duration::from_millis(500);
const FREEZE_LOOKS_ON_MAC: usize = 5;
const MAX_FROZEN_HANDLES: usize = 64;
const MOST_SURVIVORS_SHOWN: usize = 5;
const CANNOT_SEE: &str = "NUVO could not see whether the program ended.";

impl Process {
    fn in_group(&self, leader: Pid) -> bool {
        #[cfg(target_os = "linux")]
        if self.session == Some(leader) {
            return true;
        }
        self.group == Some(leader)
    }
}

pub(super) struct CommandStart {
    stamp: Option<platform::Stamp>,
    before: Option<HashSet<Pid>>,
}

impl CommandStart {
    pub(super) fn new(root: Pid, end: Instant, cancel: &AtomicBool) -> Self {
        // Resolve clock ties even for background processes Bash can no longer list.
        #[cfg(target_os = "linux")]
        let before = table(root, end, cancel).map(|table| table.into_keys().collect());
        #[cfg(not(target_os = "linux"))]
        let before = mac::children(root, end, cancel);
        Self {
            stamp: platform::now(),
            before,
        }
    }

    fn current(&self, table: &Table, id: Pid) -> Option<bool> {
        let stamp = platform::started(&table.get(&id)?.started)?;
        Some(match stamp.cmp(self.stamp.as_ref()?) {
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => !self.before.as_ref()?.contains(&id),
        })
    }
}

#[cfg(target_os = "linux")]
fn table(root: Pid, end: Instant, cancel: &AtomicBool) -> Option<Table> {
    #[cfg(test)]
    if PS_FAIL.get() {
        return None;
    }
    linux::table(root, end, cancel)
}

#[cfg(not(target_os = "linux"))]
fn table(_root: Pid, end: Instant, cancel: &AtomicBool) -> Option<Table> {
    mac::full(end, cancel)
}

fn ancestors(table: &Table, id: Pid) -> impl Iterator<Item = Pid> + '_ {
    std::iter::successors(Some(id), |id| table.get(id)?.parent).take(table.len())
}

fn descendants(table: &Table, root: Pid) -> impl Iterator<Item = (Pid, usize)> {
    family(table, [root]).filter(|&(_, distance)| distance != 0)
}

fn family(
    table: &Table,
    roots: impl IntoIterator<Item = Pid>,
) -> impl Iterator<Item = (Pid, usize)> {
    let mut children: HashMap<Pid, Vec<Pid>> = HashMap::new();
    for (&id, process) in table {
        if let Some(parent) = process.parent {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut seen: HashSet<_> = roots.into_iter().collect();
    let mut pending: Vec<_> = seen.iter().map(|&id| (id, 0)).collect();
    let mut found: Vec<_> = pending
        .iter()
        .copied()
        .filter(|(id, _)| table.get(id).is_some_and(|process| !process.zombie))
        .collect();
    while let Some((parent, distance)) = pending.pop() {
        if let Some(children) = children.get(&parent) {
            for &id in children {
                if seen.insert(id) {
                    pending.push((id, distance + 1));
                    if !table[&id].zombie {
                        found.push((id, distance + 1));
                    }
                }
            }
        }
    }
    found.into_iter()
}

fn bash_pid(table: &Table, root: Pid, boxed: bool) -> Option<Pid> {
    #[cfg(target_os = "linux")]
    if boxed {
        // Bubblewrap starts a launcher and a reaper before the Bash we asked for.
        return descendants(table, root)
            .filter(|&(id, _)| {
                command(table, id).as_deref() == Some(b"/bin/bash\0--noprofile\0--norc\0")
            })
            .min_by_key(|&(_, distance)| distance)
            .map(|(id, _)| id);
    }
    let _ = boxed;
    table
        .get(&root)
        .filter(|process| !process.zombie)
        .map(|_| root)
}

#[cfg(target_os = "linux")]
fn command(table: &Table, id: Pid) -> Option<Vec<u8>> {
    let cmd = linux::command(id)?;
    linux::matches(table, id).then_some(cmd)
}

fn signal(table: &Table, root: Pid, id: Pid, signal: Signal) -> bool {
    #[cfg(target_os = "linux")]
    if ancestors(table, id)
        .take_while(|&child| child != root)
        .chain(std::iter::once(root))
        .any(|child| !linux::matches(table, child))
    {
        // A process that left Bash's tree after the snapshot is no longer ours to signal.
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    if ancestors(table, id)
        .take_while(|&id| id != root)
        .chain(std::iter::once(root))
        .any(|id| table.get(&id).is_none_or(|process| process.zombie))
    {
        return false;
    }
    let _ = (table, root);
    kill_process(id, signal).is_ok()
}

/// A program that a command left running, by the process that Bash started for it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Left {
    pub name: String,
    pid: i32,
    started: String,
    #[cfg(target_os = "linux")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    known: HashMap<i32, String>,
}

impl Left {
    fn new(pid: Pid, process: &Process, name: String) -> Self {
        Self {
            name,
            pid: pid.as_raw_nonzero().get(),
            started: process.started.clone(),
            #[cfg(target_os = "linux")]
            boot_id: linux::boot_id(),
            known: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn of(child: &std::process::Child, name: &str) -> Self {
        Self::at(Pid::from_child(child), name)
    }

    #[cfg(test)]
    pub(crate) fn at(pid: Pid, name: &str) -> Self {
        let end = Instant::now() + super::GIT_LIMIT;
        let table = table(pid, end, &AtomicBool::new(false)).unwrap();
        Self::new(pid, &table[&pid], name.to_owned())
    }

    pub(crate) fn id(&self) -> String {
        let started: String = self.started.split_whitespace().collect();
        format!("{}-{started}", self.pid)
    }

    pub(crate) fn is(&self, other: &Self) -> bool {
        self.pid == other.pid && self.started == other.started
    }

    /// Which of these still run. When the system does not say, all of them do.
    pub(crate) fn run(these: &[&Self]) -> Vec<bool> {
        #[cfg(target_os = "linux")]
        let boot_id = linux::boot_id();
        let records = these.iter().map(|left| {
            #[cfg(target_os = "linux")]
            let current = left.on_boot(boot_id.as_deref());
            #[cfg(not(target_os = "linux"))]
            let current = Some(true);
            (left, current)
        });
        let ids: HashSet<_> = records
            .clone()
            .filter(|(_, current)| *current == Some(true))
            .flat_map(|(left, _)| left.identities().map(|(id, _)| id))
            .collect();
        let table = if ids.is_empty() {
            Some(Table::new())
        } else {
            platform::these(ids.into_iter())
        };
        records
            .map(|(left, current)| {
                current.is_none_or(|current| {
                    current
                        && table.as_ref().is_none_or(|table| {
                            left.identities().any(|(id, started)| {
                                table.get(&id).is_some_and(|process| {
                                    !process.zombie
                                        && (process.started.is_empty()
                                            || &process.started == started)
                                })
                            })
                        })
                })
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    fn on_boot(&self, boot_id: Option<&str>) -> Option<bool> {
        self.boot_id
            .as_deref()
            .map_or(Some(true), |saved| boot_id.map(|boot| saved == boot))
    }

    fn identities(&self) -> impl Iterator<Item = (Pid, &String)> {
        std::iter::once((&self.pid, &self.started))
            .chain(self.known.iter().filter(|(id, _)| **id != self.pid))
            .filter(|&(&id, _)| id > 0)
            .filter_map(|(&id, started)| Some((Pid::from_raw(id)?, started)))
    }

    /// End it with all that it started. False when it was already gone.
    pub(crate) fn stop(&mut self) -> Result<bool, String> {
        #[cfg(target_os = "linux")]
        match self.on_boot(linux::boot_id().as_deref()) {
            Some(true) => {}
            Some(false) => {
                self.known.clear();
                return Ok(false);
            }
            None => {
                return Err(
                    "NUVO could not check when the computer started. Try Stop again.".into(),
                );
            }
        }
        let go = AtomicBool::new(false);
        let (result, known) = self.stop_with(
            |end, _known| {
                let table = platform::full(end, &go)?;
                #[cfg(target_os = "linux")]
                if !linux::accounts_for(&table, _known, rustix::process::test_kill_process, end) {
                    return None;
                }
                Some(table)
            },
            platform::aim,
            cfg!(target_os = "linux"),
        );
        self.known.clear();
        if result.is_err() {
            self.known
                .extend(known.into_iter().filter_map(|(id, started)| {
                    let id = id.as_raw_nonzero().get();
                    (id != self.pid).then_some((id, started))
                }));
        }
        result
    }

    fn stop_with<H: Fn(Signal) -> SignalResult<()>>(
        &self,
        look: impl FnMut(Instant, &HashMap<Pid, String>) -> Option<Table>,
        aim: impl FnMut(Pid, &str) -> Option<H>,
        has_handles: bool,
    ) -> (Result<bool, String>, HashMap<Pid, String>) {
        let Some(pid) = (self.pid > 0).then(|| Pid::from_raw(self.pid)).flatten() else {
            return (Ok(false), HashMap::new());
        };
        let mut program = ProgramTree::new(pid, &self.started, &platform::origin);
        program
            .known
            .extend(self.identities().map(|(id, started)| (id, started.clone())));
        let result = program.sweep(look, aim, has_handles);
        if let Some(keep) = &program.keep {
            program.known.retain(|id, _| keep.contains(id));
        }
        (result, program.known)
    }
}

impl ProgramTree<'_> {
    fn sweep<H: Fn(Signal) -> SignalResult<()>>(
        &mut self,
        mut look: impl FnMut(Instant, &HashMap<Pid, String>) -> Option<Table>,
        mut aim: impl FnMut(Pid, &str) -> Option<H>,
        has_handles: bool,
    ) -> Result<bool, String> {
        let until = Instant::now() + STOP_LIMIT;
        let stopped = self.stop(&mut look, &mut aim, has_handles, until)?;
        if stopped && !self.strangers.is_empty() {
            // Some only finish the work of the program.
            wait_until(Instant::now() + 2 * super::POLL, until);
            if let Some(tree) = look(until, &self.known) {
                let (still_there, _) = self.members(&tree);
                if !still_there.is_empty() {
                    self.keep
                        .get_or_insert_default()
                        .extend(still_there.keys().copied());
                    return Err(still_running(still_there));
                }
            }
            if !self.strangers.is_empty() {
                let strangers = named(std::mem::take(&mut self.strangers));
                return Err(format!(
                    "The program ended, but it may have started {strangers}, which NUVO left running."
                ));
            }
        }
        Ok(stopped)
    }
}

impl ProgramTree<'_> {
    fn stop<H: Fn(Signal) -> SignalResult<()>>(
        &mut self,
        look: &mut impl FnMut(Instant, &HashMap<Pid, String>) -> Option<Table>,
        mut aim: &mut impl FnMut(Pid, &str) -> Option<H>,
        has_handles: bool,
        until: Instant,
    ) -> Result<bool, String> {
        let pid = self.root;
        let signal_end = until - VERIFY_TIME;
        let freeze_end = signal_end - super::POLL;
        let tree = look(signal_end, &self.known).ok_or(CANNOT_SEE)?;
        let (mut targets, _) = self.members(&tree);
        if targets.is_empty() {
            return Ok(false);
        }
        for (&id, process) in &targets {
            if Instant::now() >= signal_end {
                break;
            }
            if let Some(send) = aim(id, &process.started)
                && Instant::now() < signal_end
            {
                let _ = send(Signal::TERM);
            }
        }

        let term_poll = if has_handles {
            Duration::from_millis(100)
        } else {
            // Each look on a Mac starts ps.
            Duration::from_millis(400)
        };
        let term_start = Instant::now();
        let term_until = (term_start + TERM_TIME).min(freeze_end);
        let mut next = term_start + term_poll;
        while next < term_until {
            wait_until(next, term_until);
            let now = Instant::now();
            if now >= term_until {
                break;
            }
            if let Some(tree) = look(term_until, &self.known)
                && self.members(&tree).0.is_empty()
            {
                return Ok(true);
            }
            next = now + term_poll;
        }
        wait_until(term_until, term_until);

        let mut frozen = HashMap::new();
        let mut failures = Table::new();
        let mut froze = false;
        let mut quiet = false;
        let mut stable = false;
        let freeze_looks = if has_handles {
            usize::MAX
        } else {
            FREEZE_LOOKS_ON_MAC
        };
        for _ in 0..freeze_looks {
            if Instant::now() >= freeze_end {
                break;
            }
            let Some(tree) = look(freeze_end, &self.known) else {
                wait_until(Instant::now() + super::POLL, freeze_end);
                continue;
            };
            resume_reused(&tree, &mut frozen, &mut aim, &mut failures, has_handles);
            let discovered;
            (targets, discovered) = self.members(&tree);
            if targets.is_empty() {
                if has_handles {
                    self.keep = Some(failures.keys().copied().collect());
                }
                return ended(failures);
            }
            let stopped = targets.values().all(|process| process.stopped);
            // A child could have started during the look that first found its parent stopped.
            if quiet && stopped && !discovered {
                stable = true;
                break;
            }
            quiet = stopped;
            if quiet {
                continue;
            }
            // Stop the parent first so it cannot start more children during this pass.
            for id in std::iter::once(pid).chain(targets.keys().copied().filter(|&id| id != pid)) {
                if Instant::now() >= freeze_end {
                    break;
                }
                if let Some(process) = targets.get(&id).filter(|process| !process.stopped) {
                    let kept = frozen.get(&id).and_then(|(_, send)| send.as_ref());
                    let opened = kept.is_none().then(|| aim(id, &process.started)).flatten();
                    if let Some(send) = kept.or(opened.as_ref())
                        && Instant::now() < freeze_end
                        && send(Signal::STOP).is_ok()
                    {
                        froze = true;
                        // Leave file descriptors available for the next look.
                        let keep = frozen.len() < MAX_FROZEN_HANDLES;
                        frozen
                            .entry(id)
                            .or_insert_with(|| (process.clone(), opened.filter(|_| keep)));
                    }
                }
            }
            wait_until(Instant::now() + super::POLL, freeze_end);
        }

        if !has_handles && !stable {
            let tree = (0..2)
                .take_while(|_| Instant::now() < signal_end)
                .find_map(|_| look(signal_end, &self.known));
            if let Some(tree) = tree {
                resume_reused(&tree, &mut frozen, &mut aim, &mut failures, has_handles);
                let discovered;
                (targets, discovered) = self.members(&tree);
                stable = quiet && !discovered && targets.values().all(|process| process.stopped);
                if targets.is_empty() {
                    return ended(failures);
                }
            } else {
                targets.clear();
            }
        }
        let recorded = has_handles && !stable;
        // Linux can still check each recorded process when a full look fails.
        if let Some(kill) = kill_order(&targets, &self.known, recorded, pid, signal_end) {
            for (id, started) in kill {
                if Instant::now() >= signal_end {
                    break;
                }
                let old = frozen
                    .get(&id)
                    .filter(|(process, _)| process.started == *started);
                let kept = old.and_then(|(_, send)| send.as_ref());
                let opened = kept.is_none().then(|| aim(id, started)).flatten();
                if Instant::now() >= signal_end {
                    break;
                }
                match kept.or(opened.as_ref()).map(|send| send(Signal::KILL)) {
                    Some(Ok(())) => {
                        if old.is_some() {
                            frozen.remove(&id);
                        }
                    }
                    Some(Err(Errno::SRCH)) => {}
                    None if old.is_none() => {}
                    _ => {
                        let process = old.map(|(process, _)| process).or_else(|| targets.get(&id));
                        failures.insert(id, process.cloned().unwrap_or_default());
                    }
                }
            }
        }

        // A Mac needs a current look before resuming any process by number.
        let first_check_end = if !has_handles && !frozen.is_empty() {
            until
        } else {
            until - VERIFY_TIME / 2
        };
        wait_until(Instant::now() + super::POLL, first_check_end);
        let mut checked = look(first_check_end, &self.known);
        if first_check_end == until {
            resume_frozen(
                checked.as_ref(),
                &mut frozen,
                &mut aim,
                &mut failures,
                has_handles,
            );
        }
        let mut remaining = checked.as_ref().map(|tree| self.members(tree).0);
        if first_check_end < until
            && remaining.as_ref().is_none_or(|table| !table.is_empty())
            && Instant::now() < until
        {
            if let Some(tree) = &checked {
                resume_reused(tree, &mut frozen, &mut aim, &mut failures, has_handles);
            }
            wait_until(Instant::now() + super::POLL, first_check_end);
            checked = look(until, &self.known);
            remaining = checked.as_ref().map(|tree| self.members(tree).0);
        }
        if has_handles {
            resume_frozen(
                checked.as_ref(),
                &mut frozen,
                &mut aim,
                &mut failures,
                has_handles,
            );
        }
        let uncertain = remaining.is_none() || froze && !stable;
        if let Some(remaining) = &remaining {
            self.keep = Some(remaining.keys().chain(failures.keys()).copied().collect());
        }
        let mut remaining = remaining.unwrap_or_default();
        remaining.extend(failures);
        if !uncertain {
            return ended(remaining);
        }
        Err(if remaining.is_empty() {
            CANNOT_SEE.into()
        } else {
            format!("{CANNOT_SEE} {}", still_running(remaining))
        })
    }
}

fn kill_order<'a>(
    targets: &Table,
    known: &'a HashMap<Pid, String>,
    recorded: bool,
    root: Pid,
    end: Instant,
) -> Option<impl Iterator<Item = (Pid, &'a String)>> {
    let mut depths = HashMap::new();
    let mut path = Vec::new();
    let mut order = BTreeMap::<_, Vec<_>>::new();
    for (&id, started) in known {
        if Instant::now() >= end {
            return None;
        }
        if !recorded && !targets.contains_key(&id) {
            continue;
        }
        let mut next = Some(id);
        let mut depth = 0;
        while let Some(parent) = next {
            if Instant::now() >= end {
                return None;
            }
            match depths.entry(parent) {
                Entry::Occupied(entry) => {
                    depth = *entry.get();
                    break;
                }
                Entry::Vacant(entry) => {
                    // A process may move while we look. Stop walking if we reach it again.
                    entry.insert(0);
                    path.push(parent);
                    next = targets.get(&parent).and_then(|p| p.parent);
                }
            }
        }
        for parent in path.drain(..).rev() {
            if Instant::now() >= end {
                return None;
            }
            depth += 1;
            depths.insert(parent, depth);
        }
        // A group can get CONT if its stopped children are left without a parent.
        order
            .entry((id == root, Reverse(depth)))
            .or_default()
            .push((id, started));
    }
    Some(order.into_values().flatten())
}

struct ProgramTree<'a> {
    root: Pid,
    started: &'a str,
    own_group: bool,
    known: HashMap<Pid, String>,
    /// What the system calls each of them for good, see `Origin`.
    numbers: HashSet<u64>,
    versions: HashSet<i32>,
    /// What ran at the first look.
    before: Option<HashMap<Pid, String>>,
    /// Its parent and group at that look.
    parent: Option<Pid>,
    group: Option<Pid>,
    /// Started since then in the same group by a parent that has ended. NUVO cannot tell by whom.
    strangers: Table,
    /// Of those that are known, the ones to look for at the next Stop. `None`: all.
    keep: Option<HashSet<Pid>>,
    origin: &'a dyn Fn(Pid) -> Option<Origin>,
}

/// Numbers that the system gives only once. Another process takes over the children of one that
/// ends, but the number of the first parent stays.
#[derive(Clone, Copy)]
struct Origin {
    own: u64,
    parent: u64,
    /// The same with other numbers. A child whose parent ends before the child has become another
    /// program (`exec`) keeps only these. An older system gives 0 for the parent.
    /// The system gives each once until all numbers of 32 bits are used, then from the beginning.
    version: i32,
    parent_version: i32,
}

impl<'a> ProgramTree<'a> {
    fn new(root: Pid, started: &'a str, origin: &'a dyn Fn(Pid) -> Option<Origin>) -> Self {
        Self {
            root,
            started,
            own_group: false,
            known: HashMap::from([(root, started.to_owned())]),
            numbers: HashSet::new(),
            versions: HashSet::new(),
            before: None,
            parent: None,
            group: None,
            strangers: Table::new(),
            keep: None,
            origin,
        }
    }

    fn strangers(&mut self, tree: &Table, members: &Table) -> Table {
        let Some(before) = &self.before else {
            let root = tree.get(&self.root);
            self.parent = root.and_then(|root| root.parent);
            self.group = root.and_then(|root| root.group);
            let all = tree.iter();
            self.before = Some(all.map(|(&id, p)| (id, p.started.clone())).collect());
            return Table::new();
        };
        let new = tree.iter().filter(|&(id, process)| {
            self.group.is_some()
                && process.group == self.group
                && !process.zombie
                && !members.contains_key(id)
                && before.get(id) != Some(&process.started)
                // A living parent in the group started it. Whoever takes over the children of
                // others is in another group.
                && process.parent.is_none_or(|parent| {
                    parent == Pid::INIT
                        || tree
                            .get(&parent)
                            .is_none_or(|parent| parent.group != self.group)
                })
        });
        let mut new: Table = new.map(|(&id, process)| (id, process.clone())).collect();
        if !new.is_empty() {
            // The shell that started the program has others, and they have theirs.
            let others: HashSet<_> = family(tree, self.parent).map(|(id, _)| id).collect();
            new.retain(|id, _| !others.contains(id));
            // What they have started themselves goes with them.
            let all = family(tree, new.keys().copied()).map(|(id, _)| (id, tree[&id].clone()));
            new = all.collect();
        }
        new
    }

    fn members(&mut self, tree: &Table) -> (Table, bool) {
        if let Some(root) = tree.get(&self.root) {
            self.own_group =
                root.started == self.started && (self.own_group || root.in_group(self.root));
        }
        let seeds = tree.iter().filter_map(|(&id, process)| {
            (self.known.get(&id) == Some(&process.started)
                || self.own_group && process.in_group(self.root))
            .then_some(id)
        });
        let mut seeds: HashSet<_> = seeds.collect();
        let members = loop {
            let members: Table = family(tree, seeds.iter().copied())
                .map(|(id, _)| (id, tree[&id].clone()))
                .collect();
            for origin in members.keys().filter_map(|&id| (self.origin)(id)) {
                self.numbers.insert(origin.own);
                self.versions.insert(origin.version);
            }
            let left_behind = tree.iter().filter(|&(&id, process)| {
                process.parent == Some(Pid::INIT)
                    && !process.zombie
                    && !members.contains_key(&id)
                    && (self.origin)(id).is_some_and(|origin| {
                        self.numbers.contains(&origin.parent)
                            || origin.parent_version != 0
                                && self.versions.contains(&origin.parent_version)
                    })
            });
            let before = seeds.len();
            seeds.extend(left_behind.map(|(&id, _)| id));
            if seeds.len() == before {
                break members;
            }
        };
        self.strangers = self.strangers(tree, &members);
        let mut discovered = false;
        for (&id, process) in &members {
            if self.known.get(&id) != Some(&process.started) {
                discovered = true;
                self.known.insert(id, process.started.clone());
            }
        }
        (members, discovered)
    }
}

fn wait_until(at: Instant, end: Instant) {
    std::thread::sleep(at.min(end).saturating_duration_since(Instant::now()));
}

fn resume_reused<H: Fn(Signal) -> SignalResult<()>>(
    tree: &Table,
    frozen: &mut Frozen<H>,
    aim: &mut impl FnMut(Pid, &str) -> Option<H>,
    failures: &mut Table,
    has_handles: bool,
) {
    // If the number was reused during a signal, let the stopped replacement run again.
    frozen.retain(|&id, (old, _)| {
        let Some(current) = tree.get(&id).filter(|process| !process.zombie) else {
            return false;
        };
        if current.started != old.started {
            if !has_handles
                && current.stopped
                && let Some(send) = aim(id, &current.started)
                && !matches!(send(Signal::CONT), Ok(()) | Err(Errno::SRCH))
            {
                failures.insert(id, current.clone());
            }
            return false;
        }
        true
    });
}

fn resume_frozen<H: Fn(Signal) -> SignalResult<()>>(
    checked: Option<&Table>,
    frozen: &mut Frozen<H>,
    aim: &mut impl FnMut(Pid, &str) -> Option<H>,
    failures: &mut Table,
    has_handles: bool,
) {
    if let Some(tree) = checked {
        resume_reused(tree, frozen, aim, failures, has_handles);
    }
    for (id, (old, send)) in frozen.drain() {
        let result = send
            .or_else(|| aim(id, &old.started))
            .map(|send| send(Signal::CONT));
        if !matches!(result, Some(Ok(()) | Err(Errno::SRCH))) {
            failures.insert(id, old);
        }
    }
}

fn ended(failures: Table) -> Result<bool, String> {
    if failures.is_empty() {
        Ok(true)
    } else {
        Err(still_running(failures))
    }
}

fn still_running(remaining: Table) -> String {
    format!("NUVO could not stop {}.", named(remaining))
}

fn named(remaining: Table) -> String {
    let count = remaining.len();
    let mut remaining: Vec<_> = remaining.into_iter().collect();
    remaining.sort_unstable_by_key(|&(id, _)| id.as_raw_nonzero().get());
    let mut shown = remaining
        .into_iter()
        .take(MOST_SURVIVORS_SHOWN)
        .map(|(id, process)| {
            if process.name.is_empty() {
                format!("process {id}")
            } else {
                format!("{} (process {id})", process.name)
            }
        })
        .collect::<Vec<_>>();
    if count > MOST_SURVIVORS_SHOWN {
        shown.push(format!("{} more", count - MOST_SURVIVORS_SHOWN));
    }
    shown.join(", ")
}

/// What Bash left running, each with the command as it was written.
pub(super) fn left(root: Pid, boxed: bool, jobs: &Jobs) -> Vec<Left> {
    // On a Mac each look starts a program.
    if jobs.is_empty() && cfg!(not(target_os = "linux")) {
        return Vec::new();
    }
    let end = Instant::now() + super::GIT_LIMIT;
    let Some(table) = table(root, end, &AtomicBool::new(false)) else {
        return Vec::new();
    };
    let Some(bash) = Bash::find(&table, root, boxed) else {
        return Vec::new();
    };
    let mut found: BTreeMap<i32, Left> = BTreeMap::new();
    for id in bash.descendants(&table) {
        let own = |&pid: &Pid| pid != bash.id;
        let (leader, name) = match bash.earlier_job(&table, jobs, id) {
            Ok(Some(job)) => job,
            // After `disown` Bash does not name it any more.
            Ok(None) => match ancestors(&table, id).take_while(own).last() {
                Some(leader) => (leader, ""),
                None => continue,
            },
            Err(()) => continue,
        };
        let pid = leader.as_raw_nonzero().get();
        found.entry(pid).or_insert_with(|| {
            let name = Some(name)
                .filter(|name| !name.is_empty())
                .map_or_else(|| platform::called(leader), str::to_owned);
            Left::new(leader, &table[&leader], name)
        });
    }
    found.into_values().collect()
}

#[cfg(target_os = "linux")]
pub(super) fn background(root: Pid, boxed: bool, _jobs: &Jobs) -> Vec<String> {
    let Some(table) = table(
        root,
        Instant::now() + super::GIT_LIMIT,
        &AtomicBool::new(false),
    ) else {
        return Vec::new();
    };
    let Some(bash) = bash_pid(&table, root, boxed) else {
        return Vec::new();
    };
    descendants(&table, bash)
        .filter_map(|(id, _)| command(&table, id))
        .map(|cmd| shown(&cmd))
        .collect()
}

/// A command as a person wrote it. Small systems have one program for `sleep`, `cat` and all the
/// others; there the process names that one first: `coreutils --coreutils-prog-shebang=sleep PATH 97`.
#[cfg(target_os = "linux")]
fn shown(command: &[u8]) -> String {
    let command = String::from_utf8_lossy(command);
    let words: Vec<_> = command.trim_end_matches('\0').split('\0').collect();
    if let [_, name, _, rest @ ..] = &words[..]
        && let Some(name) = name.strip_prefix("--coreutils-prog-shebang=")
    {
        return [&[name], rest].concat().join(" ");
    }
    words.join(" ")
}

#[cfg(not(target_os = "linux"))]
pub(super) fn background(root: Pid, boxed: bool, jobs: &Jobs) -> Vec<String> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let Some(table) = table(
        root,
        Instant::now() + super::GIT_LIMIT,
        &AtomicBool::new(false),
    ) else {
        return Vec::new();
    };
    let Some(bash) = Bash::find(&table, root, boxed) else {
        return Vec::new();
    };
    bash.descendants(&table)
        .into_iter()
        .filter_map(|id| jobs.name(id.as_raw_nonzero().get()))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

struct Bash {
    id: Pid,
    namespace: usize,
}

impl Bash {
    fn find(table: &Table, root: Pid, boxed: bool) -> Option<Self> {
        let id = bash_pid(table, root, boxed)?;
        let namespace = if cfg!(target_os = "linux") && boxed {
            namespace_pids(id)?
                .split_whitespace()
                .count()
                .checked_sub(1)?
        } else {
            0
        };
        Some(Self { id, namespace })
    }

    fn descendants(&self, table: &Table) -> Vec<Pid> {
        let mut children: Vec<_> = descendants(table, self.id).collect();
        children.sort_unstable_by_key(|&(_, distance)| Reverse(distance));
        children.into_iter().map(|(id, _)| id).collect()
    }

    /// A missing PID mapping could hide an earlier job. Leave that branch alone.
    fn earlier_job<'a>(
        &self,
        table: &Table,
        jobs: &'a Jobs,
        id: Pid,
    ) -> Result<Option<(Pid, &'a str)>, ()> {
        for ancestor in ancestors(table, id).take_while(|&pid| pid != self.id) {
            let pid = shell_pid(ancestor, self.namespace).ok_or(())?;
            if let Some(name) = jobs.name(pid) {
                return Ok(Some((ancestor, name)));
            }
        }
        Ok(None)
    }

    fn signal_command(
        &self,
        table: &Table,
        jobs: &Jobs,
        command: &CommandStart,
        how: Signal,
    ) -> bool {
        if jobs.uncertain {
            return false;
        }
        let mut active = false;
        for id in self.descendants(table) {
            if let Ok(None) = self.earlier_job(table, jobs, id)
                && ancestors(table, id)
                    .take_while(|&pid| pid != self.id)
                    .all(|pid| command.current(table, pid) == Some(true))
            {
                signal(table, self.id, id, how);
                active = true;
            }
        }
        active
    }
}

pub(super) struct Interruption {
    bash: Bash,
    started: String,
    active: bool,
    #[cfg(not(target_os = "linux"))]
    known: Table,
    #[cfg(not(target_os = "linux"))]
    last_poll: Instant,
}

impl Interruption {
    pub(super) fn start(
        root: Pid,
        boxed: bool,
        jobs: &Jobs,
        command: &CommandStart,
        end: Instant,
        cancel: &AtomicBool,
    ) -> Option<Self> {
        let table = table(root, end, cancel)?;
        let bash = Bash::find(&table, root, boxed)?;
        // Bash needs the signal before it resumes after a child exits.
        if !signal(&table, root, bash.id, Signal::URG) {
            return None;
        }
        let started = table.get(&bash.id)?.started.clone();
        let active = bash.signal_command(&table, jobs, command, Signal::TERM);
        #[cfg(not(target_os = "linux"))]
        let known_ids: HashSet<_> = descendants(&table, bash.id)
            .map(|(id, _)| id)
            .chain(std::iter::once(bash.id))
            .collect();
        Some(Self {
            bash,
            started,
            active,
            #[cfg(not(target_os = "linux"))]
            known: table
                .into_iter()
                .filter(|(id, _)| known_ids.contains(id))
                .collect(),
            #[cfg(not(target_os = "linux"))]
            last_poll: Instant::now(),
        })
    }

    pub(super) fn done(
        &mut self,
        jobs: &Jobs,
        command: &CommandStart,
        replied: bool,
        end: Instant,
        cancel: &AtomicBool,
    ) -> bool {
        if !self.active && !replied {
            return false;
        }
        // Check after Bash replies in case it started another child before the signal.
        #[cfg(target_os = "linux")]
        let next = table(self.bash.id, end, cancel);
        #[cfg(not(target_os = "linux"))]
        let next = {
            if self.last_poll.elapsed() < Duration::from_millis(200) {
                return false;
            }
            self.last_poll = Instant::now();
            mac::ps(Some(&self.known), end, cancel)
        };
        if let Some(table) = next
            && table
                .get(&self.bash.id)
                .is_some_and(|process| !process.zombie && process.started == self.started)
        {
            self.active = self
                .bash
                .signal_command(&table, jobs, command, Signal::KILL);
            return replied && !self.active;
        }
        false
    }
}

pub(super) fn stop_jobs(
    root: Pid,
    boxed: bool,
    jobs: &Jobs,
    end: Instant,
    cancel: &AtomicBool,
    previous: Option<&mut Option<Interruption>>,
) -> Vec<String> {
    let mut names = Vec::new();
    if jobs.is_empty() {
        return names;
    }
    #[cfg(target_os = "linux")]
    let next = {
        let _ = previous;
        table(root, end, cancel)
    };
    #[cfg(not(target_os = "linux"))]
    let next = match previous {
        Some(Some(interruption)) => {
            let wait = Duration::from_millis(200).saturating_sub(interruption.last_poll.elapsed());
            if Instant::now() + wait >= end || cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return names;
            }
            std::thread::sleep(wait);
            interruption.last_poll = Instant::now();
            mac::ps(Some(&interruption.known), end, cancel)
        }
        Some(None) => None,
        None => table(root, end, cancel),
    };
    let Some(table) = next else {
        return names;
    };
    let Some(bash) = Bash::find(&table, root, boxed) else {
        return names;
    };
    for id in bash.descendants(&table) {
        if let Ok(Some((leader, name))) = bash.earlier_job(&table, jobs, id)
            && signal(&table, bash.id, id, Signal::KILL)
            && id == leader
            && !name.is_empty()
        {
            names.push(name.to_owned());
        }
    }
    names
}

fn shell_pid(id: Pid, namespace: usize) -> Option<i32> {
    if namespace == 0 {
        return Some(id.as_raw_nonzero().get());
    }
    namespace_pids(id)?
        .split_whitespace()
        .nth(namespace)?
        .parse()
        .ok()
}

fn namespace_pids(id: Pid) -> Option<String> {
    let status = std::fs::read_to_string(format!("/proc/{id}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:").map(str::to_owned))
}

#[cfg(test)]
mod tests;
