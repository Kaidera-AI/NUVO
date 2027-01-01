// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Models on Google Cloud. A person gives the service account file once. NUVO signs a short note
//! with it and gets a token from Google that opens the models for one hour. File and token stay in
//! memory.

use std::{
    fmt,
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use reqwest::Url;
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::{Value, json};

use crate::{
    client::lock,
    config::Format,
    messages,
    transport::{Event, LoopbackDns, NAME, unreachable_because},
};

const TOKEN: &str = "https://oauth2.googleapis.com/token";
const SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
const NOT_A_FILE: &str = "This is not a service account file of Google Cloud. In the Google Cloud console open IAM, Service accounts, Keys, and make a key of the type JSON.";
/// The code of a sign-in that Google refused, and what the person reads then.
pub(crate) const REFUSED: &str = "google_sign_in";
pub(crate) const NOT_ACCEPTED: &str = "Google did not accept the service account file. Its key may be deleted or switched off: make a new one in the Google Cloud console and add it again. Check the clock of this computer too.";
pub(crate) const NO_RIGHT: &str = "Google Cloud refused access. The service account needs the role Agent Platform User (roles/aiplatform.user), the project needs the Vertex AI API switched on, and some models must be allowed there first.";
/// Anything shorter could be a word of a project.
const SHORTEST_LINE: usize = 16;

pub(crate) struct Google {
    mail: String,
    key: RsaKeyPair,
    /// The key as it stands in the file, so that no line of it reaches a text.
    lines: Vec<String>,
    project: String,
    sign_in: Url,
    token: Mutex<Option<Token>>,
}

struct Token {
    text: String,
    from: SystemTime,
    until: SystemTime,
}

impl fmt::Debug for Google {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl Google {
    /// The file, as an object or as its text.
    pub(crate) fn new(file: &Value) -> Result<Self, String> {
        let read;
        let file = match file {
            Value::String(text) => {
                read = serde_json::from_str(text).map_err(|_| NOT_A_FILE)?;
                &read
            }
            file => file,
        };
        let field = |name: &str| file[name].as_str().filter(|value| !value.is_empty());
        if field("type") != Some("service_account") {
            return Err(NOT_A_FILE.into());
        }
        let mail = field("client_email").ok_or(NOT_A_FILE)?.to_owned();
        let project = field("project_id")
            .filter(|project| {
                project
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-:.".contains(&byte))
            })
            .ok_or(NOT_A_FILE)?
            .to_owned();
        let lines: Vec<_> = field("private_key")
            .ok_or(NOT_A_FILE)?
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with("-----"))
            .map(str::to_owned)
            .collect();
        let broken = "The private key in the service account file cannot be read. Make a new key in the Google Cloud console.";
        let key = STANDARD.decode(lines.concat()).map_err(|_| broken)?;
        let key = RsaKeyPair::from_pkcs8(&key).map_err(|_| broken)?;
        // The note opens Google only. Another address in the file counts only on this computer.
        let sign_in = field("token_uri")
            .map(|address| Self::check_address(address, "token_uri"))
            .transpose()?
            .flatten()
            .filter(|address| address.scheme() == "http" && Self::loopback(address))
            .unwrap_or_else(|| Url::parse(TOKEN).expect("a fixed address"));
        Ok(Self {
            mail,
            key,
            lines,
            project,
            sign_in,
            token: Mutex::new(None),
        })
    }

    /// Where the models are, if the app names no address.
    pub(crate) fn address(&self) -> String {
        format!(
            "https://aiplatform.googleapis.com/v1/projects/{}/locations/global",
            self.project
        )
    }

    /// The token opens all of the person's cloud, so it goes to Google only.
    pub(crate) fn may_go_to(url: &Url) -> bool {
        match url.scheme() {
            "https" => url
                .host_str()
                .is_some_and(|host| host.ends_with(".googleapis.com")),
            "http" => Self::loopback(url),
            _ => false,
        }
    }

    fn loopback(url: &Url) -> bool {
        matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
    }

    pub(crate) fn check_address(address: &str, setting: &str) -> Result<Option<Url>, String> {
        let url = Url::parse(address).ok();
        if url
            .as_ref()
            .is_some_and(|url| url.scheme() == "http" && !Self::loopback(url))
        {
            return Err(format!(
                "Use HTTPS for {setting} with a Google service account."
            ));
        }
        Ok(url)
    }

    pub(crate) fn secrets(&self) -> impl Iterator<Item = &str> {
        self.lines
            .iter()
            .map(String::as_str)
            .filter(|line| line.len() >= SHORTEST_LINE)
    }

    pub(crate) fn token_text(&self) -> Option<String> {
        lock(&self.token).as_ref().map(|token| token.text.clone())
    }

    pub(crate) fn forget_token(&self) {
        *lock(&self.token) = None;
    }

    fn note(&self, now: u64) -> Result<String, &'static str> {
        let part = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let mut note = format!(
            "{}.{}",
            part(json!({"alg": "RS256", "typ": "JWT"})),
            part(json!({
                "iss": self.mail, "scope": SCOPE, "aud": self.sign_in.as_str(),
                "iat": now, "exp": now + 3600,
            }))
        );
        let mut signature = vec![0; self.key.public().modulus_len()];
        self.key
            .sign(
                &RSA_PKCS1_SHA256,
                &SystemRandom::new(),
                note.as_bytes(),
                &mut signature,
            )
            .map_err(|_| "NUVO could not sign in with the service account file.")?;
        note.push('.');
        note.push_str(&URL_SAFE_NO_PAD.encode(signature));
        Ok(note)
    }

    /// The token of this hour, or a new one. The clock of the wall counts: a computer can sleep.
    pub(crate) async fn token(&self) -> Result<String, Event> {
        let now = SystemTime::now();
        if let Some(token) = &*lock(&self.token)
            && (token.from..token.until).contains(&now)
        {
            return Ok(token.text.clone());
        }
        let seconds = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let note = self.note(seconds).map_err(Event::Broken)?;
        let mut client = reqwest::Client::builder()
            .user_agent(NAME)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(20));
        if self.sign_in.scheme() == "http" {
            client = client.no_proxy().dns_resolver2(LoopbackDns);
        }
        let unreachable = |error: reqwest::Error| {
            Event::Broken(unreachable_because(&error).unwrap_or(
                "NUVO could not reach Google's sign-in. Check the network and try again.",
            ))
        };
        let answer = client
            .build()
            .map_err(unreachable)?
            .post(self.sign_in.clone())
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!(
                "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer&assertion={note}"
            ))
            .send()
            .await
            .map_err(unreachable)?;
        let status = answer.status();
        let body = answer.text().await.map_err(unreachable)?;
        let body: Value = serde_json::from_str(&body).unwrap_or_default();
        let text = body["access_token"]
            .as_str()
            .filter(|text| status.is_success() && !text.is_empty());
        let Some(text) = text else {
            return Err(refused(status.as_u16(), &body));
        };
        // Google says one hour. A twelfth of it is kept back for a long request and a wrong clock.
        let seconds = body["expires_in"].as_u64().unwrap_or(3600).min(3600);
        *lock(&self.token) = Some(Token {
            text: text.to_owned(),
            from: now,
            until: now + Duration::from_secs(seconds - seconds / 12),
        });
        Ok(text.to_owned())
    }
}

