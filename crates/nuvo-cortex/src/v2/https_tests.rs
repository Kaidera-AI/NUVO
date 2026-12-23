// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{cell::RefCell, collections::VecDeque};

const ROW: &str = "01890abc-def0-7123-8abc-1234567890a1";
const OTHER: &str = "01890abc-def0-7123-8abc-1234567890a2";
const WORKER_ID: &str = "01890abc-def0-7123-8abc-1234567890a3";
const RUN: &str = "01890abc-def0-7123-8abc-1234567890a4";
const KEY: &str = "01890abc-def0-7123-8abc-1234567890a5";
const RETURN_KEY: &str = "01890abc-def0-7123-8abc-1234567890a6";

type Sent = (Method, String, Option<String>, Option<Value>);

struct Stub {
    replies: RefCell<VecDeque<Reply>>,
    requests: RefCell<Vec<Sent>>,
}

impl Exchange for Stub {
    fn exchange(
        &self,
        method: Method,
        url: Url,
        key: Option<&str>,
        body: Option<&Value>,
        _: OffsetDateTime,
    ) -> Result<Reply, HttpError> {
        self.requests.borrow_mut().push((
            method,
            url.to_string(),
            key.map(str::to_owned),
            body.cloned(),
        ));
        Ok(self
            .replies
            .borrow_mut()
            .pop_front()
            .expect("expected scoped request"))
    }
}

fn reply(status: u16, body: Value) -> Reply {
    Reply::from_wire(status, serde_json::to_vec(&body).unwrap(), None, None)
}

fn client(replies: Vec<Reply>) -> CortexHttp<Stub> {
    CortexHttp::bind(
        "https://fixture.invalid/v2/handoffs",
        Scope::new("fixture", "worker", "worker@fixture").unwrap(),
        WORKER_ID,
        vec![ROW.into()],
        OffsetDateTime::now_utc() + time::Duration::minutes(1),
        Stub {
            replies: RefCell::new(replies.into()),
            requests: RefCell::default(),
        },
    )
    .unwrap()
}

fn row(id: &str, class: &str, state: &str, holder: Option<&str>, report: Value) -> Value {
    json!({"id":id,"kind":class,"round":7,"state":state,
        "to":{"kind":"worker","ref":WORKER_ID},"holder":holder,
        "created_at":"2026-11-28T00:00:00Z","latest_return":report})
}

#[test]
fn queue_filters_to_explicit_act_authority_and_preserves_the_cursor() {
    let client = client(vec![reply(
        200,
        json!({"items":[
        row(ROW, "task", "pending", None, Value::Null),
        row(OTHER, "task", "pending", None, Value::Null)
    ], "next":"opaque Cursor"}),
    )]);
    let page = client.get_mine(MINE_PATH, Some("previous+cursor")).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].row.id, ROW);
    assert_eq!(page.next.as_deref(), Some("opaque Cursor"));
    let calls = client.transport.requests.borrow();
    let request = Url::parse(&calls[0].1).unwrap();
    assert!(
        request
            .query_pairs()
            .any(|(k, v)| k == "after" && v == "previous+cursor")
    );
}

fn busy(seconds: u64) -> Reply {
    let mut headers = HeaderMap::new();
    headers.insert(
        RETRY_AFTER,
        HeaderValue::from_str(&seconds.to_string()).unwrap(),
    );
    Reply {
        retry_after: retry_after(&headers),
        ..reply(429, json!({"type":"busy","status":429}))
    }
}

#[test]
fn retry_after_repeats_the_same_cursor_after_the_delay() {
    let client = client(vec![busy(1), reply(200, json!({"items":[],"next":"next"}))]);
    let started = std::time::Instant::now();
    let result = client.get_mine(MINE_PATH, Some("opaque + cursor"));
    assert_eq!(
        result.as_ref().err(),
        None,
        "eligible 429 must retry the same GET"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(result.ok().unwrap().next.as_deref(), Some("next"));
    let calls = client.transport.requests.borrow();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], calls[1]);
    assert!(
        Url::parse(&calls[1].1)
            .unwrap()
            .query_pairs()
            .any(|(name, value)| name == "after" && value == "opaque + cursor")
    );
}

