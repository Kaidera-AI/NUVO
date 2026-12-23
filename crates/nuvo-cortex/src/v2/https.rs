// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    time::Duration,
};

use reqwest::{
    Method, Url,
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER},
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;

const COLLECTION: &str = "/v2/handoffs";
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HttpError {
    OutsideAdmission,
    Unavailable,
    Authentication,
    RejectedEvidence {
        request_id: Option<String>,
    },
    EvidenceDigest {
        request_id: Option<String>,
    },
    Protocol,
    Conflict,
    Refused {
        status: u16,
        code: Option<&'static str>,
        request_id: Option<String>,
    },
}

pub struct Reply {
    status: u16,
    body: Vec<u8>,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    problem: Option<VerifiedProblem>,
}

impl Reply {
    fn from_wire(
        status: u16,
        body: Vec<u8>,
        retry_after: Option<Duration>,
        request_id: Option<String>,
    ) -> Self {
        let success = (200..300).contains(&status);
        let problem = if carries_refusal(status) {
            serde_json::from_slice::<WireProblem>(&body)
                .ok()
                .filter(|problem| problem.status == status)
                .map(|problem| VerifiedProblem {
                    code: allowlisted_code(status, &problem.kind),
                })
        } else {
            None
        };
        Self {
            status,
            body: if success { body } else { Vec::new() },
            retry_after,
            request_id,
            problem,
        }
    }
}

pub trait Exchange {
    fn exchange(
        &self,
        method: Method,
        url: Url,
        key: Option<&str>,
        body: Option<&Value>,
        expires: OffsetDateTime,
    ) -> Result<Reply, HttpError>;
}

pub struct HttpsTransport {
    client: Client,
    authorization: HeaderValue,
}

impl HttpsTransport {
    fn new(token: &str) -> Result<Self, HttpError> {
        if token.is_empty() || token.len() > 4096 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(HttpError::Authentication);
        }
        let mut authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| HttpError::Authentication)?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .http1_only()
            .https_only(true)
            .connection_verbose(false)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| HttpError::Unavailable)?;
        Ok(Self {
            client,
            authorization,
        })
    }
}

impl Exchange for HttpsTransport {
    fn exchange(
        &self,
        method: Method,
        url: Url,
        key: Option<&str>,
        body: Option<&Value>,
        expires: OffsetDateTime,
    ) -> Result<Reply, HttpError> {
        let mut request = self
            .client
            .request(method, url)
            .header(ACCEPT, "application/json, application/problem+json")
            .header(AUTHORIZATION, self.authorization.clone());
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key);
        }
        if let Some(body) = body {
            let bytes = serde_json::to_vec(body).map_err(|_| HttpError::Protocol)?;
            request = request.header(CONTENT_TYPE, "application/json").body(bytes);
        }
        let remaining = Duration::try_from(expires - OffsetDateTime::now_utc())
            .ok()
            .filter(|duration| !duration.is_zero())
            .ok_or(HttpError::OutsideAdmission)?;
        let response = request
            .timeout(remaining.min(Duration::from_secs(30)))
            .send()
            .map_err(|_| HttpError::Unavailable)?;
        read_wire_reply(
            response.status().as_u16(),
            &response.headers().clone(),
            response,
        )
    }
}

