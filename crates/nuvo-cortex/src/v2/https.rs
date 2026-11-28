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
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::*;

const COLLECTION: &str = "/v2/handoffs";
const MAX_RESPONSE: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HttpError {
    OutsideAdmission,
    Unavailable,
    Authentication,
    RejectedEvidence,
    EvidenceDigest,
    Protocol,
    Conflict,
}

pub struct Reply {
    status: u16,
    body: Vec<u8>,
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
        let status = response.status().as_u16();
        let mut body = Vec::new();
        if (200..300).contains(&status) || status == 422 {
            let media_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .map(str::trim);
            let expected_type = if status == 422 {
                "application/problem+json"
            } else {
                "application/json"
            };
            if media_type != Some(expected_type) {
                return Err(HttpError::Protocol);
            }
            response
                .take(MAX_RESPONSE as u64 + 1)
                .read_to_end(&mut body)
                .map_err(|_| HttpError::Unavailable)?;
            if body.len() > MAX_RESPONSE {
                return Err(HttpError::Protocol);
            }
        }
        Ok(Reply { status, body })
    }
}

#[derive(Deserialize)]
struct WireProblem {
    #[serde(rename = "type")]
    kind: String,
    status: u16,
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
        if OffsetDateTime::now_utc() >= self.expires {
            return Err(HttpError::OutsideAdmission);
        }
        let read = method == Method::GET;
        let reply = self
            .transport
            .exchange(method, url, key, body, self.expires);
        if OffsetDateTime::now_utc() >= self.expires {
            return Err(HttpError::OutsideAdmission);
        }
        let reply = reply?;
        match reply.status {
            200..=299 => serde_json::from_slice(&reply.body)
                .map(Some)
                .map_err(|_| HttpError::Protocol),
            401 | 403 => Err(HttpError::Authentication),
            404 if read => Ok(None),
            409 | 412 => Err(HttpError::Conflict),
            422 => {
                let problem: WireProblem =
                    serde_json::from_slice(&reply.body).map_err(|_| HttpError::Protocol)?;
                Err(match (problem.status, problem.kind.as_str()) {
                    (422, "evidence_hash_mismatch") => HttpError::EvidenceDigest,
                    (422, "invalid_request") => HttpError::RejectedEvidence,
                    _ => HttpError::Protocol,
                })
            }
            408 | 429 | 500..=599 => Err(HttpError::Unavailable),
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
