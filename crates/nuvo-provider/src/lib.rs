// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Provider port and the three supported wire formats.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireFormat {
    OpenAiResponses,
    OpenAiChatCompletions,
    AnthropicMessages,
}

pub struct ModelRequest<'a> {
    pub wire: WireFormat,
    pub model: &'a str,
    pub input: &'a [u8],
}

pub trait Provider {
    type Response;
    type Error;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<Self::Response, Self::Error>;
}
