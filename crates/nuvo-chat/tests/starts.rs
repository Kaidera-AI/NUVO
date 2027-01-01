// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

#![cfg(target_os = "macos")]

use nuvo_chat::process::{SpawnLocked, pipe};
use std::{
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

#[test]
fn concurrent_starts_do_not_keep_another_childs_output_open() {
    use std::{
        io::{Read, Write},
        sync::{Arc, Barrier},
    };

    const WORKERS: usize = 4;
    const ROUNDS: usize = 24;
    let ready = Arc::new(Barrier::new(WORKERS + 1));
    let peers: Vec<_> = (0..WORKERS)
        .map(|_| {
            let ready = ready.clone();
            thread::spawn(move || {
                ready.wait();
                (0..ROUNDS)
                    .map(|_| {
                        Command::new("sh")
                            .args(["-c", "read -r line"])
                            .stdin(Stdio::piped())
                            .spawn_locked()
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();

    let (done, finished) = mpsc::channel();
    let reader = thread::spawn(move || {
        ready.wait();
        for _ in 0..ROUNDS {
            let (mut reader, writer) = pipe().unwrap();
            let mut child = Command::new("sh")
                .args(["-c", "printf ready"])
                .stdout(writer)
                .spawn_locked()
                .unwrap();
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"ready");
            assert!(child.wait().unwrap().success());
        }
        let _ = done.send(());
    });

    // Keep the other children alive until the reader has seen EOF.
    let result = finished.recv_timeout(Duration::from_secs(10));
    for peer in peers {
        for mut child in peer.join().unwrap() {
            writeln!(child.stdin.take().unwrap(), "done").unwrap();
            assert!(child.wait().unwrap().success());
        }
    }
    result.expect("output should end while the other children are still running");
    reader.join().unwrap();
}
