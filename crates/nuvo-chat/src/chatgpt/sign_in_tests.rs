// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::sync::{Arc, Mutex, mpsc};

use base64::engine::general_purpose::STANDARD;
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use serde_json::json;

use super::super::tests::{RENEW, field, kept as folder, record};
use super::*;
use crate::{
    client::lock,
    stand_in::{Asked, KEY, stand_in},
};

const ID: &str = "oaiapp_invented";
const RIGHT: &str = "openid profile email offline_access chatgpt.tokens.use.direct";

fn pair() -> RsaKeyPair {
    let text: String = KEY.split_whitespace().collect();
    RsaKeyPair::from_pkcs8(&STANDARD.decode(text).unwrap()).unwrap()
}

fn key_list() -> Value {
    let parts: RsaPublicKeyComponents<Vec<u8>> = pair().public().into();
    let part = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
    json!({"keys": [
        {"kty": "EC", "kid": "other", "use": "sig"},
        {"kty": "RSA", "kid": "one", "use": "sig", "alg": "RS256", "n": part(&parts.n), "e": part(&parts.e)},
    ]})
}

fn note(head: &Value, claims: &Value) -> String {
    let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let signed = format!("{}.{}", part(head), part(claims));
    let pair = pair();
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &RSA_PKCS1_SHA256,
        &SystemRandom::new(),
        signed.as_bytes(),
        &mut signature,
    )
    .unwrap();
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature))
}

fn head() -> Value {
    json!({"alg": "RS256", "kid": "one"})
}

/// What the page of the browser carries to OpenAI and back.
fn part(address: &str, name: &str) -> Option<String> {
    let url = Url::parse(address).unwrap();
    let mut found = url.query_pairs().filter(|(key, _)| key == name);
    found.next().map(|(_, value)| value.into_owned())
}

/// OpenAI for one person. It learns the nonce that the browser brought, as the real one does.
struct OpenAi {
    address: String,
    asked: Arc<Mutex<Vec<Asked>>>,
    nonce: Arc<Mutex<String>>,
}

fn openai(subject: &'static str, rights: &'static str) -> OpenAi {
    let own = Arc::new(Mutex::new(String::new()));
    let nonce = Arc::new(Mutex::new(String::new()));
    let (me, brought) = (Arc::clone(&own), Arc::clone(&nonce));
    let (address, asked) = stand_in(move |_, asked| {
        let me = lock(&me).clone();
        let say = |body: Value| (200, body.to_string());
        match asked.line.as_str() {
            RENEW => say(json!({
                "access_token": "new-access", "refresh_token": "new-refresh",
                "expires_in": 3600, "scope": rights,
                "id_token": note(&head(), &json!({
                    "iss": me, "aud": [ID], "sub": subject, "email": "person@example.com",
                    "nonce": *lock(&brought), "exp": now() + 300,
                })),
            })),
            "GET /.well-known/openid-configuration HTTP/1.1" => {
                say(json!({"issuer": me, "jwks_uri": format!("{me}/keys")}))
            }
            "GET /keys HTTP/1.1" => say(key_list()),
            "GET /v1/models HTTP/1.1" => say(json!({"models": [
                {"slug": "gpt-6.2-sol", "display_name": "Sol 6.2", "visibility": "list"},
                {"slug": "inner", "display_name": "Inner", "visibility": "hide"},
                {"slug": "gpt-6.2-luna", "visibility": "list"},
            ]})),
            "POST /api/accounts/oauth/revoke HTTP/1.1" => say(json!({})),
            other => (404, other.into()),
        }
    });
    *lock(&own) = address.clone();
    OpenAi {
        address,
        asked,
        nonce,
    }
}

impl OpenAi {
    fn open(&self, data: &Path, other: bool) -> SignIn {
        let place = Place::new(Some(data)).unwrap();
        let sign_in = SignIn::begin(
            place,
            &data.join("home"),
            Some(self.address.clone()),
            None,
            other,
        );
        let sign_in = sign_in.unwrap_or_else(|why| panic!("{why:?}"));
        *lock(&self.nonce) = part(sign_in.address(), "nonce").unwrap();
        sign_in
    }
}

/// What the browser is sent to after the person allowed it.
fn last_page(sign_in: &SignIn, more: &str) -> String {
    let state = part(sign_in.address(), "state").unwrap();
    format!("{}?code=invented-code&state={state}{more}", sign_in.back)
}

