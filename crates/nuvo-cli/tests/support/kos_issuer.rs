// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{BufRead, BufReader, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver},
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

pub struct Issuer {
    policy: Arc<Mutex<Value>>,
    barrier: Arc<(Mutex<Option<&'static str>>, Condvar)>,
    probes: Receiver<Value>,
    stream: UnixStream,
}

impl Issuer {
    // The CI launcher passes a private socket to the child. No RPC field or
    // asserted local pathname can substitute for possession of that channel.
    pub fn open(policy: Value, pause_before: Option<&'static str>) -> (Self, UnixStream) {
        Self::open_scripted(policy, pause_before, |_, _| {})
    }

    pub fn open_scripted(
        policy: Value,
        pause_before: Option<&'static str>,
        mut before_reply: impl FnMut(&Value, &mut Value) + Send + 'static,
    ) -> (Self, UnixStream) {
        let (stream, child) = UnixStream::pair().unwrap();
        let mut replies = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let (observed, probes) = mpsc::channel();
        let policy = Arc::new(Mutex::new(policy));
        let issued = Arc::clone(&policy);
        let barrier = Arc::new((Mutex::new(pause_before), Condvar::new()));
        let waiting = Arc::clone(&barrier);
        thread::spawn(move || {
            loop {
                let mut line = String::new();
                if reader
                    .read_line(&mut line)
                    .ok()
                    .is_none_or(|bytes| bytes == 0)
                {
                    break;
                }
                let probe: Value = serde_json::from_str(&line).expect("authority probe is JSON");
                if observed.send(probe.clone()).is_err() {
                    break;
                }
                let (pause, released) = &*waiting;
                let phase = pause.lock().unwrap();
                if phase.is_some_and(|name| probe["phase"] == name) {
                    drop(released.wait_while(phase, |name| name.is_some()).unwrap());
                }
                let reply = {
                    let mut current = issued.lock().unwrap();
                    before_reply(&probe, &mut current);
                    json!({"id":probe["id"],"admission":current.clone()})
                };
                if writeln!(replies, "{reply}")
                    .and_then(|()| replies.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
        (
            Self {
                policy,
                barrier,
                probes,
                stream,
            },
            child,
        )
    }

    pub fn update(&self, edit: impl FnOnce(&mut Value)) {
        edit(&mut self.policy.lock().unwrap());
    }

    pub fn wait_for(&self, phase: &str, wait: Duration) {
        let deadline = std::time::Instant::now() + wait;
        loop {
            let probe = self
                .probes
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("child did not check authority at the requested boundary");
            if probe["phase"] == phase {
                return;
            }
        }
    }

    pub fn observed(&self, phase: &str) -> bool {
        self.probes.try_iter().any(|probe| probe["phase"] == phase)
    }

    pub fn release(&self) {
        let (pause, released) = &*self.barrier;
        *pause.lock().unwrap() = None;
        released.notify_all();
    }

    pub fn disconnect(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        self.release();
    }
}

impl Drop for Issuer {
    fn drop(&mut self) {
        self.disconnect();
    }
}
