// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Guard port for authorizing a scoped file operation.

pub trait Guard {
    type Request;
    type AuthorizedCall;
    type Refusal;

    fn authorize(&self, request: Self::Request) -> Result<Self::AuthorizedCall, Self::Refusal>;
}
