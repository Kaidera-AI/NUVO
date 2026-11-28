// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::sync::LazyLock;

use jsonschema::{Registry, Validator};
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value, json};

const EVENT_URI: &str = "https://schemas.kaidera.invalid/nuvo/v1/events.v1.json";
const RECEIPT_URI: &str = "https://schemas.kaidera.invalid/nuvo/v1/receipt.v1.json";
const EVENTS: &str = include_str!("../../../schemas/events.v1.json");
const RECEIPT: &str = include_str!("../../../schemas/receipt.v1.json");
const RPC: &str = include_str!("../../../schemas/rpc.v1.json");
const STATE: &str = include_str!("../../../schemas/run-state.v1.json");

struct Validators {
    event: Validator,
    identity: Validator,
    receipt: Validator,
    rpc: Validator,
}

static VALIDATORS: LazyLock<Option<Validators>> = LazyLock::new(|| {
    let event: Value = serde_json::from_str(EVENTS).ok()?;
    let receipt: Value = serde_json::from_str(RECEIPT).ok()?;
    let rpc: Value = serde_json::from_str(RPC).ok()?;
    let state: Value = serde_json::from_str(STATE).ok()?;
    let registry = Registry::new()
        .add(EVENT_URI, event.clone())
        .ok()?
        .add(RECEIPT_URI, receipt.clone())
        .ok()?
        .add(state["$id"].as_str()?, state.clone())
        .ok()?
        .add(rpc["$id"].as_str()?, rpc.clone())
        .ok()?
        .prepare()
        .ok()?;
    let options = jsonschema::draft202012::options()
        .offline()
        .with_registry(&registry)
        .should_validate_formats(true);
    Some(Validators {
        event: options.build(&event).ok()?,
        identity: options
            .build(&json!({"$ref":format!("{EVENT_URI}#/$defs/identity")}))
            .ok()?,
        receipt: options.build(&receipt).ok()?,
        rpc: options.build(&rpc).ok()?,
    })
});

pub(super) fn valid_event(value: &Value) -> bool {
    VALIDATORS.as_ref().is_some_and(|v| v.event.is_valid(value))
}

pub(super) fn valid_identity(value: &Value) -> bool {
    VALIDATORS
        .as_ref()
        .is_some_and(|v| v.identity.is_valid(value))
}

pub fn valid_receipt(value: &Value) -> bool {
    VALIDATORS
        .as_ref()
        .is_some_and(|v| v.receipt.is_valid(value))
}

pub fn valid_rpc(value: &Value) -> bool {
    VALIDATORS.as_ref().is_some_and(|v| v.rpc.is_valid(value))
}

pub fn parse_unique(bytes: &[u8]) -> Option<Value> {
    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let Unique(value) = Unique::deserialize(&mut parser).ok()?;
    parser.end().ok()?;
    Some(value)
}

struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueValue)
    }
}

struct UniqueValue;

impl<'de> Visitor<'de> for UniqueValue {
    type Value = Unique;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique member names")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<Unique, E> {
        Err(E::custom("expected integer number"))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Unique, S::Error> {
        let mut values = Vec::new();
        while let Some(Unique(value)) = seq.next_element::<Unique>()? {
            values.push(value);
        }
        Ok(Unique(Value::Array(values)))
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Unique, M::Error> {
        let mut values = Map::new();
        while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
            if values.insert(key, value).is_some() {
                return Err(de::Error::custom("duplicate JSON member"));
            }
        }
        Ok(Unique(Value::Object(values)))
    }
}