fn read_wire_reply(
    status: u16,
    headers: &HeaderMap,
    response: impl Read,
) -> Result<Reply, HttpError> {
    let retry_after = (status == 429).then(|| retry_after(headers)).flatten();
    let request_id = if carries_refusal(status) {
        refusal_request_id(headers)
    } else {
        None
    };
    let success = (200..300).contains(&status);
    let media_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim);
    let problem_json = media_type == Some("application/problem+json");
    if (success && media_type != Some("application/json")) || (status == 422 && !problem_json) {
        return Err(HttpError::Protocol);
    }
    let mut body = Vec::new();
    if success || (problem_json && carries_refusal(status)) {
        let read = response
            .take(MAX_RESPONSE as u64 + 1)
            .read_to_end(&mut body);
        let result = match read {
            Err(_) => Err(HttpError::Unavailable),
            Ok(_) if body.len() > MAX_RESPONSE => Err(HttpError::Protocol),
            Ok(_) => Ok(()),
        };
        if let Err(error) = result {
            if success || status == 422 {
                return Err(error);
            }
            // Optional diagnostic text cannot erase an authoritative status
            // or the headers the caller uses to decide whether to retry.
            body.clear();
        }
    }
    Ok(Reply::from_wire(status, body, retry_after, request_id))
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    // Cortex 0.2.5 sends a single delta-seconds value.
    let mut values = headers.get_all(RETRY_AFTER).iter();
    let digits = values.next()?.to_str().ok()?.trim();
    if values.next().is_some() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().map(Duration::from_secs)
}

fn refusal_request_id(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all("cortex-request-id").iter();
    let id = values.next()?.to_str().ok()?;
    if values.next().is_some() || !valid_v7(id) {
        return None;
    }
    Some(id.into())
}

#[derive(Deserialize)]
struct WireProblem {
    #[serde(rename = "type")]
    kind: String,
    status: u16,
}

struct VerifiedProblem {
    code: Option<&'static str>,
}

fn carries_refusal(status: u16) -> bool {
    matches!(
        status,
        400 | 401 | 403..=405 | 409 | 413 | 415 | 422 | 428 | 429
    )
}

fn allowlisted_code(status: u16, kind: &str) -> Option<&'static str> {
    Some(match (status, kind) {
        (400 | 405 | 415 | 422, "invalid_request") => "invalid_request",
        (401, "token_missing") => "token_missing",
        (401, "token_invalid") => "token_invalid",
        (401, "token_expired") => "token_expired",
        (401, "token_revoked") => "token_revoked",
        (401, "worker_retired") => "worker_retired",
        (403, "missing_scope") => "missing_scope",
        (403, "target_not_allowed") => "target_not_allowed",
        (404, "not_found") => "not_found",
        (409, "already_claimed") => "already_claimed",
        (409, "invalid_transition") => "invalid_transition",
        (409, "not_holder") => "not_holder",
        (413, "body_too_large") => "body_too_large",
        (422, "evidence_hash_mismatch") => "evidence_hash_mismatch",
        (422, "evidence_source_invalid") => "evidence_source_invalid",
        (422, "evidence_required") => "evidence_required",
        (422, "risks_required") => "risks_required",
        (422, "idempotency_key_reused") => "idempotency_key_reused",
        (428, "idempotency_key_required") => "idempotency_key_required",
        (429, "busy") => "busy",
        _ => return None,
    })
}

#[derive(Deserialize)]
struct WireTo {
    kind: String,
    #[serde(rename = "ref")]
    reference: String,
}

#[derive(Deserialize)]
struct WireEvidence {
    kind: String,
    sha256: String,
    size: u64,
}

#[derive(Deserialize)]
struct WireReturn {
    round: u32,
    author: String,
    evidence: Vec<WireEvidence>,
}

#[derive(Deserialize)]
struct WireRow {
    id: String,
    kind: String,
    state: String,
    round: u32,
    to: WireTo,
    holder: Option<String>,
    created_at: String,
    latest_return: Option<WireReturn>,
}

