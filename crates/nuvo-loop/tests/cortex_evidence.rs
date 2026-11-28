// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

mod support;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use nuvo_cortex::{
    Claim, CortexError, EvidenceArtifact, EvidenceLocation, Scope, ScopedCortex, WorkKind,
    WorkState,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{
    CLAIM_KEY, CortexDouble, FixtureError, INLINE_LIMIT, PROJECT, RETURN_KEY, ROLE, RUN, WORKER,
    row,
};

fn canonical(value: &Value) -> Vec<u8> {
    serde_json_canonicalizer::to_vec(value).unwrap()
}

fn base_receipt() -> Value {
    serde_json::from_str(include_str!("fixtures/receipt.json")).unwrap()
}

fn padded_receipt(size: usize) -> Vec<u8> {
    let mut receipt = base_receipt();
    let extra = size - canonical(&receipt).len();
    let inputs = receipt["input_hashes"].as_array_mut().unwrap();
    let prototype = json!({"kind":"file","input_id":"x".repeat(128),"sha256":"0".repeat(64)});
    let full = canonical(&prototype).len() + 1;
    let count = extra.div_ceil(full);
    let mut trim = count * full - extra;
    for index in 0..count {
        let mut item = prototype.clone();
        let prefix = format!("file-{index:08}-");
        let capacity = 128 - prefix.len();
        let remove = capacity.min(trim);
        trim -= remove;
        item["input_id"] = json!(prefix + &"x".repeat(capacity - remove));
        inputs.push(item);
    }
    let bytes = canonical(&receipt);
    assert_eq!(bytes.len(), size);
    bytes
}

fn artifact(bytes: &[u8]) -> EvidenceArtifact {
    EvidenceArtifact {
        location: EvidenceLocation::InlineBase64(STANDARD.encode(bytes)),
        sha256: Sha256::digest(bytes).into(),
    }
}

fn claimed() -> (ScopedCortex<CortexDouble>, Claim) {
    let offer = row(1, WorkKind::Act);
    let mut client = ScopedCortex::new(
        Scope::new(PROJECT, ROLE, WORKER).unwrap(),
        CortexDouble::new(vec![offer.clone()]),
    );
    let claim = client.claim(&offer, RUN, CLAIM_KEY).unwrap();
    (client, claim)
}

fn assert_server_refusal(fixture: &EvidenceArtifact, size: u64, reason: FixtureError) {
    let (mut client, claim) = claimed();
    assert_eq!(
        client.return_and_readback(&claim, fixture, size, RETURN_KEY),
        Err(CortexError::Transport(reason))
    );
    let server = client.into_transport();
    assert_eq!(
        server.returns, 1,
        "the fixture must reach the server double"
    );
    assert_eq!(server.rows[0].row.state, WorkState::Claimed);
    assert!(server.rows[0].latest_return.is_none());
}

#[test]
fn server_refuses_canonical_inline_receipt_one_byte_over_limit() {
    let bytes = padded_receipt(INLINE_LIMIT + 1);
    assert_server_refusal(
        &artifact(&bytes),
        bytes.len() as u64,
        FixtureError::InlineLimit,
    );
}

#[test]
fn server_refuses_in_limit_receipt_with_wrong_digest() {
    let bytes = canonical(&base_receipt());
    let mut fixture = artifact(&bytes);
    fixture.sha256[0] ^= 1;
    assert_server_refusal(
        &fixture,
        bytes.len() as u64,
        FixtureError::EvidenceHashMismatch,
    );
}

#[test]
fn at_limit_control_with_matching_digest_commits_and_reads_back() {
    let bytes = padded_receipt(INLINE_LIMIT);
    let fixture = artifact(&bytes);
    let (mut client, claim) = claimed();
    let proof = client
        .return_and_readback(&claim, &fixture, bytes.len() as u64, RETURN_KEY)
        .unwrap();
    assert_eq!(proof.size, INLINE_LIMIT as u64);
    assert_eq!(proof.sha256, fixture.sha256);
}

#[test]
fn claims_carry_the_adapter_incarnation() {
    let (_, claim) = claimed();
    assert_eq!(claim.incarnation, 23);
}

#[test]
fn a_reviewed_return_remains_recoverable_without_another_post() {
    let bytes = canonical(&base_receipt());
    let evidence = artifact(&bytes);
    let (mut client, claim) = claimed();
    let first = client
        .return_and_readback(&claim, &evidence, bytes.len() as u64, RETURN_KEY)
        .unwrap();
    let mut server = client.into_transport();
    server.rows[0].row.state = WorkState::Accepted;
    let mut client = ScopedCortex::new(Scope::new(PROJECT, ROLE, WORKER).unwrap(), server);
    assert_eq!(
        client.return_and_readback(&claim, &evidence, bytes.len() as u64, RETURN_KEY),
        Ok(first)
    );
    assert_eq!(client.into_transport().returns, 1);
}
