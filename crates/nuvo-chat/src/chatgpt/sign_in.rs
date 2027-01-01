// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A person signs in to the ChatGPT plan: the browser opens OpenAI's page, and OpenAI sends the
//! browser back to this computer with a short-lived code. NUVO never sees the password.

use std::{
    env,
    io::{ErrorKind, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, RsaPublicKeyComponents};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{
    ChatGpt, Doors, NO_CLIENT, OPENAI, STAND_IN, USAGE, USE_PLAN, answer, code, form, now, pairs,
    record::{Place, Record, host_id, word},
    sentence, take_tokens, words, wrong_with_file,
};
use crate::{
    client::POLL,
    config::{protect_provider_key, redact},
    transport::{Event, runtime},
};

/// OpenAI knows NUVO by this name, on every computer the same.
const NAME: &str = "NUVO";
/// Stands for a registration that is still to be made.
const NEW: &str = "dynamic_agent_client";
const RIGHTS: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const BACK: &str = "/auth/callback";
/// A person may have to find a password first.
const PATIENCE: Duration = Duration::from_secs(15 * 60);
const LONGEST: usize = 16 * 1024;

/// Why a sign-in did not come about: a word for programs, and what the person reads.
#[derive(Debug)]
pub struct Failed {
    pub reason: &'static str,
    pub message: String,
}

fn failed(reason: &'static str, message: impl Into<String>) -> Failed {
    Failed {
        reason,
        message: message.into(),
    }
}

fn kept(message: String) -> Failed {
    failed("file", message)
}

/// Who is signed in.
#[derive(Debug)]
pub struct Account {
    pub id: String,
    pub email: Option<String>,
    pub signed_in: bool,
    /// The person allowed NUVO to use the plan.
    pub plan: bool,
}

impl Account {
    fn of(record: &Record) -> Self {
        Self {
            id: record.client_id.clone(),
            email: record.email.clone(),
            signed_in: record.signed_in(),
            plan: record.signed_in() && record.allows(USE_PLAN),
        }
    }
}

/// A model of the plan: its name for requests, and the one for people.
pub struct Model {
    pub id: String,
    pub label: String,
}

/// A sign-in that waits for the person.
pub struct SignIn {
    listener: TcpListener,
    port: u16,
    address: String,
    back: String,
    state: String,
    nonce: String,
    verifier: String,
    doors: Doors,
    place: Place,
    /// The sign-in when this window opened, including for --new.
    started: Option<Record>,
    /// The registration of the same person from before.
    known: Option<Record>,
}

enum Heard {
    /// Something else on this computer, or an old page. The sign-in goes on.
    Other(&'static str),
    Back(Result<Back, Failed>),
}

struct Back {
    code: String,
    client_id: String,
}

impl SignIn {
    /// `other` registers another account in the place of the one from before.
    pub fn open(port: Option<u16>, other: bool) -> Result<Self, Failed> {
        let place = protected()?;
        // Doors lets nothing pass but OpenAI and this computer itself.
        let stand_in = env::var(STAND_IN).ok();
        Self::begin(place, &home()?, stand_in, port, other)
    }

    fn begin(
        place: Place,
        home: &Path,
        stand_in: Option<String>,
        port: Option<u16>,
        other: bool,
    ) -> Result<Self, Failed> {
        let started = place.read().unwrap_or_default();
        let known = started
            .clone()
            .filter(|record| !other && !record.client_id.is_empty());
        let issuer = known.as_ref().map(|record| record.issuer.clone());
        let doors = Doors::of(&issuer.or(stand_in).unwrap_or_else(|| OPENAI.into()));
        let doors = doors.map_err(kept)?;
        let host = host_id(home).map_err(kept)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port.unwrap_or(0)))
            .and_then(|listener| listener.set_nonblocking(true).map(|()| listener));
        let busy = |_| {
            failed(
                "port",
                "NUVO could not listen for the browser at this port. Choose another one with --port.",
            )
        };
        let listener = listener.map_err(busy)?;
        let port = listener.local_addr().map_err(busy)?.port();
        let random = || word().map_err(|why| kept(why.into()));
        let (state, nonce, verifier) = (random()?, random()?, random()?);
        let back = format!("http://127.0.0.1:{port}{BACK}");
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let resource = doors.models();
        let mut fields = vec![
            (
                "client_id",
                known.as_ref().map_or(NEW, |record| &record.client_id),
            ),
            ("ext_agent_host_id", &host),
            ("response_type", "code"),
            ("redirect_uri", &back),
            ("scope", RIGHTS),
            ("resource", &resource),
            ("state", &state),
            ("nonce", &nonce),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge),
        ];
        match &known {
            None => fields.push(("agent_name_hint", NAME)),
            // Without this OpenAI would not ask again whether NUVO may use the plan.
            Some(record) if !record.scopes.is_empty() && !record.allows(USE_PLAN) => {
                fields.push(("prompt", "consent"));
            }
            // The address stands in the list of programs of this computer while the browser
            // opens. So it names neither the person nor their last sign-in.
            Some(_) => {}
        }
        let address = format!("{}?{}", doors.at("/api/accounts/authorize"), pairs(&fields));
        Ok(Self {
            listener,
            port,
            address,
            back,
            state,
            nonce,
            verifier,
            doors,
            place,
            started,
            known,
        })
    }

    /// The page that the person has to open.
    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Wait for the browser, or for the address of its last page as somebody copied it: a browser
    /// on another computer does not reach this one.
    pub fn finish(self, copied: &Receiver<String>, note: impl Fn(&str)) -> Result<Account, Failed> {
        let end = Instant::now() + PATIENCE;
        let (back, browser) = loop {
            if let Ok(line) = copied.try_recv() {
                match self.copied(line.trim()) {
                    Heard::Back(back) => break (back, None),
                    Heard::Other(why) => note(why),
                }
            }
            match self.listener.accept() {
                Ok((mut browser, _)) => match self.hear(&mut browser) {
                    Some(Heard::Back(back)) => break (back, Some(browser)),
                    Some(Heard::Other(why)) => show(&mut browser, 400, why),
                    None => show(&mut browser, 404, "There is nothing here."),
                },
                Err(error)
                    if !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
                {
                    return Err(failed(
                        "port",
                        "NUVO can no longer hear the browser. Try again.",
                    ));
                }
                Err(_) => std::thread::sleep(POLL),
            }
            if Instant::now() > end {
                let mut why =
                    "Nobody finished the sign-in within 15 minutes. Start it again.".to_owned();
                if self.known.is_some() {
                    why += " If OpenAI's page showed an error, add --new.";
                }
                return Err(failed("timeout", why));
            }
        };
        let mut before = None;
        let done = back.and_then(|back| {
            let (account, old) = self.exchange(back)?;
            before = old;
            Ok(account)
        });
        if let Some(mut browser) = browser {
            match &done {
                Ok(account) if account.plan => show(
                    &mut browser,
                    200,
                    &format!(
                        "You're using your ChatGPT plan in NUVO. What NUVO asks a model there counts toward your plan and its limits. See and limit it in ChatGPT: <a href=\"{USAGE}\">{USAGE}</a>. You can close this page."
                    ),
                ),
                Ok(_) => show(&mut browser, 200, NOT_GIVEN),
                Err(why) => show(&mut browser, 200, &escaped(&why.message)),
            }
        }
        if before.is_some_and(|old| !ended_there(&old)) {
            note(
                "The account from before is signed out on this computer. OpenAI could not be told: take NUVO away in the ChatGPT settings of that account too.",
            );
        }
        done
    }

    /// None: a browser asks for a little picture too, and others may knock here.
    fn hear(&self, browser: &mut TcpStream) -> Option<Heard> {
        browser.set_nonblocking(false).ok()?;
        browser
            .set_read_timeout(Some(Duration::from_secs(3)))
            .ok()?;
        let (mut head, mut piece) = (Vec::new(), [0; 2048]);
        while !head.windows(4).any(|end| end == b"\r\n\r\n") {
            let read = browser.read(&mut piece).ok().filter(|read| *read > 0)?;
            head.extend_from_slice(&piece[..read]);
            if head.len() > LONGEST {
                return None;
            }
        }
        let head = String::from_utf8(head).ok()?;
        let target = head.strip_prefix("GET ")?.split_once(' ')?.0;
        // A page of the web that leads here under another name is none of ours.
        let host = format!("127.0.0.1:{}", self.port);
        let ours = head.lines().any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("host") && value.trim() == host
            })
        });
        let url = Url::parse(&format!("http://{host}{target}")).ok()?;
        (ours && url.path() == BACK).then(|| self.returned(&url))
    }

    fn copied(&self, line: &str) -> Heard {
        match Url::parse(line) {
            Ok(url) if url.path() == BACK && url.host_str() == Some("127.0.0.1") => {
                self.returned(&url)
            }
            _ => Heard::Other(
                "This is not the address of the last page. It begins with http://127.0.0.1 and stands in the browser after you allowed the sign-in.",
            ),
        }
    }

    fn returned(&self, url: &Url) -> Heard {
        let field = |name: &str| {
            let mut found = url.query_pairs().filter(|(key, _)| key == name);
            let first = found.next().map(|(_, value)| value.into_owned());
            // Twice the same field is a trick.
            first.filter(|value| !value.is_empty() && found.next().is_none())
        };
        if field("state").as_deref() != Some(&self.state) {
            return Heard::Other(
                "This page belongs to another sign-in. Go back to the page that NUVO opened last.",
            );
        }
        let incomplete = || {
            failed(
                "incomplete",
                "OpenAI did not finish the sign-in. Start it again.",
            )
        };
        Heard::Back((|| {
            if field("iss").is_some_and(|issuer| issuer != self.doors.issuer) {
                return Err(incomplete());
            }
            match field("error").as_deref() {
                Some("access_denied") => {
                    return Err(failed("declined", NOT_GIVEN));
                }
                Some(error) => {
                    let error: String = error.chars().take(80).collect();
                    return Err(failed(
                        "refused",
                        format!("OpenAI did not accept the sign-in: {error}"),
                    ));
                }
                None => {}
            }
            let given = field("client_id");
            let client_id = match &self.known {
                Some(known) if given.as_ref().is_none_or(|id| *id == known.client_id) => {
                    known.client_id.clone()
                }
                Some(_) => return Err(other_account()),
                None => given
                    .filter(|id| id != NEW && id.len() <= 200)
                    .ok_or_else(incomplete)?,
            };
            let code = field("code").ok_or_else(incomplete)?;
            Ok(Back { code, client_id })
        })())
    }

    /// Who signed in, and the sign-in of another account whose place it took.
    fn exchange(&self, back: Back) -> Result<(Account, Option<Record>), Failed> {
        let away = "NUVO could not reach OpenAI's sign-in. Check the network and try again.";
        let network = || failed("network", away);
        let mut started = self.started.clone();
        // The registration stands from now on, also if the code does not work any more.
        if self.known.is_none() {
            let _lock = self.place.lock().map_err(kept)?;
            let old = self.place.read().ok().flatten();
            if old == started && !old.as_ref().is_some_and(Record::signed_in) {
                let registration = Record {
                    issuer: self.doors.issuer.clone(),
                    client_id: back.client_id.clone(),
                    ..Record::default()
                };
                self.place.write(&registration).map_err(kept)?;
                started = Some(registration);
            }
        }
        let asked = now();
        let runtime = runtime().ok_or_else(network)?;
        let (status, body, keys) = runtime.block_on(async {
            let client = self.doors.client().map_err(|_| network())?;
            let request = client.post(self.doors.at("/api/accounts/oauth/token"));
            let fields = [
                ("grant_type", "authorization_code"),
                ("client_id", back.client_id.as_str()),
                ("code", &back.code),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.back),
                ("resource", &self.doors.models()),
            ];
            let (status, body) = answer(form(request, &fields))
                .await
                .map_err(|why| failed("network", why.unwrap_or(away)))?;
            let keys = if status == 200 {
                keys(&self.doors, &client).await.ok_or_else(network)?
            } else {
                Value::Null
            };
            Ok::<_, Failed>((status, body, keys))
        })?;
        if status != 200 {
            if code(&body) == Some(NO_CLIENT) {
                self.forget_registration().map_err(kept)?;
            }
            let said = code(&body).unwrap_or(words(&body)).to_owned();
            let said = redact(said, &[&back.code, &self.verifier]);
            let said: String = said.chars().take(120).collect();
            return Err(failed(
                "refused",
                format!("OpenAI did not accept the sign-in ({status}: {said}). Start it again."),
            ));
        }
        let person = person(
            body["id_token"].as_str().unwrap_or_default(),
            &keys,
            &self.doors.issuer,
            &back.client_id,
            &self.nonce,
            now(),
        )
        .ok_or_else(|| {
            failed(
                "identity",
                "NUVO could not make sure that this sign-in comes from OpenAI. Check the clock of this computer and start again.",
            )
        })?;
        if let Some(known) = &self.known
            && !known.subject.is_empty()
            && known.subject != person.subject
        {
            return Err(other_account());
        }
        let mut record = Record {
            issuer: self.doors.issuer.clone(),
            client_id: back.client_id,
            subject: person.subject,
            email: person.email,
            ..Record::default()
        };
        if !take_tokens(&mut record, &body, asked) {
            return Err(failed(
                "incomplete",
                "OpenAI gave no complete sign-in. Start it again.",
            ));
        }
        let lock = self.place.lock().map_err(kept)?;
        let old = self.place.read().ok().flatten();
        // A renewal by an open chat changes the tokens, not whose sign-in it is.
        let whose = |record: &Option<Record>| {
            let record = record.as_ref().filter(|record| record.signed_in());
            record.map(|record| (record.client_id.clone(), record.subject.clone()))
        };
        if whose(&old).is_some() && whose(&old) != whose(&started) {
            drop(lock);
            let message = if ended_there(&record) {
                "Another sign-in was saved while this one was in progress; use that sign-in or start again."
            } else {
                "Another sign-in was saved while this one was in progress; remove NUVO in the ChatGPT settings of the account you just tried to sign in with."
            };
            return Err(failed("changed", message));
        }
        let other =
            old.filter(|old| old.client_id != record.client_id && !old.refresh_token.is_empty());
        // A sign-in that works does not go away for one that opens no plan.
        if !record.allows(USE_PLAN) && other.as_ref().is_some_and(|old| old.allows(USE_PLAN)) {
            drop(lock);
            ended_there(&record);
            return Err(failed("declined", KEPT_THE_FIRST));
        }
        self.place.write(&record).map_err(kept)?;
        Ok((Account::of(&record), other))
    }

    /// OpenAI does not know it any more. The next sign-in makes a new one.
    fn forget_registration(&self) -> Result<(), String> {
        let _lock = self.place.lock()?;
        if let Some(known) = &self.known
            && let Some(mut record) = self.place.read()?
            && record.client_id == known.client_id
        {
            record.forget_tokens();
            record.client_id.clear();
            self.place.write(&record)?;
        }
        Ok(())
    }
}

