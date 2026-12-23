// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Dispatch and read provider requests while the ACP host remains responsive.

use std::{
    future::Future,
    net::ToSocketAddrs,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use reqwest::{
    Client, Response,
    dns::{Addrs, Name, Resolve, Resolving},
};
use serde_json::Value;
use tower::{Layer, Service};

use crate::{
    client::{POLL, lock},
    config::{Format, Provider, SecretHeaders, private_ip},
    messages,
    model::{Access, RequestError},
};

/// A model on a small machine can take minutes before its first word.
const SILENCE: Duration = Duration::from_secs(300);
const MAX_LINE: usize = 8 * 1024 * 1024;

const CONNECTING: u8 = 0;
const CONNECTED: u8 = 1;
const REPLACED: u8 = 2;

pub(crate) struct Connection {
    phase: Arc<AtomicU8>,
    task: tokio::task::AbortHandle,
    ended: Mutex<Option<Receiver<()>>>,
}

impl Connection {
    /// Join only work whose connector has yet to return a usable connection.
    pub(crate) fn revoke_pending(&self) {
        if self
            .phase
            .compare_exchange(CONNECTING, REPLACED, Ordering::AcqRel, Ordering::Acquire)
            == Err(CONNECTED)
        {
            return;
        }
        self.task.abort();
        let mut ended = lock(&self.ended);
        if let Some(signal) = ended.take() {
            let _ = signal.recv();
        }
    }
}

pub(crate) struct Inflight {
    events: Receiver<Event>,
    connection: Arc<Connection>,
    _headers: SecretHeaders,
}

impl Drop for Inflight {
    fn drop(&mut self) {
        self.connection.revoke_pending();
        self.connection.task.abort();
    }
}

/// Marks a usable connection after TCP, TLS and any proxy handshake.
#[derive(Clone)]
struct TrackConnection(Arc<AtomicU8>);

impl<S> Layer<S> for TrackConnection {
    type Service = TrackedConnector<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TrackedConnector {
            inner,
            phase: Arc::clone(&self.0),
        }
    }
}

#[derive(Clone)]
struct TrackedConnector<S> {
    inner: S,
    phase: Arc<AtomicU8>,
}

impl<S, R> Service<R> for TrackedConnector<S>
where
    S: Service<R>,
    S::Future: Send + 'static,
    S::Error: From<std::io::Error>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<S::Response, S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: R) -> Self::Future {
        let connect = self.inner.call(request);
        let phase = Arc::clone(&self.phase);
        Box::pin(async move {
            let connection = connect.await?;
            if phase.compare_exchange(CONNECTING, CONNECTED, Ordering::AcqRel, Ordering::Acquire)
                == Err(REPLACED)
            {
                return Err(
                    std::io::Error::other("Provider account replaced while connecting.").into(),
                );
            }
            Ok(connection)
        })
    }
}

pub(crate) enum Event {
    Accepted,
    Replaced,
    Line(String),
    Refused {
        status: u16,
        body: String,
        retry: Option<bool>,
        retry_after: Option<Duration>,
    },
    Broken(String),
}

