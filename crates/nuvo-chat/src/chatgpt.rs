// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A person's own ChatGPT plan, through the door that OpenAI opened for open-source programs:
//! "Sign in with ChatGPT" (developers.openai.com/siwc). NUVO comes there under its own name.

mod record;
pub mod sign_in;

use std::{
    env, fmt,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};

use crate::{
    client::{POLL, lock},
    config::{Format, private_ip},
    transport::{Event, NAME, PrivateDns, unreachable_because},
};
use record::{Place, Record};

/// The short name of the plan, for apps and records.
pub(crate) const PLAN: &str = "chatgpt";
/// This door takes the tools of a program only in a group.
pub(crate) const GROUP: &str = "nuvo";
const OPENAI: &str = "https://auth.openai.com";
const MODELS: &str = "https://api.openai.com/v1";
/// For tests only: the address of somebody on this computer who plays OpenAI.
const STAND_IN: &str = "NUVO_PLAN_STAND_IN";
/// The right to use the plan. A person can sign in and not give it.
const USE_PLAN: &str = "chatgpt.tokens.use.direct";
/// Here a person sees what each program uses of the plan, and can limit it.
pub(crate) const USAGE: &str = "https://chatgpt.com/settings/usage";

/// NUVO's own codes, beside those of OpenAI.
const SIGNED_OUT: &str = "plan_signed_out";
const NOT_ALLOWED: &str = "plan_not_allowed";
const BROKEN_FILE: &str = "plan_file";
/// OpenAI's word for a registration that it does not know.
const NO_CLIENT: &str = "invalid_client";

/// Renewals under way in this program.
static RENEWING: AtomicUsize = AtomicUsize::new(0);

pub(crate) struct ChatGpt {
    place: Place,
    models: Url,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    /// What went with the last request.
    record: Option<Record>,
    /// OpenAI did not take this token, whatever its time says.
    refused: Option<String>,
}

impl fmt::Debug for ChatGpt {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

/// The addresses of whoever gave a sign-in: OpenAI, or a stand-in on this computer for tests.
struct Doors {
    issuer: String,
    stand_in: bool,
}

impl Doors {
    fn of(issuer: &str) -> Result<Self, String> {
        let stand_in = issuer != OPENAI;
        let here = |url: Url| {
            url.scheme() == "http"
                && url.path() == "/"
                && url
                    .host_str()
                    .and_then(|host| host.parse().ok())
                    .is_some_and(|ip: std::net::IpAddr| ip.is_loopback() && private_ip(ip))
        };
        // A file alone must not lead the tokens to another program of this computer.
        let wanted = cfg!(test)
            || env::var(STAND_IN)
                .is_ok_and(|address| address.trim_end_matches('/') == issuer.trim_end_matches('/'));
        if stand_in && !(wanted && Url::parse(issuer).is_ok_and(here)) {
            return Err("This ChatGPT sign-in does not come from OpenAI. Sign in again.".into());
        }
        Ok(Self {
            issuer: issuer.trim_end_matches('/').to_owned(),
            stand_in,
        })
    }

    fn at(&self, path: &str) -> String {
        format!("{}{path}", self.issuer)
    }

    fn models(&self) -> String {
        if self.stand_in {
            self.at("/v1")
        } else {
            MODELS.into()
        }
    }

    fn client(&self) -> Result<Client, reqwest::Error> {
        let mut client = Client::builder()
            .user_agent(NAME)
            .redirect(reqwest::redirect::Policy::none())
            // A kept connection may be closed by now, and a code or token works only once.
            .pool_max_idle_per_host(0)
            .timeout(Duration::from_secs(20));
        if self.stand_in {
            client = client.no_proxy().dns_resolver2(PrivateDns);
        }
        client.build()
    }
}

impl ChatGpt {
    /// The person may sign in later: only a request needs the file.
    pub(crate) fn new(data_home: Option<&Path>) -> Result<Self, String> {
        let place = Place::new(data_home)?;
        let record = place.read().unwrap_or_default();
        let issuer = record.as_ref().map_or(OPENAI, |record| &record.issuer);
        let models = Doors::of(issuer)?.models();
        Ok(Self {
            place,
            models: Url::parse(&models).map_err(|_| "The address of the plan is wrong.")?,
            // So that its tokens reach no text, also before the first request.
            held: Mutex::new(Held {
                record,
                refused: None,
            }),
        })
    }

