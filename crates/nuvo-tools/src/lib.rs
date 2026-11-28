// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! File-tool port. Implementations consume an authorization from the guard.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileOperation {
    Read,
    List,
    Grep,
    Write,
    Edit,
}

pub trait FileTools {
    type AuthorizedCall;
    type Output;
    type Error;

    fn invoke(&mut self, call: Self::AuthorizedCall) -> Result<Self::Output, Self::Error>;
}
