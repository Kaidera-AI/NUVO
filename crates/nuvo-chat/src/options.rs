// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashSet,
    env,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    auto::{self, Choice, Price, Rated, Strength},
    chatgpt::{self, ChatGpt},
    client::lock,
    compaction::MIN_WINDOW,
    config::{Format, Provider, SHORTEST_KEY, SecretHeaders, Secrets, provider_url},
    google::{self, Google},
    model::RequestError,
    transport::Connection,
};

/// Weakest first. A host may ask for a level the model lacks; the nearest one is used.
const LEVELS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
pub(crate) const SAME_MODELS: &str =
    "Choose a different model for Partner before sending this message.";
const AUTO_CONFLICT: &str =
    "Choose the leading model explicitly because Auto may pick the same model as Partner.";

#[derive(Clone)]
pub(crate) struct Accounts(Arc<Mutex<Registry>>);

pub(crate) struct Registry {
    accounts: Vec<Account>,
    legacy: bool,
    legacy_initial: Option<Selection>,
    unavailable: String,
    // Active accounts and requests own the headers. Retired ones disappear when
    // the last request using them finishes.
    secrets: Vec<Weak<Secrets>>,
    connecting: Vec<(String, Weak<Connection>)>,
    /// Providers taken away because their budget is used up, until they are set again.
    spent: HashSet<String>,
    /// The values of private files, hidden under Full access.
    pub(crate) hidden: crate::hidden::Hidden,
}

struct Account {
    id: String,
    label: String,
    url: Url,
    headers: SecretHeaders,
    models: Vec<Model>,
}

pub(crate) struct Model {
    id: String,
    pub(crate) selection_id: String,
    pub(crate) label: String,
    format: Format,
    window: Option<usize>,
    tokens_per_minute: Option<usize>,
    max_output: Option<usize>,
    adaptive_thinking: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
    pub(crate) rated: Option<Rated>,
    price: Option<auto::UsdPrice>,
    strength: Option<Strength>,
    pub(crate) automatic: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Set {
    provider_id: String,
    label: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    headers: std::collections::BTreeMap<String, String>,
    /// The whole service account file of Google Cloud, as an object or as its text.
    google_service_account: Option<Value>,
    /// The subscription that pays: `chatgpt`. Then there is no address and no header.
    plan: Option<String>,
    /// Where `nuvo plan sign-in` kept its file: what XDG_DATA_HOME was then.
    plan_data_home: Option<PathBuf>,
    models: Vec<Offered>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Offered {
    id: String,
    #[serde(default)]
    label: String,
    format: String,
    #[serde(alias = "window")]
    context_window: Option<usize>,
    #[serde(alias = "tokens_per_minute")]
    tokens_per_minute: Option<usize>,
    max_output: Option<usize>,
    #[serde(default)]
    adaptive_thinking: bool,
    #[serde(default)]
    efforts: Vec<String>,
    default_effort: Option<String>,
    #[serde(default, deserialize_with = "auto::optional")]
    price: Option<Price>,
    #[serde(default, deserialize_with = "auto::optional")]
    strength: Option<Strength>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
pub(crate) struct Selection {
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) auto: Option<Arc<Choice>>,
}

impl Accounts {
    pub(crate) fn from_env(base: Result<Provider, String>) -> Self {
        Self::from_start(base, &env::var("NUVO_MODELS").unwrap_or_default())
    }

    pub(crate) fn from_start(base: Result<Provider, String>, list: &str) -> Self {
        let legacy = base.and_then(|base| Account::legacy(base, list));
        let mut registry = Self::empty();
        match legacy {
            Ok((account, initial)) => {
                registry.legacy_initial = Some(initial);
                registry.secrets.push(account.headers.weak());
                registry.accounts.push(account);
            }
            Err(why) => registry.unavailable = why,
        }
        Self(Arc::new(Mutex::new(registry)))
    }

    pub(crate) fn for_host() -> Self {
        Self(Arc::new(Mutex::new(Registry {
            legacy: false,
            ..Self::empty()
        })))
    }

    pub(crate) fn are_from_env(&self) -> bool {
        self.read().legacy
    }

    fn empty() -> Registry {
        Registry {
            accounts: Vec::new(),
            legacy: true,
            legacy_initial: None,
            unavailable: "NUVO has no provider model available.".into(),
            secrets: Vec::new(),
            connecting: Vec::new(),
            spent: HashSet::new(),
            hidden: Default::default(),
        }
    }

    pub(crate) fn read(&self) -> std::sync::MutexGuard<'_, Registry> {
        lock(&self.0)
    }

    pub(crate) fn redact(&self, text: String) -> String {
        self.read().redact(text)
    }
}

impl Registry {
    pub(crate) fn set(&mut self, params: &Value) -> Result<Value, String> {
        let set: Set =
            Set::deserialize(params).map_err(|_| "NUVO could not read the provider account.")?;
        let id = set.provider_id;
        if id.is_empty() || id.contains('/') {
            return Err("A provider ID must be nonempty and contain no slash.".into());
        }
        let google = set
            .google_service_account
            .filter(|file| !file.is_null())
            .map(|file| Google::new(&file))
            .transpose()?;
        let chatgpt = match set.plan.as_deref() {
            None => None,
            Some(chatgpt::PLAN)
                if google.is_none() && set.base_url.is_empty() && set.headers.is_empty() =>
            {
                Some(ChatGpt::new(set.plan_data_home.as_deref())?)
            }
            Some(chatgpt::PLAN) => {
                return Err("A plan takes no address, no header and no key.".into());
            }
            Some(_) => return Err("NUVO does not know this plan.".into()),
        };
        let address = match (&google, &chatgpt) {
            (_, Some(plan)) => plan.models().to_string(),
            (Some(google), _) if set.base_url.is_empty() => google.address(),
            _ => set.base_url,
        };
        if google.is_some() {
            Google::check_address(&address, "baseUrl")?;
        }
        let url = provider_url(&address)?;
        if url.query().is_some() {
            return Err("A provider address cannot contain a query string.".into());
        }
        let mut headers = SecretHeaders::new(set.headers)?.with_google(google, &url)?;
        let on_plan = chatgpt.is_some();
        if let Some(chatgpt) = chatgpt {
            headers = headers.with_chatgpt(chatgpt);
        }
        let mut seen = HashSet::new();
        let mut models = Vec::new();
        let mut skipped = Vec::new();
        let has_auto = set
            .models
            .iter()
            .any(|model| model.id.eq_ignore_ascii_case(auto::ID));
        for model in set.models {
            let format = match model.format.as_str() {
                "openai-responses" if on_plan => Format::Responses,
                "openai-chat-completions" if !on_plan => Format::ChatCompletions,
                "openai-responses" if headers.google().is_none() => Format::Responses,
                "anthropic-messages" if !on_plan => Format::Messages,
                _ => {
                    skipped.push(model.id);
                    continue;
                }
            };
            if [model.context_window, model.tokens_per_minute]
                .into_iter()
                .flatten()
                .any(|limit| limit < MIN_WINDOW)
            {
                skipped.push(model.id);
                continue;
            }
            if model.id.is_empty()
                || model.max_output == Some(0)
                || !seen.insert(model.id.clone())
                || !model
                    .efforts
                    .iter()
                    .all(|effort| LEVELS.contains(&effort.as_str()))
                || model
                    .default_effort
                    .as_ref()
                    .is_some_and(|effort| !model.efforts.contains(effort))
            {
                return Err("The provider account contains an invalid model entry.".into());
            }
            let default = model.default_effort.clone().or_else(|| {
                ["medium", "high"]
                    .into_iter()
                    .find(|level| model.efforts.iter().any(|effort| effort == level))
                    .map(str::to_owned)
                    .or_else(|| model.efforts.first().cloned())
            });
            models.push(model.build(format!("{id}/"), format, default));
        }
        auto::offer(&mut models, &id, has_auto);
        let account = Account {
            id,
            label: set.label,
            url,
            headers,
            models,
        };
        let old_account = (!self.legacy).then_some(account.id.as_str());
        self.revoke_pending(old_account);
        if self.legacy {
            self.legacy = false;
            self.legacy_initial = None;
            self.accounts.clear();
            self.unavailable = "NUVO has no provider model available.".into();
        }
        self.secrets.push(account.headers.weak());
        self.spent.remove(&account.id);
        if let Some(existing) = self.accounts.iter_mut().find(|old| old.id == account.id) {
            *existing = account;
        } else {
            self.accounts.push(account);
        }
        self.secrets.retain(|headers| headers.strong_count() > 0);
        Ok(if skipped.is_empty() {
            json!({})
        } else {
            json!({"skipped": skipped})
        })
    }

