// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc::{self, Receiver, Sender},
    thread::JoinHandle,
    time::Duration,
};

use serde_json::{Value, json};

pub const GIF_DATA: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
#[allow(dead_code)] // Only the order test writes the fixture to disk.
pub const GIF_BYTES: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff\x21\xf9\x04\x01\x00\x00\x00\x00\x2c\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x01\x44\x00\x3b";

pub const KEY: &str = "test-key-7f3a9c51d2";
pub const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

#[allow(dead_code)] // Not every test program uses every answer.
pub enum Say {
    Text(&'static str),
    Call(&'static str, Value),
    Refuse(u16),
    Error(u16, Value),
    RetryAfter(u16, Value, u64),
    GatedError(u16, Value, Receiver<()>),
    GatedText(&'static str, Receiver<()>),
    Redirect(String),
    Raw(&'static str),
    Events(Vec<Value>),
    MessageEvents(Vec<Value>),
    /// Closes the connection after these, without a last "[DONE]".
    Closed(Vec<Value>),
    /// The whole reply, whatever it is.
    Bytes(Vec<u8>),
    Hang,
    Gated(Vec<Value>, Sender<()>, Receiver<()>),
}

/// Answers each request with the next line of the script and passes on what
/// it was sent.
pub fn model(script: Vec<Say>) -> (String, Receiver<(String, Value)>) {
    model_with(script, |_, _, say| say)
}

pub fn model_with(
    script: Vec<Say>,
    respond: impl FnMut(&str, &Value, Say) -> Say + Send + 'static,
) -> (String, Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (seen, _) = serve(listener, script.into_iter(), respond);
    (address, seen)
}

/// Keep watching for requests after the script ends, until the test closes the listener.
#[allow(dead_code)] // Only the council tests need to keep watching after the last reply.
pub fn watch_model(
    script: Vec<Say>,
    respond: impl FnMut(&str, &Value, Say) -> Say + Send + 'static,
) -> (String, Receiver<(String, Value)>, impl FnOnce()) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let script = script
        .into_iter()
        .chain(std::iter::repeat_with(|| Say::Refuse(500)));
    let (seen, serving) = serve(listener, script, respond);
    (format!("http://{address}/v1"), seen, move || {
        // The listener sees the shutdown marker after the app's connections.
        TcpStream::connect(address)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        serving.join().unwrap();
    })
}

fn serve(
    listener: TcpListener,
    script: impl Iterator<Item = Say> + Send + 'static,
    mut respond: impl FnMut(&str, &Value, Say) -> Say + Send + 'static,
) -> (Receiver<(String, Value)>, JoinHandle<()>) {
    let (sender, seen) = mpsc::channel();
    let serving = std::thread::spawn(move || {
        let mut script = script.enumerate().peekable();
        'requests: while script.peek().is_some() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    continue 'requests;
                }
                if head.is_empty() && line == "\n" {
                    break 'requests;
                }
                if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = size.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            if head.starts_with("GET /api/version ") {
                // NUVO wants to know whether this is Ollama. It is not.
                stream.write_all(NOT_FOUND).unwrap();
                continue;
            }
            // A sign-in comes as a form.
            let form = |_| Value::String(String::from_utf8(body.clone()).unwrap());
            let body = serde_json::from_slice(&body).unwrap_or_else(form);
            let (index, say) = script.next().unwrap();
            let say = respond(&head, &body, say);
            let _ = sender.send((head, body));
            if let Say::GatedError(_, _, release) | Say::GatedText(_, release) = &say {
                release.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let chunks = match say {
                Say::Refuse(status) => {
                    write!(stream, "HTTP/1.1 {status} No\r\ncontent-length: 0\r\n\r\n").unwrap();
                    continue;
                }
                Say::Error(status, body) | Say::GatedError(status, body, _) => {
                    let body = body.to_string();
                    write!(stream, "HTTP/1.1 {status} No\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                Say::RetryAfter(status, body, seconds) => {
                    let body = body.to_string();
                    write!(stream, "HTTP/1.1 {status} No\r\ncontent-type: application/json\r\nretry-after: {seconds}\r\ncontent-length: {}\r\n\r\n{body}", body.len()).unwrap();
                    continue;
                }
                Say::Redirect(target) => {
                    write!(
                        stream,
                        "HTTP/1.1 307 Redirect\r\nlocation: {target}\r\ncontent-length: 0\r\n\r\n"
                    )
                    .unwrap();
                    continue;
                }
                Say::Raw(line) => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\ndata: {line}\n\n"
                    )
                    .unwrap();
                    continue;
                }
                Say::Closed(events) => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
                    )
                    .unwrap();
                    for event in events {
                        write!(stream, "data: {event}\n\n").unwrap();
                    }
                    continue;
                }
                Say::Bytes(reply) => {
                    let _ = stream.write_all(&reply);
                    continue;
                }
                Say::MessageEvents(events) => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
                    )
                    .unwrap();
                    for event in events {
                        let kind = event["type"].as_str().unwrap();
                        if write!(stream, "event: {kind}\ndata: {event}\n\n").is_err() {
                            break;
                        }
                    }
                    continue;
                }
                Say::Events(events) => events,
                Say::Hang => vec![json!({"choices": [{"delta": {"content": "Wait."}}]})],
                Say::Gated(events, ready, release) => {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
                    )
                    .unwrap();
                    for event in events {
                        write!(stream, "data: {event}\n\n").unwrap();
                    }
                    stream.flush().unwrap();
                    // The test may have seen it already and gone on.
                    let _ = ready.send(());
                    let _ = release.recv();
                    let _ = write!(stream, "data: [DONE]\n\n");
                    continue;
                }
                // An empty answer says that it is whole. Without a word for its end it is a fault.
                Say::Text("") => vec![json!({"choices":[{"delta":{},"finish_reason":"stop"}]})],
                Say::Text(text) | Say::GatedText(text, _) => text
                    .split_inclusive(' ')
                    .map(|word| json!({"choices": [{"delta": {"content": word}}]}))
                    .collect(),
                Say::Call(name, arguments) => {
                    let arguments = arguments.to_string();
                    let (first, second) = arguments.split_at(arguments.len() / 2);
                    let part =
                        |value: Value| json!({"choices": [{"delta": {"tool_calls": [value]}}]});
                    vec![
                        part(json!({"index": 0, "id": format!("c{index}"),
                            "function": {"name": name, "arguments": first}})),
                        part(json!({"index": 0, "function": {"arguments": second}})),
                    ]
                }
            };
            let hang = matches!(chunks.as_slice(), [only] if only.to_string().contains("Wait"));
            let supplied_usage = chunks.iter().any(|chunk| chunk["usage"].is_object());
            // NUVO may be gone: a safety stop of one council member ends the calls of the others.
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            );
            for chunk in chunks {
                let _ = write!(stream, "data: {chunk}\n\n");
            }
            let _ = stream.flush();
            if hang {
                std::thread::sleep(Duration::from_secs(20));
            }
            if !supplied_usage {
                let usage = json!({"model": "scripted-chat", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 2}});
                let _ = write!(stream, "data: {usage}\n\n");
            }
            let _ = write!(stream, "data: [DONE]\n\n");
        }
    });
    (seen, serving)
}

/// An answer in pieces whose line breaks: the last piece, which ends it, never comes.
pub fn cut(events: &[Value]) -> Say {
    let events: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked";
    Say::Bytes(format!("{head}\r\n\r\n{:x}\r\n{events}\r\n", events.len()).into())
}
