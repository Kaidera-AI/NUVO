// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

/// Decode ordinary JSON while refusing repeated member names at any depth.
pub fn parse_unique_json(bytes: &[u8]) -> Option<Value> {
    parse::<true>(bytes)
}

/// Decode evidence JSON, whose contract requires integer numbers.
pub fn parse_unique_integers(bytes: &[u8]) -> Option<Value> {
    parse::<false>(bytes)
}

fn parse<const FLOATS: bool>(bytes: &[u8]) -> Option<Value> {
    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let Unique(value) = Unique::<FLOATS>::deserialize(&mut parser).ok()?;
    parser.end().ok()?;
    Some(value)
}

struct Unique<const FLOATS: bool>(Value);

impl<'de, const FLOATS: bool> Deserialize<'de> for Unique<FLOATS> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueValue::<FLOATS>)
    }
}

struct UniqueValue<const FLOATS: bool>;

impl<'de, const FLOATS: bool> Visitor<'de> for UniqueValue<FLOATS> {
    type Value = Unique<FLOATS>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique member names")
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Unique<FLOATS>, E> {
        Ok(Unique(value.into()))
    }
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Unique<FLOATS>, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Unique<FLOATS>, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Unique<FLOATS>, E> {
        if !FLOATS {
            return Err(E::custom("expected integer number"));
        }
        Number::from_f64(value)
            .map(|number| Unique(Value::Number(number)))
            .ok_or_else(|| E::custom("expected finite JSON number"))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Unique<FLOATS>, E> {
        Ok(Unique(value.into()))
    }
    fn visit_unit<E: de::Error>(self) -> Result<Unique<FLOATS>, E> {
        Ok(Unique(Value::Null))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Unique<FLOATS>, S::Error> {
        let mut values = Vec::new();
        while let Some(Unique(value)) = seq.next_element::<Unique<FLOATS>>()? {
            values.push(value);
        }
        Ok(Unique(Value::Array(values)))
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Unique<FLOATS>, M::Error> {
        let mut values = Map::new();
        while let Some((key, Unique(value))) = map.next_entry::<String, Unique<FLOATS>>()? {
            if values.insert(key, value).is_some() {
                return Err(de::Error::custom("duplicate JSON member"));
            }
        }
        Ok(Unique(Value::Object(values)))
    }
}