fn browser(address: &str, host: Option<&str>) -> String {
    let url = Url::parse(address).unwrap();
    let here = format!("127.0.0.1:{}", url.port().unwrap());
    let mut socket = TcpStream::connect(&here).unwrap();
    let query = url.query().unwrap_or_default();
    write!(
        socket,
        "GET {}?{query} HTTP/1.1\r\nHost: {}\r\n\r\n",
        url.path(),
        host.unwrap_or(&here)
    )
    .unwrap();
    let mut page = String::new();
    socket.read_to_string(&mut page).unwrap();
    page
}

type Waiting = std::thread::JoinHandle<Result<Account, Failed>>;

fn finish(sign_in: SignIn) -> (mpsc::Sender<String>, Waiting, Arc<Mutex<Vec<String>>>) {
    let (sender, copied) = mpsc::channel();
    let notes = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&notes);
    let waiting = std::thread::spawn(move || {
        sign_in.finish(&copied, |note| lock(&seen).push(note.to_owned()))
    });
    (sender, waiting, notes)
}

/// One sign-in in which everything goes well at the browser.
fn through(openai: &OpenAi, data: &Path, other: bool, more: &str) -> Result<Account, Failed> {
    let sign_in = openai.open(data, other);
    let page = last_page(&sign_in, more);
    let (_open, waiting, _) = finish(sign_in);
    browser(&page, None);
    waiting.join().unwrap()
}

#[test]
fn a_person_signs_in_with_the_browser_and_the_plan_is_ready() {
    let openai = openai("user-1", RIGHT);
    let data = tempfile::tempdir().unwrap();
    let sign_in = openai.open(data.path(), false);
    let address = sign_in.address().to_owned();
    assert!(address.starts_with(&format!("{}/api/accounts/authorize?", openai.address)));
    let models = format!("{}/v1", openai.address);
    let back = format!("http://127.0.0.1:{}/auth/callback", sign_in.port());
    for (name, value) in [
        ("client_id", "dynamic_agent_client"),
        ("agent_name_hint", "NUVO"),
        ("response_type", "code"),
        ("scope", RIGHTS),
        ("resource", &models),
        ("redirect_uri", &back),
        ("code_challenge_method", "S256"),
    ] {
        assert_eq!(part(&address, name).as_deref(), Some(value), "{name}");
    }
    let host = part(&address, "ext_agent_host_id").unwrap();
    assert!(host.starts_with("urn:uuid:"), "{host}");
    let state = part(&address, "state").unwrap();
    let page = last_page(&sign_in, &format!("&client_id={ID}"));
    let (_open, waiting, _) = finish(sign_in);

    // Others knock at the same door first.
    let icon = page.replace("/auth/callback", "/favicon.ico");
    assert!(browser(&icon, None).starts_with("HTTP/1.1 404"));
    assert!(browser(&page, Some("evil.example.com")).starts_with("HTTP/1.1 404"));
    let old = browser(&page.replace(&state, "another"), None);
    assert!(
        old.starts_with("HTTP/1.1 400") && old.contains("another sign-in"),
        "{old}"
    );
    assert!(lock(&openai.asked).is_empty());

    let last = browser(&page, None);
    assert!(last.contains("You're using your ChatGPT plan") && last.contains(USAGE));
    assert!(last.contains("cache-control: no-store") && !last.contains("new-access"));
    let account = waiting.join().unwrap().unwrap();
    assert!(account.signed_in && account.plan && account.id == ID);
    assert_eq!(account.email.as_deref(), Some("person@example.com"));
    {
        let asked = lock(&openai.asked);
        let verifier = field(&asked[0], "code_verifier");
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        assert_eq!(part(&address, "code_challenge"), Some(challenge));
        for (name, value) in [
            ("grant_type", "authorization_code"),
            ("code", "invented-code"),
            ("client_id", ID),
            ("redirect_uri", &back),
        ] {
            assert_eq!(field(&asked[0], name), value);
        }
    }

    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let models = offered(&plan).unwrap();
    let models: Vec<_> = models.iter().map(|m| (&*m.id, &*m.label)).collect();
    assert_eq!(
        models,
        [("gpt-6.2-sol", "Sol 6.2"), ("gpt-6.2-luna", "gpt-6.2-luna")]
    );
    let asked = lock(&openai.asked);
    let sent = &asked.last().unwrap().headers;
    assert!(sent.contains("authorization: Bearer new-access"), "{sent}");
}

