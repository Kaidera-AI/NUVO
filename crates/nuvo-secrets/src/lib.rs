// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! Output filtering and unambiguous decoding for trusted boundaries.

mod json;

pub use json::{parse_unique_integers, parse_unique_json};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sink {
    Journal,
    Rpc,
    ProviderError,
    Receipt,
}

pub trait SecretFilter {
    type Error;

    fn filter(&self, sink: Sink, bytes: &[u8]) -> Result<Vec<u8>, Self::Error>;
}

use std::sync::LazyLock;

use regex::bytes::RegexSet;
use serde_json::Value;

static CREDENTIAL_SHAPES: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?-u:sk-[A-Za-z0-9_-]{20,})",
        r"(?-u:(?:gh[pousr]_|github_pat_)[A-Za-z0-9_]{20,})",
        r"(?-u:(?:AKIA|ASIA)[A-Z0-9]{16})",
        r"(?-u:(?:ctk_|cortex_)[A-Za-z0-9_-]{20,})",
        r"(?-u:(?i:bearer|basic)[ \t]+[A-Za-z0-9_./=+~-]{8,})",
        r"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----",
    ])
    .expect("static credential patterns")
});

/// Errors carry a sink and a class without retaining the rejected data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilterError {
    EmptyCredential,
    Excluded(Sink),
    InvalidJson(Sink),
}

#[derive(Clone, Default)]
pub struct ExclusionFilter {
    resolved: Vec<Vec<u8>>,
}

impl ExclusionFilter {
    pub fn new<I, S>(resolved: I) -> Result<Self, FilterError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let resolved: Vec<_> = resolved
            .into_iter()
            .map(|s| s.as_ref().as_bytes().to_vec())
            .collect();
        if resolved.iter().any(Vec::is_empty) {
            return Err(FilterError::EmptyCredential);
        }
        Ok(Self { resolved })
    }

    pub fn check_bytes(&self, sink: Sink, bytes: &[u8]) -> Result<(), FilterError> {
        if self.resolved.iter().any(|value| {
            bytes
                .windows(value.len())
                .any(|window| window == value.as_slice())
        }) || CREDENTIAL_SHAPES.is_match(bytes)
        {
            return Err(FilterError::Excluded(sink));
        }
        Ok(())
    }

    /// Inspect decoded values and member names so JSON escaping cannot hide a credential.
    pub fn check_value(&self, sink: Sink, value: &Value) -> Result<(), FilterError> {
        match value {
            Value::String(text) => self.check_bytes(sink, text.as_bytes())?,
            Value::Array(items) => {
                for item in items {
                    self.check_value(sink, item)?;
                }
            }
            Value::Object(fields) => {
                for (key, item) in fields {
                    self.check_bytes(sink, key.as_bytes())?;
                    self.check_value(sink, item)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn encode(&self, sink: Sink, value: &Value) -> Result<Vec<u8>, FilterError> {
        self.check_value(sink, value)?;
        let data = serde_json::to_vec(value).map_err(|_| FilterError::InvalidJson(sink))?;
        self.check_bytes(sink, &data)?;
        Ok(data)
    }
}

impl SecretFilter for ExclusionFilter {
    type Error = FilterError;

    fn filter(&self, sink: Sink, bytes: &[u8]) -> Result<Vec<u8>, Self::Error> {
        self.check_bytes(sink, bytes)?;
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            self.check_value(sink, &value)?;
        }
        Ok(bytes.to_vec())
    }
}

/// Provider error records retain only typed information suitable for evidence.
#[derive(Clone, Copy)]
pub enum ProviderFailure {
    Missing,
    Auth,
    RateLimited,
    Unavailable,
    Protocol,
}

impl ExclusionFilter {
    pub fn encode_provider_error(&self, failure: ProviderFailure) -> Result<Vec<u8>, FilterError> {
        let code = match failure {
            ProviderFailure::Missing => "missing_provider",
            ProviderFailure::Auth => "provider_auth",
            ProviderFailure::RateLimited => "provider_rate_limited",
            ProviderFailure::Unavailable => "provider_unavailable",
            ProviderFailure::Protocol => "provider_protocol",
        };
        self.encode(
            Sink::ProviderError,
            &serde_json::json!({"code":code,"stage":"provider"}),
        )
    }
}
