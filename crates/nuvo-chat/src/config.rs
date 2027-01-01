// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Startup settings, provider addresses, and in-memory request headers.

use std::{
    borrow::Cow,
    env,
    ffi::OsStr,
    fmt,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Once, OnceLock, Weak},
};

use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue},
};

use sha2::{Digest, Sha256};

use crate::{
    chatgpt::{self, ChatGpt},
    fusion::{Pair, Way},
    google::Google,
    options::{Accounts, Selection},
};

/// Removed from every child process.
const PRIVATE: [&str; 11] = [
    "NUVO_CONTEXT_WINDOW",
    "NUVO_TOKENS_PER_MINUTE",
    "NUVO_EFFORT",
    "NUVO_PROVIDER_URL",
    "NUVO_PROVIDER_KEY",
    "NUVO_PROVIDER_FORMAT",
    "NUVO_MODEL",
    "NUVO_MODELS",
    "NUVO_PARTNER",
    "NUVO_FUSION",
    "NUVO_PLAN",
];

#[derive(Clone)]
pub struct Provider {
    pub url: Url,
    pub model: String,
    pub format: Format,
    pub effort: Option<String>,
    /// Host-supplied context window for this exact model, if known.
    pub context_window: Option<usize>,
    /// How many tokens the provider takes in a minute for this model, if known.
    pub tokens_per_minute: Option<usize>,
    pub max_output: Option<usize>,
    pub adaptive_thinking: bool,
    pub headers: SecretHeaders,
    pub provider_id: String,
    pub legacy: bool,
    pub selection_id: String,
    pub(crate) price: Option<crate::auto::UsdPrice>,
    /// The subscription that pays for it, by its short name. None: a key, or nobody.
    pub(crate) plan: Option<&'static str>,
    /// Whose subscription it is. What a model of one account thought opens in no other.
    pub(crate) account: String,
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

    /// The whole address, also when it was given whole.
    pub(crate) fn complete(self, url: &mut Url) {
        let path = url.path().trim_end_matches('/');
        let path = path.strip_suffix(self.endpoint()).unwrap_or(path);
        let path = format!("{path}{}", self.endpoint());
        url.set_path(&path);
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
    pub(crate) fn clean_leftovers(home: PathBuf) -> std::io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new().spawn(move || {
            crate::fusion::copy::clean_leftovers(&home);
            #[cfg(target_os = "macos")]
            crate::sandbox::clean_leftovers();
        })
    }

    /// Where NUVO keeps what is its own.
    pub(crate) fn folder() -> Result<PathBuf, String> {
        let get = |name: &str| env::var_os(name).filter(|value| !value.is_empty());
        let home = get("NUVO_HOME")
            .map(PathBuf::from)
            .or_else(|| get("HOME").map(|home| PathBuf::from(home).join(".local/share/nuvo")))
            .ok_or("Neither NUVO_HOME nor HOME is set.")?;
        std::path::absolute(home).map_err(|error| error.to_string())
    }

    /// Read the environment and close this process to its own children, which
    /// could otherwise read the key from its process entry.
    pub fn from_env() -> Result<Self, String> {
        protect_provider_key()?;
        let key = take_key();
        let get = |name: &str| {
            let value = if name == "NUVO_PROVIDER_KEY" {
                key.clone()
            } else {
                env::var(name).ok()
            };
            value.filter(|value| !value.is_empty())
        };
        let home = Self::folder()?;
        crate::store::output::clean_leftovers();
        static CLEAN: Once = Once::new();
        CLEAN.call_once(|| drop(Self::clean_leftovers(home.clone())));
        let positive = |name: &str| {
            get(name)
                .map(|value| {
                    value
                        .parse::<usize>()
                        .ok()
                        .filter(|value| *value > 0)
                        .ok_or_else(|| format!("{name} must be a positive integer."))
                })
                .transpose()
        };
        let window = positive("NUVO_CONTEXT_WINDOW")?;
        let minute = positive("NUVO_TOKENS_PER_MINUTE")?;
        Ok(Self {
            accounts: Accounts::from_env(Provider::from_names(&get).map(|mut provider| {
                provider.context_window = window;
                provider.tokens_per_minute = minute;
                provider
            })),
            home,
            emx_file: get("NUVO_EMX_FILE").map(PathBuf::from),
            cortex: find("cortex").map(|program| Cortex {
                program,
                profile: get("CORTEX_AGENT_PROFILE"),
            }),
        })
    }

