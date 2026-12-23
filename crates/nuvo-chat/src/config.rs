// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Startup settings, provider addresses, and in-memory request headers.

use std::{
    env, fmt,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Weak},
};

use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue},
};

use sha2::{Digest, Sha256};

use crate::options::Accounts;

/// Removed from every child process.
const PRIVATE: [&str; 6] = [
    "NUVO_EFFORT",
    "NUVO_PROVIDER_URL",
    "NUVO_PROVIDER_KEY",
    "NUVO_PROVIDER_FORMAT",
    "NUVO_MODEL",
    "NUVO_MODELS",
];

#[derive(Clone)]
pub struct Provider {
    pub url: Url,
    pub model: String,
    pub format: Format,
    pub effort: Option<String>,
    /// Host-supplied context window for this exact model, if known.
    pub context_window: Option<usize>,
    pub max_output: Option<usize>,
    pub adaptive_thinking: bool,
    pub headers: SecretHeaders,
    pub provider_id: String,
    pub legacy: bool,
    pub selection_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    ChatCompletions,
    Responses,
    Messages,
}

impl Format {
    pub(crate) fn endpoint(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Responses => "/responses",
            Self::Messages => "/messages",
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub(crate) accounts: Accounts,
    pub home: PathBuf,
    pub emx_file: Option<PathBuf>,
    pub cortex: Option<Cortex>,
}

#[derive(Clone)]
pub struct Cortex {
    pub program: PathBuf,
    /// The worker this chat signs in as; without it, the terminal's own.
    pub profile: Option<String>,
}

impl Config {
    /// Read the environment and close this process to its own children, which
    /// could otherwise read the key from its process entry.
    pub fn from_env() -> Result<Self, String> {
        protect_provider_key()?;
        let get = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        let home = get("NUVO_HOME")
            .map(PathBuf::from)
            .or_else(|| get("HOME").map(|home| PathBuf::from(home).join(".local/share/nuvo")))
            .ok_or("Neither NUVO_HOME nor HOME is set.")?;
        let home = std::path::absolute(home).map_err(|error| error.to_string())?;
        let window = get("NUVO_CONTEXT_WINDOW")
            .map(|value| {
                value
                    .parse::<usize>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or("NUVO_CONTEXT_WINDOW must be a positive integer.")
            })
            .transpose()?;
        Ok(Self {
            accounts: Accounts::from_env(
                Provider::new(
                    get("NUVO_PROVIDER_URL"),
                    get("NUVO_PROVIDER_KEY"),
                    get("NUVO_PROVIDER_FORMAT"),
                    get("NUVO_MODEL"),
                    get("NUVO_EFFORT"),
                )
                .map(|mut provider| {
                    provider.context_window = window;
                    provider
                }),
            ),
            home,
            emx_file: get("NUVO_EMX_FILE").map(PathBuf::from),
            cortex: find("cortex").map(|program| Cortex {
                program,
                profile: get("CORTEX_AGENT_PROFILE"),
            }),
        })
    }
}

pub(crate) fn protect_provider_key() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(|_| "NUVO could not protect the provider key.".to_owned())?;
    Ok(())
}