    pub(crate) fn disable(&mut self, params: &Value) -> Result<Value, String> {
        let id = params["providerId"]
            .as_str()
            .filter(|id| !id.is_empty() && !id.contains('/'))
            .ok_or("A provider ID must be nonempty and contain no slash.")?;
        if params["reason"] == "budget" {
            self.spent.insert(id.into());
        } else {
            self.spent.remove(id);
        }
        self.revoke_pending(Some(id));
        self.accounts.retain(|account| account.id != id);
        self.secrets.retain(|headers| headers.strong_count() > 0);
        if self.accounts.is_empty() {
            self.legacy_initial = None;
        }
        Ok(json!({}))
    }

    pub(crate) fn redact(&self, text: String) -> String {
        self.redactions().redact(text)
    }

    pub(crate) fn redactions(&self) -> Redactions {
        let mut all = self.account_redactions();
        if self.hidden.on {
            all.2.extend(self.hidden.values.iter().cloned());
        }
        all
    }

    /// Without the values of private files.
    pub(crate) fn account_redactions(&self) -> Redactions {
        let accounts: Vec<_> = self
            .secrets
            .iter()
            .filter_map(SecretHeaders::upgrade)
            .collect();
        let tokens = accounts.iter().flat_map(SecretHeaders::tokens).collect();
        Redactions(accounts, tokens, proxy_passwords())
    }

    pub(crate) fn legacy(&self) -> bool {
        self.legacy
    }

    pub(crate) fn track_connection(&mut self, id: String, connection: &Arc<Connection>) {
        self.connecting
            .retain(|(_, connection)| connection.strong_count() > 0);
        self.connecting.push((id, Arc::downgrade(connection)));
    }

    fn revoke_pending(&mut self, provider: Option<&str>) {
        self.connecting.retain(|(id, connection)| {
            let Some(connection) = connection.upgrade() else {
                return false;
            };
            if provider.is_some_and(|provider| provider != id) {
                return true;
            }
            connection.revoke_pending();
            false
        });
    }
}

fn proxy_passwords() -> Vec<String> {
    let mut passwords = Vec::new();
    for name in [
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "https_proxy",
        "http_proxy",
        "all_proxy",
    ] {
        let Ok(address) = env::var(name) else {
            continue;
        };
        let address = if address.contains("://") {
            address
        } else {
            format!("http://{address}")
        };
        let Ok(url) = Url::parse(&address) else {
            continue;
        };
        let Some(encoded) = url.password() else {
            continue;
        };
        let escaped = encoded.replace('+', "%2B").replace('&', "%26");
        let mut query = url.clone();
        query.set_query(Some(&format!("value={escaped}")));
        let Some((_, decoded)) = query.query_pairs().next() else {
            continue;
        };
        if decoded.len() < SHORTEST_KEY {
            continue;
        }
        let raw = address
            .split_once("://")
            .unwrap()
            .1
            .split(['/', '?', '#'])
            .next()
            .and_then(|authority| authority.rsplit_once('@'))
            .and_then(|(user, _)| user.split_once(':'))
            .map(|(_, password)| password);
        passwords.extend(raw.into_iter().chain(Some(encoded)).map(str::to_owned));
        passwords.push(decoded.into_owned());
    }
    passwords
}

/// The accounts, and the tokens that some of them have at the moment.
#[derive(Default)]
pub(crate) struct Redactions(Vec<SecretHeaders>, Vec<String>, Vec<String>);

impl Redactions {
    pub(crate) fn redact(&self, text: String) -> String {
        let values: Vec<_> = self.secret_values().collect();
        crate::config::redact(text, &values)
    }

    /// Redact secret strings in data returned by a tool or provider.
    pub(crate) fn scrub_value(&self, value: &mut Value) -> bool {
        match value {
            Value::String(text) if self.secret_values().any(|secret| text.contains(secret)) => {
                *text = self.redact(std::mem::take(text));
                false
            }
            Value::Array(items) => {
                let mut clean = true;
                for item in items {
                    clean &= self.scrub_value(item);
                }
                clean
            }
            Value::Object(fields) => {
                let mut clean = true;
                for (name, mut item) in std::mem::take(fields) {
                    let name = if self.secret_values().any(|secret| name.contains(secret)) {
                        clean = false;
                        self.redact(name)
                    } else {
                        name
                    };
                    clean = self.scrub_value(&mut item) && clean;
                    fields.insert(name, item);
                }
                clean
            }
            _ => true,
        }
    }

    pub(crate) fn secret_values(&self) -> impl Iterator<Item = &str> {
        self.provider_values()
            .chain(self.2.iter().map(String::as_str))
    }