    /// The two models that the environment names for an order, or for an app without a partner.
    pub(crate) fn fusion(&self, leader: Option<&Selection>) -> Result<Option<Pair>, String> {
        fusion_settings(
            &self.accounts,
            leader,
            &env::var("NUVO_MODELS").unwrap_or_default(),
            env::var_os("NUVO_PARTNER").as_deref(),
            env::var_os("NUVO_FUSION").as_deref(),
        )
    }
}

/// How the two models of a message work together. The app names the partner, never the way.
pub(crate) fn fusion_way() -> Result<Way, String> {
    way(env::var_os("NUVO_FUSION").as_deref())
}

fn way(setting: Option<&OsStr>) -> Result<Way, String> {
    // As with every other variable, an empty value is no value.
    match setting.map(OsStr::to_str) {
        None | Some(Some("" | "check")) => Ok(Way::Check),
        Some(Some("full")) => Ok(Way::Full),
        _ => Err("Set NUVO_FUSION to check or full.".into()),
    }
}

fn fusion_settings(
    accounts: &Accounts,
    leader: Option<&Selection>,
    models: &str,
    partner: Option<&OsStr>,
    setting: Option<&OsStr>,
) -> Result<Option<Pair>, String> {
    let Some(partner) = partner.filter(|partner| !partner.is_empty()) else {
        return Ok(None);
    };
    let way = way(setting)?;
    let partner = partner
        .to_str()
        .ok_or("Choose a model from NUVO_MODELS for NUVO_PARTNER.")?;
    let registry = accounts.read();
    let partner = registry.env_partner(models, partner)?;
    let leader = leader
        .cloned()
        .ok_or("Set NUVO_MODEL to choose the leading model.")?;
    Ok(Some(Pair {
        leader,
        partner,
        way,
    }))
}

/// The provider key, taken out of the environment. The program calls this first, before anything
/// else runs in it: from then on nothing that NUVO starts can inherit the key, whatever starts it.
/// A Mac also shows the environment a program was started with to every program of the same user
/// (`ps -E`), so the key is written over there.
pub fn take_key() -> Option<String> {
    static KEY: OnceLock<Option<String>> = OnceLock::new();
    let take = || {
        let key = env::var("NUVO_PROVIDER_KEY").ok();
        blank(c"NUVO_PROVIDER_KEY");
        // Nothing else reads or changes the environment yet.
        unsafe { env::remove_var("NUVO_PROVIDER_KEY") };
        key
    };
    KEY.get_or_init(take).clone()
}

fn blank(name: &std::ffi::CStr) {
    unsafe extern "C" {
        fn getenv(name: *const std::ffi::c_char) -> *mut std::ffi::c_char;
    }
    // Nothing else reads or changes the environment yet, and nobody holds a pointer into it.
    unsafe {
        let value = getenv(name.as_ptr());
        if !value.is_null() {
            let length = std::ffi::CStr::from_ptr(value).count_bytes();
            value.write_bytes(b'x', length);
        }
    }
}

#[cfg(test)]
#[test]
fn a_blanked_value_is_gone_from_the_environment() {
    unsafe { env::set_var("NUVO_TEST_BLANK", "invented") };
    blank(c"NUVO_TEST_BLANK");
    assert_eq!(env::var("NUVO_TEST_BLANK").unwrap(), "xxxxxxxx");
    blank(c"NUVO_TEST_BLANK_NOT_SET");
}

pub(crate) fn protect_provider_key() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable)
        .map_err(|_| "NUVO could not protect the provider key.".to_owned())?;
    Ok(())
}

