// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Projection from committed events to a canonical receipt.

mod inputs;
mod project;
mod recovery;

use nuvo_journal::{JournalError, Writer, parse_unique, valid_receipt, validate_records};
use nuvo_secrets::{ExclusionFilter, FilterError, Sink};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub use project::has_unsettled_model_dispatch;
pub use recovery::{
    CommittedEvidence, EvidenceReader, IntegratedTerminal, PendingReturn, RecoveryError,
    reconcile_direct_return, recover_direct, recover_direct_in_window, recover_integrated,
};

pub struct SealedReceipt {
    pub canonical_json: Vec<u8>,
    pub sha256: [u8; 32],
    through_seq: u64,
}

impl SealedReceipt {
    pub fn through_seq(&self) -> u64 {
        self.through_seq
    }

    pub fn digest_hex(&self) -> String {
        use std::fmt::Write;
        let mut hex = String::with_capacity(64);
        for byte in self.sha256 {
            write!(hex, "{byte:02x}").expect("writing to a String");
        }
        hex
    }

    fn reference(&self) -> Value {
        json!({"receipt_sha256":self.digest_hex(),"through_seq":self.through_seq})
    }
}

pub trait ReceiptProjector {
    type Error;

    fn seal(&self, committed_events: &[String]) -> Result<SealedReceipt, Self::Error>;
}

pub struct CanonicalProjector<'a>(pub &'a ExclusionFilter);