fn refused(status: u16, body: &Value) -> Event {
    let words = body["error_description"]
        .as_str()
        .or(body["error"].as_str())
        .unwrap_or("no reason given");
    // An answer without a token is no success, whatever its number says.
    let status = if status < 400 { 502 } else { status };
    Event::Refused {
        status,
        body: json!({"error": {"code": REFUSED, "message": format!(
            "Google did not accept the service account file: {words}"
        )}})
        .to_string(),
        retry: None,
        retry_after: None,
        request_id: None,
    }
}

pub(crate) fn is_cloud(url: &Url) -> bool {
    Google::may_go_to(url) && url.path().contains("/projects/")
}

/// Google has one door for Claude and one for all other models. The app names the place:
/// `.../projects/<project>/locations/<location>`.
pub(crate) fn complete(url: &mut Url, format: Format, model: &str) {
    let path = url.path();
    let end = ["/endpoints/", "/publishers/"]
        .iter()
        .filter_map(|door| path.find(door))
        .min()
        .unwrap_or(path.len());
    let place = path[..end].trim_end_matches('/');
    let path = match format {
        Format::Messages => {
            format!("{place}/publishers/anthropic/models/{model}:streamRawPredict")
        }
        _ => format!("{place}/endpoints/openapi{}", format.endpoint()),
    };
    url.set_path(&path);
}

/// Claude's name stands in the address and its version in the body.
pub(crate) fn body(format: Format, body: &mut Value) {
    if format == Format::Messages
        && let Some(fields) = body.as_object_mut()
    {
        fields.remove("model");
        fields.insert("anthropic_version".into(), json!(messages::VERSION));
    }
}

#[cfg(test)]
#[path = "google/tests.rs"]
mod tests;
