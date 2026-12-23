// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{future::Future, pin::pin, time::Duration};

use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, RequestBuilder};
use tokio::{runtime::Runtime, time::timeout};

use crate::{HttpRequest, HttpResponse, MAX_BODY_BYTES, Refusal, Transport, WireFormat};

// Keep the configured provider timeout when the admission window is longer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const WINDOW_POLL_INTERVAL: Duration = Duration::from_millis(25);

pub struct HttpTransport {
    client: Client,
    runtime: Runtime,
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Refusal::Unavailable)?;
        Ok(Self { client, runtime })
    }
}

impl Transport for HttpTransport {
    fn post(&mut self, request: HttpRequest<'_>) -> Result<HttpResponse, Refusal> {
        let observe = request.remaining;
        self.post_observed(request, observe)
    }

    fn post_observed(
        &mut self,
        request: HttpRequest<'_>,
        observe: &dyn Fn() -> Option<Duration>,
    ) -> Result<HttpResponse, Refusal> {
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
        self.runtime.block_on(wait_for_response(
            read_response(outgoing.timeout(remaining.min(REQUEST_TIMEOUT))),
            remaining,
            observe,
        ))
    }
}

async fn wait_for_response(
    response: impl Future<Output = Result<HttpResponse, Refusal>>,
    mut remaining: Duration,
    read_window: &dyn Fn() -> Option<Duration>,
) -> Result<HttpResponse, Refusal> {
    let mut response = pin!(response);
    loop {
        let ready = timeout(remaining.min(WINDOW_POLL_INTERVAL), &mut response).await;
        // Recheck even when the response became ready on the same poll. Dropping
        // a pending future ends NUVO's local wait; the provider may keep working.
        remaining = read_window()
            .filter(|duration| !duration.is_zero())
            .ok_or(Refusal::WindowExpired)?;
        if let Ok(result) = ready {
            return result;
        }
    }
}

async fn read_response(outgoing: RequestBuilder) -> Result<HttpResponse, Refusal> {
    let mut response = outgoing
        .send()
        .await
        .map_err(|_| Refusal::TransportUncertain)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    if (200..300).contains(&status) {
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Refusal::TransportUncertain)?
        {
            if chunk.len() > MAX_BODY_BYTES - body.len() {
                return Err(Refusal::ResponseUnverified);
            }
            body.extend_from_slice(&chunk);
        }
    }
    Ok(HttpResponse { status, body })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use tokio::time::{Instant, sleep};

    use super::*;

    #[test]
    fn revoke_drops_a_response_that_would_block_past_the_stop_deadline() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let revoked_at = Cell::new(None);
            let response = async {
                revoked_at.set(Some(Instant::now()));
                sleep(Duration::from_secs(61)).await;
                panic!("the revoked provider call was allowed to finish");
            };
            let result = wait_for_response(response, REQUEST_TIMEOUT, &|| {
                revoked_at.get().is_none().then_some(REQUEST_TIMEOUT)
            })
            .await;
            assert!(matches!(result, Err(Refusal::WindowExpired)));
            assert!(revoked_at.get().unwrap().elapsed() < Duration::from_secs(60));
        });
    }

    #[test]
    fn revoke_wins_when_the_provider_response_is_ready_in_the_same_poll() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
            let revoked = Cell::new(false);
            let response = async {
                revoked.set(true);
                Ok(HttpResponse {
                    status: 200,
                    body: b"late reply".to_vec(),
                })
            };
            let result = wait_for_response(response, REQUEST_TIMEOUT, &|| {
                (!revoked.get()).then_some(REQUEST_TIMEOUT)
            })
            .await;
            assert!(revoked.get());
            assert!(matches!(result, Err(Refusal::WindowExpired)));
        });
    }
}