#[test]
fn retry_after_refuses_a_wait_that_would_spend_the_admission() {
    let mut client = client(vec![busy(2)]);
    client.expires = OffsetDateTime::now_utc() + time::Duration::seconds(1);
    assert!(matches!(
        client.get_mine(MINE_PATH, None),
        Err(HttpError::OutsideAdmission)
    ));
    assert_eq!(client.transport.requests.borrow().len(), 1);
}

#[test]
fn retry_after_allows_only_one_retry() {
    let client = client(vec![busy(0), busy(0)]);
    assert!(matches!(
        client.get_mine(MINE_PATH, None),
        Err(HttpError::Refused {
            status: 429,
            code: Some("busy"),
            request_id: None
        })
    ));
    assert_eq!(client.transport.requests.borrow().len(), 2);
}

#[test]
fn retry_after_does_not_replay_a_write_in_transport() {
    for (first, expected) in [
        (
            busy(1),
            HttpError::Refused {
                status: 429,
                code: Some("busy"),
                request_id: None,
            },
        ),
        (reply(503, Value::Null), HttpError::Unavailable),
    ] {
        let client = client(vec![first]);
        let url = client.row_url(ROW, Some("return")).unwrap();
        let body = json!({"evidence":[{"kind":"artifact","ref":"fixture"}]});
        assert_eq!(
            client.request::<Value>(Method::POST, url.clone(), Some(RETURN_KEY), Some(&body)),
            Err(expected)
        );
        assert_eq!(
            client.transport.requests.borrow().as_slice(),
            &[(
                Method::POST,
                url.to_string(),
                Some(RETURN_KEY.into()),
                Some(body)
            )]
        );
    }
}

#[test]
fn claim_and_return_bind_the_same_round_and_receipt() {
    let reports = json!({"round":7,"author":WORKER_ID,"evidence":[
        {"kind":"artifact","sha256":"07".repeat(32),"size":3}
    ]});
    let pending = row(ROW, "task", "pending", None, Value::Null);
    let claimed = row(ROW, "task", "claimed", Some(WORKER_ID), Value::Null);
    let transport = client(vec![
        reply(200, pending.clone()),
        reply(200, pending),
        reply(200, json!({"id":ROW,"state":"claimed","round":7})),
        reply(200, claimed.clone()),
        reply(200, claimed),
        reply(200, json!({"id":ROW,"state":"returned","round":7})),
        reply(200, row(ROW, "task", "accepted", None, reports)),
    ]);
    let mut scoped = ScopedCortex::new(
        Scope::new("fixture", "worker", "worker@fixture").unwrap(),
        transport,
    );
    let offer = scoped.exact_eligible(ROW).unwrap().unwrap();
    let claim = scoped.claim(&offer, RUN, KEY).unwrap();
    assert_eq!(claim.incarnation, 8);
    let artifact = EvidenceArtifact {
        location: EvidenceLocation::InlineBase64("YWJj".into()),
        sha256: [7; 32],
    };
    assert_eq!(
        scoped
            .return_and_readback(&claim, &artifact, 3, RETURN_KEY)
            .unwrap()
            .size,
        3
    );
    let http = scoped.into_transport();
    let calls = http.transport.requests.borrow();
    assert_eq!(calls[2].2.as_deref(), Some(KEY));
    assert_eq!(
        calls[5].3.as_ref().unwrap()["evidence"][0]["inline_b64"],
        "YWJj"
    );
}