const NOT_GIVEN: &str = "You did not allow NUVO to use your ChatGPT plan. Start the sign-in again if you want to, or use a model with a key.";

const KEPT_THE_FIRST: &str = "This ChatGPT account does not let NUVO use its plan, so NUVO keeps the account from before. Start the sign-in again and allow it if you want to change.";

fn other_account() -> Failed {
    failed(
        "other_account",
        "This is another ChatGPT account than before. Sign in with the first one, or add --new to put the other one in its place.",
    )
}

/// The folder of the sign-in, in a program whose memory no other program of the person can read.
fn protected() -> Result<Place, Failed> {
    protect_provider_key()
        .and_then(|()| Place::new(None))
        .map_err(kept)
}

fn home() -> Result<PathBuf, Failed> {
    let set = |name: &str| env::var_os(name).filter(|value| !value.is_empty());
    set("NUVO_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(set("HOME")?).join(".local/share/nuvo")))
        .ok_or_else(|| kept("HOME is not set.".into()))
}

struct Person {
    subject: String,
    email: Option<String>,
}

/// The public keys with which OpenAI signs. OpenAI may move them, so it is asked where they are.
async fn keys(doors: &Doors, client: &reqwest::Client) -> Option<Value> {
    let (status, about) = answer(client.get(doors.at("/.well-known/openid-configuration")))
        .await
        .ok()?;
    let place = about["jwks_uri"].as_str()?;
    if status != 200 || about["issuer"] != doors.issuer.as_str() || !within(doors, place) {
        return None;
    }
    let (status, keys) = answer(client.get(place)).await.ok()?;
    (status == 200 && keys["keys"].is_array()).then_some(keys)
}

fn within(doors: &Doors, address: &str) -> bool {
    let origin = |address: &str| Url::parse(address).ok().map(|url| url.origin());
    origin(address).is_some() && origin(address) == origin(&doors.issuer)
}

/// Whom the signed note names. None unless OpenAI made it, for NUVO, in this very sign-in.
fn person(
    note: &str,
    keys: &Value,
    issuer: &str,
    client_id: &str,
    nonce: &str,
    now: u64,
) -> Option<Person> {
    let (signed, signature) = note.rsplit_once('.')?;
    let (head, claims) = signed.split_once('.')?;
    let open = |part: &str| URL_SAFE_NO_PAD.decode(part).ok();
    let head: Value = serde_json::from_slice(&open(head)?).ok()?;
    if head["alg"] != "RS256" {
        return None;
    }
    let signature = open(signature)?;
    let fits = |key: &&Value| {
        key["kty"] == "RSA"
            && (head["kid"].is_null() || key["kid"] == head["kid"])
            && matches!(key["use"].as_str(), None | Some("sig"))
    };
    let opens = |key: &Value| {
        let part = |name: &str| open(key[name].as_str()?);
        let (Some(n), Some(e)) = (part("n"), part("e")) else {
            return false;
        };
        RsaPublicKeyComponents { n: &n, e: &e }
            .verify(&RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &signature)
            .is_ok()
    };
    if !keys["keys"].as_array()?.iter().filter(fits).any(opens) {
        return None;
    }
    let claims: Value = serde_json::from_slice(&open(claims)?).ok()?;
    let audience = &claims["aud"];
    let for_nuvo = *audience == client_id
        || audience.as_array().is_some_and(|all| {
            all.iter().any(|one| one == client_id) && (all.len() == 1 || claims["azp"] == client_id)
        });
    let text = |name: &str| claims[name].as_str().filter(|text| !text.is_empty());
    (claims["iss"] == issuer
        && for_nuvo
        && (claims["azp"].is_null() || claims["azp"] == client_id)
        && claims["nonce"] == nonce
        && claims["exp"].as_u64()?.saturating_add(60) > now)
        .then_some(())?;
    Some(Person {
        subject: text("sub")?.to_owned(),
        email: text("email").map(str::to_owned),
    })
}

/// Who is signed in here, without asking OpenAI.
pub fn status() -> Result<Option<Account>, Failed> {
    let record = protected()?.read().map_err(kept)?;
    Ok(record.as_ref().map(Account::of))
}

/// The models that the plan offers to programs, in OpenAI's order.
pub fn models() -> Result<Vec<Model>, Failed> {
    protected()?;
    offered(&ChatGpt::new(None).map_err(kept)?)
}

fn offered(plan: &ChatGpt) -> Result<Vec<Model>, Failed> {
    let away = "NUVO could not reach OpenAI. Check the network and try again.";
    let network = || failed("network", away);
    let runtime = runtime().ok_or_else(network)?;
    let (status, body) = runtime.block_on(async {
        let stand_in = plan.models().scheme() == "http";
        let doors = Doors {
            issuer: String::new(),
            stand_in,
        };
        let client = doors.client().map_err(|_| network())?;
        let address = format!("{}/models", plan.models().as_str().trim_end_matches('/'));
        for attempt in 0..2 {
            let token = plan.token().await.map_err(|event| match event {
                Event::Refused { status, body, .. } => {
                    let body = serde_json::from_str(&body).unwrap_or_default();
                    match wrong_with_file(code(&body), words(&body)) {
                        Some(message) => failed("access_refused", message),
                        None => refusal(status, &body, plan),
                    }
                }
                Event::Broken(why) => failed("network", why),
                _ => network(),
            })?;
            let request = client.get(&address).bearer_auth(&token);
            let result = answer(request)
                .await
                .map_err(|why| failed("network", why.unwrap_or(away)))?;
            if result.0 != 401 || attempt == 1 {
                return Ok(result);
            }
            plan.refuse_token(token);
        }
        unreachable!()
    })?;
    if status != 200 {
        return Err(refusal(status, &body, plan));
    }
    let listed = body["models"].as_array().into_iter().flatten();
    Ok(listed
        .filter(|model| model["visibility"] == "list")
        .filter_map(|model| {
            let id = model["slug"].as_str().filter(|id| !id.is_empty())?;
            let label = model["display_name"].as_str().unwrap_or(id);
            Some(Model {
                id: id.into(),
                label: label.into(),
            })
        })
        .collect())
}

pub(super) fn refusal(status: u16, body: &Value, plan: &ChatGpt) -> Failed {
    match sentence(Some(status), code(body)) {
        Some((reason, message)) => failed(reason, message),
        None => {
            let tokens = plan.token_texts();
            let tokens: Vec<_> = tokens.iter().map(String::as_str).collect();
            let said = redact(words(body).to_owned(), &tokens);
            let said: String = said.chars().take(200).collect();
            failed("refused", format!("OpenAI refused ({status}). {said}"))
        }
    }
}

/// End the sign-in, at OpenAI too. False: OpenAI could not be reached, so the person should take
/// NUVO's right away there. The registration stays for the next time.
pub fn sign_out() -> Result<bool, Failed> {
    end(&protected()?)
}

pub(super) fn end(place: &Place) -> Result<bool, Failed> {
    if matches!(place.read(), Ok(None)) {
        return Ok(true);
    }
    let _lock = place.lock().map_err(kept)?;
    let mut record = match place.read() {
        Ok(Some(record)) => record,
        Ok(None) => return Ok(true),
        // Whatever stands there, the person wants it gone.
        Err(_) => {
            let nobody = Record {
                issuer: OPENAI.into(),
                ..Record::default()
            };
            place.write(&nobody).map_err(kept)?;
            return Ok(false);
        }
    };
    let ended = record.refresh_token.is_empty() || ended_there(&record);
    record.forget_tokens();
    place.write(&record).map_err(kept)?;
    Ok(ended)
}

fn ended_there(record: &Record) -> bool {
    let (Ok(doors), Some(runtime)) = (Doors::of(&record.issuer), runtime()) else {
        return false;
    };
    runtime.block_on(async {
        let Ok(client) = doors.client() else {
            return false;
        };
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(attempt)).await;
            }
            let request = client.post(doors.at("/api/accounts/oauth/revoke"));
            let fields = [
                ("token", record.refresh_token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", &record.client_id),
            ];
            match answer(form(request, &fields)).await {
                Ok((200, _)) => return true,
                Ok((status, _)) if status < 500 => return false,
                _ => {}
            }
        }
        false
    })
}

/// The folder in which this program looks for the sign-in.
fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn show(browser: &mut TcpStream, status: u16, words: &str) {
    let page = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>NUVO</title><body style=\"font:1.1rem system-ui,sans-serif;max-width:34rem;margin:15vh auto;padding:0 1rem\"><h1>NUVO</h1><p>{words}</p></body></html>"
    );
    let _ = browser.set_write_timeout(Some(Duration::from_secs(3)));
    // The address of this page holds the code. It goes to no other page and into no cache.
    let _ = write!(
        browser,
        "HTTP/1.1 {status} NUVO\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\ncache-control: no-store\r\nreferrer-policy: no-referrer\r\ncontent-security-policy: default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'\r\nconnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = browser.flush();
}

#[cfg(test)]
#[path = "sign_in_tests.rs"]
mod tests;
