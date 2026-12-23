// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A chat with NUVO: one model loop, a few tools, and the Agent Client
//! Protocol on standard input and output.

mod agent;
mod client;
mod compaction;
mod completions;
mod config;
mod cortex;
mod emx;
mod files;
mod guard;
mod lanes;
mod messages;
mod model;
mod options;
mod order;
mod overflow;
mod responses;
mod sandbox;
mod server;
mod shell;
mod store;
mod tools;
mod transport;

pub use config::Config;
pub use order::{Order, not_started as order_not_started};
pub use server::serve;