impl Provider {
    pub fn new(
        url: Option<String>,
        key: Option<String>,
        format: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Self, String> {
        let url = url.ok_or("No provider address was given (NUVO_PROVIDER_URL).")?;
        let model = model.ok_or("No model was given (NUVO_MODEL).")?;
        let format = match format.as_deref() {
            None | Some("chat_completions") => Format::ChatCompletions,
            Some("responses") => Format::Responses,
            Some("messages") => Format::Messages,
            Some(other) => return Err(format!("Unknown provider format: {other}.")),
        };
        let mut url = provider_url(&url)?;
        let headers = match key {
            Some(key) if format == Format::Messages => {
                SecretHeaders::new([("x-api-key".to_string(), key)])?
            }
            Some(key) => {
                SecretHeaders::new([(AUTHORIZATION.to_string(), format!("Bearer {key}"))])?
            }
            None => SecretHeaders::default(),
        };
        let suffix = format.endpoint();
        if !url.path().ends_with(suffix) {
            let path = format!("{}{suffix}", url.path().trim_end_matches('/'));
            url.set_path(&path);
        }
        let selection_id = format!("env/{model}");
        Ok(Self {
            url,
            model,
            format,
            effort,
            context_window: None,
            max_output: None,
            adaptive_thinking: false,
            headers,
            provider_id: "env".into(),
            legacy: true,
            selection_id,
        })
    }

    /// A provider and account marker for reasoning that can be replayed there.
    /// Keep the address itself out of the transcript.
    pub fn place(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.url.as_str());
        hash.update(b"\0");
        hash.update(&self.provider_id);
        hash.update(b"\0");
        hash.update(self.format.endpoint());
        hash.finalize()[..16]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

pub(crate) fn provider_url(address: &str) -> Result<Url, String> {
    let url = Url::parse(address).map_err(|_| "The provider address is not a valid URL.")?;
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return Err("A provider address cannot contain credentials or a fragment.".into());
    }
    if url.scheme() == "https" || (url.scheme() == "http" && private_host(&url)) {
        return Ok(url);
    }
    Err("Use HTTPS for a provider outside this computer or its private network.".into())
}

fn private_host(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    match host.trim_matches(['[', ']']).parse::<IpAddr>() {
        Ok(ip) => private_ip(ip),
        Err(_) => !host.contains('.') || host.ends_with(".local"),
    }
}

pub(crate) fn private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (a == 100 && (64..128).contains(&b))
        }
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

#[derive(Clone, Default)]
pub(crate) struct SecretHeaders {
    headers: Arc<HeaderMap>,
}

impl fmt::Debug for SecretHeaders {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl SecretHeaders {
    pub(crate) fn new(values: impl IntoIterator<Item = (String, String)>) -> Result<Self, String> {
        let mut headers = HeaderMap::new();
        let invalid = "A provider header is invalid.";
        for (name, value) in values {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid)?;
            let mut value = HeaderValue::from_str(&value).map_err(|_| invalid)?;
            value.to_str().map_err(|_| invalid)?;
            value.set_sensitive(true);
            if headers.insert(name, value).is_some() {
                return Err("The provider account contains a duplicate header.".into());
            }
        }
        Ok(Self {
            headers: Arc::new(headers),
        })
    }

    pub(crate) fn weak(&self) -> Weak<HeaderMap> {
        Arc::downgrade(&self.headers)
    }

    pub(crate) fn upgrade(headers: &Weak<HeaderMap>) -> Option<Self> {
        Some(Self {
            headers: headers.upgrade()?,
        })
    }

    pub(crate) fn request_headers(&self) -> HeaderMap {
        (*self.headers).clone()
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &str> {
        self.headers
            .values()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| {
                let bearer = value.split_once(' ').and_then(|(scheme, token)| {
                    scheme
                        .eq_ignore_ascii_case("bearer")
                        .then_some(token.trim())
                });
                [Some(value), bearer]
                    .into_iter()
                    .flatten()
                    .filter(|value| !value.is_empty())
            })
    }
}

pub(crate) fn redact(text: String, values: &[&str]) -> String {
    if !values.iter().any(|value| text.contains(value)) {
        return text;
    }
    let marker = if values.iter().any(|value| "[key removed]".contains(value)) {
        "█"
    } else {
        "[key removed]"
    };
    let mut clean = String::new();
    let mut remaining = text.as_str();
    while let Some((start, value)) = values
        .iter()
        .filter_map(|value| Some((remaining.find(value)?, value)))
        .min_by_key(|(start, value)| (*start, std::cmp::Reverse(value.len())))
    {
        clean.push_str(&remaining[..start]);
        clean.push_str(marker);
        remaining = &remaining[start + value.len()..];
    }
    clean.push_str(remaining);
    clean
}

pub fn child(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    for name in PRIVATE {
        command.env_remove(name);
    }
    command
}

/// Whether this folder is the project or lies in it. The home folder and those above it are no
/// project: the person's own programs lie there.
pub(crate) fn lies_in(place: &Path, project: &Path) -> bool {
    let Ok(project) = project.canonicalize() else {
        return false;
    };
    let home = env::var_os("HOME").and_then(|home| Path::new(&home).canonicalize().ok());
    project.parent().is_some()
        && home.is_none_or(|home| !home.starts_with(&project))
        && place.canonicalize().is_ok_and(|place| place.starts_with(project))
}

fn find(program: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(program))
        .find(|path| path.is_file())
}
