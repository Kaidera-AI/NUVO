// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! An order that a person's own ChatGPT plan pays for, and the command that signs in.

use std::io::{BufRead, BufReader, Read};

use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use reqwest::Url;
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents},
};

use super::*;
use crate::{
    plan_file::{call, fits, kept, new_tokens, sign_in, stand_in, text},
    scripted::model_with,
};

/// Made for the tests. It opens nothing.
const SIGNS: &str = include_str!("../../../nuvo-chat/src/google/test-key.txt");

/// The order, and the folder outside its project where the sign-in stands.
fn on_plan(address: &str, words: &str) -> (Order, tempfile::TempDir) {
    let mut order = Order::new(address, words, "1");
    let data = tempfile::tempdir().unwrap();
    order
        .command
        .env_remove("NUVO_PROVIDER_URL")
        .env_remove("NUVO_PROVIDER_KEY")
        .env_remove("NUVO_PROVIDER_FORMAT")
        .env("NUVO_PLAN", "chatgpt")
        .env("NUVO_MODEL", "gpt-6.2-sol")
        .envs([stand_in(address)])
        .env("XDG_DATA_HOME", data.path());
    (order, data)
}

#[test]
fn the_plan_does_the_work_of_an_order_and_the_report_names_it() {
    let write = call("write", &json!({"path": "a.txt", "content": "done\n"}));
    let (address, seen) = model(vec![Say::Closed(write), Say::Closed(text("Written."))]);
    let (mut order, data) = on_plan(&address, "Write a.txt.");
    sign_in(data.path(), &address, 3000);
    let output = finish(order.spawn(), 0);
    assert_end(&output, "finished");
    let start = &events(&output)[0];
    assert_eq!(start["plan"], "chatgpt", "{start}");
    assert_eq!(start["model"], "chatgpt/gpt-6.2-sol", "{start}");
    assert_eq!(
        fs::read_to_string(order.path().join("a.txt")).unwrap(),
        "done\n"
    );
    let [(head, first), (_, second)] = seen.try_iter().collect::<Vec<_>>().try_into().unwrap();
    assert!(head.starts_with("POST /v1/responses "), "{head}");
    assert!(
        head.contains("authorization: Bearer first-access-of-the-plan"),
        "{head}"
    );
    assert_eq!(first["model"], "gpt-6.2-sol");
    assert_eq!(
        (&first["store"], &first["stream"]),
        (&json!(false), &json!(true))
    );
    fits(&first);
    fits(&second);
    assert_eq!(first["tools"].as_array().unwrap().len(), 1);
    let input = second["input"].as_array().unwrap();
    assert!(input.iter().any(|item| item["type"] == "function_call"));
    let said = String::from_utf8_lossy(&output.stdout).into_owned() + &order.result();
    assert!(!said.contains("of-the-plan"), "{said}");
}

#[test]
fn a_refused_token_is_renewed_once_and_nothing_is_asked_twice() {
    let ended = json!({"error": {"code": "invalid_token", "message": "expired"}});
    let (address, seen) = model(vec![
        Say::Error(401, ended),
        Say::Error(200, new_tokens()),
        Say::Closed(text("Good.")),
        Say::Closed(text("Good.")),
    ]);
    let (mut order, data) = on_plan(&address, "Say good.");
    sign_in(data.path(), &address, 3000);
    let output = finish(order.spawn(), 0);
    assert_end(&output, "finished");
    let seen: Vec<_> = seen.try_iter().collect();
    let sent = seen[1].1.as_str().unwrap();
    assert!(
        seen[1]
            .0
            .starts_with("POST /api/accounts/oauth/token HTTP/1.1")
    );
    assert!(
        sent.contains("refresh_token=first-refresh-of-the-plan"),
        "{sent}"
    );
    assert!(seen[2].0.contains("Bearer second-access-of-the-plan"));
    assert_eq!(seen[0].1, seen[2].1);
    assert_eq!(
        kept(data.path())["refresh_token"],
        "second-refresh-of-the-plan"
    );
}

