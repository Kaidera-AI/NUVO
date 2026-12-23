// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use nuvo_cli::rpc;
use nuvo_engine::{EngineError, NativeEngine, RunInput, RunStop, StopRequest};
use nuvo_journal::Writer;
use nuvo_provider::{ModelResponse, Provider, Refusal};
use nuvo_receipt::recover_integrated;
use serde_json::json;

use crate::control::ActiveTurn;

use super::{Job, Selection, SharedChannel, append, disposition, emit, park, projection};

pub(super) fn run(
    engine: &mut NativeEngine<impl Provider<Response = ModelResponse, Error = Refusal>>,
    job: Job,
    selection: Selection<'_>,
    channel: SharedChannel,
    connected: &AtomicBool,
) -> Writer {
    let Job {
        mut writer,
        binding,
        record,
        payload,
    } = job;
    let stop = Turn {
        mailbox: ActiveTurn::default(),
        channel,
        connected,
        binding: &binding,
        record: &record,
    };
    if !stop.granted("start_turn") {
        let _ = park(&mut writer);
        let _ = disposition(&mut writer, &record, Some("authority_missing"));
        return writer;
    }
    let params = &payload["params"];
    if let (Some(task_id), Some(task), Some(turn_id)) = (
        params["task_id"].as_str(),
        payload["input"].as_str(),
        params["turn_id"].as_str(),
    ) {
        let input = RunInput {
            task_id,
            task,
            turn_id,
            wire: selection.wire,
            provider: selection.provider,
            requested_model: selection.model,
            profile_sha256: selection.profile,
        };
        // A lost launcher closes dispatch, while the current writer retains
        // authority to record a stop or park the uncertain operation.
        let local_window = || Some(Duration::from_secs(120));
        if engine
            .run_controlled(&mut writer, input, selection.skill, &local_window, &stop)
            .is_err()
        {
            let _ = park(&mut writer);
            return writer;
        }
        if let Ok(now) = nuvo_engine::utc_now()
            && let Ok(terminal) = recover_integrated(&mut writer, &now)
            && let Ok(admission) = projection::admission(
                &binding,
                writer.events(),
                Some(terminal.receipt.canonical_json.clone()),
            )
            && let Ok(notification) = rpc::terminal_notification(&admission, &writer, &terminal)
        {
            let _ = emit(&notification);
        }
    }
    writer
}

struct Turn<'a> {
    mailbox: ActiveTurn,
    channel: SharedChannel,
    connected: &'a AtomicBool,
    binding: &'a super::Binding,
    record: &'a rpc::Record,
}

impl Turn<'_> {
    fn granted(&self, phase: &str) -> bool {
        self.connected.load(Ordering::Acquire)
            && self.channel.lock().is_ok_and(|mut channel| {
                channel.observe(phase).is_ok_and(|grant| {
                    grant.start
                        && grant.binding == *self.binding
                        && grant.valid_until > std::time::Instant::now()
                })
            })
    }

    fn authorized(&self, phase: &str) -> bool {
        self.mailbox.allows_dispatch() && self.granted(phase) && self.mailbox.allows_dispatch()
    }
}

impl RunStop for Turn<'_> {
    fn start(&self, writer: &Writer, turn: &str) -> Result<(), EngineError> {
        self.mailbox.start(writer, turn)
    }

    fn record_start(&self, writer: &mut Writer, turn: &str) -> Result<(), EngineError> {
        self.start(writer, turn)?;
        let seq = writer.events().last().ok_or(EngineError::Authority)?["seq"].clone();
        disposition(writer, self.record, None).map_err(|_| EngineError::Authority)?;
        let admission = projection::admission(self.binding, writer.events(), None)
            .map_err(|_| EngineError::Authority)?;
        let notification = rpc::lifecycle_notification(
            &admission,
            "turn/started",
            json!({
                "run_id": self.binding.identity["run_id"],
                "binding_generation": self.binding.identity["binding_generation"],
                "turn_id":turn,"seq":seq
            }),
            writer.filter(),
        )
        .map_err(|_| EngineError::Authority)?;
        emit(&notification).map_err(|_| EngineError::Authority)
    }

    fn before_model(
        &self,
        writer: &mut Writer,
        turn: &str,
        call: &str,
    ) -> Result<bool, EngineError> {
        if !self.authorized("dispatch_model") {
            return Ok(false);
        }
        append(
            writer,
            "nuvo",
            "model_dispatch_intent",
            json!({"turn_id":turn,"model_call_id":call}),
        )
        .map_err(|_| EngineError::Authority)?;
        Ok(true)
    }

    fn allows_dispatch(&self) -> bool {
        self.authorized("renew")
    }

    fn take_pending(&self, writer: &Writer) -> Result<Option<StopRequest>, EngineError> {
        self.mailbox.take_pending(writer)
    }

    fn finish(&self, writer: &Writer) -> Result<Option<StopRequest>, EngineError> {
        self.mailbox.finish(writer)
    }

    fn acknowledge(&self, sequence: u64) -> Result<(), EngineError> {
        self.mailbox.acknowledge(sequence)
    }
}
