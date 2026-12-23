// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A provider client bound to one admitted slot and model.

mod catalogue;
mod http;
mod wire;

use std::time::Duration;

pub use reqwest::Url;
use serde::Deserialize;
use serde_json::Value;

pub use catalogue::Catalogue;
pub use http::HttpTransport;

const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub enum WireFormat {
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

impl WireFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiChatCompletions => "openai-chat-completions",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }
}

pub struct ModelRequest<'a> {
    pub wire: WireFormat,
    pub model: &'a str,
    /// UTF-8 JSON object containing the wire's input/messages and allowed options.
    /// The client adds the bound model and controls streaming and retention.
    pub input: &'a [u8],
    /// Read the remaining admission window at dispatch and while waiting.
    /// None closes the window and cancels the local wait for an in-flight response.
    pub remaining: &'a dyn Fn() -> Option<Duration>,
}

pub trait Provider {
    type Response;
    type Error;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<Self::Response, Self::Error>;

    /// Poll settlement on the original request after admission. The default
    /// preserves the ordinary wait semantics for other providers.
    fn respond_observed(
        &mut self,
        request: ModelRequest<'_>,
        _observe: &dyn Fn() -> Option<Duration>,
    ) -> Result<Self::Response, Self::Error> {
        self.respond(request)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    InvalidCatalogue,
    MissingSlot,
    AuthorityMismatch,
    WindowExpired,
    InvalidInput,
    CredentialUnavailable,
    ProviderAuth,
    RateLimited,
    Exhausted,
    Unavailable,
    /// The exchange ended without an authoritative response to the POST.
    TransportUncertain,
    /// Local response handling could not verify a provider outcome.
    ResponseUnverified,
    Protocol,
    /// The provider did not supply an exact served name safe for evidence.
    /// The engine must park before sealing a receipt or returning the run.
    UnrecordableServedModel,
}

impl Refusal {
    /// Code in the W0 provider-stage refusal envelope.
    pub const fn contract_code(self) -> &'static str {
        match self {
            Self::InvalidCatalogue | Self::InvalidInput => "invalid_input",
            Self::MissingSlot => "missing_provider",
            Self::AuthorityMismatch => "scope_mismatch",
            Self::WindowExpired => "work_held",
            Self::CredentialUnavailable => "credential_refused",
            Self::ProviderAuth => "provider_auth",
            Self::RateLimited => "provider_rate_limited",
            Self::Exhausted | Self::Unavailable | Self::TransportUncertain => {
                "provider_unavailable"
            }
            Self::Protocol | Self::ResponseUnverified | Self::UnrecordableServedModel => {
                "provider_protocol"
            }
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.contract_code())
    }
}

impl std::error::Error for Refusal {}

pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResponseDisposition {
    Final,
    Continue,
}

pub struct ModelResponse {
    pub wire: WireFormat,
    pub provider: String,
    pub served_model: String,
    pub usage: Usage,
    pub disposition: ResponseDisposition,
    /// Provider continuation for the engine. This payload is private.
    pub output: Value,
}

impl ModelResponse {
    /// Returns the exact observed name under the W0 served-model rule.
    /// The engine compares it with the filtered value and parks if evidence
    /// cannot preserve the name unmodified.
    pub fn receipt_model(&self) -> Option<&str> {
        is_model_id(&self.served_model).then_some(self.served_model.as_str())
    }
}

/// Resolves an opaque reference only for this slot and exact destination.
/// Implementations must check their own admission and destination binding.
pub trait CredentialResolver {
    fn resolve(&mut self, reference: &str, slot: &str, destination: &Url) -> Option<String>;
}

/// Deliberately has no Debug implementation. Body and authorization are private.
pub struct HttpRequest<'a> {
    pub destination: &'a Url,
    pub wire: WireFormat,
    pub body: &'a [u8],
    pub credential: Option<&'a str>,
    pub remaining: &'a dyn Fn() -> Option<Duration>,
}

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// The transport sends a single POST to the exact destination. It must not
/// follow redirects, replay the POST or log request/response contents.
pub trait Transport {
    fn post(&mut self, request: HttpRequest<'_>) -> Result<HttpResponse, Refusal>;

    fn post_observed(
        &mut self,
        request: HttpRequest<'_>,
        _observe: &dyn Fn() -> Option<Duration>,
    ) -> Result<HttpResponse, Refusal> {
        self.post(request)
    }
}

pub struct ProviderClient<'a, T, C> {
    slot: &'a catalogue::Slot,
    model: String,
    credential_reference: Option<&'a str>,
    transport: T,
    credentials: C,
}

impl<'a, T, C> ProviderClient<'a, T, C> {
    pub fn bind(
        catalogue: &'a Catalogue,
        slot: &str,
        model: &str,
        credential_reference: Option<&'a str>,
        transport: T,
        credentials: C,
    ) -> Result<Self, Refusal> {
        let slot = catalogue.slot(slot).ok_or(Refusal::MissingSlot)?;
        if !slot.models.contains(model) {
            return Err(Refusal::AuthorityMismatch);
        }
        if slot.needs_credential {
            if credential_reference.is_none_or(str::is_empty) {
                return Err(Refusal::CredentialUnavailable);
            }
        } else if credential_reference.is_some() {
            return Err(Refusal::AuthorityMismatch);
        }
        Ok(Self {
            slot,
            model: model.to_owned(),
            credential_reference,
            transport,
            credentials,
        })
    }
}

impl<T: Transport, C: CredentialResolver> Provider for ProviderClient<'_, T, C> {
    type Response = ModelResponse;
    type Error = Refusal;

    fn respond(&mut self, request: ModelRequest<'_>) -> Result<ModelResponse, Refusal> {
        let observe = request.remaining;
        self.respond_observed(request, observe)
    }

    fn respond_observed(
        &mut self,
        request: ModelRequest<'_>,
        observe: &dyn Fn() -> Option<Duration>,
    ) -> Result<ModelResponse, Refusal> {
        if request.wire != self.slot.wire || request.model != self.model {
            return Err(Refusal::AuthorityMismatch);
        }
        let remaining = request.remaining;
        let body = wire::encode(request)?;
        let credential = self
            .credential_reference
            .map(|reference| {
                self.credentials
                    .resolve(reference, &self.slot.id, &self.slot.destination)
                    .filter(|key| {
                        !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic())
                    })
                    .ok_or(Refusal::CredentialUnavailable)
            })
            .transpose()?;

        let response = self.transport.post_observed(
            HttpRequest {
                destination: &self.slot.destination,
                wire: self.slot.wire,
                body: &body,
                credential: credential.as_deref(),
                remaining,
            },
            observe,
        )?;
        wire::decode(response, self.slot, credential.as_deref())
    }
}

/// Chosen models use the catalogue grammar within the RPC and receipt limit.
pub fn is_chosen_model_id(value: &str) -> bool {
    value.len() <= 128 && is_catalogue_model_id(value)
}

fn is_catalogue_model_id(value: &str) -> bool {
    is_model_id(value)
        && value
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

fn is_contract_id(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte))
}

fn is_model_id(value: &str) -> bool {
    value.len() <= 256
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._:/-".contains(&byte))
}