#[test]
fn a_reached_limit_ends_the_order_at_once_and_says_where_to_look() {
    let code = "subscription_sharing_usage_limit_exceeded";
    let limit = json!({"error": {"code": code, "message": "Usage limit."}});
    let failed = json!({"type": "response.failed", "response": {"error": {"code": code, "message": "Usage limit."}}});
    for say in [Say::RetryAfter(429, limit, 3600), Say::Closed(vec![failed])] {
        let (address, seen) = model(vec![say, Say::Closed(text("Never."))]);
        let (mut order, data) = on_plan(&address, "Say good.");
        sign_in(data.path(), &address, 3000);
        let begun = std::time::Instant::now();
        let output = finish(order.spawn(), 1);
        assert!(begun.elapsed() < Duration::from_secs(5));
        let end = assert_end(&output, "failed");
        assert_eq!(end["kind"], "limit_reached", "{end}");
        assert_eq!(
            (&end["plan"], &end["providerCode"]),
            (&json!("chatgpt"), &json!(code))
        );
        let result = order.result();
        assert!(
            result.contains("https://chatgpt.com/settings/usage"),
            "{result}"
        );
        assert_eq!(seen.try_iter().count(), 1);
    }
}

#[test]
fn an_order_without_a_sign_in_says_what_to_do_and_a_mixture_does_not_start() {
    let (mut order, _data) = on_plan("http://127.0.0.1:9/v1", "Say good.");
    let output = finish(order.spawn(), 1);
    let end = assert_end(&output, "failed");
    assert_eq!(end["kind"], "access_refused", "{end}");
    assert!(order.result().contains("Sign in again"));
    for (name, value, says) in [
        ("NUVO_PROVIDER_KEY", "a-key-of-somebody", "no key"),
        ("NUVO_PLAN", "claude", "does not know the plan claude"),
    ] {
        let (mut order, _data) = on_plan("http://127.0.0.1:9/v1", "Say good.");
        order.command.env(name, value);
        let output = finish(order.spawn(), 3);
        let end = assert_end(&output, "not_started");
        assert!(end["message"].as_str().unwrap().contains(says), "{end}");
    }
}

/// Both models of Fusion and the one that reviews at the end come from the same plan.
#[test]
fn two_models_of_the_plan_work_together() {
    let edit = json!({"path": "answer.txt", "edits": [{"oldText": "wrong", "newText": "correct"}]});
    let script = vec![
        text("I inspected the project."),
        text("I inspected the project."),
        text("Use the exact value."),
        text("Change answer.txt."),
        call("edit", &edit),
        text("The value is correct now."),
        call("read", &json!({"path": "answer.txt"})),
        text("The value is correct.\nACCEPT"),
    ];
    let (address, seen) = model(script.into_iter().map(Say::Closed).collect());
    let (mut order, data) = on_plan(
        &address,
        "Correct the wrong value in answer.txt and say in one sentence what you changed there.",
    );
    sign_in(data.path(), &address, 3000);
    super::over::git(order.path(), &["init", "-q"]);
    fs::write(order.path().join("answer.txt"), "wrong\n").unwrap();
    let partner = "chatgpt/gpt-6.2-luna";
    order
        .command
        // The copies that a check needs lie outside the project.
        .env("NUVO_HOME", data.path().join("nuvo-home"))
        .env("NUVO_PARTNER", partner)
        .env("NUVO_FUSION", "full")
        .env(
            "NUVO_MODELS",
            json!([{"id": partner, "format": "responses"}]).to_string(),
        );
    let output = finish(order.spawn(), 0);
    assert_end(&output, "finished");
    let bodies: Vec<_> = seen.try_iter().map(|(_, body)| body).collect();
    assert_eq!(
        bodies.len(),
        8,
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    bodies.iter().for_each(fits);
    for name in ["gpt-6.2-sol", "gpt-6.2-luna"] {
        let asked = bodies.iter().filter(|body| body["model"] == name).count();
        assert_eq!(asked, 4, "{name}");
    }
}

/// The file says who gave the sign-in. By itself it leads no token to a program of this computer.
#[test]
fn a_sign_in_of_somebody_else_than_openai_does_not_start() {
    let (address, seen) = model(vec![Say::Closed(text("Never."))]);
    let (mut order, data) = on_plan(&address, "Say good.");
    sign_in(data.path(), &address, 3000);
    order.command.env_remove("NUVO_PLAN_STAND_IN");
    let output = finish(order.spawn(), 3);
    let end = assert_end(&output, "not_started");
    let why = end["message"].as_str().unwrap();
    assert!(why.contains("does not come from OpenAI"), "{end}");
    assert_eq!(seen.try_iter().count(), 0);
}

/// The commands of an order see the whole project and what `--read` gives.
#[test]
fn an_order_that_could_read_the_sign_in_does_not_start() {
    let (address, seen) = model(vec![Say::Closed(text("Never."))]);
    let (mut inside, _data) = on_plan(&address, "Say good.");
    let own = inside.path().join("data");
    sign_in(&own, &address, 3000);
    inside.command.env("XDG_DATA_HOME", own);
    let (mut given, data) = on_plan(&address, "Say good.");
    sign_in(data.path(), &address, 3000);
    given.command.arg("--read").arg(data.path());
    // The file alone is enough.
    let (mut file, place) = on_plan(&address, "Say good.");
    sign_in(place.path(), &address, 3000);
    let kept = place.path().join("nuvo/credentials-chatgpt.json");
    file.command.arg("--read").arg(kept);
    // An app says itself where the sign-in of its account stands.
    let mut app = Order::new(&address, "Say good.", "1");
    let own = app.path().join("accounts");
    sign_in(&own, &address, 3000);
    let account = json!({"account": {"providerId": "mine", "label": "Mine", "plan": "chatgpt", "planDataHome": own,
        "models": [{"id": "gpt-6.2-sol", "format": "openai-responses"}]}, "model": "mine/gpt-6.2-sol"});
    app.command
        .args(["--account", "-"])
        .envs([stand_in(&address)])
        .stdin(Stdio::piped());
    for (mut order, input) in [
        (inside, None),
        (given, None),
        (file, None),
        (app, Some(account.to_string())),
    ] {
        let mut child = order.spawn();
        if let Some(input) = input {
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).unwrap();
        }
        let output = finish(child, 3);
        let end = assert_end(&output, "not_started");
        let why = end["message"].as_str().unwrap();
        assert!(why.contains("could read the sign-in"), "{end}");
    }
    assert_eq!(seen.try_iter().count(), 0);
}