    pub(crate) fn models(&self) -> &Url {
        &self.models
    }

    /// Where the tokens stand.
    pub(crate) fn folder(&self) -> &Path {
        self.place.folder()
    }

    /// Somebody is signed in and lets NUVO use the plan.
    pub(crate) fn ready(&self) -> bool {
        let record = self.place.read().ok().flatten();
        record.is_some_and(|record| record.signed_in() && record.allows(USE_PLAN))
    }

    pub(crate) fn token_texts(&self) -> Vec<String> {
        let held = lock(&self.held);
        let record = held.record.iter();
        record
            .flat_map(|record| [&record.access_token, &record.refresh_token])
            .filter(|token| !token.is_empty())
            .cloned()
            .collect()
    }

    /// Whose plan it is now. What one account sealed opens in no other.
    pub(crate) fn account(&self) -> String {
        let record = self.place.read().ok().flatten();
        record.map(|record| record.client_id).unwrap_or_default()
    }

    /// OpenAI did not take this token: the next one is new. Of several requests at the same time
    /// a later one may come back with a token that is replaced already.
    pub(crate) fn refuse_token(&self, token: String) {
        let mut held = lock(&self.held);
        let last = held.record.as_ref();
        if last.is_some_and(|record| record.access_token == token) {
            held.refused = Some(token);
        }
    }

    /// The token for a request that was written for `account`. The person may have signed in
    /// with another one meanwhile, and what one account sealed is not sent to the other.
    pub(crate) async fn token_of(&self, account: &str) -> Result<String, Event> {
        let record = self.renewed().await?;
        if record.client_id != account {
            return Err(own(
                BROKEN_FILE,
                "The ChatGPT account changed just now. Send the message again.".into(),
            ));
        }
        Ok(record.access_token)
    }

    /// The token of this hour, or a new one.
    pub(crate) async fn token(&self) -> Result<String, Event> {
        Ok(self.renewed().await?.access_token)
    }

