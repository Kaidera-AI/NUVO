// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Dispatch and read provider requests while the ACP host remains responsive.

use std::{
    future::Future,
    net::ToSocketAddrs,
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering},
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
    chatgpt,
    client::{POLL, lock},
    config::{Format, Provider, SecretHeaders, private_ip},
    google, messages,
    model::{Access, RequestError, plain_word},
};

/// Some providers ask every program for its true name. An account may bring another one.
pub(crate) const NAME: &str = concat!("NUVO/", env!("CARGO_PKG_VERSION"));
/// A model on a small machine can take minutes before its first word.
pub(crate) const SILENCE: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 300 });
/// A private model gets this long to start its answer.
pub(crate) const FIRST_WORD: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 1800 });
/// As long as it sends signs of life, a model may think for longer than that.
pub(crate) const THINKING: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 1800 });
/// After this long without a first word the person reads why nothing happens.
pub(crate) const QUIET: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 45 });
/// The provider ended the answer in good order, and too early. It does not say why.
pub(crate) const BROKE_OFF: &str = "The answer broke off before its end. Try again.";
/// The line itself broke, as networks do.
pub(crate) const LINE_BROKE: &str =
    "The connection broke off before the end of the answer. Try again.";
/// How often a host with a line of its own reads how far a long call is.
pub(crate) const LIVE: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 3000 });
const MAX_LINE: usize = 8 * 1024 * 1024;
/// Far more than the longest answer of any model, with all its thinking. A server that never ends must not fill the memory.
const MAX_ANSWER: usize = (if cfg!(test) { 16 } else { 256 }) * 1024 * 1024;

pub(crate) fn private_provider(provider: &Provider) -> bool {
    if provider.url.scheme() == "http" {
        // HTTP connections use PrivateDns, which accepts only private addresses.
        return true;
    }
    provider.url.host_str().is_some_and(|host| {
        let host = host.trim_end_matches('.').trim_matches(['[', ']']);
        host.eq_ignore_ascii_case("localhost") || host.parse().is_ok_and(private_ip)
    })
}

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
    /// The tokens a minute that the provider named for this model; 0 when it named none.
    pub(crate) minute: Arc<AtomicUsize>,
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
    /// With the provider's number for the request, if it gives one.
    Accepted(Option<String>),
    Replaced,
    Line(String),
    Refused {
        status: u16,
        body: String,
        retry: Option<bool>,
        retry_after: Option<Duration>,
        request_id: Option<String>,
    },
    Broken(&'static str),
    Silent,
}

impl Inflight {
    /// Keep events that reached NUVO before the connection was stopped.
    pub(crate) fn queued_on_stop(&self) -> Option<Event> {
        self.connection.task.abort();
        self.events.try_recv().ok()
    }

