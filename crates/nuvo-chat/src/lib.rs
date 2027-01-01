// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A chat with NUVO: one model loop, a few tools, and the Agent Client
//! Protocol on standard input and output.

#![deny(clippy::disallowed_methods)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "test fixtures may start programs directly"
    )
)]

mod agent;
mod app_words;
mod auto;
mod big_delete;
mod calls;
mod chatgpt;
mod client;
mod command;
mod compaction;
mod completions;
mod config;
mod cortex;
mod council;
mod disk;
mod emx;
mod fault;
mod files;
mod fusion;
mod google;
mod guard;
mod hidden;
mod host;
mod lanes;
mod left;
mod mcp;
mod messages;
mod model;
mod ollama;
mod options;
mod order;
mod overflow;
mod pictures;
#[cfg(test)]
mod prefix;
pub mod process;
mod responses;
mod review;
mod sandbox;
mod second;
mod server;
mod shell;
mod skills;
#[cfg(test)]
#[path = "../../nuvo-cli/tests/support/small_disk.rs"]
mod small_disk;
#[cfg(test)]
mod stand_in;
mod stopped;
mod store;
mod tools;
mod transport;
mod twin;
mod written;

pub use chatgpt::sign_in as plan;
pub use command::command;
pub use config::{Config, take_key};
pub use mcp::end_mcp_when_left;
pub use order::{
    Order,
    answer::{Question, refused as question_refused},
    not_started as order_not_started,
};
#[cfg(target_os = "macos")]
pub use sandbox::end_box_when_left;
pub use server::serve;