#[test]
fn evidence_refusals_are_reported_without_an_automatic_repeat() {
    let proof = Claim {
        row_id: ROW.into(),
        run_id: RUN.into(),
        round: 7,
        incarnation: 8,
    };
    let ordinary = serde_json::to_vec(&json!({"fixture":"opaque synthetic evidence"})).unwrap();
    let empty = serde_json::to_vec(&json!({"fixture":""})).unwrap();
    let padded =
        serde_json::to_vec(&json!({"fixture":"x".repeat(1_048_577 - empty.len())})).unwrap();
    assert_eq!(padded.len(), 1_048_577);
    let correct: [u8; 32] = Sha256::digest(&padded).into();
    let mut incorrect: [u8; 32] = Sha256::digest(&ordinary).into();
    incorrect[0] ^= 1;
    // The response body follows the Cortex 896eb903 problem+json wire struct.
    for (bytes, digest, problem, expected) in [
        (
            &padded,
            correct,
            json!({
                "type":"invalid_request","title":"Invalid request","status":422,
                "detail":"evidence.inline_b64: longer than its limit",
                "fix":"Correct the request; the detail says what is wrong.","request_id":KEY,
            }),
            HttpError::RejectedEvidence { request_id: None },
        ),
        (
            &ordinary,
            incorrect,
            json!({
                "type":"evidence_hash_mismatch","title":"Evidence hash mismatch","status":422,
                "detail":"The digest does not match the attached bytes.",
                "fix":"Send the SHA-256 of the exact bytes you attach.","request_id":KEY,
            }),
            HttpError::EvidenceDigest { request_id: None },
        ),
    ] {
        let mut client = client(vec![reply(422, problem)]);
        client.claims.insert(ROW.into(), proof.clone());
        let artifact = EvidenceArtifact {
            location: EvidenceLocation::InlineBase64(STANDARD.encode(bytes)),
            sha256: digest,
        };
        assert_eq!(
            client.post_return(&proof, RETURN_KEY, &artifact).err(),
            Some(expected)
        );
        let after = client.transport.requests.borrow();
        assert_eq!(after.len(), 1);
        let evidence = &after[0].3.as_ref().unwrap()["evidence"][0];
        assert_eq!(
            STANDARD
                .decode(evidence["inline_b64"].as_str().unwrap())
                .unwrap(),
            *bytes
        );
        assert_eq!(evidence["sha256"], hex(digest));
    }
}

#[test]
fn exact_route_refuses_a_row_outside_admission_before_exchange() {
    let client = client(vec![]);
    assert!(matches!(
        client.get_row(OTHER),
        Err(HttpError::OutsideAdmission)
    ));
    assert!(client.transport.requests.borrow().is_empty());
}

#[test]
fn record_cannot_start_even_if_its_row_id_was_listed() {
    let client = client(vec![reply(
        200,
        row(ROW, "record", "pending", None, Value::Null),
    )]);
    let scoped = ScopedCortex::new(
        Scope::new("fixture", "worker", "worker@fixture").unwrap(),
        client,
    );
    assert!(scoped.exact_eligible(ROW).unwrap().is_none());
}

#[test]
fn restart_ignores_matching_evidence_from_another_round() {
    let proof = Claim {
        row_id: ROW.into(),
        run_id: RUN.into(),
        round: 7,
        incarnation: 8,
    };
    let report = json!({"round":8,"author":WORKER_ID,"evidence":[
        {"kind":"artifact","sha256":"07".repeat(32),"size":3}
    ]});
    let mut observed = row(ROW, "task", "returned", None, report);
    observed["round"] = json!(8);
    let client = client(vec![reply(200, observed)]);
    assert!(client.read_committed(&proof).unwrap().is_none());
    let calls = client.transport.requests.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Method::GET);
}