    pub(crate) fn next(&self, cancel: &AtomicBool, patience: Duration) -> Option<Event> {
        let silent = Instant::now() + patience;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if self.connection.phase.load(Ordering::Acquire) == REPLACED {
                return Some(Event::Replaced);
            }
            let event = self
                .events
                .recv_timeout(POLL.min(silent.saturating_duration_since(Instant::now())));
            if self.connection.phase.load(Ordering::Acquire) == REPLACED {
                return Some(Event::Replaced);
            }
            match event {
                Ok(event) => return Some(event),
                Err(RecvTimeoutError::Disconnected) => {
                    return Some(Event::Broken(BROKE_OFF));
                }
                Err(RecvTimeoutError::Timeout) if Instant::now() >= silent => {
                    return Some(Event::Silent);
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

pub(crate) fn runtime() -> Option<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .ok()
        })
        .as_ref()
}

pub(crate) enum Request {
    Stream(Value),
    Ollama(&'static str, Option<Value>),
}

/// Submit the request under the same lock that replaces or disables accounts.
/// Awaiting the response happens outside the lock, so an in-flight request can finish.
pub(crate) fn start(
    access: &Access<'_>,
    request: impl FnOnce(&Provider) -> Result<Request, RequestError>,
) -> Result<(Provider, Inflight), RequestError> {
    let rt = runtime().ok_or("NUVO could not start its connection.")?;
    let _entered = rt.enter();
    let mut registry = access.accounts.read();
    let (provider, headers, account) = registry.resolve(access.selection)?;
    let headers = headers.clone();
    let account = account.to_owned();
    let phase = Arc::new(AtomicU8::new(CONNECTING));
    let mut client = Client::builder()
        .user_agent(NAME)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .connector_layer(TrackConnection(Arc::clone(&phase)))
        .connect_timeout(Duration::from_secs(10));
    if provider.url.scheme() == "http" {
        client = if headers.google().is_some() {
            client.no_proxy().dns_resolver2(LoopbackDns)
        } else {
            client.no_proxy().dns_resolver2(PrivateDns)
        };
    }
    let client = client
        .build()
        .map_err(|_| RequestError::connection(&registry, &provider))?;
    let google = headers.google().is_some();
    let mut request_headers = headers.request_headers();
    if provider.format == Format::Messages && !google {
        request_headers
            .entry(messages::VERSION_HEADER)
            .or_insert(reqwest::header::HeaderValue::from_static(messages::VERSION));
    }
    let request = match request(&provider)? {
        Request::Ollama(path, body) => {
            let mut url = provider.url.clone();
            let base = url
                .path()
                .strip_suffix("/v1/chat/completions")
                .filter(|_| url.scheme() == "http" && provider.format == Format::ChatCompletions)
                .ok_or("Not a local chat provider.")?;
            url.set_path(&format!("{base}{path}"));
            if let Some(body) = body {
                client
                    .post(url)
                    .headers(request_headers)
                    .header("content-type", "application/json")
                    .body(body.to_string())
            } else {
                client.get(url).headers(request_headers)
            }
        }
        Request::Stream(mut body) => {
            if google {
                google::body(provider.format, &mut body);
            } else if headers.chatgpt().is_some() {
                chatgpt::body(provider.format, &mut body);
            }
            client
                .post(provider.url.clone())
                .header("content-type", "application/json")
                .header("accept", "text/event-stream")
                .headers(request_headers)
                .body(body.to_string())
        }
    };
    let (sender, events) = mpsc::sync_channel(64);
    let signs_in = headers.clone();
    let owner = provider.account.clone();
    let minute = Arc::new(AtomicUsize::new(0));
    let named = Arc::clone(&minute);
    let job = rt.spawn(async move {
        let answer = match signed(request, &signs_in, &owner).await {
            Ok(answer) => answer,
            Err(event) => {
                publish(&sender, event).await;
                return;
            }
        };
        if let Ok(response) = &answer {
            named.store(tokens_a_minute(response.headers()), Ordering::Release);
        }
        match answer {
            Ok(response) if response.status().is_success() => {
                let request_id = request_id(response.headers());
                if publish(&sender, Event::Accepted(request_id)).await {
                    lines(response, &sender).await;
                }
            }
            Ok(mut response) => {
                let status = response.status().as_u16();
                if status == 401
                    && let Some(google) = signs_in.google()
                {
                    google.forget_token();
                }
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
                let request_id = request_id(response.headers());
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
                        request_id,
                    },
                )
                .await;
            }
            Err(error) => {
                let why = unreachable_because(&error).unwrap_or(if error.is_connect() {
                    "The provider could not be reached. Check the network and the address; a model on your own computer needs its server running."
                } else {
                    "The connection to the provider broke off. Try again."
                });
                publish(&sender, Event::Broken(why)).await;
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
            minute,
            _headers: headers,
        },
    ))
}

/// A proxy or a certificate that this computer does not take fails like any other connection:
/// only the libraries name it, in their own words, in one link of the error. The outer links carry
/// the address, so a word anywhere in the text proves nothing. The innermost reason counts.
pub(crate) fn unreachable_because(
    error: &(dyn std::error::Error + 'static),
) -> Option<&'static str> {
    let mut why = None;
    let mut link = Some(error);
    while let Some(error) = link {
        let text = error.to_string();
        let certificate = text
            .strip_prefix("invalid peer certificate: ")
            .unwrap_or_default();
        let starts = |words: &[&str]| words.iter().any(|word| certificate.starts_with(word));
        why = match text.as_str() {
            "tunnel error: proxy authorization required" => Some(
                "The proxy of your network asks for a name and a password. Write them into its address, in the proxy setting of your app or in HTTPS_PROXY: http://name:password@proxy:port",
            ),
            "tunnel error: unsuccessful" => Some(
                "The proxy of your network does not let NUVO through. Ask the person who looks after it to allow this address.",
            ),
            "tunnel error: failed to create underlying connection"
            | "SOCKS error: failed to create underlying connection" => Some(
                "The proxy of your network could not be reached. Check its address in the proxy setting of your app or in HTTPS_PROXY.",
            ),
            _ if starts(&["UnknownIssuer"]) => Some(
                "This computer does not trust the server's certificate. In a company network, ask for the company's certificate and add it to the certificates of this computer.",
            ),
            _ if starts(&[
                "Expired",
                "NotValidYet",
                "certificate expired",
                "certificate not valid yet",
            ]) =>
            {
                Some(
                    "The server's certificate is not valid at the time of this computer. Check its date and time.",
                )
            }
            _ => why,
        };
        link = error.source();
    }
    why
}

/// Send it with the token of the hour, if the account has a sign-in and no fixed key.
async fn signed(
    request: reqwest::RequestBuilder,
    account: &SecretHeaders,
    owner: &str,
) -> Result<reqwest::Result<Response>, Event> {
    if let Some(google) = account.google() {
        let token = google.token().await?;
        return Ok(request.bearer_auth(token).send().await);
    }
    let Some(plan) = account.chatgpt() else {
        return Ok(request.send().await);
    };
    let second = request.try_clone();
    let token = plan.token_of(owner).await?;
    let answer = request.bearer_auth(&token).send().await;
    match (second, &answer) {
        // The token ended before its time, and nothing was answered yet: once more with a new one.
        (Some(second), Ok(refused)) if refused.status() == 401 => {
            plan.refuse_token(token);
            let token = plan.token_of(owner).await?;
            Ok(second.bearer_auth(token).send().await)
        }
        _ => Ok(answer),
    }
}

/// The number under which the provider finds the request again: Azure, OpenAI, Anthropic, AWS.
fn request_id(headers: &reqwest::header::HeaderMap) -> Option<String> {
    [
        "apim-request-id",
        "x-request-id",
        "request-id",
        "x-amzn-requestid",
    ]
    .into_iter()
    .find_map(|name| headers.get(name)?.to_str().ok().filter(|id| plain_word(id)))
    .map(str::to_owned)
}

/// OpenAI and Azure name it. Anything but a plain number counts as none.
fn tokens_a_minute(headers: &reqwest::header::HeaderMap) -> usize {
    headers
        .get("x-ratelimit-limit-tokens")
        .and_then(|value| value.to_str().ok())
        .filter(|text| text.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|text| text.parse().ok())
        .unwrap_or(0)
}

pub(crate) struct PrivateDns;
pub(crate) struct LoopbackDns;

impl Resolve for PrivateDns {
    fn resolve(&self, name: Name) -> Resolving {
        resolve_private(name, false)
    }
}

impl Resolve for LoopbackDns {
    fn resolve(&self, name: Name) -> Resolving {
        resolve_private(name, true)
    }
}

fn resolve_private(name: Name, loopback: bool) -> Resolving {
    Box::pin(async move {
        let addrs =
            tokio::task::spawn_blocking(move || (name.as_str(), 0).to_socket_addrs()).await??;
        let mut private = addrs
            .filter(move |addr| {
                if loopback {
                    addr.ip().is_loopback()
                } else {
                    private_ip(addr.ip())
                }
            })
            .peekable();
        if private.peek().is_none() {
            return Err(std::io::Error::other(
                "The provider did not resolve to a private address.",
            )
            .into());
        }
        Ok(Box::new(private) as Addrs)
    })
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
    let (mut size, mut broke) = (0, false);
    while let Some(chunk) = response.chunk().await.unwrap_or_else(|_| {
        broke = true;
        None
    }) {
        size += chunk.len();
        if size > MAX_ANSWER {
            let why =
                "The answer had no end, so NUVO stopped it. Try again, or choose another model.";
            publish(sender, Event::Broken(why)).await;
            return;
        }
        for piece in chunk.split_inclusive(|byte| *byte == b'\n') {
            if line.len() + piece.len() > MAX_LINE {
                publish(sender, Event::Broken(crate::model::UNREADABLE)).await;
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
    if broke {
        publish(sender, Event::Broken(LINE_BROKE)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_number_is_a_limit_of_tokens() {
        for (value, expected) in [
            ("200000", 200_000),
            ("0", 0),
            ("", 0),
            ("+5", 0),
            ("-5", 0),
            ("2e5", 0),
            ("200000, 1", 0),
            ("99999999999999999999999", 0),
        ] {
            let mut headers = reqwest::header::HeaderMap::new();
            assert_eq!(tokens_a_minute(&headers), 0);
            headers.insert("x-ratelimit-limit-tokens", value.parse().unwrap());
            assert_eq!(tokens_a_minute(&headers), expected, "{value}");
        }
    }

    #[test]
    fn a_full_queue_keeps_the_pending_event() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        sender.send(Event::Accepted(None)).unwrap();
        let reader = rt.spawn(async move {
            assert!(matches!(receiver.try_recv(), Ok(Event::Accepted(_))));
            receiver
        });
        assert!(rt.block_on(publish(&sender, Event::Line("word".into()))));
        let receiver = rt.block_on(reader).unwrap();
        assert!(matches!(receiver.try_recv(), Ok(Event::Line(text)) if text == "word"));
    }

    #[test]
    fn a_closed_receiver_stops_publishing() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        assert!(!rt.block_on(publish(&sender, Event::Accepted(None))));
    }

    #[test]
    fn published_event_allows_the_response_to_continue() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (sender, receiver) = mpsc::sync_channel(1);
        assert!(rt.block_on(publish(&sender, Event::Accepted(None))));
        assert!(matches!(receiver.try_recv(), Ok(Event::Accepted(_))));
    }

    #[test]
    fn secure_localhost_with_a_final_dot_gets_the_private_wait() {
        let provider = Provider::new(
            Some("https://localhost./v1".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        assert!(private_provider(&provider));
    }

    #[test]
    fn secure_localhost_gets_the_private_first_word_wait() {
        let provider = Provider::new(
            Some("https://localhost/v1".into()),
            None,
            None,
            Some("model".into()),
            None,
        )
        .unwrap();
        assert!(private_provider(&provider));
    }

    #[test]
    fn a_certificate_the_computer_does_not_take_is_named() {
        let said = |reason: &str| {
            let inner = std::io::Error::other(format!("invalid peer certificate: {reason}"));
            unreachable_because(&std::io::Error::other(inner))
        };
        assert_eq!(
            said("UnknownIssuer"),
            Some(
                "This computer does not trust the server's certificate. In a company network, ask for the company's certificate and add it to the certificates of this computer."
            )
        );
        for reason in [
            "Expired",
            "certificate expired: verification time 5 (UNIX), but certificate is not valid after 4 (1 seconds ago)",
            "NotValidYet",
            "certificate not valid yet: verification time 4 (UNIX), but certificate is not valid before 5 (1 seconds in future)",
        ] {
            assert_eq!(
                said(reason),
                Some(
                    "The server's certificate is not valid at the time of this computer. Check its date and time."
                ),
                "{reason}"
            );
        }
        assert_eq!(said("BadSignature"), None);
        // Another server answered under this name: the clock is not the reason.
        assert_eq!(
            said(
                "certificate not valid for name \"a.example\"; certificate is only valid for b.example"
            ),
            None
        );
        assert_eq!(said("not valid for name \"Expired.example\""), None);
        // The library writes the address into the outer text.
        for text in [
            "Connection refused",
            "error sending request for url (https://a.example/invalid peer certificate: Expired)",
        ] {
            let error = std::io::Error::other(text);
            assert_eq!(unreachable_because(&error), None, "{text}");
        }
    }
}