impl Provider {
    fn from_names(get: &impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let (url, key) = (get("NUVO_PROVIDER_URL"), get("NUVO_PROVIDER_KEY"));
        match get("NUVO_PLAN").as_deref() {
            None => Self::new(
                url,
                key,
                get("NUVO_PROVIDER_FORMAT"),
                get("NUVO_MODEL"),
                get("NUVO_EFFORT"),
            ),
            Some(chatgpt::PLAN) if url.is_none() && key.is_none() => {
                Self::on_plan(get("NUVO_MODEL"), get("NUVO_EFFORT"))
            }
            Some(chatgpt::PLAN) => Err("NUVO_PLAN uses your subscription and needs no address and no key. Take away NUVO_PROVIDER_URL and NUVO_PROVIDER_KEY, or NUVO_PLAN.".into()),
            Some(other) => Err(format!("NUVO does not know the plan {other}. It knows: chatgpt.")),
        }
    }

    /// The person's own ChatGPT plan, with the sign-in of `nuvo plan sign-in chatgpt`.
    fn on_plan(model: Option<String>, effort: Option<String>) -> Result<Self, String> {
        let plan = ChatGpt::new(None)?;
        let url = plan.models().to_string();
        let provider = Self::new(Some(url), None, Some("responses".into()), model, effort)?;
        Ok(Self {
            headers: provider.headers.with_chatgpt(plan),
            selection_id: format!("{}/{}", chatgpt::PLAN, provider.model),
            provider_id: chatgpt::PLAN.into(),
            plan: Some(chatgpt::PLAN),
            ..provider
        })
    }

