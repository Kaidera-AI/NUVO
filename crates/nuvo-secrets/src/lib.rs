// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Output filtering port for the trusted sinks.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sink {
    Journal,
    Rpc,
    ProviderError,
    Receipt,
}

pub trait SecretFilter {
    type Error;

    fn filter(&self, sink: Sink, bytes: &[u8]) -> Result<Vec<u8>, Self::Error>;
}