#[test]
fn evidence_refusal_rejects_a_legacy_code_field_or_inconsistent_status() {
    let client = client(vec![
        reply(422, json!({"code":"evidence_hash_mismatch","status":422})),
        reply(422, json!({"type":"evidence_hash_mismatch","status":400})),
    ]);
    for _ in 0..2 {
        assert_eq!(
            client.request::<Value>(
                Method::POST,
                client.row_url(ROW, Some("return")).unwrap(),
                Some(RETURN_KEY),
                None,
            ),
            Err(HttpError::Protocol)
        );
    }
}

fn assert_refusals(cases: &[(u16, &str, Option<&'static str>)]) {
    for &(status, code, expected_code) in cases {
        let client = client(vec![Reply {
            request_id: Some(KEY.into()),
            ..reply(
                status,
                json!({
                    "type":code, "status":status, "detail":"private diagnostic text",
                    "title":"private title", "fix":"private explanation",
                }),
            )
        }]);
        assert!(client.transport.replies.borrow()[0].body.is_empty());
        let result = client.request::<Value>(Method::GET, client.endpoint.clone(), None, None);
        assert_eq!(
            result,
            Err(HttpError::Refused {
                status,
                code: expected_code,
                request_id: Some(KEY.into()),
            }),
            "expected typed refusal for {status} {code}"
        );
        assert_eq!(client.transport.requests.borrow().len(), 1);
    }
}

#[test]
fn request_format_refusals_preserve_status() {
    assert_refusals(&[
        (400, "invalid_request", Some("invalid_request")),
        (405, "invalid_request", Some("invalid_request")),
        (415, "invalid_request", Some("invalid_request")),
        (400, "not_public", None),
    ]);
}

#[test]
fn authentication_and_authorization_refusals_stay_distinct() {
    assert_refusals(&[
        (401, "token_expired", Some("token_expired")),
        (403, "missing_scope", Some("missing_scope")),
        (403, "target_not_allowed", Some("target_not_allowed")),
        (403, "token_expired", None),
    ]);
}

#[test]
fn collection_and_post_not_found_are_refusals_but_exact_read_can_be_absent() {
    assert_refusals(&[(404, "not_found", Some("not_found"))]);
    let client = client(vec![
        reply(404, json!({"type":"not_found","status":404})),
        reply(404, json!({"type":"not_found","status":404})),
    ]);
    assert!(client.get_row(ROW).is_ok_and(|row| row.is_none()));
    assert_eq!(
        client.request::<Value>(
            Method::POST,
            client.row_url(ROW, Some("claim")).unwrap(),
            Some(KEY),
            None
        ),
        Err(HttpError::Refused {
            status: 404,
            code: Some("not_found"),
            request_id: None,
        })
    );
    assert_eq!(client.transport.requests.borrow().len(), 2);
}

#[test]
fn conflict_refusals_preserve_allowlisted_codes() {
    assert_refusals(&[
        (409, "already_claimed", Some("already_claimed")),
        (409, "invalid_transition", Some("invalid_transition")),
        (409, "not_holder", Some("not_holder")),
    ]);
}

#[test]
fn size_and_missing_key_refusals_stay_distinct() {
    assert_refusals(&[
        (413, "body_too_large", Some("body_too_large")),
        (
            428,
            "idempotency_key_required",
            Some("idempotency_key_required"),
        ),
    ]);
}

#[test]
fn validation_refusals_preserve_only_code_and_correlation() {
    assert_refusals(&[
        (422, "invalid_request", Some("invalid_request")),
        (
            422,
            "evidence_source_invalid",
            Some("evidence_source_invalid"),
        ),
        (422, "evidence_required", Some("evidence_required")),
        (422, "risks_required", Some("risks_required")),
        (
            422,
            "idempotency_key_reused",
            Some("idempotency_key_reused"),
        ),
        (422, "untrusted_text", None),
    ]);
}

#[test]
fn throttling_is_a_typed_refusal_without_an_eligible_retry() {
    assert_refusals(&[(429, "busy", Some("busy"))]);
}

#[test]
fn refusal_correlation_requires_a_single_cortex_uuid_v7_header() {
    let mut headers = HeaderMap::new();
    headers.insert("cortex-request-id", HeaderValue::from_static(KEY));
    assert_eq!(refusal_request_id(&headers).as_deref(), Some(KEY));
    headers.append("cortex-request-id", HeaderValue::from_static(KEY));
    assert_eq!(refusal_request_id(&headers), None);
    headers.insert(
        "cortex-request-id",
        HeaderValue::from_static("opaque fixture"),
    );
    assert_eq!(refusal_request_id(&headers), None);
}

#[test]
fn diagnostic_body_failure_preserves_an_eligible_429_retry() {
    struct Truncated;
    impl Read for Truncated {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::UnexpectedEof.into())
        }
    }

    struct WireStub {
        oversized: bool,
        requests: RefCell<Vec<(Method, Url)>>,
    }

    impl Exchange for WireStub {
        fn exchange(
            &self,
            method: Method,
            url: Url,
            _: Option<&str>,
            _: Option<&Value>,
            _: OffsetDateTime,
        ) -> Result<Reply, HttpError> {
            let mut requests = self.requests.borrow_mut();
            requests.push((method, url));
            if requests.len() == 2 {
                return Ok(reply(200, json!({"items":[],"next":"after-retry"})));
            }
            let headers = diagnostic_headers();
            if self.oversized {
                read_wire_reply(
                    429,
                    &headers,
                    std::io::repeat(b'x').take(MAX_RESPONSE as u64 + 1),
                )
            } else {
                read_wire_reply(429, &headers, Truncated)
            }
        }
    }

    for oversized in [true, false] {
        let transport = WireStub {
            oversized,
            requests: RefCell::default(),
        };
        let client = CortexHttp::bind(
            "https://fixture.invalid/v2/handoffs",
            Scope::new("fixture", "worker", "worker@fixture").unwrap(),
            WORKER_ID,
            vec![ROW.into()],
            OffsetDateTime::now_utc() + time::Duration::minutes(1),
            transport,
        )
        .unwrap();
        let page = client
            .get_mine(MINE_PATH, Some("original cursor"))
            .expect("eligible 429 must retry after an unusable diagnostic body");
        assert_eq!(page.next.as_deref(), Some("after-retry"));
        let requests = client.transport.requests.borrow();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0], requests[1]);
    }
}