    pub fn new(
        url: Option<String>,
        key: Option<String>,
        format: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Self, String> {
        // The service account file of Google Cloud can stand where a key stands.
        let google = key
            .as_deref()
            .filter(|key| key.trim_start().starts_with('{'))
            .map(|file| Google::new(&file.into()))
            .transpose()?;
        let url = url
            .or_else(|| google.as_ref().map(Google::address))
            .ok_or("No provider address was given (NUVO_PROVIDER_URL).")?;
        let model = model.ok_or("No model was given (NUVO_MODEL).")?;
        let format = match format.as_deref() {
            None | Some("chat_completions") => Format::ChatCompletions,
            Some("responses") => Format::Responses,
            Some("messages") => Format::Messages,
            Some(other) => return Err(format!("Unknown provider format: {other}.")),
        };
        if google.is_some() {
            Google::check_address(&url, "NUVO_PROVIDER_URL")?;
        }
        let mut url = provider_url(&url)?;
        let headers = match key.filter(|_| google.is_none()) {
            Some(key) if format == Format::Messages => {
                SecretHeaders::new([("x-api-key".to_string(), key)])?
            }
            Some(key) => {
                SecretHeaders::new([(AUTHORIZATION.to_string(), format!("Bearer {key}"))])?
            }
            None => SecretHeaders::default(),
        };
        let headers = headers.with_google(google, &url)?;
        if headers.google().is_none() {
            format.complete(&mut url);
        } else if format == Format::Responses {
            return Err(NO_RESPONSES.into());
        }
        let selection_id = format!("env/{model}");
        Ok(Self {
            url,
            model,
            format,
            effort,
            context_window: None,
            tokens_per_minute: None,
            max_output: None,
            adaptive_thinking: false,
            headers,
            provider_id: "env".into(),
            legacy: true,
            selection_id,
            price: None,
            plan: None,
            account: String::new(),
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
        if self.plan.is_some() {
            hash.update(b"\0");
            hash.update(&self.account);
        }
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

pub(crate) fn private_host(url: &Url) -> bool {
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

/// Anything shorter is a word, not a key of a provider.
pub(crate) const SHORTEST_KEY: usize = 8;

#[derive(Clone, Default)]
pub(crate) struct SecretHeaders(Arc<Secrets>);

/// What opens a provider: headers that stay the same, or a sign-in that gives a new one each hour.
#[derive(Default)]
pub(crate) struct Secrets {
    headers: HeaderMap,
    google: Option<Google>,
    chatgpt: Option<ChatGpt>,
}

pub(crate) const NO_RESPONSES: &str =
    "Google Cloud has no Responses address. Use chat completions, or messages for Claude.";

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
        Ok(Self(Arc::new(Secrets {
            headers,
            ..Secrets::default()
        })))
    }

    pub(crate) fn with_google(self, google: Option<Google>, url: &Url) -> Result<Self, String> {
        let Some(google) = google else {
            return Ok(self);
        };
        if !Google::may_go_to(url) {
            return Err("A service account file of Google Cloud goes only with an address that ends in googleapis.com.".into());
        }
        let mut headers = self.request_headers();
        headers.remove(AUTHORIZATION);
        Ok(Self(Arc::new(Secrets {
            headers,
            google: Some(google),
            chatgpt: None,
        })))
    }

    /// A plan has its own sign-in and takes nothing that an app adds.
    pub(crate) fn with_chatgpt(self, chatgpt: ChatGpt) -> Self {
        Self(Arc::new(Secrets {
            chatgpt: Some(chatgpt),
            ..Secrets::default()
        }))
    }

    pub(crate) fn google(&self) -> Option<&Google> {
        self.0.google.as_ref()
    }

    pub(crate) fn chatgpt(&self) -> Option<&ChatGpt> {
        self.0.chatgpt.as_ref()
    }

    /// The tokens that a sign-in has given for now.
    pub(crate) fn tokens(&self) -> Vec<String> {
        let google = self.google().and_then(Google::token_text);
        let chatgpt = self.chatgpt().map(ChatGpt::token_texts);
        google
            .into_iter()
            .chain(chatgpt.into_iter().flatten())
            .collect()
    }

    pub(crate) fn weak(&self) -> Weak<Secrets> {
        Arc::downgrade(&self.0)
    }

    pub(crate) fn upgrade(secrets: &Weak<Secrets>) -> Option<Self> {
        Some(Self(secrets.upgrade()?))
    }

    pub(crate) fn request_headers(&self) -> HeaderMap {
        self.0.headers.clone()
    }

    /// The key of the service account file. The tokens of the hour come from `tokens`.
    pub(crate) fn values(&self) -> impl Iterator<Item = &str> {
        let google = self.google().into_iter().flat_map(Google::secrets);
        self.0
            .headers
            .values()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| {
                let bearer = value.split_once(' ').and_then(|(scheme, token)| {
                    scheme
                        .eq_ignore_ascii_case("bearer")
                        .then_some(token.trim())
                });
                // For a server of one's own many people write `none` or `x`. Without such a word
                // the commands and files of the project would no longer be right.
                [Some(value), bearer]
                    .into_iter()
                    .flatten()
                    .filter(|value| value.len() >= SHORTEST_KEY)
            })
            .chain(google)
    }
}

pub(crate) fn redact(text: String, values: &[&str]) -> String {
    match redact_prefix(&text, values, text.len()).0 {
        Cow::Borrowed(_) => text,
        Cow::Owned(clean) => clean,
    }
}

/// Clean every match that starts in the prefix, including one that ends beyond it.
pub(crate) fn redact_prefix<'a>(
    text: &'a str,
    values: &[&str],
    through: usize,
) -> (Cow<'a, str>, usize) {
    // A replacement must not complete another secret by joining with the surrounding text.
    let marker = if values
        .iter()
        .any(|value| value.contains(['[', ']']) || "[key removed]".contains(value))
    {
        "█"
    } else {
        "[key removed]"
    };
    let mut clean = String::new();
    let mut used = 0;
    while let Some((start, value)) = values
        .iter()
        .filter(|value| !value.is_empty())
        .filter_map(|value| Some((used + text[used..].find(value)?, value)))
        .filter(|(start, _)| *start < through)
        .min_by_key(|(start, value)| (*start, std::cmp::Reverse(value.len())))
    {
        clean.push_str(&text[used..start]);
        clean.push_str(marker);
        crate::hidden::replaced(value);
        used = start + value.len();
        if used >= through {
            return (clean.into(), used);
        }
    }
    if used == 0 {
        return (text[..through].into(), through);
    }
    clean.push_str(&text[used..through]);
    (clean.into(), through)
}

pub fn child(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = crate::command(program);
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
        && place
            .canonicalize()
            .is_ok_and(|place| place.starts_with(project))
}

pub(crate) fn find(program: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(program))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(url: &str, format: Option<&str>) -> Provider {
        Provider::new(
            Some(url.into()),
            None,
            format.map(str::to_owned),
            Some("model".into()),
            None,
        )
        .unwrap()
    }

    #[test]
    fn fusion_environment_requires_a_listed_model_and_a_known_way() {
        let models = r#"[
            {"id":"local/one","format":"chat_completions"},
            {"id":"local/two","format":"chat_completions","efforts":["high","low"]}
        ]"#;
        let accounts = Accounts::from_start(Ok(provider("https://example.test", None)), models);
        let leader = accounts.read().initial();
        let settings = |model: Option<&str>, way: Option<&str>| {
            fusion_settings(
                &accounts,
                leader.as_ref(),
                models,
                model.map(OsStr::new),
                way.map(OsStr::new),
            )
        };
        assert!(settings(None, None).unwrap().is_none());
        for way in ["", "other", "CHECK"] {
            assert!(settings(None, Some(way)).unwrap().is_none());
            assert!(settings(Some(""), Some(way)).unwrap().is_none());
        }
        for way in ["other", "CHECK"] {
            assert_eq!(
                settings(Some("two"), Some(way)).err().unwrap(),
                "Set NUVO_FUSION to check or full."
            );
        }
        for model in ["env/model", "other"] {
            assert_eq!(
                settings(Some(model), None).err().unwrap(),
                "Choose a model from NUVO_MODELS for NUVO_PARTNER."
            );
        }
        for (model, setting, expected) in [
            ("two", None, Way::Check),
            ("two", Some(""), Way::Check),
            ("local/two", Some("full"), Way::Full),
            ("local/two", Some("check"), Way::Check),
        ] {
            let pair = settings(Some(model), setting).unwrap().unwrap();
            let registry = accounts.read();
            assert_eq!(pair.leader.model, "env/model");
            assert_eq!(pair.partner.model, "local/two");
            assert_eq!(pair.way, expected);
            assert_eq!(
                registry
                    .provider(Some(&pair.partner))
                    .unwrap()
                    .effort
                    .as_deref(),
                Some("high")
            );
        }
    }