    pub(crate) fn provider_values(&self) -> impl Iterator<Item = &str> {
        let tokens = self.1.iter().map(String::as_str);
        self.0.iter().flat_map(SecretHeaders::values).chain(tokens)
    }
}

impl Account {
    fn legacy(base: Provider, list: &str) -> Result<(Self, Selection), String> {
        let mut url = base.url;
        let suffix = base.format.endpoint();
        let path = url
            .path()
            .strip_suffix(suffix)
            .unwrap_or(url.path())
            .to_owned();
        url.set_path(&path);
        let mut models = Vec::new();
        let mut initial = None;
        if !list.trim().is_empty() {
            let offered: Vec<Offered> = serde_json::from_str(list)
                .map_err(|_| "The host's list of models (NUVO_MODELS) cannot be read.")?;
            let mut seen = HashSet::new();
            for mut model in offered {
                let (account, deployment) = model
                    .id
                    .split_once('/')
                    .filter(|(account, model)| !account.is_empty() && !model.is_empty())
                    .ok_or("The host's list of models has a wrong entry.")?;
                let format = match model.format.as_str() {
                    "chat_completions" => Format::ChatCompletions,
                    "responses" => Format::Responses,
                    _ => return Err("The host's list of models has a wrong format.".into()),
                };
                if !seen.insert(model.id.clone())
                    || model.tokens_per_minute == Some(0)
                    || !model
                        .efforts
                        .iter()
                        .all(|effort| LEVELS.contains(&effort.as_str()))
                {
                    return Err("The host's list of models has a wrong entry.".into());
                }
                if initial.is_none() && (model.id == base.model || deployment == base.model) {
                    initial = Some(model.id.clone());
                    if deployment == base.model && format == base.format {
                        model.context_window = model.context_window.or(base.context_window);
                        model.tokens_per_minute =
                            model.tokens_per_minute.or(base.tokens_per_minute);
                    }
                    if model.efforts.is_empty() {
                        model.efforts.extend(base.effort.clone());
                    }
                }
                let prefix = format!("{account}/");
                let deployment = deployment.to_owned();
                if model.label.is_empty() {
                    model.label.clone_from(&model.id);
                }
                model.id = deployment;
                let effort = model.efforts.first().cloned();
                models.push(model.build(prefix, format, effort));
            }
        }
        let model = initial.unwrap_or_else(|| {
            let selection_id = base.selection_id;
            models.insert(
                0,
                Model {
                    selection_id: selection_id.clone(),
                    label: base.model.clone(),
                    id: base.model,
                    format: base.format,
                    window: base.context_window,
                    tokens_per_minute: base.tokens_per_minute,
                    max_output: base.max_output,
                    adaptive_thinking: base.adaptive_thinking,
                    // Which ones it takes only the provider knows. Without a word none is sent.
                    efforts: LEVELS.map(str::to_owned).to_vec(),
                    default_effort: base.effort.clone(),
                    rated: None,
                    price: base.price,
                    strength: None,
                    automatic: false,
                },
            );
            selection_id
        });
        let id = model
            .split_once('/')
            .map_or(base.provider_id.as_str(), |(id, _)| id)
            .to_owned();
        let account = Self {
            label: id.clone(),
            id,
            url,
            headers: base.headers,
            models,
        };
        Ok((
            account,
            Selection {
                model,
                effort: base.effort,
                auto: None,
            },
        ))
    }
}

impl Offered {
    fn build(self, prefix: String, format: Format, default_effort: Option<String>) -> Model {
        Model {
            selection_id: prefix + &self.id,
            label: if self.label.is_empty() {
                self.id.clone()
            } else {
                self.label
            },
            id: self.id,
            format,
            window: self.context_window,
            tokens_per_minute: self.tokens_per_minute,
            max_output: self.max_output,
            adaptive_thinking: self.adaptive_thinking,
            efforts: self.efforts,
            default_effort,
            price: self.price.as_ref().and_then(Price::usd),
            rated: self
                .price
                .zip(self.strength)
                .and_then(|(price, strength)| Rated::new(price, strength)),
            strength: self.strength,
            automatic: false,
        }
    }
}

impl Registry {
    fn models(&self) -> impl Iterator<Item = (&Account, &Model)> {
        self.accounts
            .iter()
            .flat_map(|account| account.models.iter().map(move |model| (account, model)))
    }

    /// Where the sign-ins of the plans stand.
    pub(crate) fn sign_ins(&self) -> Vec<PathBuf> {
        let plans = self.accounts.iter().filter_map(|a| a.headers.chatgpt());
        plans.map(|plan| plan.folder().to_owned()).collect()
    }

    fn find(&self, id: &str) -> Option<(&Account, &Model)> {
        self.models().find(|(_, model)| model.selection_id == id)
    }

    pub(crate) fn list(&self) -> Value {
        let providers: Vec<_> = self.accounts.iter().map(|account| {
            let models: Vec<_> = account.models.iter().map(|model| &model.id).collect();
            let mut listed = json!({"providerId": account.id, "label": account.label, "baseUrl": account.url.as_str(), "models": models});
            if account.headers.chatgpt().is_some() {
                listed["plan"] = json!(chatgpt::PLAN);
            }
            listed
        }).collect();
        json!({"providers": providers})
    }

    pub(crate) fn initial(&self) -> Option<Selection> {
        self.legacy_initial.clone().or_else(|| {
            let (_, model) = self.models().find(|(_, model)| !model.automatic)?;
            Some(model.select(None))
        })
    }

    pub(crate) fn env_partner(&self, list: &str, name: &str) -> Result<Selection, String> {
        let unknown = "Choose a model from NUVO_MODELS for NUVO_PARTNER.";
        let offered: Vec<Offered> = serde_json::from_str(list).map_err(|_| unknown)?;
        let id = if let Some(model) = offered.iter().find(|model| model.id == name) {
            &model.id
        } else {
            let mut matches = offered
                .iter()
                .filter(|model| model.id.split_once('/').is_some_and(|(_, id)| id == name));
            let model = matches.next().filter(|_| matches.next().is_none());
            &model.ok_or(unknown)?.id
        };
        self.partner(id).ok_or_else(|| unknown.into())
    }

    /// An order names a model only, never a thought level or several words.
    pub(crate) fn second(
        &self,
        current: Option<&Selection>,
        model: &str,
        who: &str,
    ) -> Result<Selection, String> {
        let unknown = || format!("The {who} model is not configured for this account.");
        let model = model.trim();
        self.require_concrete(model)?;
        if model.split_whitespace().count() != 1 || LEVELS.contains(&model) {
            return Err(unknown());
        }
        let next = self.command(current, model).map_err(|_| unknown())?;
        if current.is_some_and(|current| self.same_model(current, &next)) {
            return Err(format!("The {who} must be another model."));
        }
        Ok(next)
    }

    pub(crate) fn reviewer(
        &self,
        worker: Option<&Selection>,
        name: &str,
    ) -> Result<(Selection, String), String> {
        let different = |next: &Selection| {
            worker.is_none_or(|worker| {
                !self.same_model(worker, next)
                    && !self
                        .find(&worker.model)
                        .zip(self.find(&next.model))
                        .is_some_and(|((worker_account, worker), (review_account, reviewer))| {
                            worker.id == reviewer.id && worker_account.url == review_account.url
                        })
            })
        };
        // The account that did the work comes first, then the strongest model, then the list's order.
        let another = || {
            // Also when that model is no longer offered.
            let account = worker.and_then(|worker| Some(worker.model.split_once('/')?.0));
            let rank = |(place, model): &(&Account, &Model)| {
                (account == Some(place.id.as_str()), model.strength)
            };
            self.models()
                .filter(|(_, model)| !model.automatic && different(&model.select(None)))
                .reduce(|best, next| {
                    if rank(&next) > rank(&best) {
                        next
                    } else {
                        best
                    }
                })
                .map(|(_, model)| model.select(None))
        };
        let missing = || "Set up another model to review this change.".to_owned();
        let next = if name.is_empty() {
            another().ok_or_else(missing)?
        } else {
            // When two accounts offer the name, the one that did the work is meant.
            let near = || {
                let (account, _) = worker?.model.split_once('/')?;
                self.models()
                    .find(|(place, model)| place.id == account && self.is_named(place, model, name))
            };
            let (_, model) = match self.find(name).or_else(near) {
                Some(found) => found,
                None => self
                    .named_model(name)?
                    .ok_or("Choose a review model from the chat's model list.")?,
            };
            if model.automatic {
                return Err(auto::CHATS_ONLY.into());
            }
            let next = model.select(None);
            if !different(&next) {
                if another().is_none() {
                    return Err(missing());
                }
                return Err("Choose a review model different from the worker's model.".into());
            }
            next
        };
        let name = self.find(&next.model).map_or_else(
            || next.model.clone(),
            |(account, model)| self.shown_name(account, model),
        );
        Ok((next, name))
    }

    /// A person writes a model as the list shows it or as the provider calls it.
    fn is_named(&self, account: &Account, model: &Model, word: &str) -> bool {
        [&model.id, &model.label, &self.shown_name(account, model)]
            .iter()
            .any(|name| name.eq_ignore_ascii_case(word))
    }