    async fn renewed(&self) -> Result<Record, Event> {
        let refused = lock(&self.held).refused.clone();
        // The file counts, each time: the person may have signed out meanwhile, or changed the
        // account, in another window.
        let kept = self.place.read().ok().flatten().filter(|record| {
            record.fresh(now())
                && record.allows(USE_PLAN)
                && refused.as_ref() != Some(&record.access_token)
        });
        let record = if let Some(record) = kept {
            record
        } else {
            // Each renewal token works once. So a renewal goes to its end by itself, also when
            // the person presses Stop meanwhile: the new token would be lost with the answer.
            let going = Renewing::new();
            let place = self.place.clone();
            tokio::spawn(async move {
                let _going = going;
                current(place, refused).await
            })
            .await
            .map_err(|_| Event::Broken("The ChatGPT sign-in could not be renewed. Try again."))??
        };
        if Doors::of(&record.issuer).map(|doors| doors.models())
            != Ok(self.models.as_str().trim_end_matches('/').into())
        {
            return Err(own(
                BROKEN_FILE,
                "The sign-in changed. Open a new chat.".into(),
            ));
        }
        lock(&self.held).record = Some(record.clone());
        Ok(record)
    }
}

struct Renewing;

impl Renewing {
    fn new() -> Self {
        RENEWING.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Renewing {
    fn drop(&mut self) {
        RENEWING.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A program that ends now would lose a token that is on its way.
pub(crate) fn finish_renewals() {
    let end = Instant::now() + Duration::from_secs(20);
    while RENEWING.load(Ordering::Acquire) > 0 && Instant::now() < end {
        std::thread::sleep(POLL);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The sign-in as it stands in the file, renewed when it is time. Of several programs one renews.
async fn current(place: Place, refused: Option<String>) -> Result<Record, Event> {
    let file = |why: String| own(BROKEN_FILE, why);
    let opened = {
        let place = place.clone();
        tokio::task::spawn_blocking(move || Ok((place.lock()?, place.read()?)))
            .await
            .map_err(|_| Event::Broken("The ChatGPT sign-in could not be read. Try again."))?
    };
    let (_lock, record): (_, Option<Record>) = opened.map_err(file)?;
    let mut record = record
        .filter(Record::signed_in)
        .ok_or_else(|| own(SIGNED_OUT, String::new()))?;
    if !record.allows(USE_PLAN) {
        return Err(own(NOT_ALLOWED, String::new()));
    }
    let taken = refused.as_ref() != Some(&record.access_token);
    if taken && record.fresh(now()) {
        return Ok(record);
    }
    if let Err(why) = place.write(&record) {
        return if taken && now() < record.expires_at {
            Ok(record)
        } else {
            Err(file(why))
        };
    }
    let doors = Doors::of(&record.issuer).map_err(file)?;
    let away = "NUVO could not reach OpenAI's sign-in. Check the network and try again.";
    let asked = now();
    let answer = match doors.client() {
        Ok(client) => {
            let request = client.post(doors.at("/api/accounts/oauth/token"));
            answer(form(
                request,
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &record.client_id),
                    ("refresh_token", &record.refresh_token),
                    ("resource", &doors.models()),
                ],
            ))
            .await
        }
        Err(_) => Err(None),
    };
    let (status, body) = match answer {
        Ok((status, body)) if status < 500 => (status, body),
        // The old token still opens the plan for a few minutes.
        _ if taken && record.lives(now()) => return Ok(record),
        // A proxy or a certificate that stopped the way says why, when a library names it.
        Err(Some(why)) => return Err(Event::Broken(why)),
        _ => return Err(Event::Broken(away)),
    };
    if status == 200 && take_tokens(&mut record, &body, asked) {
        place.write(&record).map_err(file)?;
        if !record.allows(USE_PLAN) {
            return Err(own(NOT_ALLOWED, String::new()));
        }
        return Ok(record);
    }
    let code = code(&body).unwrap_or_default();
    // OpenAI no longer knows this registration: the next sign-in makes a new one.
    let unknown = code == NO_CLIENT;
    if unknown {
        record.client_id.clear();
    }
    if unknown
        || matches!(
            code,
            "invalid_grant"
                | "invalid_refresh_token"
                | "token_expired"
                | "refresh_token_expired"
                | "refresh_token_invalidated"
                | "refresh_token_reused"
        )
    {
        record.forget_tokens();
        place.write(&record).map_err(file)?;
        return Err(own(SIGNED_OUT, String::new()));
    }
    if taken && record.lives(now()) {
        return Ok(record);
    }
    Err(refused_by(status, &body))
}

/// The tokens of an answer, all of them or none.
fn take_tokens(record: &mut Record, body: &Value, asked: u64) -> bool {
    let text = |name: &str| body[name].as_str().filter(|text| !text.is_empty());
    let (Some(access), Some(seconds)) = (text("access_token"), body["expires_in"].as_u64()) else {
        return false;
    };
    // Without a word the rights are the old ones, and the renewal token too.
    if let Some(scope) = text("scope") {
        record.scopes = scope.split_whitespace().map(str::to_owned).collect();
    }
    if let Some(refresh) = text("refresh_token") {
        record.refresh_token = refresh.into();
    }
    record.access_token = access.into();
    record.expires_at = asked.saturating_add(seconds);
    record.refresh_from = body["earliest_refresh_at"].as_u64().unwrap_or_default();
    !record.refresh_token.is_empty()
}

fn code(body: &Value) -> Option<&str> {
    let error = &body["error"];
    error["code"]
        .as_str()
        .or(body["code"].as_str())
        .or(error.as_str())
}

/// What OpenAI says in words, wherever it stands.
fn words(body: &Value) -> &str {
    body["error"]["message"]
        .as_str()
        .or(body["error_description"].as_str())
        .or(body["detail"].as_str())
        .or(body["error"].as_str())
        .unwrap_or_default()
}

fn refused_by(status: u16, body: &Value) -> Event {
    // An answer without a token is no success, whatever its number says.
    let status = if status < 400 { 502 } else { status };
    refusal(status, code(body).unwrap_or("plan_refused"), words(body))
}

fn own(code: &str, words: String) -> Event {
    refusal(401, code, &words)
}

fn refusal(status: u16, code: &str, words: &str) -> Event {
    Event::Refused {
        status,
        body: json!({"error": {"code": code, "message": words}}).to_string(),
        retry: None,
        retry_after: None,
        request_id: None,
    }
}

fn form(request: RequestBuilder, fields: &[(&str, &str)]) -> RequestBuilder {
    request
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept", "application/json")
        .body(pairs(fields))
}

fn pairs(fields: &[(&str, &str)]) -> String {
    let mut url = Url::parse("http://form").expect("a fixed address");
    url.query_pairs_mut().extend_pairs(fields);
    url.query().unwrap_or_default().to_owned()
}

/// Err: the reason a library names for a proxy or a certificate that stopped the way; None when
/// nothing came, it did not end, or it was too big.
async fn answer(request: RequestBuilder) -> Result<(u16, Value), Option<&'static str>> {
    let unreachable = |error: reqwest::Error| unreachable_because(&error);
    let mut response = request.send().await.map_err(unreachable)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        if body.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
}

/// What is wrong with the file of the sign-in, in NUVO's own words.
pub(crate) fn wrong_with_file<'a>(code: Option<&str>, words: &'a str) -> Option<&'a str> {
    (code == Some(BROKEN_FILE) && !words.is_empty()).then_some(words)
}

/// The kind of a refusal for the app, and what the person reads.
pub(crate) fn sentence(
    status: Option<u16>,
    code: Option<&str>,
) -> Option<(&'static str, &'static str)> {
    let not_allowed = "This sign-in does not allow NUVO to use your ChatGPT plan. Sign in again and allow it, or choose a model with a key.";
    let again =
        "NUVO is not signed in to your ChatGPT plan, or OpenAI ended the sign-in. Sign in again.";
    Some(match (code.unwrap_or_default(), status) {
        (SIGNED_OUT, _) => ("access_refused", again),
        (BROKEN_FILE, _) => (
            "access_refused",
            "The file of the ChatGPT sign-in cannot be used. Sign in again.",
        ),
        (
            NOT_ALLOWED
            | "chatpass_v2_scope_not_authorized"
            | "chatpass_v2_invalid_authorization_context",
            _,
        ) => ("access_refused", not_allowed),
        ("subscription_sharing_usage_limit_exceeded", _) => (
            "limit_reached",
            "The limit of your ChatGPT plan is reached, or the one you set for NUVO. See https://chatgpt.com/settings/usage, or choose another model.",
        ),
        ("subscription_sharing_user_not_eligible", _) => (
            "access_refused",
            "OpenAI does not let this ChatGPT account or workspace use its plan in other programs. Choose a model with a key.",
        ),
        ("subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable", _) => {
            (
                "provider_error",
                "OpenAI cannot check your ChatGPT plan just now. Try again in a few minutes.",
            )
        }
        (
            "subscription_sharing_unsupported_capability"
            | "subscription_sharing_route_not_supported",
            _,
        ) => (
            "provider_error",
            "Your ChatGPT plan does not take this request: it does not offer this model or something in the request. Choose another model.",
        ),
        ("subscription_sharing_invalid_user", _) | (_, Some(401)) => ("access_refused", again),
        (_, Some(403)) => (
            "access_refused",
            "OpenAI does not admit your ChatGPT plan here, for example because of the country. Choose a model with a key.",
        ),
        _ => return None,
    })
}

/// OpenAI could not look the plan up just now.
pub(crate) fn passes(code: &str) -> bool {
    matches!(
        code,
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable"
    )
}

/// The same request in the form of this door: the tools in their group, and each call says which.
pub(crate) fn body(format: Format, body: &mut Value) {
    if format != Format::Responses {
        return;
    }
    // Reading `body["tools"]` would add an empty one to a request without tools.
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut)
        && !tools.is_empty()
    {
        let tools = std::mem::take(tools);
        body["tools"] = json!([{
            "type": "namespace", "name": GROUP,
            "description": "Everything NUVO can do on this computer.", "tools": tools,
        }]);
    }
    for item in body["input"].as_array_mut().into_iter().flatten() {
        if item["type"] == "function_call" {
            item["namespace"] = json!(GROUP);
        }
    }
}

#[cfg(test)]
#[path = "chatgpt/tests.rs"]
mod tests;
