// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::super::Ending;
use super::*;
use std::os::unix::process::CommandExt;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;

#[test]
fn records_with_the_same_process_number_keep_only_the_live_identity() {
    use crate::process::SpawnLocked;

    let child = Ending(
        Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn_locked()
            .unwrap(),
    );
    let live = Left::of(&child.0, "live");
    let mut stale = live.clone();
    stale.started = "older".into();
    for (records, expected) in [
        ([&live, &stale], [true, false]),
        ([&stale, &live], [false, true]),
    ] {
        #[cfg(target_os = "linux")]
        let before = linux::OPENS.get();
        assert_eq!(Left::run(&records), expected);
        #[cfg(target_os = "linux")]
        assert_eq!(linux::OPENS.get() - before, 1);
    }
}

#[test]
fn stopping_a_parent_also_kills_a_child_started_on_term() {
    stop_a_parent_that_starts_a_child_on_term("wait");
}

#[test]
fn stopping_a_parent_also_kills_a_child_it_leaves_on_term() {
    stop_a_parent_that_starts_a_child_on_term("exit");
}

fn stop_a_parent_that_starts_a_child_on_term(after_start: &str) {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child");
    let mut child = Ending(Command::new("/bin/bash")
        .args(["-c", "trap 'sleep 30 & echo $! > \"$1\"; \"$2\"' TERM; echo ready; while :; do read -r -t 1 line; done", "fixture"])
        .arg(&pidfile).arg(after_start).process_group(0).stdout(std::process::Stdio::piped()).spawn().unwrap());
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let mut left = Left::of(&child.0, "fixture program");
    let stopped = left.stop();
    let spawned = std::fs::read_to_string(&pidfile).unwrap();
    let pid = Pid::from_raw(spawned.trim().parse().unwrap()).unwrap();
    let live = table(pid, Instant::now() + STOP_LIMIT, &AtomicBool::new(false));
    #[cfg(not(target_os = "linux"))]
    assert!(live.is_some(), "could not list processes");
    let running = live.is_some_and(|live| live.get(&pid).is_some_and(|p| !p.zombie));
    assert_eq!(stopped, Ok(true));
    assert!(!running);
}

fn sleeper() -> Ending {
    Ending(
        Command::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .unwrap(),
    )
}

