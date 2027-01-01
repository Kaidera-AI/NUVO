// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! What a person reads when the proxy of their company does not let NUVO through.

use super::*;

const NAME: &str = "The proxy of your network asks for a name and a password. Write them into its address, in the proxy setting of your app or in HTTPS_PROXY: http://name:password@proxy:port";
const REFUSES: &str = "The proxy of your network does not let NUVO through. Ask the person who looks after it to allow this address.";
const AWAY: &str = "The proxy of your network could not be reached. Check its address in the proxy setting of your app or in HTTPS_PROXY.";

/// A proxy that gives every request this first line; without one nobody listens at its address.
fn proxy(answer: Option<&'static str>) -> String {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = proxy.local_addr().unwrap().to_string();
    if let Some(answer) = answer {
        std::thread::spawn(move || {
            for stream in proxy.incoming() {
                let mut stream = stream.unwrap();
                let mut asked = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while asked.read_line(&mut line).unwrap_or(0) > 2 {
                    line.clear();
                }
                let _ = write!(stream, "HTTP/1.1 {answer}\r\ncontent-length: 0\r\n\r\n");
            }
        });
    }
    address
}

/// All that NUVO writes for one message in a chat with an account of the app behind this proxy.
fn written_behind(address: &str) -> String {
    let (home, project) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut host = Host::launch(home.path(), None, &[("HTTPS_PROXY", address)]);
    let models = json!([{"id":"m","format":"openai-chat-completions"}]);
    let account = account("a", "https://provider.example/v1", json!({}), models);
    assert!(set_account(&mut host, &account)["result"].is_object());
    let session = host.open(project.path());
    host.prompt(&session, "Hello", "no");
    host.stop()
}

#[test]
fn a_proxy_that_asks_for_a_name_says_where_to_write_it() {
    let address = proxy(Some("407 Proxy Authentication Required"));
    let written = written_behind(&format!("http://{address}"));
    assert!(written.contains(NAME), "{written}");
}

#[test]
fn a_proxy_that_refuses_is_named() {
    let address = proxy(Some("403 Forbidden"));
    let written = written_behind(&format!("http://{address}"));
    assert!(written.contains(REFUSES), "{written}");
}

#[test]
fn a_proxy_that_is_away_is_named() {
    for scheme in ["http", "socks5h"] {
        let written = written_behind(&format!("{scheme}://{}", proxy(None)));
        assert!(written.contains(AWAY), "{scheme}: {written}");
    }
}

#[test]
fn an_mcp_server_behind_the_proxy_names_the_reason_too() {
    for (answer, words) in [
        (Some("407 Proxy Authentication Required"), NAME),
        (Some("403 Forbidden"), REFUSES),
        (None, AWAY),
    ] {
        let home = tempfile::tempdir().unwrap();
        let (address, seen) = model(vec![mcp_call("web", "inspect"), Say::Text("Done.")]);
        let behind = format!("http://{}", proxy(answer));
        let mut host = Host::start(home.path(), &address, "model", &[("HTTPS_PROXY", &behind)]);
        let server =
            json!([{"type":"http","name":"web","url":"https://tools.example/mcp","headers":[]}]);
        let session = mcp_open(&mut host, home.path(), server);
        host.prompt(&session, "Look.", "once");
        let mut told = String::new();
        for (_, body) in seen.try_iter() {
            told = body.to_string();
        }
        let words = words.trim_end_matches('.');
        let sentence = format!("MCP server web cannot be reached. {words}.");
        assert!(told.contains(&sentence), "{told}");
        assert!(!told.contains(&format!("{sentence}.")), "{told}");
        host.stop();
    }
}