fn diagnostic_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/problem+json"),
    );
    headers.insert(RETRY_AFTER, HeaderValue::from_static("0"));
    headers.insert("cortex-request-id", HeaderValue::from_static(KEY));
    headers
}

#[test]
fn oversized_optional_problem_keeps_headers_and_required_bodies_stay_bounded() {
    let mut headers = diagnostic_headers();
    let oversized = || std::io::repeat(b'x').take(MAX_RESPONSE as u64 + 1);
    let throttled = read_wire_reply(429, &headers, oversized()).unwrap();
    assert_eq!(throttled.status, 429);
    assert_eq!(throttled.retry_after, Some(Duration::ZERO));
    assert_eq!(throttled.request_id.as_deref(), Some(KEY));
    assert!(throttled.body.is_empty() && throttled.problem.is_none());
    assert!(matches!(
        read_wire_reply(422, &headers, oversized()),
        Err(HttpError::Protocol)
    ));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    assert!(matches!(
        read_wire_reply(200, &headers, oversized()),
        Err(HttpError::Protocol)
    ));
}

fn recovery_claim() -> Claim {
    Claim {
        row_id: ROW.into(),
        run_id: RUN.into(),
        round: 7,
        incarnation: 8,
    }
}

fn recover_at() -> String {
    (OffsetDateTime::now_utc() - time::Duration::seconds(1))
        .format(&Rfc3339)
        .unwrap()
}

fn recovery_client(replies: Vec<Reply>) -> ScopedCortex<CortexHttp<Stub>> {
    let http = client(replies);
    ScopedCortex::new(http.scope.clone(), http)
}

