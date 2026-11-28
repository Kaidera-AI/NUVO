// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{io::Read, time::Duration};

use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};

use crate::{HttpRequest, HttpResponse, MAX_BODY_BYTES, Refusal, Transport, WireFormat};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub struct HttpTransport {
    client: Client,
}

impl HttpTransport {
    pub fn new() -> Result<Self, Refusal> {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .http1_only()
            .connection_verbose(false)
            .connect_timeout(Duration::from_secs(10))
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| Refusal::Unavailable)?;
        Ok(Self { client })
    }
}

impl Transport for HttpTransport {
    fn post(&mut self, request: HttpRequest<'_>) -> Result<HttpResponse, Refusal> {
        let mut outgoing = self
            .client
            .post(request.destination.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json");
        if request.wire == WireFormat::AnthropicMessages {
            outgoing = outgoing.header("anthropic-version", "2023-06-01");
        }
        if let Some(credential) = request.credential {
            if request.destination.scheme() != "https" {
                return Err(Refusal::AuthorityMismatch);
            }
            let (name, value) = match request.wire {
                WireFormat::AnthropicMessages => (
                    reqwest::header::HeaderName::from_static("x-api-key"),
                    HeaderValue::from_str(credential),
                ),
                _ => (
                    AUTHORIZATION,
                    HeaderValue::from_str(&format!("Bearer {credential}")),
                ),
            };
            let mut value = value.map_err(|_| Refusal::CredentialUnavailable)?;
            value.set_sensitive(true);
            outgoing = outgoing.header(name, value);
        }

        let outgoing = outgoing.body(request.body.to_vec());
        let remaining = (request.remaining)()
            .filter(|duration| !duration.is_zero())
            .ok_or(Refusal::WindowExpired)?;
        let response = outgoing
            .timeout(remaining.min(REQUEST_TIMEOUT))
            .send()
            .map_err(|_| Refusal::Unavailable)?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        if (200..300).contains(&status) {
            response
                .take(MAX_BODY_BYTES as u64 + 1)
                .read_to_end(&mut body)
                .map_err(|_| Refusal::Unavailable)?;
            if body.len() > MAX_BODY_BYTES {
                return Err(Refusal::Protocol);
            }
        }
        Ok(HttpResponse { status, body })
    }
}
