// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

use serde_json::{Value, json};

pub const KEY: &str = "test-key-7f3a9c51d2";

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
    mut respond: impl FnMut(&str, &Value, Say) -> Say + Send + 'static,
) -> (String, Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/v1", listener.local_addr().unwrap());
    let (sender, seen) = mpsc::channel();
    std::thread::spawn(move || {
        for (index, say) in script.into_iter().enumerate() {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut length) = (String::new(), 0);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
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
            let body = serde_json::from_slice(&body).unwrap();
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
                    ready.send(()).unwrap();
                    let _ = release.recv();
                    let _ = write!(stream, "data: [DONE]\n\n");
                    continue;
                }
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
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n"
            )
            .unwrap();
            for chunk in chunks {
                write!(stream, "data: {chunk}\n\n").unwrap();
            }
            stream.flush().unwrap();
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
    (address, seen)
}