    #[test]
    fn responses_use_the_responses_endpoint() {
        assert_eq!(
            provider("https://example.test/v1", Some("responses"))
                .url
                .path(),
            "/v1/responses"
        );
    }

    #[test]
    fn messages_use_the_messages_endpoint() {
        assert_eq!(
            provider("https://example.test/v1", Some("messages"))
                .url
                .path(),
            "/v1/messages"
        );
    }

    #[test]
    fn unspecified_format_uses_chat_completions() {
        assert_eq!(
            provider("https://example.test/v1", None).url.path(),
            "/v1/chat/completions"
        );
    }

    #[test]
    fn provider_address_cannot_have_a_fragment() {
        assert!(provider_url("https://example.test/v1#fragment").is_err());
    }

    #[test]
    fn private_shared_network_accepts_http_at_its_lower_bound() {
        assert!(provider_url("http://100.64.0.1/v1").is_ok());
        assert!(provider_url("http://100.63.0.1/v1").is_err());
    }

    #[test]
    fn endpoint_is_added_once() {
        assert_eq!(
            provider("https://example.test/v1/responses", Some("responses"))
                .url
                .path(),
            "/v1/responses"
        );
        assert_eq!(
            provider("https://example.test/v1/responses/", Some("responses"))
                .url
                .path(),
            "/v1/responses"
        );
        assert_eq!(
            provider("https://example.test/v1", Some("responses"))
                .url
                .path(),
            "/v1/responses"
        );
    }
}