/// A browser on another computer cannot open the last page: the person pastes its address.
#[test]
fn the_address_of_the_last_page_can_be_pasted() {
    let openai = openai("user-1", RIGHT);
    let data = tempfile::tempdir().unwrap();
    let sign_in = openai.open(data.path(), false);
    let page = last_page(&sign_in, &format!("&client_id={ID}"));
    let address = sign_in.address().to_owned();
    let (paste, waiting, notes) = finish(sign_in);
    for wrong in [
        "hello",
        &address,
        &page.replace("127.0.0.1", "example.com"),
        &page.replace("state=", "state=x"),
    ] {
        paste.send(wrong.to_owned()).unwrap();
    }
    paste.send(format!("  {page} \r")).unwrap();
    assert!(waiting.join().unwrap().unwrap().plan);
    let notes = lock(&notes);
    assert_eq!(notes.len(), 4);
    assert!(notes[0].contains("not the address") && notes[3].contains("another sign-in"));
}

#[test]
fn what_does_not_fit_ends_the_sign_in_and_keeps_no_token() {
    for (more, reason) in [
        ("&error=access_denied&client_id=oaiapp_invented", "declined"),
        ("&error=server_error", "refused"),
        ("", "incomplete"),
        ("&client_id=dynamic_agent_client", "incomplete"),
        ("&client_id=oaiapp_invented&code=two", "incomplete"),
        (
            "&client_id=oaiapp_invented&iss=https%3A%2F%2Fexample.com",
            "incomplete",
        ),
    ] {
        let openai = openai("user-1", RIGHT);
        let data = tempfile::tempdir().unwrap();
        let why = through(&openai, data.path(), false, more).unwrap_err();
        assert_eq!(why.reason, reason, "{more}");
        assert!(lock(&openai.asked).is_empty(), "{more}");
        let place = Place::new(Some(data.path())).unwrap();
        assert!(place.read().unwrap().is_none(), "{more}");
    }
}

#[test]
fn a_note_that_openai_did_not_write_for_this_sign_in_is_refused() {
    let issuer = "https://auth.openai.com";
    let claims = json!({"iss": issuer, "aud": ID, "sub": "user-1", "nonce": "n", "exp": 1000});
    let check = |note: &str, now: u64| person(note, &key_list(), issuer, ID, "n", now).is_some();
    let good = note(&head(), &claims);
    assert!(check(&good, 1000) && !check(&good, 1060));
    for (name, value) in [
        ("iss", json!("https://example.com")),
        ("aud", json!("oaiapp_other")),
        ("aud", json!([ID, "oaiapp_other"])),
        ("azp", json!("oaiapp_other")),
        ("nonce", json!("old")),
        ("nonce", Value::Null),
        ("exp", Value::Null),
        ("sub", json!("")),
    ] {
        let mut wrong = claims.clone();
        wrong[name] = value;
        assert!(!check(&note(&head(), &wrong), 900), "{wrong}");
    }
    let mut several = claims.clone();
    several["aud"] = json!([ID, "oaiapp_other"]);
    several["azp"] = json!(ID);
    assert!(check(&note(&head(), &several), 900));
    for head in [
        json!({"alg": "none"}),
        json!({"alg": "HS256", "kid": "one"}),
        json!({"alg": "RS256", "kid": "two"}),
    ] {
        assert!(!check(&note(&head, &claims), 900), "{head}");
    }
    // Other words under the same signature.
    let (_, signature) = good.rsplit_once('.').unwrap();
    let mut other = claims;
    other["sub"] = json!("user-2");
    let other = note(&head(), &other);
    let (words, _) = other.rsplit_once('.').unwrap();
    assert!(!check(&format!("{words}.{signature}"), 900));
    assert!(!check("", 900) && !check("a.b", 900) && !check("a.b.c", 900));
}

#[test]
fn the_keys_of_openai_come_only_from_openai() {
    let (elsewhere, asked) = stand_in(|_, _| (200, key_list().to_string()));
    let there = format!("{elsewhere}/keys");
    let (address, _) = stand_in(move |_, asked| {
        let me = asked.headers.lines().find_map(|h| h.strip_prefix("host: "));
        let me = format!("http://{}", me.unwrap());
        (200, json!({"issuer": me, "jwks_uri": there}).to_string())
    });
    let doors = Doors::of(&address).unwrap();
    let client = doors.client().unwrap();
    let found = runtime().unwrap().block_on(keys(&doors, &client));
    assert!(found.is_none() && lock(&asked).is_empty());
}