    /// The label of a model, with its account when two accounts offer the same.
    fn shown_name(&self, account: &Account, model: &Model) -> String {
        let duplicate = self.models().any(|(other, offered)| {
            other.id != account.id
                && (offered.id.eq_ignore_ascii_case(&model.id) || offered.label == model.label)
        });
        if duplicate && !model.automatic {
            format!("{} ({})", model.label, account.label)
        } else {
            model.label.clone()
        }
    }

    pub(crate) fn same_model(&self, first: &Selection, second: &Selection) -> bool {
        // The same model may be offered under two names.
        let place = |one: &Selection| {
            self.provider(Some(one)).ok().map(|one| {
                let path = one.url.path();
                let path = path.strip_suffix(one.format.endpoint()).unwrap_or(path);
                let place = (one.url.authority().to_owned(), path.to_owned());
                (place, one.model)
            })
        };
        first.model == second.model
            || place(first)
                .zip(place(second))
                .is_some_and(|(first, second)| first == second)
    }

    pub(crate) fn pair_conflict(
        &self,
        leader: &Selection,
        partner: &Selection,
    ) -> Option<&'static str> {
        let Some(auto) = leader.auto.as_deref() else {
            return self.same_model(leader, partner).then_some(SAME_MODELS);
        };
        let offered = self.auto_models(&leader.model);
        let same = |model: &str| {
            let concrete = Selection {
                model: model.into(),
                effort: None,
                auto: None,
            };
            self.same_model(&concrete, partner)
        };
        if let Choice::Chosen { model, .. } = auto
            && offered
                .iter()
                .any(|offered| !offered.automatic && offered.selection_id == *model)
        {
            return same(model).then_some(SAME_MODELS);
        }
        // Auto's first choice may cost a request. Make sure it can only choose a different model.
        offered
            .iter()
            .any(|model| model.rated.is_some() && same(&model.selection_id))
            .then_some(AUTO_CONFLICT)
    }

    fn named_model(&self, word: &str) -> Result<Option<(&Account, &Model)>, String> {
        let full = self.find(word).or_else(|| {
            self.models()
                .find(|(_, model)| model.selection_id.eq_ignore_ascii_case(word))
        });
        if full.is_some() {
            return Ok(full);
        }
        let matches: Vec<_> = self
            .models()
            .filter(|(account, model)| self.is_named(account, model, word))
            .collect();
        if matches.len() > 1 {
            let choices: Vec<_> = matches
                .iter()
                .map(|(_, model)| model.selection_id.as_str())
                .collect();
            return Err(format!(
                "NUVO: {word} matches several models. Choose {}.",
                choices.join(", ")
            ));
        }
        Ok(matches.first().copied())
    }

    pub(crate) fn require_concrete(&self, name: &str) -> Result<(), String> {
        if auto::named(name)
            && !self
                .named_model(name)
                .ok()
                .flatten()
                .is_some_and(|(_, model)| !model.automatic)
        {
            return Err(auto::CHATS_ONLY.into());
        }
        Ok(())
    }

    /// The words after `/model`: a model, with or without its account, and an effort.
    pub(crate) fn command(
        &self,
        current: Option<&Selection>,
        words: &str,
    ) -> Result<Selection, String> {
        let mut next = current.cloned();
        let (mut chosen, mut level) = (false, false);
        for word in words.split_whitespace() {
            // After the model a level is a level, even where another model has that name.
            if let Some(selection) = &mut next
                && chosen
                && LEVELS.contains(&word)
            {
                selection.effort = Some(word.into());
                level = true;
                continue;
            }
            if let Some((_, model)) = self.named_model(word)? {
                chosen = true;
                next = Some(model.select(next.as_ref()));
            } else if LEVELS.contains(&word) {
                if let Some(selection) = &mut next {
                    selection.effort = Some(word.into());
                    level = true;
                }
            } else {
                return Err(format!("NUVO: there is no model or effort {word} here."));
            }
        }
        let next = next.ok_or("NUVO: Choose a model using its full name.")?;
        let model = self.find(&next.model);
        if level && model.is_some_and(|(_, model)| model.efforts.is_empty()) {
            return Err(format!(
                "NUVO: {} offers no effort to choose, so nothing was changed.",
                next.model
            ));
        }
        Ok(next)
    }

    pub(crate) fn describe(&self, selection: &Selection) -> String {
        let effort = self
            .find(&selection.model)
            .and_then(|(_, model)| model.effort(selection.effort.as_deref()))
            .map_or_else(String::new, |effort| format!(", effort {effort}"));
        let offered: Vec<_> = self
            .models()
            .map(|(_, model)| model.selection_id.as_str())
            .collect();
        format!(
            "NUVO: this chat uses {}{effort}.\nOffered: {}.",
            selection.model,
            offered.join(", ")
        )
    }

    pub(crate) fn options(&self, selection: Option<&Selection>) -> Value {
        self.chat_options(selection, None)
    }

    pub(crate) fn chat_options(
        &self,
        selection: Option<&Selection>,
        partner: Option<&str>,
    ) -> Value {
        let offered = |with_auto| {
            self.models()
                .filter(move |(_, model)| with_auto || !model.automatic)
                .map(|(account, model)| {
                    (model.selection_id.as_str(), self.shown_name(account, model))
                })
        };
        let mut options = Vec::new();
        if partner.is_some() || selection.is_some() || self.models().next().is_some() {
            options.push(select(
                "model",
                "Model",
                selection.map_or("", |selection| selection.model.as_str()),
                offered(true),
            ));
        }
        if let Some(partner) = partner {
            options.push(select(
                "partner",
                "Partner",
                partner,
                std::iter::once(("none", "None".into())).chain(offered(false)),
            ));
        }
        if let Some(selection) = selection
            && let Some((_, model)) = self.find(&selection.model)
            && let Some(effort) = model.effort(selection.effort.as_deref())
        {
            let efforts = model
                .efforts
                .iter()
                .map(|effort| (effort.as_str(), effort.clone()));
            options.push(select("thought_level", "Effort", effort, efforts));
        }
        json!(options)
    }

    pub(crate) fn partner(&self, id: &str) -> Option<Selection> {
        let (_, model) = self.find(id).filter(|(_, model)| !model.automatic)?;
        Some(model.select(None))
    }

    pub(crate) fn select(
        &self,
        current: Option<&Selection>,
        id: &str,
        value: &str,
    ) -> Result<Selection, String> {
        match id {
            "model" if let Some((_, model)) = self.find(value) => Ok(model.select(current)),
            "thought_level"
                if LEVELS.contains(&value)
                    && let Some(current) = current
                    && self.find(&current.model).is_some() =>
            {
                let mut selection = current.clone();
                selection.effort = Some(value.into());
                Ok(selection)
            }
            _ => Err("NUVO does not offer that configuration option or value.".into()),
        }
    }

    pub(crate) fn provider(&self, selection: Option<&Selection>) -> Result<Provider, RequestError> {
        self.resolve(selection).map(|(provider, _, _)| provider)
    }

    pub(crate) fn auto_models(&self, id: &str) -> &[Model] {
        if self.legacy {
            return &[];
        }
        id.split_once('/')
            .and_then(|(id, _)| self.accounts.iter().find(|account| account.id == id))
            .map_or(&[], |account| &account.models)
    }

