// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeSet, net::IpAddr};

use reqwest::Url;
use serde::Deserialize;

use crate::{Refusal, WireFormat, is_catalogue_model_id, is_contract_id};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogueData {
    slots: Vec<SlotData>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotData {
    id: String,
    provider: String,
    wire: WireFormat,
    base_url: String,
    models: Vec<String>,
    auth: Auth,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Auth {
    ApiKey,
    LoopbackWithoutKey,
}

pub struct Catalogue {
    slots: Vec<Slot>,
}

pub(crate) struct Slot {
    pub id: String,
    pub provider: String,
    pub wire: WireFormat,
    pub destination: Url,
    pub models: BTreeSet<String>,
    pub needs_credential: bool,
}

impl Catalogue {
    /// Loads a trusted profile's route data. The caller verifies the profile pin
    /// and admission before this data can select a provider.
    pub fn from_json(bytes: &[u8]) -> Result<Self, Refusal> {
        let data: CatalogueData =
            serde_json::from_slice(bytes).map_err(|_| Refusal::InvalidCatalogue)?;
        let mut slots = Vec::with_capacity(data.slots.len());
        let mut seen = BTreeSet::new();
        for data in data.slots {
            if !seen.insert(data.id.clone()) {
                return Err(Refusal::InvalidCatalogue);
            }
            slots.push(Slot::try_from(data)?);
        }
        Ok(Self { slots })
    }

    /// The verified destination, wire and label for a configured slot.
    pub fn binding(&self, name: &str) -> Option<(&Url, WireFormat, &str)> {
        let slot = self.slot(name)?;
        Some((&slot.destination, slot.wire, &slot.provider))
    }

    pub(crate) fn slot(&self, name: &str) -> Option<&Slot> {
        self.slots.iter().find(|slot| slot.id == name)
    }
}

impl TryFrom<SlotData> for Slot {
    type Error = Refusal;

    fn try_from(data: SlotData) -> Result<Self, Refusal> {
        if !is_contract_id(&data.id)
            || !is_contract_id(&data.provider)
            || data.models.is_empty()
            || data
                .models
                .iter()
                .any(|model| !is_catalogue_model_id(model))
        {
            return Err(Refusal::InvalidCatalogue);
        }

        let mut destination = Url::parse(&data.base_url).map_err(|_| Refusal::InvalidCatalogue)?;
        if destination.host_str().is_none()
            || !destination.username().is_empty()
            || destination.password().is_some()
            || destination.query().is_some()
            || destination.fragment().is_some()
        {
            return Err(Refusal::InvalidCatalogue);
        }

        let needs_credential = match (data.auth, destination.scheme()) {
            (Auth::ApiKey, "https") => true,
            (Auth::LoopbackWithoutKey, "http" | "https") if is_loopback(&destination) => false,
            _ => return Err(Refusal::InvalidCatalogue),
        };
        let endpoint = match data.wire {
            WireFormat::OpenAiResponses => "responses",
            WireFormat::OpenAiChatCompletions => "chat/completions",
            WireFormat::AnthropicMessages => "messages",
        };
        destination
            .path_segments_mut()
            .map_err(|_| Refusal::InvalidCatalogue)?
            .pop_if_empty()
            .extend(endpoint.split('/'));

        Ok(Self {
            id: data.id,
            provider: data.provider,
            wire: data.wire,
            destination,
            models: data.models.into_iter().collect(),
            needs_credential,
        })
    }
}

fn is_loopback(destination: &Url) -> bool {
    destination
        .host_str()
        .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok())
        .is_some_and(|ip| ip.is_loopback())
}
