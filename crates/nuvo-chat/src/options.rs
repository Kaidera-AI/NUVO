// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::HashSet,
    env,
    sync::{Arc, Mutex, Weak},
};

use reqwest::{Url, header::HeaderMap};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    client::lock,
    compaction::MIN_WINDOW,
    config::{Format, Provider, SecretHeaders, provider_url},
    model::RequestError,
    transport::Connection,
};

/// Weakest first. A host may ask for a level the model lacks; the nearest one is used.
const LEVELS: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Clone)]
pub(crate) struct Accounts(Arc<Mutex<Registry>>);

pub(crate) struct Registry {
    accounts: Vec<Account>,
    legacy: bool,
    legacy_initial: Option<Selection>,
    unavailable: String,
    // Active accounts and requests own the headers. Retired ones disappear when
    // the last request using them finishes.
    secrets: Vec<Weak<HeaderMap>>,
    connecting: Vec<(String, Weak<Connection>)>,
}

struct Account {
    id: String,
    label: String,
    url: Url,
    headers: SecretHeaders,
    models: Vec<Model>,
}

struct Model {
    id: String,
    selection_id: String,
    label: String,
    format: Format,
    window: Option<usize>,
    max_output: Option<usize>,
    adaptive_thinking: bool,
    efforts: Vec<String>,
    default_effort: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Set {
    provider_id: String,
    label: String,
    base_url: String,
    headers: std::collections::BTreeMap<String, String>,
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
    max_output: Option<usize>,
    #[serde(default)]
    adaptive_thinking: bool,
    #[serde(default)]
    efforts: Vec<String>,
    default_effort: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Selection {
    model: String,
    effort: Option<String>,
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

    fn empty() -> Registry {
        Registry {
            accounts: Vec::new(),
            legacy: true,
            legacy_initial: None,
            unavailable: "NUVO has no provider model available.".into(),
            secrets: Vec::new(),
            connecting: Vec::new(),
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
        let url = provider_url(&set.base_url)?;
        if url.query().is_some() {
            return Err("A provider address cannot contain a query string.".into());
        }
        let headers = SecretHeaders::new(set.headers)?;
        let mut seen = HashSet::new();
        let mut models = Vec::new();
        let mut skipped = Vec::new();
        for model in set.models {
            let format = match model.format.as_str() {
                "openai-chat-completions" => Format::ChatCompletions,
                "openai-responses" => Format::Responses,
                "anthropic-messages" => Format::Messages,
                _ => {
                    skipped.push(model.id);
                    continue;
                }
            };
            if model
                .context_window
                .is_some_and(|window| window < MIN_WINDOW)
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
            });
            models.push(model.build(format!("{id}/"), format, default));
        }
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
        Redactions(
            self.secrets
                .iter()
                .filter_map(SecretHeaders::upgrade)
                .collect(),
        )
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

pub(crate) struct Redactions(Vec<SecretHeaders>);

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
        self.0.iter().flat_map(SecretHeaders::values)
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
                    max_output: base.max_output,
                    adaptive_thinking: base.adaptive_thinking,
                    efforts: base.effort.iter().cloned().collect(),
                    default_effort: base.effort.clone(),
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
            max_output: self.max_output,
            adaptive_thinking: self.adaptive_thinking,
            efforts: self.efforts,
            default_effort,
        }
    }
}

impl Registry {
    fn models(&self) -> impl Iterator<Item = (&Account, &Model)> {
        self.accounts
            .iter()
            .flat_map(|account| account.models.iter().map(move |model| (account, model)))
    }

    fn find(&self, id: &str) -> Option<(&Account, &Model)> {
        self.models().find(|(_, model)| model.selection_id == id)
    }

    pub(crate) fn list(&self) -> Value {
        let providers: Vec<_> = self.accounts.iter().map(|account| {
            let models: Vec<_> = account.models.iter().map(|model| &model.id).collect();
            json!({"providerId": account.id, "label": account.label, "baseUrl": account.url.as_str(), "models": models})
        }).collect();
        json!({"providers": providers})
    }

