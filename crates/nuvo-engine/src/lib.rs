// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Turn execution port.

pub trait TurnEngine {
    type Input;
    type Output;
    type Error;

    fn run_turn(
        &mut self,
        run_id: &str,
        turn_id: &str,
        input: Self::Input,
    ) -> Result<Self::Output, Self::Error>;
}

mod conversation;
mod gateway;
mod native;

pub use native::{
    EngineError, NativeEngine, RunInput, RunOutcome, RunStop, StopReason, StopRequest,
    recover_stopped_integrated, utc_now,
};

pub use nuvo_skills::{SkillRoot, SkillRootRef, SkillSource};