#[test]
fn stopping_a_parent_remembers_a_child_started_during_term_grace() {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("child");
    // The outer process owns the group so cleanup also reaches the orphan on failure.
    let mut fixture = Ending(
        Command::new("/bin/bash")
            .args(["-c", "exec 3<&0; /bin/bash -c \"$@\" <&3 & exec sleep 60 >/dev/null", "fixture"])
            .args([
                "trap 'sleep 0.6; sleep 60 >/dev/null & echo $! > \"$1\"; sleep 0.5; exit' TERM; echo \"$$\"; while :; do read -r -t 1 line; done",
                "fixture",
            ])
            .arg(&pidfile)
            .process_group(0)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = line.trim().parse().unwrap();
    let id = Pid::from_raw(pid).unwrap();
    let group = Pid::from_child(&fixture.0);
    let end = Instant::now() + STOP_LIMIT;
    let cancel = AtomicBool::new(false);
    let tree = platform::full(end, &cancel).unwrap();
    assert_eq!(tree[&id].group, Some(group));
    assert_ne!(id, group);
    let mut left = Left {
        name: "fixture program".into(),
        pid,
        started: tree[&id].started.clone(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    assert_eq!(left.stop(), Ok(true));
    let spawned = std::fs::read_to_string(&pidfile).unwrap();
    let spawned = Pid::from_raw(spawned.trim().parse().unwrap()).unwrap();
    let tree = platform::full(Instant::now() + STOP_LIMIT, &cancel).unwrap();
    assert!(tree.get(&spawned).is_none_or(|p| p.zombie));
    assert!(!tree[&group].zombie && !tree[&group].stopped);
}

/// When a program ends, another process takes over its children. Where the system still knows the
/// first parent, they belong to the program, and what was somebody else's does not.
#[test]
fn a_child_is_known_after_its_parent_has_ended() {
    let id = |number| Pid::from_raw(number).unwrap();
    let process = |parent| Process {
        parent: Some(id(parent)),
        // All of them are in the group of the shell.
        group: Some(id(5)),
        started: "now".into(),
        ..Process::default()
    };
    // Number: its own for good, and that of its first parent, then its version and that of the
    // first parent. 16 became another program after its parent had ended. 17 tells no version.
    let origins = HashMap::from([
        (10, (100, 50, 7, 3)),
        (11, (110, 100, 8, 7)),
        (12, (120, 110, 9, 8)),
        (13, (130, 60, 4, 2)),
        (14, (140, 50, 5, 3)),
        (16, (160, 1, 10, 7)),
        (17, (170, 1, 0, 0)),
    ]);
    let origin = |id: Pid| {
        let &(own, parent, version, parent_version) = origins.get(&id.as_raw_nonzero().get())?;
        Some(Origin {
            own,
            parent,
            version,
            parent_version,
        })
    };
    let unknown = |_: Pid| None;
    for (origin, expected) in [
        (&origin as &dyn Fn(Pid) -> Option<Origin>, vec![11, 12, 16]),
        (&unknown, vec![]),
    ] {
        let mut program = ProgramTree::new(id(10), "now", origin);
        // A script in the group is there all the time, and starts 15 later on.
        let running = HashMap::from([
            (id(4), process(3)),
            (id(10), process(5)),
            (id(13), process(1)),
        ]);
        assert_eq!(program.members(&running).0.len(), 1);
        // It has started two others since, and ended.
        let later = HashMap::from([
            (id(11), process(1)),
            (id(12), process(11)),
            (id(13), process(1)),
            (id(14), process(1)),
            (id(4), process(3)),
            (id(15), process(4)),
            (id(16), process(1)),
            (id(17), process(1)),
        ]);
        let (members, discovered) = program.members(&later);
        let mut members: Vec<_> = members.keys().map(|id| id.as_raw_nonzero().get()).collect();
        members.sort_unstable();
        assert_eq!(members, expected);
        assert_eq!(discovered, !expected.is_empty());
        // The others may be of the program or not. That stands in the answer.
        let strangers = program.strangers.len();
        assert_eq!(strangers, if expected.is_empty() { 5 } else { 2 });
    }
}

/// A script in the same group starts one program after the other. Its parent is there, so NUVO
/// does not take one for a child that the stopped program has left behind.
#[test]
fn what_a_script_beside_the_program_starts_is_not_named() {
    use std::io::{BufRead, BufReader};

    for _ in 0..3 {
        let mut fixture = Ending(
            Command::new("/bin/bash")
                .args(["-c", "/bin/bash -c 'sleep 60 >/dev/null & echo $!; wait' & while :; do sleep 0.05 >/dev/null; done"])
                .process_group(0)
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(fixture.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = line.trim().parse().unwrap();
        let id = Pid::from_raw(pid).unwrap();
        let end = Instant::now() + STOP_LIMIT;
        let tree = platform::full(end, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree[&id].group, Some(Pid::from_child(&fixture.0)));
        let mut left = Left {
            name: "sleep 60".into(),
            pid,
            started: tree[&id].started.clone(),
            #[cfg(target_os = "linux")]
            boot_id: None,
            known: HashMap::new(),
        };
        assert_eq!(left.stop(), Ok(true));
    }
}

/// The program ends when it is asked to. Its child does not, and goes on starting others.
#[test]
fn a_child_that_stays_and_starts_others_is_ended_with_them() {
    use std::io::{BufRead, BufReader};

    let mut fixture = Ending(
        Command::new("/bin/bash")
            .args(["-c", "/bin/bash -c \"$1\" & wait; exec sleep 60 >/dev/null", "fixture"])
            .arg("(trap \"\" TERM; while :; do sleep 0.05; done) >/dev/null & trap exit TERM; echo \"$$\"; while :; do sleep 0.05; done")
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = line.trim().parse().unwrap();
    let id = Pid::from_raw(pid).unwrap();
    let leader = Pid::from_child(&fixture.0);
    let look = || platform::full(Instant::now() + STOP_LIMIT, &AtomicBool::new(false)).unwrap();
    let tree = look();
    assert_eq!(tree[&id].group, Some(leader));
    let mut left = Left {
        name: "fixture program".into(),
        pid,
        started: tree[&id].started.clone(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    assert_eq!(left.stop(), Ok(true));
    let tree = look();
    let in_group = tree
        .iter()
        .filter(|(_, process)| process.group == Some(leader) && !process.zombie);
    let still: Vec<_> = in_group.map(|(&id, process)| (id, &process.name)).collect();
    assert!(still.iter().all(|&(id, _)| id == leader), "{still:?}");
}

/// The look that follows when a program may have left a child behind can still change the answer.
#[test]
fn the_last_look_for_a_child_left_behind_counts() {
    let id = |number| Pid::from_raw(number).unwrap();
    let process = |parent, started: &str| Process {
        parent: Some(id(parent)),
        group: Some(id(2_000_000_005)),
        started: started.into(),
        name: "fixture".into(),
        ..Process::default()
    };
    let left = Left {
        name: "fixture".into(),
        pid: 2_000_000_010,
        started: "then".into(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    let program = (id(left.pid), process(2_000_000_005, "then"));
    let child = (id(2_000_000_011), process(2_000_000_001, "later"));
    for (last, expected) in [
        (vec![], Ok(true)),
        (
            vec![child.clone()],
            Err(
                "The program ended, but it may have started fixture (process 2000000011), which NUVO left running.",
            ),
        ),
        (
            vec![program.clone()],
            Err("NUVO could not stop fixture (process 2000000010)."),
        ),
    ] {
        let mut looks = [vec![program.clone()], vec![child.clone()], last].into_iter();
        let look = |_, _: &HashMap<Pid, String>| Some(looks.next().unwrap().into_iter().collect());
        let aim = |_, _: &str| Some(|_: Signal| Ok(()));
        let (stopped, _) = left.stop_with(look, aim, true);
        assert_eq!(stopped, expected.map_err(str::to_owned));
        assert!(looks.next().is_none());
    }
}

/// The program ends, and what it has started goes on and starts others. Where the system tells
/// nothing about first parents, each of them is of the program or is named.
#[test]
fn what_an_orphan_starts_is_of_the_program_or_named() {
    let id = |number| Pid::from_raw(number).unwrap();
    let process = |parent| Process {
        parent: Some(id(parent)),
        group: Some(id(5)),
        started: "now".into(),
        ..Process::default()
    };
    let numbers = |table: &Table| {
        let mut ids: Vec<_> = table.keys().map(|id| id.as_raw_nonzero().get()).collect();
        ids.sort_unstable();
        ids
    };
    // 10 is the program, 5 its shell, 3 a script beside them. The child 11 runs at the first look
    // or starts later.
    for (seen, members, strangers) in [
        (true, vec![11, 12, 13], vec![]),
        (false, vec![], vec![11, 12, 13]),
    ] {
        let unknown = |_: Pid| None;
        let mut program = ProgramTree::new(id(10), "now", &unknown);
        let mut first = HashMap::from([
            (id(3), process(2)),
            (id(5), process(3)),
            (id(10), process(5)),
        ]);
        if seen {
            first.insert(id(11), process(10));
        }
        program.members(&first);
        let later = HashMap::from([
            (id(3), process(2)),
            (id(5), process(3)),
            (id(11), process(1)),
            (id(12), process(11)),
            (id(13), process(12)),
            (id(14), process(3)),
            (id(15), process(5)),
        ]);
        let found = program.members(&later).0;
        assert_eq!(numbers(&found), members);
        assert_eq!(numbers(&program.strangers), strangers);
    }
}

/// The program starts another one when it is asked to end, and ends at once, before NUVO looks
/// again. Both are in a group that also holds a program of somebody else. A Mac still knows whose
/// child it was. On Linux NUVO leaves it alone and says so.
#[test]
fn a_child_left_behind_in_a_shared_group_is_ended_or_named() {
    leave_a_child_behind("sleep 60");
}

/// The child is still a copy of the program when that one ends, and becomes another one later.
#[test]
fn a_child_that_becomes_another_program_after_its_parent_is_ended_or_named() {
    leave_a_child_behind("{ sleep 0.2; exec sleep 60; }");
}

fn leave_a_child_behind(starts: &str) {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let (child, other) = (dir.path().join("child"), dir.path().join("other"));
    let mut fixture = Ending(
        Command::new("/bin/bash")
            .args(["-c", "(sleep 60 >/dev/null & echo $! > \"$1\"); shift; /bin/bash -c \"$@\" & wait; exec sleep 60 >/dev/null", "fixture"])
            .arg(&other)
            .args([
                &format!("trap '{starts} >/dev/null & echo $! > \"$1\"; exit' TERM; echo \"$$\"; while :; do sleep 0.05; done"),
                "fixture",
            ])
            .arg(&child)
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = line.trim().parse().unwrap();
    let id = Pid::from_raw(pid).unwrap();
    let look = || platform::full(Instant::now() + STOP_LIMIT, &AtomicBool::new(false)).unwrap();
    let tree = look();
    assert_eq!(tree[&id].group, Some(Pid::from_child(&fixture.0)));
    let mut left = Left {
        name: "fixture program".into(),
        pid,
        started: tree[&id].started.clone(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    let stopped = left.stop();
    let number = |file| -> Pid {
        let text = std::fs::read_to_string(file).unwrap();
        Pid::from_raw(text.trim().parse().unwrap()).unwrap()
    };
    let tree = look();
    let child = number(child);
    let runs = tree.get(&child).is_some_and(|process| !process.zombie);
    if cfg!(target_os = "macos") {
        assert!(!runs, "its child still runs, {stopped:?}");
        assert_eq!(stopped, Ok(true));
    } else {
        assert!(runs);
        let said = stopped.unwrap_err();
        let child = child.as_raw_nonzero();
        assert!(said.contains(&format!("(process {child})")), "{said}");
        assert!(said.ends_with(", which NUVO left running."), "{said}");
    }
    let other = &tree[&number(other)];
    assert!(!other.zombie && !other.stopped);
}

#[test]
fn stopping_a_program_returns_when_it_ends_on_term() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    for (trap, description) in [
        ("exit", "ends at once"),
        ("sleep 0.5; exit", "ends after 0.5 s"),
        ("", "does not end by itself"),
    ] {
        let mut child = Ending(
            Command::new("/bin/bash")
                .args([
                    "-c",
                    "trap \"$1\" TERM; echo ready; while :; do read -r -t 1 line; done",
                    "fixture",
                    trap,
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(child.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), "ready");
        let mut left = Left::of(&child.0, "fixture program");
        let start = Instant::now();
        assert_eq!(left.stop(), Ok(true));
        let elapsed = start.elapsed();
        println!("{description}: {elapsed:?}");
        if !trap.is_empty() {
            assert!(elapsed < TERM_TIME, "{description}: {elapsed:?}");
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_process_that_is_just_ending_has_no_group() {
    let line = |parent, group| {
        format!("42 (a (b) c) X {parent} {group} {group} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 777 0")
    };
    let ending = linux::parse_stat(&line("0", "-1")).unwrap();
    assert!(ending.zombie);
    assert!(ending.parent.is_none() && ending.group.is_none() && ending.session.is_none());
    let live = linux::parse_stat(&line("41", "42")).unwrap();
    assert_eq!(
        (live.parent, live.group),
        (Pid::from_raw(41), Pid::from_raw(42))
    );
    assert_eq!(
        (live.started.as_str(), live.name.as_str()),
        ("777", "a (b) c")
    );
}

#[test]
fn ps_accepts_a_zombie_without_a_start_time() {
    let live = "42 1 42 S Mon Nov  2 12:34:56 2026 sleep";
    let zombie = "43 42 42 Z (sleep)";
    let table = ps::parse(&format!("{live}\n{zombie}"), None).unwrap();
    let process = &table[&Pid::from_raw(42).unwrap()];
    assert_eq!(process.started, "Mon Nov 2 12:34:56 2026");
    assert_eq!(
        ps::started(&process.started).as_deref(),
        Some("2026-11-02T12:34:56Z")
    );
    assert_eq!(process.name, "sleep");
    assert!(!process.zombie);
    assert!(
        table
            .get(&Pid::from_raw(43).unwrap())
            .is_none_or(|p| p.zombie)
    );
    assert!(ps::parse(&format!("{live}\n43 42 42 S (sleep)"), None).is_none());
    assert!(ps::parse("43 42 42 S - a name with spaces", None).is_none());

    let known = Table::from([(Pid::from_raw(43).unwrap(), Process::default())]);
    assert!(ps::parse("43 Z", Some(&known)).is_some());
    assert!(ps::parse("43 S", Some(&known)).is_none());
}

#[test]
fn a_failed_look_cannot_report_that_the_program_ended() {
    use crate::{client::Client, left::Background};

    let child = sleeper();
    let left = Left::of(&child.0, "fixture program");
    let id = left.id();
    let client = Client::new(Box::new(std::io::sink()));
    let background = Background::default();
    background.add(&client, "fixture", vec![left]);
    PS_FAIL.set(true);
    let reply = background.stop(&client, "fixture", &id, None);
    PS_FAIL.set(false);
    let reply = reply.unwrap();
    assert!(reply["result"].is_null());
    assert_eq!(
        reply["error"],
        "NUVO could not see whether the program ended."
    );
}

#[test]
fn a_reused_number_receives_no_signal() {
    let id = Pid::from_raw(42).unwrap();
    let left = Left {
        name: "fixture".into(),
        pid: 42,
        started: "old".into(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    let another = || Process {
        started: "new".into(),
        group: Some(id),
        ..Process::default()
    };
    assert_eq!(
        left.stop_with(
            |_, _| Some(Table::from([(id, another())])),
            |_, _| -> Option<fn(Signal) -> SignalResult<()>> { panic!("signaled another program") },
            cfg!(target_os = "linux"),
        )
        .0,
        Ok(false)
    );
}

fn stop_fixture() -> (Left, Pid) {
    let pid = Pid::from_raw(42).unwrap();
    let left = Left {
        name: "fixture".into(),
        pid: 42,
        started: "start".into(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    (left, pid)
}

#[test]
fn a_stop_needs_a_stable_freeze_unless_the_program_exits_before_kill() {
    use std::cell::Cell;

    for exits in [false, true] {
        let (left, pid) = stop_fixture();
        let signal_end = Cell::new(None);
        let freeze_looks = Cell::new(0);
        let stopped = Cell::new(false);
        let killed = Cell::new(false);
        let (result, _) = left.stop_with(
            |end, _| {
                let initial = signal_end.get().unwrap_or(end);
                signal_end.set(Some(initial));
                if end == initial - super::super::POLL {
                    freeze_looks.set(freeze_looks.get() + 1);
                }
                if killed.get() || exits && stopped.get() {
                    return Some(Table::new());
                }
                Some(Table::from([(
                    pid,
                    Process {
                        started: left.started.clone(),
                        stopped: stopped.get(),
                        ..Process::default()
                    },
                )]))
            },
            |_, _| {
                Some(|how| match how {
                    Signal::STOP if freeze_looks.get() < FREEZE_LOOKS_ON_MAC => Err(Errno::PERM),
                    Signal::STOP => {
                        stopped.set(true);
                        Ok(())
                    }
                    Signal::KILL => {
                        killed.set(true);
                        Ok(())
                    }
                    Signal::CONT => panic!("the frozen process was gone"),
                    _ => Ok(()),
                })
            },
            false,
        );
        assert!(stopped.get());
        assert_eq!(killed.get(), !exits);
        assert_eq!(
            result,
            if exits {
                Ok(true)
            } else {
                Err("NUVO could not see whether the program ended.".into())
            },
        );
    }
}

#[test]
fn a_large_freeze_bounds_live_handles_and_reaches_every_process() {
    use std::cell::Cell;

    struct Handle<'a>(&'a Cell<usize>);
    impl Drop for Handle<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    let (left, root) = stop_fixture();
    let tree: Table = (left.pid..left.pid + 1500)
        .map(|raw| {
            let id = Pid::from_raw(raw).unwrap();
            (
                id,
                Process {
                    parent: (id != root).then_some(root),
                    started: left.started.clone(),
                    ..Process::default()
                },
            )
        })
        .collect();
    let stopped = Cell::new(0);
    let killed = Cell::new(0);
    let resumed = Cell::new(0);
    let live = Cell::new(0);
    let peak = Cell::new(0);
    let (result, _) = left.stop_with(
        |_, _| {
            let mut tree = tree.clone();
            if stopped.get() == tree.len() {
                tree.values_mut().for_each(|process| process.stopped = true);
            }
            Some(tree)
        },
        |_, _| {
            live.set(live.get() + 1);
            peak.set(peak.get().max(live.get()));
            let handle = Handle(&live);
            let (stopped, killed, resumed) = (&stopped, &killed, &resumed);
            Some(move |how| {
                let _keep_open = &handle;
                match how {
                    Signal::STOP => stopped.set(stopped.get() + 1),
                    Signal::KILL => {
                        killed.set(killed.get() + 1);
                        return Err(Errno::PERM);
                    }
                    Signal::CONT => resumed.set(resumed.get() + 1),
                    _ => {}
                }
                Ok(())
            })
        },
        true,
    );
    assert!(result.unwrap_err().starts_with("NUVO could not stop"));
    assert_eq!(
        (stopped.get(), killed.get(), resumed.get()),
        (1500, 1500, 1500)
    );
    assert_eq!(live.get(), 0);
    assert!(peak.get() <= 65, "opened {} handles at once", peak.get());
}

#[test]
fn a_successful_look_forgets_frozen_processes_that_are_missing_or_zombies() {
    let (left, pid) = stop_fixture();
    for tree in [
        Table::new(),
        Table::from([(
            pid,
            Process {
                started: left.started.clone(),
                zombie: true,
                ..Process::default()
            },
        )]),
    ] {
        let old = Process {
            started: left.started.clone(),
            ..Process::default()
        };
        let send: fn(Signal) -> SignalResult<()> = |_| panic!("the frozen process was gone");
        let mut frozen = HashMap::from([(pid, (old, Some(send)))]);
        let mut failures = Table::new();
        let mut aim = |_, _: &str| panic!("the reused number received CONT");
        resume_reused(&tree, &mut frozen, &mut aim, &mut failures, false);
        assert!(frozen.is_empty());
        let replacement = Process {
            started: "new".into(),
            stopped: true,
            ..Process::default()
        };
        resume_reused(
            &Table::from([(pid, replacement)]),
            &mut frozen,
            &mut aim,
            &mut failures,
            false,
        );
        assert!(failures.is_empty());
    }
}

#[test]
fn a_mac_stop_retries_its_last_look_before_kill() {
    use std::cell::Cell;

    let (left, pid) = stop_fixture();
    let signal_end = Cell::new(None);
    let before_kill = Cell::new(0);
    let looks = Cell::new(0);
    let checks = Cell::new(0);
    let killed = Cell::new(false);
    let (result, _) = left.stop_with(
        |end, _| {
            looks.set(looks.get() + 1);
            if let Some(initial) = signal_end.get() {
                if end == initial {
                    before_kill.set(before_kill.get() + 1);
                    if before_kill.get() == 1 {
                        return None;
                    }
                } else if end > initial {
                    checks.set(checks.get() + 1);
                    if checks.get() == 1 {
                        return None;
                    }
                    if killed.get() {
                        return Some(Table::new());
                    }
                }
            } else {
                signal_end.set(Some(end));
            }
            Some(Table::from([(
                pid,
                Process {
                    started: left.started.clone(),
                    ..Process::default()
                },
            )]))
        },
        |_, _| {
            Some(|how| match how {
                Signal::STOP => Err(Errno::PERM),
                Signal::KILL => {
                    killed.set(true);
                    Ok(())
                }
                _ => Ok(()),
            })
        },
        false,
    );
    assert!(killed.get());
    assert_eq!(result, Ok(true));
    assert_eq!(before_kill.get(), 2);
    assert_eq!(checks.get(), 2);
    assert!(looks.get() <= 14);
}

#[test]
fn a_refused_kill_of_an_unfrozen_process_is_reported() {
    use std::cell::Cell;

    let (left, pid) = stop_fixture();
    for error in [Errno::SRCH, Errno::PERM] {
        let killed = Cell::new(false);
        let (result, _) = left.stop_with(
            |_, _| {
                let process = Process {
                    started: left.started.clone(),
                    name: left.name.clone(),
                    stopped: true,
                    ..Process::default()
                };
                Some(
                    (!killed.get())
                        .then_some((pid, process))
                        .into_iter()
                        .collect(),
                )
            },
            |_, _| {
                Some(|how| match how {
                    Signal::KILL => {
                        killed.set(true);
                        Err(error)
                    }
                    Signal::TERM => Ok(()),
                    _ => panic!("NUVO did not freeze this process"),
                })
            },
            cfg!(target_os = "linux"),
        );
        assert!(killed.get());
        assert_eq!(
            result,
            if error == Errno::SRCH {
                Ok(true)
            } else {
                Err("NUVO could not stop fixture (process 42).".into())
            },
        );
    }
}

#[test]
fn a_failed_freeze_look_is_retried_and_an_incomplete_freeze_is_reported() {
    use std::cell::Cell;

    for recover in [true, false] {
        let (left, pid) = stop_fixture();
        let signal = Cell::new(None);
        let failures = Cell::new(0);
        let stopped_looks = Cell::new(0);
        let deadline = Cell::new(None);
        let verified = Cell::new(false);
        let (result, _) = left.stop_with(
            |end, _| {
                let initial = deadline.get().unwrap_or(end);
                deadline.set(Some(initial));
                if end > initial {
                    verified.set(true);
                    return Some(Table::new());
                }
                let stopped = signal.get() == Some(Signal::STOP);
                if stopped && (!recover || failures.get() == 0) {
                    failures.set(failures.get() + 1);
                    return None;
                }
                if stopped {
                    stopped_looks.set(stopped_looks.get() + 1);
                }
                Some(Table::from([(
                    pid,
                    Process {
                        started: left.started.clone(),
                        stopped,
                        ..Process::default()
                    },
                )]))
            },
            |_, _| {
                Some(|how| {
                    signal.set(Some(how));
                    Ok(())
                })
            },
            cfg!(target_os = "linux"),
        );
        assert!(verified.get());
        if recover {
            assert_eq!(failures.get(), 1);
            assert!(stopped_looks.get() >= 2);
            assert_eq!(result, Ok(true));
        } else {
            assert!(failures.get() > 1);
            assert_eq!(
                result.as_ref().err().map(String::as_str),
                Some("NUVO could not see whether the program ended.")
            );
        }
    }
}

#[test]
fn a_failed_signal_to_a_frozen_process_is_reported_even_if_the_last_look_is_empty() {
    use std::cell::Cell;

    let (left, pid) = stop_fixture();
    let signal = Cell::new(None);
    for kill_error in [None, Some(Errno::PERM), Some(Errno::SRCH)] {
        signal.set(None);
        let (result, _) = left.stop_with(
            |_, _| {
                if signal.get() == Some(Signal::KILL) {
                    return Some(Table::new());
                }
                Some(Table::from([(
                    pid,
                    Process {
                        started: left.started.clone(),
                        stopped: signal.get() == Some(Signal::STOP),
                        name: left.name.clone(),
                        ..Process::default()
                    },
                )]))
            },
            |_, _| {
                // The descriptor table is full after STOP.
                (signal.get() != Some(Signal::STOP)).then_some(|how| {
                    signal.set(Some(how));
                    match how {
                        Signal::KILL => kill_error.map_or(Ok(()), Err),
                        Signal::CONT => Err(Errno::PERM),
                        _ => Ok(()),
                    }
                })
            },
            cfg!(target_os = "linux"),
        );
        if kill_error == Some(Errno::PERM) {
            assert_eq!(
                result,
                Err("NUVO could not stop fixture (process 42).".into())
            );
        } else {
            assert_eq!(result, Ok(true));
        }
        assert_eq!(signal.get(), Some(Signal::KILL));
    }
}

#[test]
fn a_slow_term_pass_leaves_time_for_verification() {
    use std::cell::Cell;

    let (left, pid) = stop_fixture();
    let deadline = Cell::new(None);
    let terms = Cell::new(0);
    let verified = Cell::new(false);
    let (result, _) = left.stop_with(
        |end, _| {
            if let Some(initial) = deadline.get() {
                assert!(end > initial);
                assert!(Instant::now() < end);
                verified.set(true);
                return Some(Table::new());
            }
            deadline.set(Some(end));
            Some(
                [pid, Pid::from_raw(43).unwrap()]
                    .into_iter()
                    .map(|id| {
                        (
                            id,
                            Process {
                                parent: (id != pid).then_some(pid),
                                started: left.started.clone(),
                                ..Process::default()
                            },
                        )
                    })
                    .collect(),
            )
        },
        |_, _| {
            Some(|how| {
                if how == Signal::TERM {
                    terms.set(terms.get() + 1);
                    let end = deadline.get().unwrap();
                    wait_until(end, end);
                }
                Ok(())
            })
        },
        cfg!(target_os = "linux"),
    );
    assert_eq!(result, Ok(true));
    assert!(verified.get());
    assert_eq!(terms.get(), 1);
}

#[test]
fn kill_order_keeps_children_ahead_of_their_recorded_parents() {
    let (left, root) = stop_fixture();
    let parent = Pid::from_raw(43).unwrap();
    let child = Pid::from_raw(44).unwrap();
    // The last look could see the child but could no longer read its parent.
    let targets = Table::from([(
        child,
        Process {
            parent: Some(parent),
            ..Process::default()
        },
    )]);
    let known = [root, parent, child]
        .map(|id| (id, left.started.clone()))
        .into();
    let order: Vec<_> = kill_order(&targets, &known, true, root, Instant::now() + STOP_LIMIT)
        .unwrap()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(order, [child, parent, root]);
}

#[test]
fn a_stop_names_five_survivors_and_resumes_every_one() {
    let (error, signals) = surviving_program(false);
    assert_eq!(
        error,
        "NUVO could not stop fixture 42 (process 42), fixture 43 (process 43), fixture 44 (process 44), fixture 45 (process 45), fixture 46 (process 46), 3 more."
    );
    for signals in signals.values() {
        assert_eq!(
            signals,
            &[Signal::TERM, Signal::STOP, Signal::KILL, Signal::CONT]
        );
    }
}

#[test]
fn a_failed_final_look_still_resumes_the_program() {
    let (error, signals) = surviving_program(true);
    assert_eq!(
        error,
        "NUVO could not see whether the program ended. NUVO could not stop fixture 42 (process 42), fixture 43 (process 43), fixture 44 (process 44), fixture 45 (process 45), fixture 46 (process 46), 2 more."
    );
    for signals in signals.values() {
        assert_eq!(signals.last(), Some(&Signal::CONT));
    }
}

fn surviving_program(fail_final_look: bool) -> (String, HashMap<Pid, Vec<Signal>>) {
    let left = Left {
        name: "fixture".into(),
        pid: 42,
        started: "start".into(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    let signals = std::cell::RefCell::new(
        (42..=48)
            .map(|id| (Pid::from_raw(id).unwrap(), Vec::new()))
            .collect::<HashMap<Pid, Vec<Signal>>>(),
    );
    let root = Pid::from_raw(left.pid).unwrap();
    let look = |_: Instant, _: &HashMap<Pid, String>| {
        let signals = signals.borrow();
        let after_kill = signals[&root].contains(&Signal::KILL);
        if fail_final_look && after_kill {
            return None;
        }
        let mut table: Table = signals
            .iter()
            .map(|(&id, log)| {
                (
                    id,
                    Process {
                        parent: (id != root).then_some(root),
                        group: Some(root),
                        started: left.started.clone(),
                        stopped: log.contains(&Signal::STOP) && !log.contains(&Signal::CONT),
                        name: format!("fixture {id}"),
                        ..Process::default()
                    },
                )
            })
            .collect();
        if after_kill {
            // Only a full look after KILL can find this child.
            table.insert(
                Pid::from_raw(49).unwrap(),
                Process {
                    group: Some(root),
                    started: "later".into(),
                    name: "fixture 49".into(),
                    ..Process::default()
                },
            );
        }
        Some(table)
    };
    let aim = |id, stamp: &str| {
        assert_eq!(stamp, left.started);
        let signals = &signals;
        Some(move |signal| {
            signals.borrow_mut().get_mut(&id).unwrap().push(signal);
            match signal {
                Signal::KILL => Err(Errno::PERM),
                _ => Ok(()),
            }
        })
    };
    let error = left
        .stop_with(look, aim, cfg!(target_os = "linux"))
        .0
        .unwrap_err();
    (error, signals.into_inner())
}

#[test]
fn stopping_a_program_leaves_unrelated_processes_running() {
    use std::{io::BufRead, io::BufReader, process::Stdio, sync::Barrier};

    let unrelated = sleeper();
    let group = Pid::from_child(&unrelated.0).as_raw_nonzero().get();
    let mut child = Command::new("/bin/bash")
        .args(["-c", "trap '' TERM; echo ready; exec sleep 60"])
        .stdout(Stdio::piped())
        .process_group(group)
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let mut left = Left::of(&child, "fixture");
    let start = Barrier::new(2);
    let (stopped, mut started_together) = std::thread::scope(|scope| {
        let other = scope.spawn(|| {
            start.wait();
            Command::new("sleep")
                .arg("60")
                .process_group(group)
                .spawn()
                .unwrap()
        });
        start.wait();
        (left.stop(), other.join().unwrap())
    });
    let full = platform::full(Instant::now() + STOP_LIMIT, &AtomicBool::new(false)).unwrap();
    for fixture in [&mut child, &mut started_together] {
        let _ = fixture.kill();
        let _ = fixture.wait();
    }
    assert_eq!(stopped, Ok(true));
    for fixture in [&unrelated.0, &started_together] {
        let process = &full[&Pid::from_child(fixture)];
        assert!(!process.stopped && !process.zombie);
    }
}

#[test]
fn stopping_a_parent_also_kills_a_child_that_ignores_term() {
    use std::io::{BufRead, BufReader};
    let mut child = Ending(
        Command::new("/bin/bash")
            .args([
                "-c",
                "bash -c 'trap \"\" TERM; echo ready; while :; do sleep 1; done' & wait",
            ])
            .stdout(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    BufReader::new(child.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let mut left = Left::of(&child.0, "test program");
    let root = Pid::from_child(&child.0);
    let tree = table(root, Instant::now() + STOP_LIMIT, &AtomicBool::new(false)).unwrap();
    let children: Vec<_> = descendants(&tree, root)
        .map(|(id, _)| Left {
            name: String::new(),
            pid: id.as_raw_nonzero().get(),
            started: tree[&id].started.clone(),
            #[cfg(target_os = "linux")]
            boot_id: None,
            known: HashMap::new(),
        })
        .collect();
    assert!(!children.is_empty());
    let stopped = left.stop();
    let still_running = Left::run(&children.iter().collect::<Vec<_>>());
    assert_eq!(stopped, Ok(true));
    assert!(!still_running.contains(&true));
}

#[test]
fn shell_preserves_an_unlisted_process_started_in_the_same_clock_tick() {
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let id = Pid::from_child(&child);
    let root = Pid::from_raw(std::process::id() as i32).unwrap();
    let end = Instant::now() + super::super::GIT_LIMIT;
    let cancel = AtomicBool::new(false);
    // Linux can leave out a child while another one of the same program ends, and the tests beside
    // this one start and end programs all the time.
    let seen = (0..20).find_map(|_| {
        let start = CommandStart::new(root, end, &cancel);
        let live = table(root, end, &cancel)?;
        let listed = start.before.as_ref()?.contains(&id) && live.contains_key(&id);
        listed.then_some((start, live))
    });
    child.kill().unwrap();
    child.wait().unwrap();
    let (mut start, live) = seen.expect("the child is never listed");
    start.stamp = platform::started(&live[&id].started);
    assert!(start.stamp.is_some());
    assert_eq!(start.current(&live, id), Some(false));
}

#[cfg(target_os = "linux")]
#[test]
fn stop_three_children_without_ps() {
    use std::io::{BufRead, BufReader, Write};

    let cancel = AtomicBool::new(false);
    let mut child = Command::new("/bin/bash")
        .args([
            "-c",
            "read -r line; sleep 60 & sleep 60 & sleep 60 & echo ready; wait; while read -r line; do :; done",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let root = Pid::from_child(&child);
    let end = Instant::now() + super::super::GIT_LIMIT;
    let start = CommandStart::new(root, end, &cancel);
    child.stdin.as_mut().unwrap().write_all(b"start\n").unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    let mut tree = table(root, end, &cancel).unwrap();
    let children: Vec<_> = descendants(&tree, root).map(|(id, _)| id).collect();
    assert_eq!(children.len(), 3);
    linux::NO_CHILDREN.set(true);
    let fallback = table(root, end, &cancel).unwrap();
    linux::NO_CHILDREN.set(false);
    for &id in &children {
        assert_eq!(tree[&id].started, fallback[&id].started);
        assert_eq!(tree[&id].parent, fallback[&id].parent);
    }
    tree.get_mut(&children[0]).unwrap().started.push('0');
    assert!(!signal(&tree, root, children[0], Signal::URG));
    tree.get_mut(&root).unwrap().started.push('0');
    assert!(!signal(&tree, root, root, Signal::URG));
    let count = std::fs::read_dir("/proc")
        .unwrap()
        .filter(|entry| {
            entry
                .as_ref()
                .is_ok_and(|e| e.file_name().to_string_lossy().parse::<u32>().is_ok())
        })
        .count();
    let calls = PS_CALLS.get();
    linux::OPENS.set(0);
    linux::DIR_OPENS.set(0);
    let stopping = Instant::now();
    let mut stopped = Interruption::start(
        root,
        false,
        &Jobs::default(),
        &start,
        stopping + super::super::GIT_LIMIT,
        &AtomicBool::new(false),
    )
    .unwrap();
    std::thread::sleep(super::super::TERM_GRACE);
    while !stopped.done(
        &Jobs::default(),
        &start,
        true,
        stopping + super::super::GIT_LIMIT,
        &cancel,
    ) {
        assert!(stopping.elapsed() < super::super::GIT_LIMIT);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    println!(
        "stop with {count} visible processes: {:?}; /proc files: {}; directories: {}; ps calls: {}",
        stopping.elapsed(),
        linux::OPENS.get() - linux::DIR_OPENS.get(),
        linux::DIR_OPENS.get(),
        PS_CALLS.get() - calls
    );
    child.kill().ok();
    child.wait().ok();
    assert_eq!(PS_CALLS.get(), calls);
}

#[cfg(target_os = "linux")]
#[test]
fn finds_children_started_by_another_thread() {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        started_tx.send(Pid::from_child(&child)).unwrap();
        stop_rx.recv().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    });
    let child = started_rx.recv().unwrap();
    let root = Pid::from_raw(std::process::id() as i32).unwrap();
    let tree = table(
        root,
        Instant::now() + super::super::GIT_LIMIT,
        &AtomicBool::new(false),
    )
    .unwrap();
    let found = descendants(&tree, root).any(|(id, _)| id == child);
    stop_tx.send(()).unwrap();
    thread.join().unwrap();
    assert!(found);
}

#[test]
fn descendants_of_five_thousand_processes() {
    let mut table = Table::new();
    for raw in 1..=5000 {
        table.insert(
            Pid::from_raw(raw).unwrap(),
            Process {
                parent: Pid::from_raw(raw - 1),
                zombie: raw == 2500,
                ..Process::default()
            },
        );
    }
    let start = Instant::now();
    let found: HashMap<_, _> = descendants(&table, Pid::from_raw(1).unwrap()).collect();
    println!("5,000 processes: {:?}", start.elapsed());
    assert_eq!(found.len(), 4998);
    assert_eq!(found.get(&Pid::from_raw(5000).unwrap()), Some(&4999));
    assert!(!found.contains_key(&Pid::from_raw(2500).unwrap()));
}

#[cfg(target_os = "linux")]
#[test]
fn a_command_of_a_small_system_has_its_own_name() {
    let small = b"/usr/bin/coreutils\0--coreutils-prog-shebang=sleep\0/usr/bin/sleep\x0097\0";
    assert_eq!(shown(small), "sleep 97");
    assert_eq!(shown(b"sleep\x0097\0"), "sleep 97");
    assert_eq!(shown(b"/bin/sh\0-c\0echo one\0"), "/bin/sh -c echo one");
}

/// Which of these still run. A process that has ended and only waits for its parent does not count.
fn alive(ids: &[&str]) -> Vec<String> {
    let found = Command::new("/bin/ps")
        .args(["-o", "pid=,state=", "-p", &ids.join(",")])
        .output()
        .unwrap();
    String::from_utf8_lossy(&found.stdout)
        .lines()
        .filter_map(|line| line.trim().split_once(char::is_whitespace))
        .filter(|(_, state)| !state.trim().starts_with('Z'))
        .map(|(id, _)| id.to_owned())
        .collect()
}

/// The program starts others just when its time to end by itself is over. Not too many: a Mac
/// allows 4,000 programs for each user, and several of these tests can run side by side.
#[test]
fn stopping_a_program_ends_what_it_starts_in_its_last_moment() {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("children");
    // Give the fixture a group for cleanup, with the program under test sharing that group.
    let mut fixture = Ending(Command::new("/bin/bash")
        .args(["-c", "/bin/bash -c \"$@\" & wait", "fixture"])
        .args(["trap 'sleep 1.85; for i in {1..300}; do sleep 47 & echo $! >> \"$1\"; done; wait' TERM; echo \"$$\"; while :; do sleep 0.1; done", "fixture"])
        .arg(&list)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap());
    let mut line = String::new();
    BufReader::new(fixture.0.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let pid = line.trim().parse().unwrap();
    let id = Pid::from_raw(pid).unwrap();
    let tree = table(id, Instant::now() + STOP_LIMIT, &AtomicBool::new(false)).unwrap();
    let mut left = Left {
        name: "fixture program".into(),
        pid,
        started: tree[&id].started.clone(),
        #[cfg(target_os = "linux")]
        boot_id: None,
        known: HashMap::new(),
    };
    let calls = PS_CALLS.get();
    let begin = Instant::now();
    let stopped = left.stop();
    let took = begin.elapsed();
    let stop_calls = PS_CALLS.get() - calls;
    std::thread::sleep(Duration::from_secs(2));
    let started = std::fs::read_to_string(&list).unwrap();
    let ids: Vec<_> = started.lines().collect();
    let running = alive(&ids);
    assert!(!ids.is_empty(), "the program started nothing");
    println!(
        "took {took:?}, {} of {} still run, {stopped:?}",
        running.len(),
        ids.len()
    );
    assert!(
        running.is_empty(),
        "{} of {} still run, {stopped:?}",
        running.len(),
        ids.len()
    );
    assert_eq!(stopped, Ok(true));
    assert!(stop_calls <= 10);
}