    pub(crate) fn missing_model(&self, model: &str) -> RequestError {
        let id = model.split_once('/').map_or("", |(id, _)| id);
        // Models that came in the environment all belong to one account.
        if self.spent.contains(id) || self.legacy && !self.spent.is_empty() {
            RequestError::budget_reached(model)
        } else {
            RequestError::model_gone(model, self.legacy)
        }
    }

    pub(crate) fn resolve(
        &self,
        selection: Option<&Selection>,
    ) -> Result<(Provider, &SecretHeaders, &str), RequestError> {
        let selection = selection.ok_or_else(|| {
            if self.legacy {
                RequestError::from(self.unavailable.clone())
            } else {
                RequestError::choose_model()
            }
        })?;
        let (account, model) = self
            .find(&selection.model)
            .ok_or_else(|| self.missing_model(&selection.model))?;
        if model.automatic || selection.auto.is_some() {
            return Err(auto::CHATS_ONLY.into());
        }
        let mut url = account.url.clone();
        if account.headers.google().is_some() {
            google::complete(&mut url, model.format, &model.id);
        } else {
            model.format.complete(&mut url);
        }
        let provider_id = model
            .selection_id
            .split_once('/')
            .map_or(account.id.as_str(), |(id, _)| id);
        let provider = Provider {
            url,
            model: model.id.clone(),
            format: model.format,
            effort: model.effort(selection.effort.as_deref()).map(str::to_owned),
            context_window: model.window,
            tokens_per_minute: model.tokens_per_minute,
            max_output: model.max_output,
            adaptive_thinking: model.adaptive_thinking,
            headers: SecretHeaders::default(),
            provider_id: provider_id.into(),
            legacy: self.legacy,
            selection_id: model.selection_id.clone(),
            price: model.price,
            plan: account.headers.chatgpt().map(|_| chatgpt::PLAN),
            account: account
                .headers
                .chatgpt()
                .map(ChatGpt::account)
                .unwrap_or_default(),
        };
        Ok((provider, &account.headers, &account.id))
    }
}

impl Model {
    pub(crate) fn automatic<'a>(account: &str, models: impl Iterator<Item = &'a Self>) -> Self {
        let levels: HashSet<_> = models
            .flat_map(|model| model.efforts.iter().map(String::as_str))
            .collect();
        let efforts = LEVELS
            .into_iter()
            .filter(|level| levels.contains(level))
            .map(str::to_owned)
            .collect();
        Self {
            id: auto::ID.into(),
            selection_id: format!("{account}/{}", auto::ID),
            label: "Auto".into(),
            format: Format::ChatCompletions,
            window: None,
            tokens_per_minute: None,
            max_output: None,
            adaptive_thinking: false,
            efforts,
            default_effort: None,
            rated: None,
            price: None,
            strength: None,
            automatic: true,
        }
    }

    fn select(&self, current: Option<&Selection>) -> Selection {
        Selection {
            model: self.selection_id.clone(),
            effort: current.and_then(|old| old.effort.clone()),
            auto: self.automatic.then(|| {
                current
                    .filter(|old| old.model == self.selection_id)
                    .and_then(|old| old.auto.clone())
                    .unwrap_or_else(|| Arc::new(Choice::Pending))
            }),
        }
    }

    /// The wanted effort, or the nearest one this model accepts; the stronger of two.
    fn effort(&self, wanted: Option<&str>) -> Option<&str> {
        let level = |effort: &str| LEVELS.iter().position(|level| *level == effort);
        let Some(wanted) = wanted.and_then(level) else {
            return self.default_effort.as_deref();
        };
        self.efforts
            .iter()
            .filter_map(|effort| Some((level(effort)?, effort)))
            .min_by_key(|(level, _)| (level.abs_diff(wanted), usize::MAX - level))
            .map(|(_, effort)| effort.as_str())
    }
}

