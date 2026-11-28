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