/// The nonce of another sign-in: the registration is kept for the next time, the tokens are not.
#[test]
fn a_wrong_identity_leaves_no_token() {
    let openai = openai("user-1", RIGHT);
    let data = tempfile::tempdir().unwrap();
    let sign_in = openai.open(data.path(), false);
    *lock(&openai.nonce) = "of-another-sign-in".into();
    let page = last_page(&sign_in, &format!("&client_id={ID}"));
    let (_open, waiting, _) = finish(sign_in);
    browser(&page, None);
    assert_eq!(waiting.join().unwrap().unwrap_err().reason, "identity");
    let kept = Place::new(Some(data.path())).unwrap().read().unwrap();
    let kept = kept.unwrap();
    assert!(!kept.signed_in() && kept.client_id == ID);
}

#[test]
fn the_same_person_signs_in_again_and_another_one_only_on_purpose() {
    let one = openai("user-invented", RIGHT);
    let mut old = record(&one.address, 3000);
    old.scopes = vec!["openid".into()];
    let (data, place) = folder(&old);
    // Without the right OpenAI has to ask the person once more.
    let sign_in = one.open(data.path(), false);
    let address = sign_in.address().to_owned();
    let value = |name| part(&address, name);
    assert_eq!(value("client_id").as_deref(), Some(ID));
    assert_eq!(value("prompt").as_deref(), Some("consent"));
    assert_eq!(value("agent_name_hint"), None);
    assert!(!address.contains("person"), "{address}");
    drop(sign_in);
    assert!(through(&one, data.path(), false, "").unwrap().plan);
    let first = place.read().unwrap().unwrap();
    assert_eq!(first.refresh_token, "new-refresh");

    // The page of the browser now belongs to somebody else.
    let two = openai("user-2", RIGHT);
    let mut old = record(&two.address, 3000);
    old.client_id = ID.into();
    let (data, place) = folder(&old);
    for more in ["", "&client_id=oaiapp_two"] {
        let why = through(&two, data.path(), false, more).unwrap_err();
        assert_eq!(why.reason, "other_account");
        assert_eq!(
            place.read().unwrap().unwrap().refresh_token,
            "first-refresh"
        );
    }
    // A new registration of the same person leaves nothing to end.
    let revoked = |openai: &OpenAi| -> Vec<_> {
        let asked = lock(&openai.asked);
        let there = asked.iter().filter(|asked| asked.line.contains("/revoke"));
        there
            .map(|asked| (field(asked, "token"), field(asked, "client_id")))
            .collect()
    };
    assert!(revoked(&two).is_empty() && revoked(&one).is_empty());
    old.client_id = "oaiapp_old".into();
    place.write(&old).unwrap();
    let new = through(&two, data.path(), true, &format!("&client_id={ID}")).unwrap();
    assert!(new.plan && new.id == ID);
    assert_eq!(place.read().unwrap().unwrap().subject, "user-2");
    // The first account no longer stands here. So NUVO's right to it ends as well.
    let first = ("first-refresh".into(), "oaiapp_old".into());
    assert_eq!(revoked(&two), [first]);
}

/// The new account lets NUVO only know who the person is. The one that works stays.
#[test]
fn another_account_without_the_plan_does_not_take_the_place_of_one_that_works() {
    let openai = openai("user-2", "openid profile email offline_access");
    let mut old = record(&openai.address, 3000);
    old.client_id = "oaiapp_old".into();
    let (data, place) = folder(&old);
    let more = format!("&client_id={ID}");
    let why = through(&openai, data.path(), true, &more).unwrap_err();
    assert_eq!(why.reason, "declined", "{why:?}");
    assert!(why.message.contains("keeps the account from before"));
    assert_eq!(place.read().unwrap().unwrap().client_id, "oaiapp_old");
    // Nobody uses the new one, so it ends at OpenAI.
    let asked = lock(&openai.asked);
    let ended = asked.iter().filter(|asked| asked.line.contains("/revoke"));
    let ended: Vec<_> = ended.map(|asked| field(asked, "client_id")).collect();
    assert_eq!(ended, [ID]);
}

