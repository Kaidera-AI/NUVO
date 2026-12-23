// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Journal storage and the writer fence.

pub trait Journal {
    type Error;

    /// Acquire a fresh generation for the named run.
    fn acquire_lease(&mut self, run_id: &str) -> Result<u64, Self::Error>;

    fn append(
        &mut self,
        run_id: &str,
        lease_generation: u64,
        event_json: &str,
    ) -> Result<u64, Self::Error>;

    fn read_committed(&self, run_id: &str) -> Result<Vec<String>, Self::Error>;
}

mod effect;
mod schema;
mod storage;

pub use effect::{EffectGate, EffectIntent, EffectObservation, EffectResult, confirmed_files};
pub use schema::{parse_unique, valid_receipt, valid_rpc};
pub use storage::{
    JournalError, Writer, read_receipt_evidence, read_run_records, read_synced_run_records,
    validate_records,
};