#[test]
fn recovery_claim_after_lost_reply_reads_back_or_replays_original_key() {
    let claim = recovery_claim();
    for already_claimed in [true, false] {
        let claimed = row(ROW, "task", "claimed", Some(WORKER_ID), Value::Null);
        let pending = row(ROW, "task", "pending", None, Value::Null);
        let replies = if already_claimed {
            vec![reply(200, claimed)]
        } else {
            vec![
                reply(200, pending.clone()),
                reply(200, pending),
                reply(200, json!({"id":ROW,"state":"claimed","round":7})),
                reply(200, claimed),
            ]
        };
        let mut cortex = recovery_client(replies);
        cortex
            .recover_claim(&claim, Some(KEY), &recover_at(), &())
            .unwrap();
        let http = cortex.into_transport();
        assert_eq!(http.claims.get(ROW), Some(&claim));
        let calls = http.transport.requests.borrow();
        let posts: Vec<_> = calls.iter().filter(|call| call.0 == Method::POST).collect();
        assert_eq!(posts.len(), if already_claimed { 0 } else { 1 });
        if let Some(post) = posts.first() {
            assert_eq!(
                post.1,
                format!("https://fixture.invalid/v2/handoffs/{ROW}/claim")
            );
            assert_eq!(post.2.as_deref(), Some(KEY));
            assert!(post.3.is_none());
            assert_eq!(calls.last().unwrap().0, Method::GET);
        }
    }
}

#[test]
fn recovery_claim_wrong_round_holder_or_expired_key_never_posts() {
    let mut wrong_round = row(ROW, "task", "pending", None, Value::Null);
    wrong_round["round"] = json!(8);
    let cases = [
        (wrong_round, recover_at()),
        (
            row(ROW, "task", "claimed", Some(OTHER), Value::Null),
            recover_at(),
        ),
        (
            row(ROW, "task", "pending", None, Value::Null),
            "2000-01-01T00:00:00Z".into(),
        ),
    ];
    for (body, time) in cases {
        let mut cortex = recovery_client(vec![reply(200, body)]);
        assert!(
            cortex
                .recover_claim(&recovery_claim(), Some(KEY), &time, &())
                .is_err()
        );
        let http = cortex.into_transport();
        assert!(http.claims.is_empty());
        assert_eq!(http.transport.requests.borrow().len(), 1);
    }
}

#[test]
fn recovery_return_reads_back_or_replays_original_body_once() {
    let claim = recovery_claim();
    let bytes = b"canonical fixture";
    let artifact = EvidenceArtifact {
        location: EvidenceLocation::InlineBase64(STANDARD.encode(bytes)),
        sha256: Sha256::digest(bytes).into(),
    };
    let report = json!({"round":7,"author":WORKER_ID,"evidence":[
        {"kind":"artifact","sha256":hex(artifact.sha256),"size":bytes.len()}
    ]});
    for already_returned in [true, false] {
        let returned = row(ROW, "task", "returned", None, report.clone());
        let replies = if already_returned {
            vec![reply(200, returned)]
        } else {
            vec![
                reply(
                    200,
                    row(ROW, "task", "claimed", Some(WORKER_ID), Value::Null),
                ),
                reply(200, json!({"id":ROW,"round":7,"state":"returned"})),
                reply(200, returned),
            ]
        };
        let mut cortex = recovery_client(replies);
        let proof = cortex
            .recover_return(
                &claim,
                &artifact,
                bytes.len() as u64,
                RETURN_KEY,
                &recover_at(),
                &(),
            )
            .unwrap();
        assert_eq!(proof.claim, claim);
        assert_eq!(proof.author, "worker@fixture");
        assert_eq!(proof.receipt.sha256, artifact.sha256);
        let http = cortex.into_transport();
        let calls = http.transport.requests.borrow();
        assert_eq!(calls.first().unwrap().0, Method::GET);
        assert_eq!(calls.last().unwrap().0, Method::GET);
        assert_eq!(calls.len(), if already_returned { 1 } else { 3 });
        if !already_returned {
            let post = &calls[1];
            assert_eq!(post.0, Method::POST);
            assert_eq!(
                post.1,
                format!("https://fixture.invalid/v2/handoffs/{ROW}/return")
            );
            assert_eq!(post.2.as_deref(), Some(RETURN_KEY));
            assert_eq!(
                post.3.as_ref().unwrap()["evidence"],
                json!([
                    {"kind":"artifact","sha256":hex(artifact.sha256),"inline_b64":STANDARD.encode(bytes)}
                ])
            );
        }
    }
}

