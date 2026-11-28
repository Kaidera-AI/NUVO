// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Projection from committed events to a canonical receipt.

pub struct SealedReceipt {
    pub canonical_json: Vec<u8>,
    pub sha256: [u8; 32],
}

pub trait ReceiptProjector {
    type Error;

    fn seal(&self, committed_events: &[String]) -> Result<SealedReceipt, Self::Error>;
}
