// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! The model that reads the project before the work and writes a plan for it.

use crate::{
    client::Client,
    config::Config,
    model::{Access, RequestError},
    store::Item,
};

use crate::second::Second;

/// A model that writes far more than it was asked for must not push the order out of sight.
pub(super) const LONGEST: usize = 16 * 1024;

const INSTRUCTION: &str = "You do not do this work and you change nothing. Another model will do it. Look at the project yourself; you may run commands. Answer with a plan of at most about 40 lines: what is there that matters (files with lines), the steps in order, how one sees that it is done, and what is easy to get wrong. If the order cannot be done without a decision of the person, end with one line that starts with \"QUESTION FOR THE LEAD:\". The project is read-only; only your private temporary folder may be written.";

pub(super) fn ask(
    config: &Config,
    client: &Client,
    second: Second<'_>,
    access: &Access<'_>,
    order: &str,
) -> Result<String, RequestError> {
    let plan = second
        .ask(
            config,
            client,
            access,
            INSTRUCTION,
            [Item::user(order.to_owned())],
        )
        .map_err(|mut error| {
            if !error.message.starts_with("The planner ") {
                error.message = format!("The planner could not be asked: {}", error.message);
            }
            error
        })?;
    if plan.trim().is_empty() {
        return Err("The planner answered nothing.".into());
    }
    Ok(plan)
}