#[derive(Deserialize)]
struct WirePage {
    items: Vec<WireRow>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct WireAck {
    id: String,
    state: String,
    round: u32,
}

/// W0 binds the run to the receipt locally and fences by exact holder and
/// round. The admission must reserve the worker and rows against another
/// claimant or a release/reclaim during its window.
pub struct CortexHttp<T = HttpsTransport> {
    endpoint: Url,
    scope: Scope,
    worker_id: String,
    admitted: BTreeSet<String>,
    expires: OffsetDateTime,
    claims: BTreeMap<String, Claim>,
    transport: T,
}

impl CortexHttp {
    pub fn connect(
        endpoint: &str,
        scope: Scope,
        worker_id: &str,
        admitted: Vec<String>,
        expires_utc: &str,
        token: &str,
    ) -> Result<Self, HttpError> {
        let expires = OffsetDateTime::parse(expires_utc, &Rfc3339)
            .map_err(|_| HttpError::OutsideAdmission)?;
        Self::bind(
            endpoint,
            scope,
            worker_id,
            admitted,
            expires,
            HttpsTransport::new(token)?,
        )
    }
}

impl<T: Exchange> ScopedCortex<CortexHttp<T>> {
    /// Reconcile the exact offered round under the direct admission's exclusive
    /// worker/row reservation. A still-pending offer may reuse the original key.
    pub fn recover_claim(
        &mut self,
        claim: &Claim,
        key: Option<&str>,
        recorded_at: &str,
        gate: &impl MutationGate,
    ) -> Result<(), CortexError<HttpError>> {
        let row = self.recovery_row(claim)?;
        if row.latest_return.is_some() {
            return Err(CortexError::ClaimUnconfirmed);
        }
        if self.scope.owns(&row, claim) && row.start_authorized {
            return self.bind_recovered_claim(claim);
        }
        let key = key.ok_or(CortexError::ClaimUnconfirmed)?;
        self.with_replay_deadline(recorded_at, |client| {
            client
                .claim_with_gate(&row, &claim.run_id, key, gate)
                .map(|_| ())
        })
    }

    /// Reconcile a validated local return intent with Cortex before any POST.
    pub fn recover_return(
        &mut self,
        claim: &Claim,
        artifact: &EvidenceArtifact,
        size: u64,
        key: &str,
        recorded_at: &str,
        gate: &impl MutationGate,
    ) -> Result<CommittedProof, CortexError<HttpError>> {
        if !valid_v7(key) || key == claim.run_id {
            return Err(CortexError::InvalidRunIdentity);
        }
        let row = self.recovery_row(claim)?;
        let expected = ReceiptProof {
            sha256: artifact.sha256,
            size,
        };
        let receipt = if row.latest_return.is_some() {
            self.checked_return(row, claim, expected)?
        } else {
            if !self.scope.owns(&row, claim) || !row.start_authorized {
                return Err(CortexError::ReturnUnconfirmed);
            }
            self.bind_recovered_claim(claim)?;
            self.with_replay_deadline(recorded_at, |client| {
                client.post_and_confirm_return(claim, artifact, expected, key, gate)
            })?
        };
        Ok(CommittedProof {
            claim: claim.clone(),
            author: self.scope.worker.clone(),
            receipt,
        })
    }

    fn recovery_row(&self, claim: &Claim) -> Result<ScopedRow, CortexError<HttpError>> {
        if !valid_v7(&claim.run_id) || claim.incarnation != round_incarnation(claim.round) {
            return Err(CortexError::InvalidRunIdentity);
        }
        self.transport
            .get(&claim.row_id, Some(claim))
            .map_err(CortexError::Transport)?
            .filter(|row| {
                row.row.id == claim.row_id
                    && row.row.round == claim.round
                    && self.scope.matches_task(row)
            })
            .ok_or(CortexError::NotEligible)
    }

    fn bind_recovered_claim(&mut self, claim: &Claim) -> Result<(), CortexError<HttpError>> {
        match self.transport.claims.entry(claim.row_id.clone()) {
            std::collections::btree_map::Entry::Occupied(entry) if entry.get() != claim => {
                Err(CortexError::ClaimUnconfirmed)
            }
            entry => {
                entry.or_insert_with(|| claim.clone());
                Ok(())
            }
        }
    }

