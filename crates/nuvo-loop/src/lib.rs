// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Execution-mode dispatch port.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunMode {
    KosIntegrated,
    DirectCortex,
    Standalone,
}

pub trait WorkLoop {
    type Work;
    type Outcome;
    type Error;

    fn run_once(&mut self, mode: RunMode, work: Self::Work) -> Result<Self::Outcome, Self::Error>;
}

mod direct;

pub use direct::{
    DirectLoop, DirectRequest, LoopError, LoopOutcome, PreparedClaim, PreparedReturn, RunDriver,
};
