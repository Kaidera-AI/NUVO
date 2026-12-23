// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    env,
    io::{BufRead, BufReader, Write},
    os::{fd::FromRawFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use nuvo_cli::rpc::Refusal;
use nuvo_journal::parse_unique;
use rustix::{
    io::{FdFlags, fcntl_setfd},
    net::{SocketType, sockopt::socket_type},
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[cfg(test)]
#[path = "credential_refusal.rs"]
mod credential_refusal;

const CONTROL_ENV: &str = "NUVO_KOS_CONTROL_FD";
const MAX_FRAME: usize = 256 * 1024;
const FIRST_CHECK: Duration = Duration::from_secs(1);
const MAX_FRESHNESS_MS: u64 = 5_000;

#[derive(Clone, Deserialize, PartialEq)]
pub(super) struct Binding {
    pub identity: Value,
    pub claim: Value,
    pub scope: Value,
    pub effective: Value,
    pub build: Value,
    pub input_sha256: String,
    pub launch_id: String,
}

#[derive(Deserialize)]
struct Permissions {
    start: bool,
    read_seal: bool,
}

#[cfg(feature = "engine-fixture")]
#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct StoppedSettlement {
    pub turn_id: String,
    pub stop_seq: u64,
    pub command_sha256: String,
    pub model_call_id: String,
    pub settlement: VerifiedResponse,
}

#[cfg(feature = "engine-fixture")]
#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct VerifiedResponse {
    pub elapsed_ms: u64,
    pub served_model: Value,
    pub usage: Value,
}

#[cfg(feature = "engine-fixture")]
type SettlementGrant = StoppedSettlement;
#[cfg(not(feature = "engine-fixture"))]
type SettlementGrant = serde::de::IgnoredAny;

#[derive(Deserialize)]
struct Grant {
    #[serde(flatten)]
    binding: Binding,
    claim_committed: bool,
    exclusive_round: bool,
    row_kind: String,
    status: String,
    permissions: Permissions,
    freshness_ms: u64,
    expires_utc: String,
    return_identity: Option<String>,
    read_seal: Option<Value>,
    settle_stopped: Option<SettlementGrant>,
}

pub(super) struct Observation {
    pub binding: Binding,
    pub start: bool,
    pub read_seal: bool,
    pub may_read_stop: bool,
    pub receipt_ref: Option<Value>,
    pub settle_stopped: Option<SettlementGrant>,
    pub valid_until: Instant,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    id: u64,
    admission: Grant,
}

pub(crate) struct Channel {
    stream: BufReader<UnixStream>,
    serial: u64,
    freshness: Duration,
    binding: Option<Binding>,
}

pub(super) fn missing() -> Refusal {
    Refusal::new("authority_missing", "admission")
}

impl Channel {
    pub fn inherited() -> Result<Option<Self>, Refusal> {
        let Some(raw) = env::var_os(CONTROL_ENV) else {
            return Ok(None);
        };
        let fd: i32 = raw
            .to_str()
            .and_then(|text| text.parse().ok())
            .filter(|fd| *fd > 2)
            .ok_or_else(missing)?;
        // Check the raw number before constructing a Rust descriptor. This
        // runs at process entry, before NUVO starts threads or opens files.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            return Err(missing());
        }
        // The launcher supplied the descriptor for NUVO to own.
        let socket = unsafe { UnixStream::from_raw_fd(fd) };
        // The address of the other end is refused for any socket that is not a connected Unix
        // one. A pair has no name, and macOS and Linux say that in different ways.
        if socket_type(&socket).map_err(|_| missing())? != SocketType::STREAM
            || socket.peer_addr().is_err()
        {
            return Err(missing());
        }
        fcntl_setfd(&socket, FdFlags::CLOEXEC).map_err(|_| missing())?;
        socket.set_nonblocking(false).map_err(|_| missing())?;
        Ok(Some(Self {
            stream: BufReader::new(socket),
            serial: 0,
            freshness: FIRST_CHECK,
            binding: None,
        }))
    }

    pub(super) fn observe(&mut self, phase: &str) -> Result<Observation, Refusal> {
        let started = Instant::now();
        let deadline = started + self.freshness;
        self.serial = self.serial.checked_add(1).ok_or_else(missing)?;
        let probe = json!({"id":self.serial,"phase":phase});
        self.stream
            .get_mut()
            .set_write_timeout(Some(self.freshness))
            .map_err(|_| missing())?;
        writeln!(self.stream.get_mut(), "{probe}").map_err(|_| missing())?;
        let frame = self.read_frame(deadline)?;
        let Reply {
            id,
            admission: grant,
        } = serde_json::from_value(parse_unique(&frame).ok_or_else(missing)?)
            .map_err(|_| missing())?;
        if id != self.serial
            || !grant.claim_committed
            || !grant.exclusive_round
            || grant.row_kind != "ACT"
            || !(1..=MAX_FRESHNESS_MS).contains(&grant.freshness_ms)
            || grant.binding.launch_id.is_empty()
            || self
                .binding
                .as_ref()
                .is_some_and(|prior| prior != &grant.binding)
        {
            return Err(missing());
        }
        let expires = OffsetDateTime::parse(&grant.expires_utc, &Rfc3339).map_err(|_| missing())?;
        let admitted_for =
            Duration::try_from(expires - OffsetDateTime::now_utc()).map_err(|_| missing())?;
        self.freshness = Duration::from_millis(grant.freshness_ms);
        let valid_until =
            (started + self.freshness).min(Instant::now() + admitted_for.min(self.freshness));
        if valid_until <= Instant::now() {
            return Err(missing());
        }
        let start = grant.status == "active" && grant.permissions.start;
        let read_seal = grant.permissions.read_seal
            && (grant.status == "active"
                || (grant.status == "returned"
                    && grant
                        .return_identity
                        .as_deref()
                        .is_some_and(|identity| !identity.is_empty())
                    && grant.read_seal.is_some()));
        let may_read_stop = phase == "interrupt"
            && (grant.status == "active"
                || (grant.status == "returned"
                    && grant
                        .return_identity
                        .as_deref()
                        .is_some_and(|identity| !identity.is_empty())));
        let settle_stopped = grant.settle_stopped.filter(|_| {
            matches!(phase, "resume" | "settle_stopped")
                && matches!(grant.status.as_str(), "active" | "held")
        });
        let permitted = if phase == "interrupt" {
            start || may_read_stop
        } else {
            start || read_seal || settle_stopped.is_some()
        };
        if !permitted {
            return Err(missing());
        }
        self.binding = Some(grant.binding.clone());
        Ok(Observation {
            binding: grant.binding,
            start,
            read_seal,
            may_read_stop,
            receipt_ref: grant.read_seal,
            settle_stopped,
            valid_until,
        })
    }

    fn read_frame(&mut self, deadline: Instant) -> Result<Vec<u8>, Refusal> {
        let mut result = Vec::new();
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(missing)?;
            self.stream
                .get_ref()
                .set_read_timeout(Some(remaining))
                .map_err(|_| missing())?;
            let buffer = self.stream.fill_buf().map_err(|_| missing())?;
            if buffer.is_empty() {
                return Err(missing());
            }
            let newline = buffer.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(buffer.len(), |position| position + 1);
            if count > MAX_FRAME - result.len() {
                return Err(missing());
            }
            result.extend_from_slice(&buffer[..count]);
            self.stream.consume(count);
            if newline.is_some() {
                return Ok(result);
            }
        }
    }
}
