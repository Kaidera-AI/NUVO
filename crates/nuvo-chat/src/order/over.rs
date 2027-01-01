// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! When the check stays red, another model starts the order over from the same files.

use std::{path::Path, sync::Arc};

use crate::{
    agent::Chat,
    client::log,
    config::Config,
    fusion::{
        keep::{self, Keep, Mark},
        partner::{go, reason, soon},
    },
    sandbox::{LOOK, OrderSecrets, Sandbox},
};

/// What the first model left when the second one began.
pub(super) struct First {
    files: Mark,
    pub answer: Option<String>,
}

/// NUVO's own copies of the files, before anybody works on them.
pub(super) fn keep(
    config: &Config,
    folder: &Path,
    private: Option<Arc<OrderSecrets>>,
) -> Result<Keep, String> {
    // An order with an account of its own reads nothing from NUVO's folder. The copies lie there.
    let home = if config.home.as_os_str().is_empty() {
        Config::folder()?
    } else {
        config.home.clone()
    };
    if let Some(line) = keep::recover(folder, &home) {
        log(&line);
    }
    Keep::begin_with_private(folder, &home, soon(), &go(), private)
}

/// Puts the files back as they were and gives the order to a new chat, which knows nothing of the
/// first one. When that is not possible, everything stays as the first model left it.
pub(super) fn start(
    chat: &mut Chat,
    config: &Config,
    answer: Option<String>,
) -> Result<First, String> {
    // The person may have copied a private file while the first model worked.
    if let Some(list) = chat.tools.sandbox().and_then(Sandbox::order_secrets) {
        chat.tools.observe_secrets()?;
        list.look(None, LOOK, &|| false)?;
    }
    let mut tools = chat.tools.beside()?;
    tools.own_end = false;
    let keep = chat
        .keep
        .as_mut()
        .ok_or("NUVO has no copies of the files.")?;
    let files = keep.mark(soon(), &go())?;
    let start = keep.start();
    keep.put_back(&start, soon(), &go())
        .map_err(|refused| config.accounts.redact(reason(&refused)))?;
    let mut next = Chat::order(config, tools);
    next.keep = chat.keep.take();
    next.private = chat.private.take();
    *chat = next;
    Ok(First { files, answer })
}

impl First {
    /// The second model's work did not pass either, so the files are again as the first one left them.
    pub(super) fn back(&self, keep: &mut Keep, config: &Config) -> Result<(), String> {
        keep.put_back(&self.files, soon(), &go())
            .map_err(|refused| config.accounts.redact(reason(&refused)))
    }
}