    fn with_replay_deadline<R>(
        &mut self,
        recorded_at: &str,
        attempt: impl FnOnce(&mut Self) -> Result<R, CortexError<HttpError>>,
    ) -> Result<R, CortexError<HttpError>> {
        let recorded = OffsetDateTime::parse(recorded_at, &Rfc3339)
            .map_err(|_| CortexError::Transport(HttpError::OutsideAdmission))?;
        // The local intent precedes the first possible POST, so its timestamp
        // is a conservative lower bound on Cortex's 24-hour key lifetime.
        let original = self.transport.expires;
        let deadline = recorded
            .checked_add(time::Duration::hours(24))
            .map(|expires| expires.min(original))
            .ok_or(CortexError::Transport(HttpError::OutsideAdmission))?;
        let now = OffsetDateTime::now_utc();
        if now < recorded || now >= deadline {
            return Err(CortexError::Transport(HttpError::OutsideAdmission));
        }
        self.transport.expires = deadline;
        let result = attempt(self);
        self.transport.expires = original;
        result
    }
}

impl<T: Exchange> CortexHttp<T> {
    fn bind(
        endpoint: &str,
        scope: Scope,
        worker_id: &str,
        admitted: Vec<String>,
        expires: OffsetDateTime,
        transport: T,
    ) -> Result<Self, HttpError> {
        let endpoint = Url::parse(endpoint).map_err(|_| HttpError::OutsideAdmission)?;
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != COLLECTION
            || !valid_row_id(worker_id)
            || admitted.is_empty()
            || admitted.iter().any(|id| !valid_row_id(id))
            || expires <= OffsetDateTime::now_utc()
        {
            return Err(HttpError::OutsideAdmission);
        }
        let count = admitted.len();
        let admitted = admitted.into_iter().collect::<BTreeSet<_>>();
        if admitted.len() != count {
            return Err(HttpError::OutsideAdmission);
        }
        Ok(Self {
            endpoint,
            scope,
            worker_id: worker_id.into(),
            admitted,
            expires,
            claims: BTreeMap::new(),
            transport,
        })
    }