#[test]
fn recovery_return_refuses_unverifiable_readback_without_posting() {
    let artifact = EvidenceArtifact {
        location: EvidenceLocation::InlineBase64(STANDARD.encode(b"x")),
        sha256: Sha256::digest(b"x").into(),
    };
    let report = json!({"round":7,"author":WORKER_ID,"evidence":[
        {"kind":"artifact","sha256":hex(artifact.sha256),"size":1}
    ]});
    for (path, mismatch) in [
        ("/author", json!(OTHER)),
        ("/round", json!(8)),
        ("/evidence/0/sha256", json!("00".repeat(32))),
        ("/evidence/0/size", json!(2)),
    ] {
        let mut report = report.clone();
        *report.pointer_mut(path).unwrap() = mismatch;
        let mut cortex =
            recovery_client(vec![reply(200, row(ROW, "task", "returned", None, report))]);
        assert!(
            cortex
                .recover_return(
                    &recovery_claim(),
                    &artifact,
                    1,
                    RETURN_KEY,
                    &recover_at(),
                    &()
                )
                .is_err()
        );
        assert_eq!(cortex.into_transport().transport.requests.borrow().len(), 1);
    }
    for (holder, timestamp) in [
        (OTHER, recover_at()),
        (WORKER_ID, "2000-01-01T00:00:00Z".into()),
    ] {
        let mut cortex = recovery_client(vec![reply(
            200,
            row(ROW, "task", "claimed", Some(holder), Value::Null),
        )]);
        assert!(
            cortex
                .recover_return(&recovery_claim(), &artifact, 1, RETURN_KEY, &timestamp, &())
                .is_err()
        );
        assert_eq!(cortex.into_transport().transport.requests.borrow().len(), 1);
    }
}

#[test]
fn recovery_mutation_gate_runs_after_final_read_for_claim_and_return() {
    struct ClosedGate;
    impl MutationGate for ClosedGate {
        type Permit = ();

        fn acquire(&self) -> Option<()> {
            None
        }
    }

    let pending = row(ROW, "task", "pending", None, Value::Null);
    let mut cortex = recovery_client(vec![reply(200, pending.clone()), reply(200, pending)]);
    assert_eq!(
        cortex.recover_claim(&recovery_claim(), Some(KEY), &recover_at(), &ClosedGate),
        Err(CortexError::MutationHeld)
    );
    let client = cortex.into_transport();
    let calls = client.transport.requests.borrow();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.0 == Method::GET));

    let claimed = row(ROW, "task", "claimed", Some(WORKER_ID), Value::Null);
    let mut cortex = recovery_client(vec![reply(200, claimed)]);
    let artifact = EvidenceArtifact {
        location: EvidenceLocation::InlineBase64(STANDARD.encode(b"x")),
        sha256: Sha256::digest(b"x").into(),
    };
    assert_eq!(
        cortex.recover_return(
            &recovery_claim(),
            &artifact,
            1,
            RETURN_KEY,
            &recover_at(),
            &ClosedGate
        ),
        Err(CortexError::MutationHeld)
    );
    let client = cortex.into_transport();
    let calls = client.transport.requests.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, Method::GET);
}