impl Inflight {
    pub(crate) fn next(&self, cancel: &AtomicBool) -> Option<Event> {
        let silent = Instant::now() + SILENCE;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if self.connection.phase.load(Ordering::Acquire) == REPLACED {
                return Some(Event::Replaced);
            }
            let event = self.events.recv_timeout(POLL);
            if self.connection.phase.load(Ordering::Acquire) == REPLACED {
                return Some(Event::Replaced);
            }
            match event {
                Ok(event) => return Some(event),
                Err(RecvTimeoutError::Disconnected) => {
                    return Some(Event::Broken("The answer ended too early.".into()));
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() > silent => {
                    return Some(Event::Broken("The provider went silent.".into()));
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Submit the request under the same lock that replaces or disables accounts.
/// Awaiting the response happens outside the lock, so an in-flight request can finish.
pub(crate) fn start(
    access: &Access<'_>,
    body: impl FnOnce(&Provider) -> Value,
) -> Result<(Provider, Inflight), RequestError> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, std::io::Error>> = OnceLock::new();
    let rt = RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
        })
        .as_ref()
        .map_err(|_| "NUVO could not start its connection.")?;
    let _entered = rt.enter();
    let mut registry = access.accounts.read();
    let (provider, headers, account) = registry.resolve(access.selection)?;
    let headers = headers.clone();
    let account = account.to_owned();
    let phase = Arc::new(AtomicU8::new(CONNECTING));
    let mut client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .connector_layer(TrackConnection(Arc::clone(&phase)))
        .connect_timeout(Duration::from_secs(10));
    if provider.url.scheme() == "http" {
        client = client.no_proxy().dns_resolver2(PrivateDns);
    } else if !provider.legacy {
        client = client.no_proxy();
    }
    let client = client
        .build()
        .map_err(|_| RequestError::connection(&registry, &provider))?;
    let mut request_headers = headers.request_headers();
    if provider.format == Format::Messages {
        request_headers
            .entry(messages::VERSION_HEADER)
            .or_insert(reqwest::header::HeaderValue::from_static(messages::VERSION));
    }
    let request = client
        .post(provider.url.clone())
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .headers(request_headers)
        .body(body(&provider).to_string());
    let (sender, events) = mpsc::sync_channel(64);
    let job = rt.spawn(async move {
        match request.send().await {
            Ok(response) if response.status().is_success() => {
                if publish(&sender, Event::Accepted).await {
                    lines(response, &sender).await;
                }
            }
            Ok(mut response) => {
                let status = response.status().as_u16();
                let retry = response
                    .headers()
                    .get("x-should-retry")
                    .and_then(|value| match value.as_bytes() {
                        b"true" => Some(true),
                        b"false" => Some(false),
                        _ => None,
                    });
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok()?.parse::<f64>().ok())
                    .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
                let mut body = Vec::new();
                let limit = 64 * 1024;
                while body.len() < limit {
                    let Ok(Some(chunk)) = response.chunk().await else {
                        break;
                    };
                    body.extend_from_slice(&chunk[..chunk.len().min(limit - body.len())]);
                }
                let body = String::from_utf8_lossy(&body).into_owned();
                publish(
                    &sender,
                    Event::Refused {
                        status,
                        body,
                        retry,
                        retry_after,
                    },
                )
                .await;
            }
            Err(error) => {
                let what = if error.is_connect() {
                    "reached"
                } else {
                    "used"
                };
                publish(
                    &sender,
                    Event::Broken(format!("The provider could not be {what}.")),
                )
                .await;
            }
        }
    });
    let task = job.abort_handle();
    let (finished, ended) = mpsc::channel();
    rt.spawn(async move {
        let _ = job.await;
        let _ = finished.send(());
    });
    let connection = Arc::new(Connection {
        phase,
        task,
        ended: Mutex::new(Some(ended)),
    });
    registry.track_connection(account, &connection);
    Ok((
        provider,
        Inflight {
            events,
            connection,
            _headers: headers,
        },
    ))
}

struct PrivateDns;

impl Resolve for PrivateDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs =
                tokio::task::spawn_blocking(move || (name.as_str(), 0).to_socket_addrs()).await??;
            let mut private = addrs.filter(|addr| private_ip(addr.ip())).peekable();
            if private.peek().is_none() {
                return Err(std::io::Error::other(
                    "The provider did not resolve to a private address.",
                )
                .into());
            }
            Ok(Box::new(private) as Addrs)
        })
    }
}

/// Keep the bounded queue without blocking a runtime worker when a turn stalls.
async fn publish(sender: &SyncSender<Event>, mut event: Event) -> bool {
    loop {
        match sender.try_send(event) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(pending)) => {
                event = pending;
                tokio::time::sleep(POLL).await;
            }
        }
    }
}

async fn lines(mut response: Response, sender: &SyncSender<Event>) {
    let mut line = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            if line.len() + piece.len() > MAX_LINE {
                publish(
                    sender,
                    Event::Broken("The provider sent an answer NUVO cannot read.".into()),
                )
                .await;
                return;
            }
            line.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                let text = String::from_utf8_lossy(&line);
                if !text.trim_end().is_empty()
                    && !publish(sender, Event::Line(text.trim_end().to_owned())).await
                {
                    return;
                }
                line.clear();
            }
        }
    }
    if !line.is_empty() {
        publish(
            sender,
            Event::Line(String::from_utf8_lossy(&line).trim_end().into()),
        )
        .await;
    }
}