    fn row_url(&self, id: &str, action: Option<&str>) -> Result<Url, HttpError> {
        if !self.admitted.contains(id) {
            return Err(HttpError::OutsideAdmission);
        }
        let mut url = self.endpoint.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| HttpError::Protocol)?;
            path.push(id);
            if let Some(action) = action {
                path.push(action);
            }
        }
        Ok(url)
    }

    pub fn deadline(&self) -> std::time::SystemTime {
        self.expires.into()
    }

    fn request<R: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        url: Url,
        key: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Option<R>, HttpError> {
        let read = method == Method::GET;
        let send = || {
            if OffsetDateTime::now_utc() >= self.expires {
                return Err(HttpError::OutsideAdmission);
            }
            let reply =
                self.transport
                    .exchange(method.clone(), url.clone(), key, body, self.expires);
            if OffsetDateTime::now_utc() >= self.expires {
                return Err(HttpError::OutsideAdmission);
            }
            reply
        };
        let mut reply = send()?;
        // Once for a throttled read. Mutation replay belongs to the
        // recovery path that can re-establish the original admission.
        if read
            && reply.status == 429
            && let Some(delay) = reply.retry_after.filter(|delay| *delay <= MAX_RETRY_AFTER)
        {
            let remaining = Duration::try_from(self.expires - OffsetDateTime::now_utc())
                .map_err(|_| HttpError::OutsideAdmission)?;
            if delay >= remaining {
                return Err(HttpError::OutsideAdmission);
            }
            std::thread::sleep(delay);
            reply = send()?;
        }
        match reply.status {
            200..=299 => serde_json::from_slice(&reply.body)
                .map(Some)
                .map_err(|_| HttpError::Protocol),
            404 if read && url.path() != COLLECTION => Ok(None),
            412 => Err(HttpError::Conflict),
            422 if reply.problem.is_none() => Err(HttpError::Protocol),
            status if carries_refusal(status) => {
                let code = reply.problem.and_then(|problem| problem.code);
                let request_id = reply.request_id;
                let returning_evidence = method == Method::POST && url.path().ends_with("/return");
                Err(match (returning_evidence, status, code) {
                    (true, 422, Some("evidence_hash_mismatch")) => {
                        HttpError::EvidenceDigest { request_id }
                    }
                    (true, 422, Some("invalid_request")) => {
                        HttpError::RejectedEvidence { request_id }
                    }
                    _ => HttpError::Refused {
                        status,
                        code,
                        request_id,
                    },
                })
            }
            408 | 500..=599 => Err(HttpError::Unavailable),
            _ => Err(HttpError::Protocol),
        }
    }

    fn project(
        &self,
        row: WireRow,
        known_claim: Option<&Claim>,
    ) -> Result<Option<ScopedRow>, HttpError> {
        if !self.admitted.contains(&row.id)
            || row.kind != "task"
            || !match row.to.kind.as_str() {
                "worker" => row.to.reference == self.worker_id,
                "job_role" => row.to.reference == self.scope.role,
                _ => false,
            }
        {
            return Ok(None);
        }
        let state = match row.state.as_str() {
            "pending" => WorkState::Pending,
            "claimed" => WorkState::Claimed,
            "returned" => WorkState::Returned,
            "accepted" => WorkState::Accepted,
            _ => WorkState::Other,
        };
        let owns = row.holder.as_deref() == Some(self.worker_id.as_str());
        let claim = known_claim.filter(|claim| claim.row_id == row.id && claim.round == row.round);
        let latest_return = match (claim, row.latest_return) {
            (Some(claim), Some(report)) if report.round == row.round => {
                let [artifact] = report.evidence.as_slice() else {
                    return Err(HttpError::Protocol);
                };
                if report.author != self.worker_id || artifact.kind != "artifact" {
                    return Err(HttpError::Protocol);
                }
                Some(CommittedProof {
                    claim: claim.clone(),
                    author: self.scope.worker.clone(),
                    receipt: ReceiptProof {
                        sha256: unhex(&artifact.sha256)?,
                        size: artifact.size,
                    },
                })
            }
            _ => None,
        };
        let created_order = OffsetDateTime::parse(&row.created_at, &Rfc3339)
            .ok()
            .and_then(|time| u64::try_from(time.unix_timestamp_nanos()).ok())
            .ok_or(HttpError::Protocol)?;
        Ok(Some(ScopedRow {
            row: WorkRow {
                id: row.id,
                round: row.round,
                state,
                kind: WorkKind::Act,
            },
            class: HandoffClass::Task,
            project: self.scope.project.clone(),
            role: self.scope.role.clone(),
            assignee: Some(self.scope.worker.clone()),
            holder: row.holder.map(|holder| {
                if owns {
                    self.scope.worker.clone()
                } else {
                    holder
                }
            }),
            claim: if owns && state == WorkState::Claimed {
                claim.cloned()
            } else {
                None
            },
            start_authorized: true,
            created_order,
            latest_return,
        }))
    }

    fn get(&self, id: &str, claim: Option<&Claim>) -> Result<Option<ScopedRow>, HttpError> {
        let Some(row) =
            self.request::<WireRow>(Method::GET, self.row_url(id, None)?, None, None)?
        else {
            return Ok(None);
        };
        if row.id != id {
            return Err(HttpError::Protocol);
        }
        self.project(row, claim)
    }

    /// Read back the journal's original claim. The receipt verifier compares the
    /// returned digest and size with the sealed local bytes before completion.
    pub fn read_committed(&self, claim: &Claim) -> Result<Option<CommittedProof>, HttpError> {
        if claim.incarnation != round_incarnation(claim.round) || !valid_v7(&claim.run_id) {
            return Err(HttpError::OutsideAdmission);
        }
        Ok(self
            .get(&claim.row_id, Some(claim))?
            .and_then(|row| row.latest_return))
    }
}

impl<T: Exchange> CortexV2 for CortexHttp<T> {
    type Error = HttpError;