/// The person reads what is wrong with the file, not only that something is.
#[test]
fn a_sign_in_that_others_can_read_is_named_as_that() {
    let (address, seen) = model(vec![Say::Closed(text("Never."))]);
    let (mut order, data) = on_plan(&address, "Say good.");
    sign_in(data.path(), &address, 3000);
    let file = data.path().join("nuvo/credentials-chatgpt.json");
    fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
    let output = finish(order.spawn(), 1);
    let end = assert_end(&output, "failed");
    let why = end["message"].as_str().unwrap();
    assert!(
        why.contains("open to other people of this computer"),
        "{end}"
    );
    assert_eq!(end["kind"], "access_refused", "{end}");
    assert_eq!(seen.try_iter().count(), 0);
}

/// The box of an order shows a command nothing of the sign-in, also when the command hides the
/// name that NUVO would refuse.
#[test]
fn a_command_of_an_order_does_not_find_the_sign_in() {
    let data = tempfile::tempdir().unwrap();
    let folder = data.path().join("nuvo");
    let hidden = r"$'\x63redentials-chatgpt.json'";
    let look = format!("cat '{}'/{hidden} 2>&1; env", folder.display());
    let bash = call("bash", &json!({"command": look}));
    let (address, seen) = model(vec![Say::Closed(bash), Say::Closed(text("Looked."))]);
    let (mut order, _data) = on_plan(&address, "Look.");
    sign_in(data.path(), &address, 3000);
    order.command.env("XDG_DATA_HOME", data.path());
    finish(order.spawn(), 0);
    let (_, second) = seen.try_iter().nth(1).unwrap();
    let second = second.to_string();
    for secret in ["of-the-plan", "user-invented", "oaiapp_invented"] {
        assert!(!second.contains(secret), "{second}");
    }
    // The box on Linux does not have the file, the one on a Mac refuses it.
    let words = ["No such file", "Operation not permitted"];
    assert!(words.iter().any(|w| second.contains(w)), "{second}");
}

fn openai() -> (String, std::sync::mpsc::Receiver<(String, Value)>) {
    let text: String = SIGNS.split_whitespace().collect();
    let pair = RsaKeyPair::from_pkcs8(&STANDARD.decode(text).unwrap()).unwrap();
    let parts: RsaPublicKeyComponents<Vec<u8>> = pair.public().into();
    let part = |bytes: &[u8]| URL_SAFE_NO_PAD.encode(bytes);
    let key = json!({"keys": [{"kty": "RSA", "n": part(&parts.n), "e": part(&parts.e)}]});
    let script = (0..6).map(|_| Say::Refuse(404)).collect();
    model_with(script, move |head, body, _| {
        let host = head
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .unwrap();
        let me = format!("http://{host}");
        let path = head.split(' ').nth(1).unwrap();
        Say::Error(
            200,
            match path {
                "/api/accounts/oauth/token" => {
                    // The test sends the nonce as the code: the real one remembers it.
                    let form = body.as_str().unwrap();
                    let nonce = form
                        .split('&')
                        .find_map(|field| field.strip_prefix("code="))
                        .unwrap();
                    let claims = json!({"iss": me, "aud": "oaiapp_new", "sub": "user-1",
                    "email": "person@example.com", "nonce": nonce, "exp": 9_999_999_999_u64});
                    let signed = [json!({"alg": "RS256"}), claims]
                        .map(|value| part(value.to_string().as_bytes()))
                        .join(".");
                    let mut signature = vec![0; pair.public().modulus_len()];
                    let random = SystemRandom::new();
                    pair.sign(
                        &RSA_PKCS1_SHA256,
                        &random,
                        signed.as_bytes(),
                        &mut signature,
                    )
                    .unwrap();
                    let mut answer = new_tokens();
                    answer["scope"] = json!("openid chatgpt.tokens.use.direct");
                    answer["id_token"] = json!(format!("{signed}.{}", part(&signature)));
                    answer
                }
                "/.well-known/openid-configuration" => {
                    json!({"issuer": me, "jwks_uri": format!("{me}/keys")})
                }
                "/keys" => key.clone(),
                "/v1/models" => json!({"models": [
                    {"slug": "gpt-6.2-sol", "display_name": "Sol 6.2", "visibility": "list"}
                ]}),
                _ => json!({}),
            },
        )
    })
}

