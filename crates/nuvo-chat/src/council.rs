// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Four or more models argue about one question until nobody has an open objection, and it ends
//! in one document. The rules are kept by code, not by the models.

pub(crate) mod engine;
pub(crate) mod member;
pub(crate) mod read;
pub(crate) mod run;
pub(crate) mod text;
pub(crate) mod types;
pub(crate) mod wire;

#[cfg(test)]
mod whole;