#[test]
fn a_later_sign_in_is_kept_and_the_earlier_one_is_revoked() {
    // The last one: a chat renewed the first sign-in meanwhile. That is not another sign-in.
    for (other, initially_signed_in, renewed) in [
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (false, true, true),
    ] {
        let own = Arc::new(Mutex::new(String::new()));
        let nonce = Arc::new(Mutex::new(String::new()));
        let (issuer, brought) = (Arc::clone(&own), Arc::clone(&nonce));
        let (at_keys, waiting_for_keys) = mpsc::channel();
        let (resume, wait) = mpsc::channel();
        let (address, asked) = stand_in(move |_, asked| {
            let issuer = lock(&issuer).clone();
            let body = match asked.line.as_str() {
                RENEW => json!({"access_token": "new-access", "refresh_token": "new-refresh",
                    "expires_in": 3600, "scope": RIGHT,
                    "id_token": note(&head(), &json!({"iss": issuer, "aud": [ID],
                        "sub": "user-invented", "nonce": *lock(&brought), "exp": now() + 300}))}),
                "GET /.well-known/openid-configuration HTTP/1.1" => {
                    json!({"issuer": issuer, "jwks_uri": format!("{issuer}/keys")})
                }
                "GET /keys HTTP/1.1" => {
                    at_keys.send(()).unwrap();
                    wait.recv().unwrap();
                    key_list()
                }
                "POST /api/accounts/oauth/revoke HTTP/1.1" => json!({}),
                _ => return (404, String::new()),
            };
            (200, body.to_string())
        });
        *lock(&own) = address.clone();
        let openai = OpenAi {
            address,
            asked,
            nonce,
        };
        let data = tempfile::tempdir().unwrap();
        let place = Place::new(Some(data.path())).unwrap();
        if initially_signed_in {
            let _lock = place.lock().unwrap();
            place.write(&record(&openai.address, 3000)).unwrap();
        }
        let sign_in = openai.open(data.path(), other);
        let first = std::thread::spawn(move || {
            sign_in.exchange(Back {
                code: "invented-code".into(),
                client_id: ID.into(),
            })
        });
        waiting_for_keys.recv().unwrap();
        let mut later = record(&openai.address, 3000);
        if renewed {
            later.access_token = "renewed-access".into();
        } else {
            later.client_id = "oaiapp_later".into();
            later.subject = "user-later".into();
        }
        {
            let _lock = place.lock().unwrap();
            place.write(&later).unwrap();
        }
        resume.send(()).unwrap();
        let done = first.join().unwrap();
        if renewed {
            assert!(done.is_ok());
            let kept = place.read().unwrap().unwrap();
            assert_eq!(kept.access_token, "new-access");
            continue;
        }
        let why = done.err().unwrap();
        assert_eq!(why.reason, "changed");
        assert!(why.message.starts_with("Another sign-in"));
        assert_eq!(place.read().unwrap().unwrap().client_id, "oaiapp_later");
        let asked = lock(&openai.asked);
        let ended: Vec<_> = asked
            .iter()
            .filter(|a| a.line.contains("/revoke"))
            .map(|a| field(a, "client_id"))
            .collect();
        assert_eq!(ended, [ID]);
    }
}

#[test]
fn models_report_the_file_error_when_renewal_cannot_be_written() {
    let saved = record(OPENAI, -5);
    let (data, place) = folder(&saved);
    std::fs::create_dir(place.folder().join("credentials-chatgpt.next")).unwrap();
    let message = place.write(&saved).unwrap_err();
    let plan = ChatGpt::new(Some(data.path())).unwrap();

    let why = offered(&plan).err().unwrap();
    assert_eq!(why.reason, "access_refused");
    assert_eq!(why.message, message);
}

