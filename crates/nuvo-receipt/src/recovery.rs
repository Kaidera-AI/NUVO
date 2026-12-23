// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use nuvo_journal::{JournalError, Writer, parse_unique, valid_rpc};
use nuvo_secrets::{FilterError, Sink};
use serde_json::{Value, json};

use crate::{ReceiptError, SealedReceipt, seal};

/// Historical committed proof from the scoped Cortex readback. Its binding
/// and author belong to the original return even after independent review.
#[derive(Clone)]
pub struct CommittedEvidence {
    pub row_id: String,
    pub run_id: String,
    pub author: String,
    pub round: u64,
    pub incarnation: u64,
    pub receipt_sha256: String,
    pub receipt_size: u64,
}

pub trait EvidenceReader {
    fn read_committed(&mut self, row_id: &str) -> Result<Option<CommittedEvidence>, RecoveryError>;
}

pub struct PendingReturn<'a> {
    pub row_id: &'a str,
    pub key: &'a str,
    pub recorded_at: &'a str,
    pub receipt: &'a SealedReceipt,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryError {
    Receipt(ReceiptError),
    Journal(JournalError),
    Filter(FilterError),
    Mode,
    MissingIntent,
    ClaimMismatch,
    ReadUnavailable,
    Unconfirmed,
    RpcProjection,
}

impl From<ReceiptError> for RecoveryError {
    fn from(error: ReceiptError) -> Self {
        Self::Receipt(error)
    }
}
impl From<JournalError> for RecoveryError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}
impl From<FilterError> for RecoveryError {
    fn from(error: FilterError) -> Self {
        Self::Filter(error)
    }
}

/// Recover direct-mode boundary (b). The only external capability here is a
/// read; absence, outage or a mismatching receipt/round leaves the run held.
pub fn recover_direct(
    writer: &mut Writer,
    timestamp: &str,
    cortex: &mut impl EvidenceReader,
) -> Result<SealedReceipt, RecoveryError> {
    recover_direct_in_window(writer, timestamp, cortex, &|| true)
}

/// Use the same run window for readback and the local confirmation.
pub fn recover_direct_in_window(
    writer: &mut Writer,
    timestamp: &str,
    cortex: &mut impl EvidenceReader,
    within_window: &dyn Fn() -> bool,
) -> Result<SealedReceipt, RecoveryError> {
    reconcile_direct_return(writer, timestamp, within_window, |intent| {
        cortex.read_committed(intent.row_id)
    })
}