    fn get_mine(&self, path: &str, cursor: Option<&str>) -> Result<MinePage, HttpError> {
        if path != MINE_PATH
            || cursor.is_some_and(|cursor| cursor.is_empty() || cursor.len() > 1024)
        {
            return Err(HttpError::OutsideAdmission);
        }
        let mut url = self.endpoint.clone();
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("mine", "true");
            if let Some(cursor) = cursor {
                query.append_pair("after", cursor);
            }
        }
        let page: WirePage = self
            .request(Method::GET, url, None, None)?
            .ok_or(HttpError::Protocol)?;
        let mut rows = Vec::new();
        for row in page.items {
            let claim = self.claims.get(&row.id);
            if let Some(entry) = self.project(row, claim)? {
                rows.push(entry);
            }
        }
        Ok(MinePage {
            rows,
            next: page.next,
        })
    }

    fn get_row(&self, id: &str) -> Result<Option<ScopedRow>, HttpError> {
        self.get(id, self.claims.get(id))
    }

    fn post_claim(
        &mut self,
        id: &str,
        round: u32,
        run_id: &str,
        key: &str,
    ) -> Result<MoveAck, HttpError> {
        if self.claims.contains_key(id) || !valid_v7(run_id) || !valid_v7(key) || run_id == key {
            return Err(HttpError::OutsideAdmission);
        }
        let ack: WireAck = self
            .request(
                Method::POST,
                self.row_url(id, Some("claim"))?,
                Some(key),
                None,
            )?
            .ok_or(HttpError::Protocol)?;
        if ack.id != id || ack.round != round || ack.state != "claimed" {
            return Err(HttpError::Conflict);
        }
        let claim = Claim {
            row_id: id.into(),
            run_id: run_id.into(),
            round,
            incarnation: round_incarnation(round),
        };
        self.claims.insert(id.into(), claim.clone());
        Ok(MoveAck {
            claim,
            state: WorkState::Claimed,
        })
    }

    fn post_return(
        &mut self,
        claim: &Claim,
        key: &str,
        artifact: &EvidenceArtifact,
    ) -> Result<MoveAck, HttpError> {
        if self.claims.get(&claim.row_id) != Some(claim) || !valid_v7(key) || key == claim.run_id {
            return Err(HttpError::OutsideAdmission);
        }
        let mut item = json!({"kind":"artifact","sha256":hex(artifact.sha256)});
        match &artifact.location {
            EvidenceLocation::Reference(reference) => item["ref"] = json!(reference),
            EvidenceLocation::InlineBase64(bytes) => item["inline_b64"] = json!(bytes),
        }
        let body = json!({"summary":"NUVO returned a sealed run receipt.",
                          "risks":"See the sealed receipt for run observations and refusals.",
                          "evidence":[item]});
        let ack: WireAck = self
            .request(
                Method::POST,
                self.row_url(&claim.row_id, Some("return"))?,
                Some(key),
                Some(&body),
            )?
            .ok_or(HttpError::Protocol)?;
        if ack.id != claim.row_id || ack.round != claim.round || ack.state != "returned" {
            return Err(HttpError::Conflict);
        }
        Ok(MoveAck {
            claim: claim.clone(),
            state: WorkState::Returned,
        })
    }
}

// Journal incarnations are one-based. Preserve the original wire round separately.
fn round_incarnation(round: u32) -> u64 {
    u64::from(round) + 1
}

fn hex(bytes: [u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(64);
    for byte in bytes {
        write!(result, "{byte:02x}").expect("writing to String");
    }
    result
}

fn unhex(input: &str) -> Result<[u8; 32], HttpError> {
    if input.len() != 64
        || !input
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(HttpError::Protocol);
    }
    let mut bytes = [0; 32];
    for (index, result) in bytes.iter_mut().enumerate() {
        *result = u8::from_str_radix(&input[index * 2..index * 2 + 2], 16)
            .map_err(|_| HttpError::Protocol)?;
    }
    Ok(bytes)
}

#[cfg(test)]
#[path = "https_tests.rs"]
mod tests;