fn nuvo(home: &Path, address: &str, words: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
    command
        .arg("plan")
        .args(words)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home)
        .env("XDG_DATA_HOME", home.join("data"))
        .envs([stand_in(address)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn lines(output: &Output) -> Vec<Value> {
    let text = String::from_utf8_lossy(&output.stdout);
    let read = |line| serde_json::from_str(line).unwrap();
    text.lines().map(read).collect()
}

/// As an app runs it: a person's browser stands on another computer, and the address of its last
/// page comes as a line.
#[test]
fn an_app_signs_a_person_in_and_out_with_the_command() {
    let (address, seen) = openai();
    let home = tempfile::tempdir().unwrap();
    let run = |words: &[&str], code| {
        let output = nuvo(home.path(), &address, words).output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        lines(&output)
    };
    let status = ["status", "chatgpt", "--json"];
    assert_eq!(run(&status, 1)[0]["signedIn"], false);

    let mut signing = nuvo(home.path(), &address, &["sign-in", "chatgpt", "--json"]);
    let mut signing = signing.stdin(Stdio::piped()).spawn().unwrap();
    let mut said = BufReader::new(signing.stdout.take().unwrap()).lines();
    let mut next = || serde_json::from_str::<Value>(&said.next().unwrap().unwrap()).unwrap();
    let open = next();
    assert_eq!(open["type"], "open");
    let url = open["url"].as_str().unwrap().to_owned();
    let field = |name: &str| {
        let mut fields = url.split_once('?').unwrap().1.split('&');
        fields
            .find_map(|field| field.strip_prefix(&format!("{name}=")))
            .unwrap()
            .to_owned()
    };
    let mut paste = signing.stdin.take().unwrap();
    writeln!(paste, "hello").unwrap();
    assert_eq!(next()["type"], "note");
    writeln!(
        paste,
        "http://127.0.0.1:{}/auth/callback?code={}&state={}&client_id=oaiapp_new",
        open["port"],
        field("nonce"),
        field("state")
    )
    .unwrap();
    let done = next();
    assert_eq!(
        done,
        json!({"type": "signed_in", "plan": "chatgpt", "account": "oaiapp_new",
            "email": "person@example.com", "signedIn": true, "usesPlan": true})
    );
    assert!(signing.wait().unwrap().success());

    assert_eq!(run(&status, 0)[0]["account"], "oaiapp_new");
    assert_eq!(
        run(&["models", "chatgpt", "--json"], 0),
        [json!({"type": "models", "plan": "chatgpt",
            "models": [{"id": "gpt-6.2-sol", "label": "Sol 6.2"}]})]
    );
    let out = run(&["sign-out", "chatgpt", "--json"], 0);
    assert_eq!(out[0]["endedAtOpenAI"], true);
    assert_eq!(run(&status, 1)[0]["signedIn"], false);
    let asked: Vec<_> = seen.try_iter().map(|(head, _)| head).collect();
    assert!(
        asked
            .last()
            .unwrap()
            .starts_with("POST /api/accounts/oauth/revoke ")
    );
    assert_eq!(kept(&home.path().join("data"))["access_token"], "");

    for wrong in [
        &["sign-in"][..],
        &["sign-in", "claude"],
        &["status", "chatgpt", "--port", "1"],
    ] {
        let output = nuvo(home.path(), &address, wrong).output().unwrap();
        assert_ne!(output.status.code(), Some(0), "{wrong:?}");
    }
}

/// The browser stands on the same computer: OpenAI sends it back to the program by itself.
#[test]
fn a_person_signs_in_in_a_terminal_and_reads_what_to_do_next() {
    let (address, _) = openai();
    let home = tempfile::tempdir().unwrap();
    let mut signing = nuvo(home.path(), &address, &["sign-in", "chatgpt"]);
    let mut signing = signing.spawn().unwrap();
    let mut said = BufReader::new(signing.stdout.take().unwrap());
    let mut words = String::new();
    let page = loop {
        let from = words.len();
        assert!(said.read_line(&mut words).unwrap() > 0, "{words}");
        if words[from..].starts_with("http://") {
            break words[from..].trim().to_owned();
        }
    };
    let fields = Url::parse(&page).unwrap();
    let field = |name: &str| {
        let mut found = fields.query_pairs().filter(|(key, _)| key == name);
        found.next().unwrap().1.into_owned()
    };
    let back = Url::parse(&field("redirect_uri")).unwrap();
    let here = format!("127.0.0.1:{}", back.port().unwrap());
    let mut browser = std::net::TcpStream::connect(&here).unwrap();
    write!(
        browser,
        "GET {}?code={}&state={}&client_id=oaiapp_new HTTP/1.1\r\nHost: {here}\r\n\r\n",
        back.path(),
        field("nonce"),
        field("state")
    )
    .unwrap();
    let mut last_page = String::new();
    browser.read_to_string(&mut last_page).unwrap();
    assert!(
        last_page.contains("You're using your ChatGPT plan in NUVO"),
        "{last_page}"
    );
    said.read_to_string(&mut words).unwrap();
    assert!(signing.wait().unwrap().success());
    println!("{words}");
    for part in [
        "as person@example.com",
        "Sol 6.2",
        "NUVO_PLAN=chatgpt NUVO_MODEL=gpt-6.2-sol",
        "https://chatgpt.com/settings/usage",
    ] {
        assert!(words.contains(part), "{part}: {words}");
    }
    assert!(!words.contains("of-the-plan"), "{words}");
}

/// What a person reads when the proxy of their company stops NUVO on the way to OpenAI.
#[test]
fn a_proxy_that_asks_for_a_name_is_named_on_the_way_to_openai() {
    const ASKS: &str = "The proxy of your network asks for a name and a password. Write them into its address, in the proxy setting of your app or in HTTPS_PROXY: http://name:password@proxy:port";
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for stream in proxy.incoming() {
            let mut stream = stream.unwrap();
            let mut asked = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while asked.read_line(&mut line).unwrap_or(0) > 2 {
                line.clear();
            }
            let _ = write!(
                stream,
                "HTTP/1.1 407 Proxy Authentication Required\r\ncontent-length: 0\r\n\r\n"
            );
        }
    });
    let home = tempfile::tempdir().unwrap();
    // `nuvo plan` as a person behind this proxy starts it: the sign-in comes from OpenAI itself,
    // so no stand-in on this computer takes the place of the way through the proxy.
    let at_openai = |words: &[&str]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_nuvo"));
        command
            .arg("plan")
            .args(words)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("HTTPS_PROXY", format!("http://{address}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    };
    // The sign-in itself, once the browser came back with a code.
    let mut signing = at_openai(&["sign-in", "chatgpt", "--json"])
        .spawn()
        .unwrap();
    let mut said = BufReader::new(signing.stdout.take().unwrap()).lines();
    let open: Value = serde_json::from_str(&said.next().unwrap().unwrap()).unwrap();
    let page = Url::parse(open["url"].as_str().unwrap()).unwrap();
    let state = page
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1;
    let here = format!("127.0.0.1:{}", open["port"]);
    let mut browser = std::net::TcpStream::connect(&here).unwrap();
    write!(
        browser,
        "GET /auth/callback?code=invented&state={state}&client_id=oaiapp_new HTTP/1.1\r\nHost: {here}\r\n\r\n"
    )
    .unwrap();
    finish(signing, 1);
    let failed: Value = serde_json::from_str(&said.next().unwrap().unwrap()).unwrap();
    assert!(
        failed["message"].as_str().unwrap().contains(ASKS),
        "{failed}"
    );
    // The list of models, with a token of this hour and with one that needs a renewal.
    for lives in [3000, -5] {
        sign_in(
            &home.path().join("data"),
            "https://auth.openai.com/v1",
            lives,
        );
        let output = finish(
            at_openai(&["models", "chatgpt", "--json"]).spawn().unwrap(),
            1,
        );
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(said.contains(ASKS), "{lives}: {said}");
    }
}