/// Give the direct driver the original validated intent and sealed bytes. The
/// driver owns Cortex authority and must independently confirm any replay.
pub fn reconcile_direct_return(
    writer: &mut Writer,
    timestamp: &str,
    within_window: &dyn Fn() -> bool,
    reconcile: impl FnOnce(PendingReturn<'_>) -> Result<Option<CommittedEvidence>, RecoveryError>,
) -> Result<SealedReceipt, RecoveryError> {
    if !within_window() {
        return Err(RecoveryError::Unconfirmed);
    }
    if writer.identity()["mode"] != "direct-cortex" {
        return Err(RecoveryError::Mode);
    }
    let receipt = seal(writer, timestamp)?;
    let events = writer.events();
    let claim = unique(events, "claimed").ok_or(RecoveryError::ClaimMismatch)?;
    let intent = unique(events, "return_intent").ok_or(RecoveryError::MissingIntent)?;
    let seal_event = unique(events, "receipt_sealed").ok_or(RecoveryError::MissingIntent)?;
    let return_count = events
        .iter()
        .filter(|record| record["event"] == "returned")
        .count();
    let expected_ref = receipt.reference();
    if claim["actor"] != "nuvo"
        || intent["actor"] != "nuvo"
        || claim["seq"].as_u64() >= Some(receipt.through_seq())
        || intent["seq"].as_u64() <= seal_event["seq"].as_u64()
        || intent["data"]["claim"] != claim["data"]
        || intent["data"]["receipt"] != expected_ref
        || claim["data"]["claimant"] != writer.identity()["worker"]
        || return_count > 1
    {
        return Err(RecoveryError::ClaimMismatch);
    }

    let round = claim["data"]["cortex_round"]
        .as_u64()
        .ok_or(RecoveryError::ClaimMismatch)?;
    let incarnation = &claim["data"]["claim_incarnation"];
    let digest = receipt.digest_hex();
    if let Some(returned) = unique(events, "returned") {
        let matched = returned["actor"] == "nuvo"
            && returned["seq"].as_u64() > intent["seq"].as_u64()
            && returned["data"]["cortex_round"].as_u64() == Some(round)
            && &returned["data"]["claim_incarnation"] == incarnation
            && returned["data"]["receipt_sha256"] == digest;
        return if matched {
            Ok(receipt)
        } else {
            Err(RecoveryError::Unconfirmed)
        };
    }

    let row_id = writer.identity()["row_id"]
        .as_str()
        .ok_or(RecoveryError::ClaimMismatch)?;
    if !within_window() {
        return Err(RecoveryError::Unconfirmed);
    }
    let observed = reconcile(PendingReturn {
        row_id,
        key: intent["data"]["idempotency_key"]
            .as_str()
            .ok_or(RecoveryError::MissingIntent)?,
        recorded_at: intent["timestamp"]
            .as_str()
            .ok_or(RecoveryError::MissingIntent)?,
        receipt: &receipt,
    })?
    .ok_or(RecoveryError::Unconfirmed)?;
    if observed.row_id != row_id
        || writer.identity()["run_id"] != observed.run_id
        || claim["data"]["claimant"] != observed.author
        || incarnation.as_u64() != Some(observed.incarnation)
        || observed.round != round
        || observed.receipt_sha256 != digest
        || observed.receipt_size != receipt.canonical_json.len() as u64
    {
        return Err(RecoveryError::Unconfirmed);
    }
    if !within_window() {
        return Err(RecoveryError::Unconfirmed);
    }
    writer.append_fact(
        "nuvo",
        "returned",
        timestamp,
        json!({
            "cortex_round":round,"claim_incarnation":incarnation,"receipt_sha256":digest,
        }),
    )?;
    Ok(receipt)
}

pub struct IntegratedTerminal {
    pub outcome: String,
    pub receipt: SealedReceipt,
}

/// Recover integrated-mode boundary (b) for KOS. No Cortex port is available.
pub fn recover_integrated(
    writer: &mut Writer,
    timestamp: &str,
) -> Result<IntegratedTerminal, RecoveryError> {
    if writer.identity()["mode"] != "kos-integrated"
        || writer
            .events()
            .iter()
            .any(|event| event["event"] == "return_intent")
    {
        return Err(RecoveryError::Mode);
    }
    let receipt = seal(writer, timestamp)?;
    let value = parse_unique(&receipt.canonical_json).ok_or(RecoveryError::RpcProjection)?;
    let outcome = value["outcome"]
        .as_str()
        .ok_or(RecoveryError::RpcProjection)?
        .to_owned();
    Ok(IntegratedTerminal { outcome, receipt })
}

impl IntegratedTerminal {
    /// The RPC surface supplies its current terminal state projection. Check
    /// the binding and receipt against the recovered journal before encoding.
    pub fn encode_notification(
        &self,
        writer: &Writer,
        state: &Value,
    ) -> Result<Vec<u8>, RecoveryError> {
        writer.ensure_healthy()?;
        let receipt =
            parse_unique(&self.receipt.canonical_json).ok_or(RecoveryError::RpcProjection)?;
        let terminal =
            unique(writer.events(), "run_terminal").ok_or(RecoveryError::RpcProjection)?;
        let seal_event =
            unique(writer.events(), "receipt_sealed").ok_or(RecoveryError::RpcProjection)?;
        let terminal_seq = terminal["seq"]
            .as_u64()
            .ok_or(RecoveryError::RpcProjection)?;
        let last_turn = writer
            .events()
            .iter()
            .rev()
            .find(|record| {
                record["event"] == "turn_started"
                    && record["seq"].as_u64().is_some_and(|seq| seq < terminal_seq)
            })
            .ok_or(RecoveryError::RpcProjection)?;
        let turn_id = last_turn["data"]["turn_id"]
            .as_str()
            .ok_or(RecoveryError::RpcProjection)?;
        let next_turn_index = last_turn["data"]["turn_index"]
            .as_u64()
            .and_then(|index| index.checked_add(1))
            .ok_or(RecoveryError::RpcProjection)?;
        let binding = writer.identity();
        if binding["mode"] != "kos-integrated"
            || &receipt["identity"] != binding
            || &state["identity"] != binding
            || state["phase"] != "terminal"
            || state["outcome"] != self.outcome
            || state["receipt"] != self.receipt.reference()
            || seal_event["data"] != self.receipt.reference()
            || state["terminal_seq"] != terminal["seq"]
            || state["lease_generation"].as_u64() != Some(writer.generation())
            || state["last_seq"].as_u64() != Some(writer.events().len() as u64)
            || state["next_turn_index"].as_u64() != Some(next_turn_index)
            || terminal["data"]["outcome"] != self.outcome
            || !writer
                .read_receipt()?
                .is_some_and(|bytes| bytes == self.receipt.canonical_json)
        {
            return Err(RecoveryError::RpcProjection);
        }
        let message = json!({"jsonrpc":"2.0","method":"turn/completed","params":{
            "run_id":binding["run_id"],"binding_generation":binding["binding_generation"],
            "turn_id":turn_id,"seq":terminal_seq,"outcome":self.outcome,
            "state":state,"receipt":receipt,
        }});
        if !valid_rpc(&message) {
            return Err(RecoveryError::RpcProjection);
        }
        Ok(writer.filter().encode(Sink::Rpc, &message)?)
    }
}

fn unique<'a>(events: &'a [Value], kind: &str) -> Option<&'a Value> {
    let mut matches = events
        .iter()
        .filter(|record| record["event"].as_str() == Some(kind));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}