    pub(crate) fn initial(&self) -> Option<Selection> {
        self.legacy_initial.clone().or_else(|| {
            let (_, model) = self.models().next()?;
            Some(Selection {
                model: model.selection_id.clone(),
                effort: None,
            })
        })
    }

    /// The words after `/model`: a model, with or without its account, and an effort.
    pub(crate) fn command(
        &self,
        current: Option<&Selection>,
        words: &str,
    ) -> Result<Selection, String> {
        let mut next = current.cloned();
        for word in words.split_whitespace() {
            let full = self
                .models()
                .find(|(_, model)| model.selection_id == word)
                .or_else(|| {
                    self.models()
                        .find(|(_, model)| model.selection_id.eq_ignore_ascii_case(word))
                });
            let named = if full.is_some() {
                full
            } else {
                let matches: Vec<_> = self
                    .models()
                    .filter(|(_, model)| model.id.eq_ignore_ascii_case(word))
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
                matches.first().copied()
            };
            if let Some((_, model)) = named {
                let effort = next.and_then(|old| old.effort);
                next = Some(Selection {
                    model: model.selection_id.clone(),
                    effort,
                });
            } else if LEVELS.contains(&word) {
                if let Some(selection) = &mut next {
                    selection.effort = Some(word.into());
                }
            } else {
                return Err(format!("NUVO: there is no model or effort {word} here."));
            }
        }
        next.ok_or_else(|| "NUVO: Choose a model using its full name.".into())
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
        if selection.is_none() && self.models().next().is_none() {
            return json!([]);
        }
        let mut options = vec![select(
            "model",
            "Model",
            selection.map_or("", |selection| selection.model.as_str()),
            self.models().map(|(account, model)| {
                let duplicate = self.models().any(|(other, offered)| {
                    other.id != account.id
                        && (offered.id.eq_ignore_ascii_case(&model.id)
                            || offered.label == model.label)
                });
                let label = if duplicate {
                    format!("{} ({})", model.label, account.label)
                } else {
                    model.label.clone()
                };
                (model.selection_id.as_str(), label)
            }),
        )];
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

    pub(crate) fn select(
        &self,
        current: Option<&Selection>,
        id: &str,
        value: &str,
    ) -> Result<Selection, String> {
        match id {
            "model" if self.find(value).is_some() => Ok(Selection {
                model: value.into(),
                effort: current.and_then(|current| current.effort.clone()),
            }),
            "thought_level"
                if LEVELS.contains(&value)
                    && let Some(current) = current
                    && self.find(&current.model).is_some() =>
            {
                Ok(Selection {
                    model: current.model.clone(),
                    effort: Some(value.into()),
                })
            }
            _ => Err("NUVO does not offer that configuration option or value.".into()),
        }
    }

    pub(crate) fn provider(&self, selection: Option<&Selection>) -> Result<Provider, RequestError> {
        self.resolve(selection).map(|(provider, _, _)| provider)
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
            .ok_or_else(|| RequestError::model_gone(&selection.model, self.legacy))?;
        let mut url = account.url.clone();
        let suffix = model.format.endpoint();
        if !url.path().ends_with(suffix) {
            let path = format!("{}{suffix}", url.path().trim_end_matches('/'));
            url.set_path(&path);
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
            max_output: model.max_output,
            adaptive_thinking: model.adaptive_thinking,
            headers: SecretHeaders::default(),
            provider_id: provider_id.into(),
            legacy: self.legacy,
            selection_id: model.selection_id.clone(),
        };
        Ok((provider, &account.headers, &account.id))
    }
}

impl Model {
    /// The wanted effort, or the nearest one this model accepts; the stronger of two.
    fn effort(&self, wanted: Option<&str>) -> Option<&str> {
        let level = |effort: &str| LEVELS.iter().position(|level| *level == effort);
        let Some(wanted) = wanted.and_then(level) else {
            return self
                .default_effort
                .as_deref()
                .or_else(|| self.efforts.first().map(String::as_str));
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
        assert!(catalog.command(Some(&start), "other").is_err());
        assert!(catalog.command(Some(&start), "deep huge").is_err());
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
}