fn select<'a>(
    category: &str,
    name: &str,
    current: &str,
    options: impl IntoIterator<Item = (&'a str, String)>,
) -> Value {
    let options: Vec<_> = options
        .into_iter()
        .map(|(value, name)| json!({"value": value, "name": name}))
        .collect();
    json!({"id": category, "category": category, "name": name, "type": "select", "currentValue": current, "options": options})
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_passwords_are_redacted_from_child_output_and_values() {
        const NAMES: [&str; 6] = [
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "https_proxy",
            "http_proxy",
            "all_proxy",
        ];
        let variant = env::var("NUVO_TEST_PROXY_CHILD").unwrap_or_default();
        let (encoded, decoded) = match variant.as_str() {
            "short" => ("%63".repeat(7), "c".repeat(7)),
            "unicode" => (
                format!("{}é+&", "a".repeat(4)),
                format!("{}é+&", "a".repeat(4)),
            ),
            _ => {
                let decoded = format!("{}@+&{}", "a".repeat(3), "b".repeat(2));
                (decoded.replace('@', "%40"), decoded)
            }
        };
        if !variant.is_empty() {
            let output = crate::config::child("env").output().unwrap();
            assert!(output.status.success());
            let output = String::from_utf8(output.stdout).unwrap();
            assert!(output.contains(&encoded));
            let redactions = Accounts::for_host().read().redactions();
            let clean = redactions.redact(format!("{output} {decoded}"));
            assert_eq!(clean.contains(&encoded), variant == "short");
            assert_eq!(clean.contains(&decoded), variant == "short");
            let mut value = json!({"result": format!("{encoded} {decoded}")});
            assert_eq!(redactions.scrub_value(&mut value), variant == "short");
            assert_eq!(value.to_string().contains(&encoded), variant == "short");
            assert_eq!(value.to_string().contains(&decoded), variant == "short");
            return;
        }
        for variant in ["long", "short", "unicode"] {
            let encoded = match variant {
                "short" => "%63".repeat(7),
                "unicode" => format!("{}é+&", "a".repeat(4)),
                _ => encoded.clone(),
            };
            for name in NAMES {
                let mut child = std::process::Command::new(env::current_exe().unwrap());
                for name in NAMES {
                    child.env_remove(name);
                }
                let output = child
                    .args([
                        "--exact",
                        "options::tests::proxy_passwords_are_redacted_from_child_output_and_values",
                    ])
                    .env("NUVO_TEST_PROXY_CHILD", variant)
                    .env(name, format!("http://user:{encoded}@localhost:1234"))
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "proxy test failed for {name}, {variant}"
                );
            }
        }
    }

    #[test]
    fn partner_is_after_model_with_its_default_effort_and_without_auto() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let price = json!({"currency":"USD","perTokens":1000,"input":1,"output":1});
        catalog
            .set(&json!({
                "providerId": "a", "label": "A", "baseUrl": "https://example.test",
                "headers": {},
                "models": [
                    {"id":"one","format":"openai-chat-completions","strength":"easy","price":price},
                    {"id":"two","format":"openai-chat-completions","strength":"hard","price":price,
                     "efforts":["low","high"],"defaultEffort":"high"}
                ]
            }))
            .unwrap();
        let leader = catalog.command(None, "a/two low").unwrap();
        let partner = catalog.partner("a/two").unwrap();
        let mut automatic = catalog.select(None, "model", "a/auto").unwrap();
        assert_eq!(
            catalog.pair_conflict(&automatic, &partner),
            Some(AUTO_CONFLICT)
        );
        automatic.auto = Some(Arc::new(Choice::Chosen {
            class: Strength::Easy,
            model: "a/one".into(),
        }));
        assert_eq!(catalog.pair_conflict(&automatic, &partner), None);
        assert_eq!(
            catalog.pair_conflict(&automatic, &catalog.partner("a/one").unwrap()),
            Some(SAME_MODELS)
        );
        assert!(catalog.partner("a/auto").is_none());
        assert!(catalog.same_model(&leader, &partner));
        assert_eq!(
            catalog.provider(Some(&partner)).unwrap().effort.as_deref(),
            Some("high")
        );
        let options = catalog.chat_options(Some(&leader), Some(&partner.model));
        assert_eq!(options[0]["options"][0]["value"], "a/auto");
        assert_eq!(options[2]["currentValue"], "low");
        assert_eq!(
            options[1],
            json!({
                "id":"partner", "category":"partner", "name":"Partner", "type":"select",
                "currentValue":"a/two", "options":[
                    {"value":"none","name":"None"},
                    {"value":"a/one","name":"one"},
                    {"value":"a/two","name":"two"}
                ]
            })
        );
        assert_eq!(
            catalog.options(Some(&leader)),
            json!([options[0], options[2]])
        );
    }

    const LIST: &str = r#"[
        {"id": "azure/gpt", "format": "responses", "window": 200000, "efforts": ["medium", "low", "high"]},
        {"id": "azure/deep", "format": "chat_completions", "window": 1000000, "efforts": ["high", "low", "max"]},
        {"id": "azure/plain", "format": "chat_completions"}
    ]"#;

    fn base() -> Provider {
        let text = |text: &str| Some(text.to_owned());
        Provider::new(
            text("http://localhost/v1"),
            None,
            text("responses"),
            text("gpt"),
            None,
        )
        .unwrap()
    }

    #[test]
    fn legacy_model_uses_its_offered_format() {
        let accounts = Accounts::from_start(Ok(base()), LIST);
        let catalog = accounts.read();
        let provider = catalog.provider(catalog.initial().as_ref()).unwrap();
        assert!(provider.format == Format::Responses);
    }

    #[test]
    fn offered_output_limit_reaches_the_provider() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let account = json!({"providerId":"sample","label":"Sample",
            "baseUrl":"https://example.test/v1","headers":{},
            "models":[{"id":"first","label":"First","format":"openai-chat-completions",
                "maxOutput":4096}]});
        catalog.set(&account).unwrap();
        let provider = catalog.provider(catalog.initial().as_ref()).unwrap();
        assert_eq!(provider.max_output, Some(4096));
    }

    #[test]
    fn each_model_brings_its_format_window_and_efforts() {
        let accounts = Accounts::from_start(Ok(base()), LIST);
        let catalog = accounts.read();
        let start = catalog.initial().unwrap();
        let first = catalog.provider(Some(&start)).unwrap();
        assert_eq!(first.effort.as_deref(), Some("medium"));
        assert_eq!(first.context_window, Some(200_000));
        let deep = catalog.select(Some(&start), "model", "azure/deep").unwrap();
        let provider = catalog.provider(Some(&deep)).unwrap();
        assert!(provider.format == Format::ChatCompletions);
        assert_eq!(provider.effort.as_deref(), Some("high"));
        assert_eq!(provider.context_window, Some(1_000_000));
        // A level this model lacks becomes its nearest one, and the host is told so.
        let medium = catalog
            .select(Some(&deep), "thought_level", "medium")
            .unwrap();
        let provider = catalog.provider(Some(&medium)).unwrap();
        assert_eq!(provider.effort.as_deref(), Some("high"));
        assert_eq!(catalog.options(Some(&medium))[1]["currentValue"], "high");
        // Back on the first model the wanted level counts again.
        let back = catalog.select(Some(&medium), "model", "azure/gpt").unwrap();
        let provider = catalog.provider(Some(&back)).unwrap();
        assert_eq!(provider.effort.as_deref(), Some("medium"));
        let plain = catalog.select(Some(&back), "model", "azure/plain").unwrap();
        assert_eq!(catalog.provider(Some(&plain)).unwrap().effort, None);
        assert_eq!(catalog.options(Some(&plain)).as_array().unwrap().len(), 1);
        assert!(catalog.select(Some(&back), "model", "azure/other").is_err());
        assert!(
            catalog
                .select(Some(&back), "thought_level", "huge")
                .is_err()
        );
    }

    #[test]
    fn the_model_command_takes_short_names_and_refuses_unknown_ones() {
        let accounts = Accounts::from_start(Ok(base()), LIST);
        let catalog = accounts.read();
        let start = catalog.initial().unwrap();
        let next = catalog.command(Some(&start), " Deep low").unwrap();
        assert!(
            catalog
                .describe(&next)
                .starts_with("NUVO: this chat uses azure/deep, effort low.")
        );
        let kept = catalog.command(Some(&next), "").unwrap();
        assert_eq!(catalog.describe(&kept), catalog.describe(&next));
        assert!(catalog.second(Some(&start), " Deep ", "reviewer").is_ok());
        assert_eq!(
            catalog
                .second(Some(&start), "azure/gpt", "reviewer")
                .err()
                .unwrap(),
            "The reviewer must be another model."
        );
        let twice = Accounts::from_start(
            Ok(base()),
            r#"[
            {"id": "one/gpt", "format": "responses"}, {"id": "two/gpt", "format": "responses"}]"#,
        );
        let twice = twice.read();
        assert_eq!(
            twice
                .second(twice.initial().as_ref(), "two/gpt", "reviewer")
                .err()
                .unwrap(),
            "The reviewer must be another model."
        );
        // The same model through the other way to ask is the same model too.
        let both = Accounts::from_start(
            Ok(base()),
            r#"[
            {"id": "one/gpt", "format": "responses"}, {"id": "two/gpt", "format": "chat_completions"}]"#,
        );
        let both = both.read();
        assert!(
            both.second(both.initial().as_ref(), "two/gpt", "reviewer")
                .is_err()
        );
        assert!(catalog.second(Some(&start), " low ", "reviewer").is_err());
        assert!(
            catalog
                .second(Some(&start), "Deep low", "reviewer")
                .is_err()
        );
        assert!(catalog.command(Some(&start), "other").is_err());
        assert!(catalog.command(Some(&start), "deep huge").is_err());
    }

    #[test]
    fn a_level_after_the_model_is_no_other_model() {
        let accounts = Accounts::from_start(
            Ok(base()),
            r#"[
            {"id": "one/gpt", "format": "responses", "efforts": ["low", "high"]},
            {"id": "two/high", "format": "responses"}]"#,
        );
        let catalog = accounts.read();
        let next = catalog.command(None, "one/gpt high").unwrap();
        assert_eq!(next.model, "one/gpt");
        assert_eq!(next.effort.as_deref(), Some("high"));
        assert_eq!(catalog.command(None, "high").unwrap().model, "two/high");
    }

    #[test]
    fn an_effort_that_the_person_chooses_is_sent_or_refused_in_words() {
        let mut base = base();
        (base.model, base.effort) = ("gpt-5".into(), None);
        base.selection_id = "work/gpt-5".into();
        let accounts = Accounts::from_start(Ok(base), "");
        let catalog = accounts.read();
        let start = catalog.initial().unwrap();
        let effort = |selection| catalog.provider(Some(selection)).unwrap().effort;
        assert_eq!(effort(&start), None);
        assert_eq!(catalog.options(Some(&start)).as_array().unwrap().len(), 1);
        let high = catalog.command(Some(&start), "gpt-5 high").unwrap();
        assert_eq!(effort(&high).as_deref(), Some("high"));
        assert!(catalog.describe(&high).contains("effort high"));

        let list = r#"[{"id": "azure/plain", "format": "chat_completions", "efforts": []}]"#;
        let accounts = Accounts::from_start(Ok(self::base()), list);
        let catalog = accounts.read();
        let start = catalog.initial();
        let refused = catalog.command(start.as_ref(), "plain high").err().unwrap();
        assert!(
            refused.contains("azure/plain offers no effort"),
            "{refused}"
        );
        assert!(catalog.command(start.as_ref(), "plain").is_ok());
    }

    #[test]
    fn the_wanted_level_stays_when_the_list_names_none() {
        let mut base = base();
        base.effort = Some("high".into());
        let list = r#"[{"id": "work/gpt", "format": "responses"}, {"id": "work/second", "format": "responses"}]"#;
        let accounts = Accounts::from_start(Ok(base), list);
        let mut catalog = accounts.read();
        let start = catalog.initial().unwrap();
        let effort = |selection| catalog.provider(Some(selection)).unwrap().effort;
        assert_eq!(effort(&start).as_deref(), Some("high"));
        let second = catalog.second(Some(&start), "second", "reviewer").unwrap();
        assert_eq!(effort(&second), None);
        // One account serves the whole list, under whatever name.
        catalog
            .disable(&json!({"providerId": "work", "reason": "budget"}))
            .unwrap();
        let error = catalog.provider(Some(&second)).err().unwrap();
        assert_eq!(error.data.unwrap()["kind"], "budget_reached");
    }

    #[test]
    fn a_wrong_list_is_refused() {
        for list in [
            "azure/gpt=responses",
            r#"[{"id": "gpt", "format": "responses"}]"#,
            r#"[{"id": "azure/gpt", "format": "other"}]"#,
            r#"[{"id": "azure/gpt", "format": "responses", "efforts": ["huge"]}]"#,
            r#"[{"id": "a/b", "format": "responses"}, {"id": "a/b", "format": "responses"}]"#,
        ] {
            assert!(Account::legacy(base(), list).is_err(), "{list}");
        }
    }

    fn offered() -> Value {
        json!({"providerId":"sample","label":"Sample","baseUrl":"https://example.test/v1",
        "headers":{},"models":[
            {"id":"first","label":"First","format":"openai-chat-completions"},
            {"id":"second","label":"Second","format":"openai-chat-completions"}
        ]})
    }

    #[test]
    fn a_review_takes_the_strongest_other_model_of_the_account() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let account = |id: &str, models: &[(&str, &str)]| {
            let mut account = offered();
            account["providerId"] = json!(id);
            account["models"] = models
                .iter()
                .map(|(id, strength)| {
                    json!({"id":id,"label":id,"format":"openai-chat-completions","strength":strength})
                })
                .collect();
            account
        };
        catalog
            .set(&account("other", &[("elsewhere", "hard")]))
            .unwrap();
        catalog
            .set(&account(
                "own",
                &[("small", "easy"), ("worker", "hard"), ("good", "normal")],
            ))
            .unwrap();
        for (worker, expected) in [
            ("own/worker", "own/good"),
            ("other/elsewhere", "own/worker"),
        ] {
            let worker = catalog.select(None, "model", worker).unwrap();
            let (reviewer, _) = catalog.reviewer(Some(&worker), "").unwrap();
            assert_eq!(reviewer.model, expected);
        }

        // A name that both accounts offer means the one that did the work.
        catalog
            .set(&account(
                "other",
                &[("elsewhere", "hard"), ("good", "hard")],
            ))
            .unwrap();
        for account in ["own", "other"] {
            let worker = catalog.models().find(|(place, _)| place.id == account);
            let worker = worker.unwrap().1.select(None);
            let (reviewer, name) = catalog.reviewer(Some(&worker), "Good").unwrap();
            assert_eq!(reviewer.model, format!("{account}/good"));
            assert_eq!(name, "good (Sample)");
            let (reviewer, _) = catalog.reviewer(Some(&worker), "other/good").unwrap();
            assert_eq!(reviewer.model, "other/good");
        }

        // The model that did the work is gone; its account still comes first.
        let worker = catalog.select(None, "model", "own/worker").unwrap();
        catalog.set(&account("own", &[("backup", "easy")])).unwrap();
        let (reviewer, _) = catalog.reviewer(Some(&worker), "").unwrap();
        assert_eq!(reviewer.model, "own/backup");

        // The name that the app shows works too.
        let mut named = account("own", &[("worker", "hard"), ("second", "normal")]);
        named["models"][1]["label"] = json!("Project Reviewer");
        catalog.set(&named).unwrap();
        let worker = catalog.select(None, "model", "own/worker").unwrap();
        for name in ["Project Reviewer", "project reviewer", "second"] {
            let (reviewer, _) = catalog.reviewer(Some(&worker), name).unwrap();
            assert_eq!(reviewer.model, "own/second", "{name}");
        }
    }

    #[test]
    fn usd_prices_follow_the_model_even_without_a_strength() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let mut account = offered();
        let price =
            json!({"currency":"USD", "perTokens":1000, "input":2, "cachedInput":1, "output":4});
        account["models"][0]["price"] = price.clone();
        catalog.set(&account).unwrap();
        let provider = catalog.provider(catalog.initial().as_ref()).unwrap();
        let price = provider.price.unwrap();
        assert_eq!(price.input, 0.002);
        assert_eq!(price.cached_input, Some(0.001));
        assert_eq!(price.output, 0.004);
        for bad in [
            json!({"currency":"EUR", "perTokens":1000, "input":2, "output":4}),
            json!({"currency":"USD", "perTokens":0, "input":2, "output":4}),
            json!({"currency":"USD", "perTokens":1000, "input":-1, "output":4}),
            json!({"currency":"USD", "perTokens":1000, "input":2, "cachedInput":-1, "output":4}),
        ] {
            account["models"][0]["price"] = bad;
            catalog.set(&account).unwrap();
            assert!(
                catalog
                    .provider(catalog.initial().as_ref())
                    .unwrap()
                    .price
                    .is_none()
            );
        }
    }

    #[test]
    fn accounts_without_price_and_strength_are_as_before() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        assert_eq!(catalog.set(&offered()).unwrap().to_string(), "{}");
        assert_eq!(
            catalog.list().to_string(),
            r#"{"providers":[{"providerId":"sample","label":"Sample","baseUrl":"https://example.test/v1","models":["first","second"]}]}"#
        );
        let initial = catalog.initial().unwrap();
        assert_eq!(
            serde_json::to_string(&initial).unwrap(),
            r#"{"model":"sample/first","effort":null}"#
        );
        assert_eq!(
            catalog.options(Some(&initial)).to_string(),
            r#"[{"id":"model","category":"model","name":"Model","type":"select","currentValue":"sample/first","options":[{"value":"sample/first","name":"First"},{"value":"sample/second","name":"Second"}]}]"#
        );
    }

    #[test]
    fn auto_needs_two_models_with_price_and_strength() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let mut account = offered();
        let price = json!({"currency":"USD","perTokens":1000,"input":1,"cachedInput":0,"output":2});
        account["models"][0]["price"] = price.clone();
        account["models"][0]["strength"] = json!("easy");
        account["models"][1]["price"] = price;
        for unknown in [json!(null), json!({}), json!("other")] {
            account["models"][1]["strength"] = unknown;
            assert!(catalog.set(&account).is_ok());
            assert_eq!(
                catalog.list()["providers"][0]["models"],
                json!(["first", "second"])
            );
        }
        account["models"][1]["strength"] = json!("normal");
        account["models"][1]["price"]["currency"] = json!("EUR");
        assert!(catalog.set(&account).is_ok());
        assert_eq!(
            catalog.list()["providers"][0]["models"],
            json!(["first", "second"])
        );
        account["models"][1]["price"]["currency"] = json!("USD");
        for bad_price in [json!(0), json!(-1), json!("unknown")] {
            account["models"][1]["price"]["perTokens"] = bad_price;
            assert!(catalog.set(&account).is_ok());
            assert_eq!(
                catalog.list()["providers"][0]["models"],
                json!(["first", "second"])
            );
        }
        account["models"][1]["price"]["perTokens"] = json!(1000);
        assert!(catalog.set(&account).is_ok());
        assert_eq!(
            catalog.list()["providers"][0]["models"],
            json!(["auto", "first", "second"])
        );
        let initial = catalog.initial().unwrap();
        assert_eq!(
            catalog.options(Some(&initial))[0]["options"][0],
            json!({"value":"sample/auto","name":"Auto"})
        );
        assert_eq!(initial.model, "sample/first");
        for role in ["planner", "reviewer"] {
            assert_eq!(
                catalog
                    .second(Some(&initial), "sample/auto", role)
                    .err()
                    .as_deref(),
                Some(auto::CHATS_ONLY)
            );
        }
        account["models"][1]["id"] = json!("auto");
        assert!(catalog.set(&account).is_ok());
        assert_eq!(
            catalog.list()["providers"][0]["models"],
            json!(["first", "auto"])
        );
        let real = catalog.command(None, "auto").unwrap();
        assert_eq!(catalog.provider(Some(&real)).unwrap().model, "auto");
    }

    #[test]
    fn a_megabyte_of_non_ascii_text_is_redacted_without_loss() {
        let accounts = Accounts::for_host();
        let key = "fake-key-0123456789";
        let mut catalog = accounts.read();
        catalog
            .set(
                &json!({"providerId":"a","label":"A","baseUrl":"https://example.test",
                "headers":{"Authorization":format!("Bearer {key}")},
                "models":[{"id":"one","format":"openai-chat-completions"}]}),
            )
            .unwrap();
        let redactions = catalog.redactions();
        drop(catalog);
        // 500_000 two-byte letters: one megabyte, with the secret at the very end.
        let text = format!("{}{key}", "é".repeat(500_000));
        let expected = format!("{}[key removed]", "é".repeat(500_000));
        assert_eq!(redactions.redact(text.clone()), expected);
        let mut value = json!({"result": text});
        assert!(!redactions.scrub_value(&mut value));
        assert_eq!(value, json!({"result": expected}));
    }

    #[test]
    fn an_address_with_the_full_endpoint_ends_in_it_once_after_resolve() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        catalog
            .set(&json!({"providerId":"a","label":"A",
                "baseUrl":"https://example.test/v1/chat/completions","headers":{},
                "models":[{"id":"m","format":"openai-chat-completions"}]}))
            .unwrap();
        let (provider, _, account) = catalog.resolve(catalog.initial().as_ref()).unwrap();
        assert_eq!(account, "a");
        assert_eq!(provider.url.path(), "/v1/chat/completions");
        // What the callers strip to compare places is the clean base.
        let base = provider
            .url
            .path()
            .strip_suffix(provider.format.endpoint())
            .unwrap();
        assert_eq!(base, "/v1");
    }

    #[test]
    fn a_window_at_the_smallest_size_is_kept_and_one_below_is_skipped() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let account = |window| {
            json!({"providerId":"a","label":"A","baseUrl":"https://example.test",
                "headers":{},"models":[{"id":"m","format":"openai-chat-completions",
                    "contextWindow":window}]})
        };
        let reply = catalog.set(&account(MIN_WINDOW - 1)).unwrap();
        assert_eq!(reply, json!({"skipped":["m"]}));
        assert!(catalog.initial().is_none());
        assert_eq!(catalog.set(&account(MIN_WINDOW)).unwrap(), json!({}));
        let provider = catalog.provider(catalog.initial().as_ref()).unwrap();
        assert_eq!(provider.context_window, Some(MIN_WINDOW));
    }

    #[test]
    fn the_same_endpoint_with_a_trailing_slash_is_the_same_model() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        for (id, url) in [
            ("one", "https://example.test/v1/"),
            ("two", "https://example.test/v1"),
        ] {
            catalog
                .set(
                    &json!({"providerId":id,"label":id,"baseUrl":url,"headers":{},
                    "models":[{"id":"gpt","format":"openai-chat-completions"}]}),
                )
                .unwrap();
        }
        let worker = catalog.partner("one/gpt").unwrap();
        let twin = catalog.partner("two/gpt").unwrap();
        // Both accounts send to the very same address.
        assert_eq!(
            catalog.provider(Some(&worker)).unwrap().url,
            catalog.provider(Some(&twin)).unwrap().url
        );
        assert!(catalog.same_model(&worker, &twin));
        assert!(catalog.reviewer(Some(&worker), "two/gpt").is_err());
    }

    #[test]
    fn a_wanted_level_below_the_range_becomes_the_nearest_one() {
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        catalog
            .set(
                &json!({"providerId":"a","label":"A","baseUrl":"https://example.test",
                "headers":{},"models":[{"id":"one","format":"openai-chat-completions",
                    "efforts":["medium","high"],"defaultEffort":"high"}]}),
            )
            .unwrap();
        let low = catalog.command(None, "a/one low").unwrap();
        // The default is high; only the nearest-level rule can answer medium.
        assert_eq!(
            catalog.provider(Some(&low)).unwrap().effort.as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn the_tokens_a_minute_of_a_model_are_read_and_a_wrong_number_is_refused() {
        let list = |limit: &str| {
            format!(
                r#"[{{"id":"azure/gpt","format":"responses","tokens_per_minute":{limit}}},
                    {{"id":"azure/other","format":"responses"}}]"#
            )
        };
        let mut base = base();
        base.tokens_per_minute = Some(700_000);
        for (limit, expected) in [("200000", 200_000), ("null", 700_000)] {
            let accounts = Accounts::from_start(Ok(base.clone()), &list(limit));
            let catalog = accounts.read();
            let first = catalog.initial().unwrap();
            let provider = catalog.provider(Some(&first)).unwrap();
            assert_eq!(provider.tokens_per_minute, Some(expected));
            let other = catalog
                .select(Some(&first), "model", "azure/other")
                .unwrap();
            let provider = catalog.provider(Some(&other)).unwrap();
            assert_eq!(provider.tokens_per_minute, None);
        }
        for wrong in ["0", "-1", "1.5", "\"many\""] {
            let accounts = Accounts::from_start(Ok(base.clone()), &list(wrong));
            assert!(accounts.read().initial().is_none(), "{wrong}");
        }
        let accounts = Accounts::for_host();
        let mut catalog = accounts.read();
        let account = |limit| {
            json!({"providerId":"a","label":"A","baseUrl":"https://example.test","headers":{},
                "models":[{"id":"m","format":"openai-chat-completions","tokensPerMinute":limit}]})
        };
        let reply = catalog.set(&account(MIN_WINDOW - 1)).unwrap();
        assert_eq!(reply, json!({"skipped":["m"]}));
        assert_eq!(catalog.set(&account(MIN_WINDOW)).unwrap(), json!({}));
        let provider = catalog.provider(catalog.initial().as_ref()).unwrap();
        assert_eq!(provider.tokens_per_minute, Some(MIN_WINDOW));
    }
}
