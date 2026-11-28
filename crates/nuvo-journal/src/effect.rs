// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::{JournalError, Writer};

pub struct EffectIntent {
    pub effect_id: String,
    pub idempotency_key: String,
    pub turn_id: String,
    pub call_id: String,
    pub tool: String,
    pub path: String,
    pub before_sha256: Option<String>,
    pub intended_sha256: String,
}

#[derive(Debug, Eq, PartialEq)]
pub enum EffectObservation {
    /// Positive attribution to this intent, not a bare matching file hash.
    Applied {
        observed_sha256: String,
    },
    /// Guard rechecked the scope, original state, and authority for this retry.
    UnchangedAndAuthorized,
    Uncertain,
}

pub trait EffectGate {
    fn inspect(&mut self, intent: &EffectIntent) -> EffectObservation;
    fn retry(&mut self, intent: &EffectIntent) -> EffectObservation;
}

#[derive(Debug, Eq, PartialEq)]
pub enum EffectResult {
    Confirmed,
    Held,
}

struct TrackedEffect {
    intent: EffectIntent,
    retried: bool,
    uncertain: bool,
    confirmed_seq: Option<u64>,
}

impl Writer {
    pub fn recover_effect(
        &mut self,
        effect_id: &str,
        timestamp: &str,
        gate: &mut impl EffectGate,
    ) -> Result<EffectResult, JournalError> {
        self.ensure_healthy()?;
        if self
            .events()
            .iter()
            .any(|event| event["event"] == "run_terminal")
        {
            return Err(JournalError::InvalidEffect);
        }
        let mut tracked = track(self.events())?;
        let effect = tracked
            .remove(effect_id)
            .ok_or(JournalError::InvalidEffect)?;
        if effect.confirmed_seq.is_some() {
            return Ok(EffectResult::Confirmed);
        }

        let mut observation = gate.inspect(&effect.intent);
        if observation == EffectObservation::UnchangedAndAuthorized
            && !effect.retried
            && !effect.uncertain
        {
            // This committed marker consumes the single retry opportunity even
            // if the writer dies while the destination is settling the retry.
            self.record_reconciliation(&effect.intent, "not_applied", timestamp)?;
            observation = gate.retry(&effect.intent);
        }
        if let EffectObservation::Applied { observed_sha256 } = observation
            && observed_sha256 == effect.intent.intended_sha256
        {
            self.append_fact(
                "nuvo",
                "effect_confirmed",
                timestamp,
                json!({
                    "effect_id":effect.intent.effect_id,
                    "idempotency_key":effect.intent.idempotency_key,
                    "observed_sha256":observed_sha256,
                    "source":"reconciled",
                }),
            )?;
            return Ok(EffectResult::Confirmed);
        }
        if !effect.uncertain {
            self.record_reconciliation(&effect.intent, "uncertain", timestamp)?;
        }
        Ok(EffectResult::Held)
    }

    fn record_reconciliation(
        &mut self,
        intent: &EffectIntent,
        outcome: &str,
        timestamp: &str,
    ) -> Result<(), JournalError> {
        self.append_fact("nuvo", "effect_reconciled", timestamp, json!({
            "effect_id":intent.effect_id, "idempotency_key":intent.idempotency_key, "outcome":outcome,
        }))?;
        Ok(())
    }
}

/// Confirmed effect projections in their durable confirmation order.
pub fn confirmed_files(events: &[Value]) -> Result<Vec<Value>, JournalError> {
    let mut files = Vec::new();
    for effect in track(events)?.into_values() {
        let seq = effect.confirmed_seq.ok_or(JournalError::InvalidEffect)?;
        files.push((seq, json!({
            "effect_id":effect.intent.effect_id, "path":effect.intent.path,
            "before_sha256":effect.intent.before_sha256, "after_sha256":effect.intent.intended_sha256,
            "confirmed_seq":seq,
        })));
    }
    files.sort_unstable_by_key(|(seq, _)| *seq);
    Ok(files.into_iter().map(|(_, file)| file).collect())
}

fn track(events: &[Value]) -> Result<BTreeMap<String, TrackedEffect>, JournalError> {
    let mut states = BTreeMap::<String, TrackedEffect>::new();
    let mut keys = BTreeSet::new();
    let mut calls = BTreeSet::new();
    for event in events {
        let data = &event["data"];
        match event["event"].as_str() {
            Some("effect_intent") => {
                let intent = read_intent(data)?;
                if intent.before_sha256.as_ref() == Some(&intent.intended_sha256)
                    || !keys.insert(intent.idempotency_key.clone())
                    || !calls.insert((intent.turn_id.clone(), intent.call_id.clone()))
                    || states.contains_key(&intent.effect_id)
                {
                    return Err(JournalError::InvalidEffect);
                }
                states.insert(
                    intent.effect_id.clone(),
                    TrackedEffect {
                        intent,
                        retried: false,
                        uncertain: false,
                        confirmed_seq: None,
                    },
                );
            }
            Some(kind @ ("effect_confirmed" | "effect_reconciled")) => {
                let id = data["effect_id"]
                    .as_str()
                    .ok_or(JournalError::InvalidEffect)?;
                let state = states.get_mut(id).ok_or(JournalError::InvalidEffect)?;
                if data["idempotency_key"].as_str() != Some(state.intent.idempotency_key.as_str())
                    || state.confirmed_seq.is_some()
                {
                    return Err(JournalError::InvalidEffect);
                }
                if kind == "effect_confirmed" {
                    if data["observed_sha256"].as_str()
                        != Some(state.intent.intended_sha256.as_str())
                    {
                        return Err(JournalError::InvalidEffect);
                    }
                    state.confirmed_seq =
                        Some(event["seq"].as_u64().ok_or(JournalError::InvalidEffect)?);
                } else {
                    match data["outcome"].as_str() {
                        Some("not_applied") if !state.retried && !state.uncertain => {
                            state.retried = true
                        }
                        Some("uncertain") if !state.uncertain => state.uncertain = true,
                        _ => return Err(JournalError::InvalidEffect),
                    }
                }
            }
            _ => {}
        }
    }
    Ok(states)
}

fn read_intent(data: &Value) -> Result<EffectIntent, JournalError> {
    let string = |key: &str| {
        data[key]
            .as_str()
            .map(str::to_owned)
            .ok_or(JournalError::InvalidEffect)
    };
    Ok(EffectIntent {
        effect_id: string("effect_id")?,
        idempotency_key: string("idempotency_key")?,
        turn_id: string("turn_id")?,
        call_id: string("call_id")?,
        tool: string("tool")?,
        path: string("path")?,
        before_sha256: data["before_sha256"].as_str().map(str::to_owned),
        intended_sha256: string("intended_sha256")?,
    })
}
