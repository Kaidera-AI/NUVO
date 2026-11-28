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

struct Stub {
    replies: RefCell<VecDeque<Reply>>,
    requests: RefCell<Vec<(Method, String, Option<String>, Option<Value>)>>,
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
    Reply {
        status,
        body: serde_json::to_vec(&body).unwrap(),
    }
}

fn client(replies: Vec<Reply>) -> CortexHttp<Stub> {
    CortexHttp::bind(
        "https://fixture.invalid/v2/handoffs",
        Scope::new("fixture", "worker", "ivo@fixture").unwrap(),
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
        Scope::new("fixture", "worker", "ivo@fixture").unwrap(),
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
            HttpError::RejectedEvidence,
        ),
        (
            &ordinary,
            incorrect,
            json!({
                "type":"evidence_hash_mismatch","title":"Evidence hash mismatch","status":422,
                "detail":"The digest does not match the attached bytes.",
                "fix":"Send the SHA-256 of the exact bytes you attach.","request_id":KEY,
            }),
            HttpError::EvidenceDigest,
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
        Scope::new("fixture", "worker", "ivo@fixture").unwrap(),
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
