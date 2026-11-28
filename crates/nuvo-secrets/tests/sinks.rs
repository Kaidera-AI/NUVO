// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use nuvo_secrets::{ExclusionFilter, ProviderFailure, SecretFilter, Sink};
use serde_json::json;

#[test]
fn every_sink_rejects_exact_resolved_values_and_known_shapes() {
    let exact = "synthetic-private-value-927";
    let filter = ExclusionFilter::new([exact]).unwrap();
    let shaped = ["sk-".to_owned(), "synthetic".repeat(5)].concat();
    let provider_record = filter
        .encode_provider_error(ProviderFailure::Protocol)
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&provider_record).unwrap(),
        json!({"code":"provider_protocol","stage":"provider"})
    );
    for sink in [Sink::Journal, Sink::Rpc, Sink::ProviderError, Sink::Receipt] {
        for secret in [exact, shaped.as_str()] {
            assert!(
                filter
                    .encode(sink, &json!({"path":format!("fixture/{secret}")}))
                    .is_err()
            );
            assert!(filter.encode(sink, &json!({(secret):"safe"})).is_err());
            assert!(filter.filter(sink, secret.as_bytes()).is_err());
        }
        let output = filter
            .encode(sink, &json!({"code":"provider_protocol"}))
            .unwrap();
        assert!(
            !output
                .windows(exact.len())
                .any(|window| window == exact.as_bytes())
        );
        assert!(
            !output
                .windows(shaped.len())
                .any(|window| window == shaped.as_bytes())
        );
    }
}