impl ReceiptProjector for CanonicalProjector<'_> {
    type Error = ReceiptError;

    fn seal(&self, committed_events: &[String]) -> Result<SealedReceipt, Self::Error> {
        let events = committed_events
            .iter()
            .map(|line| {
                self.0.check_bytes(Sink::Journal, line.as_bytes())?;
                parse_unique(line.as_bytes()).ok_or(ReceiptError::Schema)
            })
            .collect::<Result<Vec<_>, _>>()?;
        validate_records(&events, self.0)?;
        project::project(&events, self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReceiptError {
    Journal(JournalError),
    Filter(FilterError),
    Schema,
    InputEvidence,
    ModelEvidence,
    SkillEvidence,
    TerminalEvidence,
    CanonicalJson,
    SealConflict,
}

impl From<JournalError> for ReceiptError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<FilterError> for ReceiptError {
    fn from(error: FilterError) -> Self {
        Self::Filter(error)
    }
}

/// Recover a committed terminal prefix and seal it once, or replay its exact
/// immutable receipt. The caller retains the run lease during the whole operation.
pub fn seal(writer: &mut Writer, timestamp: &str) -> Result<SealedReceipt, ReceiptError> {
    writer.ensure_healthy()?;
    let (expected, found_seal) = terminal_prefix(writer.events(), writer.filter())?;
    let existing = writer.read_receipt()?;
    if let Some(bytes) = existing {
        verify_bytes(&bytes, &expected, writer.filter())?;
        if !found_seal {
            writer.store_receipt(&bytes)?;
            writer.append_fact("nuvo", "receipt_sealed", timestamp, expected.reference())?;
        }
        return Ok(SealedReceipt {
            canonical_json: bytes,
            ..expected
        });
    }
    if found_seal {
        return Err(ReceiptError::SealConflict);
    }

    writer.store_receipt(&expected.canonical_json)?;
    writer.append_fact("nuvo", "receipt_sealed", timestamp, expected.reference())?;
    Ok(expected)
}

/// Verify existing receipt bytes and their committed seal without repairing storage.
pub fn verify_sealed_prefix(
    events: &[Value],
    bytes: &[u8],
    filter: &ExclusionFilter,
) -> Result<SealedReceipt, ReceiptError> {
    validate_records(events, filter)?;
    let (expected, found_seal) = terminal_prefix(events, filter)?;
    if !found_seal {
        return Err(ReceiptError::SealConflict);
    }
    verify_bytes(bytes, &expected, filter)?;
    Ok(expected)
}

fn terminal_prefix(
    events: &[Value],
    filter: &ExclusionFilter,
) -> Result<(SealedReceipt, bool), ReceiptError> {
    let terminal = events
        .iter()
        .position(|event| event["event"] == "run_terminal")
        .ok_or(ReceiptError::TerminalEvidence)?;
    let expected = project::project(&events[..=terminal], filter)?;
    let mut found_seal = false;
    for event in &events[terminal + 1..] {
        match event["event"].as_str() {
            Some("receipt_sealed") if !found_seal && event["data"] == expected.reference() => {
                found_seal = true;
            }
            Some("receipt_sealed") => return Err(ReceiptError::SealConflict),
            Some("return_intent" | "returned" | "reviewed") if !found_seal => {
                return Err(ReceiptError::SealConflict);
            }
            Some(
                "lease_acquired"
                | "run_status_changed"
                | "return_intent"
                | "returned"
                | "reviewed"
                | "rpc_command_recorded"
                | "rpc_command_acknowledged"
                | "rpc_command_disposition"
                | "rpc_command_replay_checked"
                | "capabilities_negotiated",
            ) => {}
            _ => return Err(ReceiptError::TerminalEvidence),
        }
    }

    Ok((expected, found_seal))
}

fn verify_bytes(
    bytes: &[u8],
    expected: &SealedReceipt,
    filter: &ExclusionFilter,
) -> Result<(), ReceiptError> {
    let value = parse_unique(bytes).ok_or(ReceiptError::SealConflict)?;
    filter.check_value(Sink::Receipt, &value)?;
    if bytes != expected.canonical_json
        || !valid_receipt(&value)
        || <[u8; 32]>::from(Sha256::digest(bytes)) != expected.sha256
    {
        return Err(ReceiptError::SealConflict);
    }
    Ok(())
}

/// Verify the proposed terminal prefix before committing the terminal fact.
/// A recovery reader still checks the prefix independently before sealing.
pub fn finish(
    writer: &mut Writer,
    timestamp: &str,
    outcome: &str,
    elapsed_ms: u64,
) -> Result<SealedReceipt, ReceiptError> {
    match finish_in_window(writer, timestamp, outcome, elapsed_ms, &|| true)? {
        FinishOutcome::Sealed(receipt) => Ok(receipt),
        _ => Err(ReceiptError::TerminalEvidence),
    }
}

pub enum FinishOutcome {
    Sealed(SealedReceipt),
    ExpiredBeforeTerminal,
    /// No completion can be emitted. A later recovery may seal the existing prefix.
    ExpiredAfterTerminal,
}

/// Finish only while the caller's admission remains open.
pub fn finish_in_window(
    writer: &mut Writer,
    timestamp: &str,
    outcome: &str,
    elapsed_ms: u64,
    within_window: &dyn Fn() -> bool,
) -> Result<FinishOutcome, ReceiptError> {
    if !within_window() {
        return Ok(FinishOutcome::ExpiredBeforeTerminal);
    }
    writer.ensure_healthy()?;
    if writer
        .events()
        .iter()
        .any(|record| record["event"] == "run_terminal")
    {
        return Err(ReceiptError::TerminalEvidence);
    }
    let data = json!({"outcome":outcome,"elapsed_ms":elapsed_ms});
    let mut proposed = writer.events().to_vec();
    proposed.push(json!({
        "schema_version":1,"seq":proposed.len() as u64 + 1,"timestamp":timestamp,
        "lease_generation":writer.generation(),"identity":writer.identity(),
        "actor":"nuvo","event":"run_terminal","data":data,
    }));
    validate_records(&proposed, writer.filter())?;
    project::project(&proposed, writer.filter())?;
    if !within_window() {
        return Ok(FinishOutcome::ExpiredBeforeTerminal);
    }
    writer.append_fact("nuvo", "run_terminal", timestamp, data)?;
    if !within_window() {
        return Ok(FinishOutcome::ExpiredAfterTerminal);
    }
    let receipt = seal(writer, timestamp)?;
    Ok(if within_window() {
        FinishOutcome::Sealed(receipt)
    } else {
        FinishOutcome::ExpiredAfterTerminal
    })
}