#[test]
fn models_renew_once_when_the_access_token_is_refused() {
    let (address, asked) = stand_in(|_, asked| {
        match asked.line.as_str() {
        "GET /v1/models HTTP/1.1" if asked.headers.contains("first-access") => (401, "{}".into()),
        "GET /v1/models HTTP/1.1" => (200, json!({"models": [{"slug": "one", "visibility": "list"}]}).to_string()),
        RENEW => (200, json!({"access_token": "second-access", "refresh_token": "second-refresh", "expires_in": 3600}).to_string()),
        _ => (404, "{}".into()),
    }
    });
    let (data, _) = folder(&record(&address, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let models = offered(&plan).unwrap();
    assert_eq!(models[0].id, "one");
    let asked = lock(&asked);
    assert_eq!(
        asked.iter().map(|a| a.line.as_str()).collect::<Vec<_>>(),
        ["GET /v1/models HTTP/1.1", RENEW, "GET /v1/models HTTP/1.1"]
    );
    assert!(asked[2].headers.contains("second-access"));
}

#[test]
fn models_do_not_retry_a_second_refusal() {
    let (address, asked) = stand_in(|_, asked| {
        match asked.line.as_str() {
        "GET /v1/models HTTP/1.1" => (401, "{}".into()),
        RENEW => (200, json!({"access_token": "second-access", "refresh_token": "second-refresh", "expires_in": 3600}).to_string()),
        _ => (404, "{}".into()),
    }
    });
    let (data, _) = folder(&record(&address, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    assert_eq!(offered(&plan).err().unwrap().reason, "access_refused");
    let asked = lock(&asked);
    assert_eq!(
        asked.iter().map(|a| a.line.as_str()).collect::<Vec<_>>(),
        ["GET /v1/models HTTP/1.1", RENEW, "GET /v1/models HTTP/1.1"]
    );
}

/// The person deleted NUVO's registration, or OpenAI did.
#[test]
fn a_registration_that_openai_no_longer_knows_is_made_anew_next_time() {
    let (address, _) = stand_in(|_, _| {
        let error = json!({"error": "invalid_client",
            "error_description": "No client for invented-code."});
        (401, error.to_string())
    });
    let (data, place) = folder(&record(&address, 3000));
    let openai = OpenAi {
        address,
        asked: Arc::default(),
        nonce: Arc::default(),
    };
    let why = through(&openai, data.path(), false, "").unwrap_err();
    assert_eq!(why.reason, "refused", "{why:?}");
    assert!(place.read().unwrap().unwrap().client_id.is_empty());
    let next = openai.open(data.path(), false);
    let client = part(next.address(), "client_id");
    assert_eq!(client.as_deref(), Some("dynamic_agent_client"));
}

/// An answer that repeats what it was asked with.
#[test]
fn no_message_of_a_sign_in_shows_a_code_or_a_token() {
    let (address, _) = stand_in(|_, asked| {
        let said = format!("failed: {} {}", asked.headers, asked.body);
        (500, json!({"error": {"message": said}}).to_string())
    });
    let (data, _) = folder(&record(&address, 3000));
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let why = offered(&plan).err().unwrap();
    assert!(why.message.contains("failed:"), "{why:?}");
    assert!(!why.message.contains("first-access"), "{why:?}");
    let openai = OpenAi {
        address,
        asked: Arc::default(),
        nonce: Arc::default(),
    };
    let why = through(&openai, data.path(), false, "").unwrap_err();
    assert_eq!(why.reason, "refused");
    assert!(!why.message.contains("invented-code"), "{why:?}");
}

#[test]
fn a_person_can_sign_in_and_not_give_the_plan() {
    let openai = openai("user-1", "openid profile email offline_access");
    let data = tempfile::tempdir().unwrap();
    let more = format!("&client_id={ID}");
    let account = through(&openai, data.path(), false, &more).unwrap();
    assert!(account.signed_in && !account.plan);
    let plan = ChatGpt::new(Some(data.path())).unwrap();
    let why = offered(&plan).err().unwrap();
    assert_eq!(why.reason, "access_refused");
    assert!(why.message.contains("does not allow NUVO"), "{why:?}");
}

#[test]
fn a_sign_out_ends_it_at_openai_too() {
    let openai = openai("user-1", RIGHT);
    let (_data, place) = folder(&record(&openai.address, 3000));
    assert!(end(&place).unwrap());
    {
        let asked = lock(&openai.asked);
        assert_eq!(field(&asked[0], "token"), "first-refresh");
        assert_eq!(field(&asked[0], "client_id"), ID);
    }
    let kept = place.read().unwrap().unwrap();
    assert!(!kept.signed_in() && kept.refresh_token.is_empty() && kept.client_id == ID);
    // Nothing is left to end.
    assert!(end(&place).unwrap());
    assert_eq!(lock(&openai.asked).len(), 1);

    // Nobody listens there. A port that was free a moment ago can belong to another test.
    let (_data, place) = folder(&record("http://127.0.0.1:1", 3000));
    assert!(!end(&place).unwrap());
    assert!(!place.read().unwrap().unwrap().signed_in());
}

#[test]
fn the_number_of_the_installation_stays() {
    let home = tempfile::tempdir().unwrap();
    let ids: Vec<_> = (0..4)
        .map(|_| {
            let home = home.path().to_owned();
            std::thread::spawn(move || host_id(&home).unwrap())
        })
        .map(|thread| thread.join().unwrap())
        .collect();
    assert!(ids.iter().all(|id| *id == ids[0]));
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 1);
    std::fs::write(home.path().join("host-id"), "broken").unwrap();
    assert_ne!(host_id(home.path()).unwrap(), ids[0]);
}
