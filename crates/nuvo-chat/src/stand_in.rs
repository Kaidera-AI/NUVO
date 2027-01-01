// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

//! A maker's sign-in and models as this computer plays them, for tests.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};

use crate::client::lock;

/// Made for these tests. It opens nothing.
pub(crate) const KEY: &str = include_str!("google/test-key.txt");

pub(crate) struct Asked {
    pub line: String,
    pub headers: String,
    pub body: String,
}

/// One address for everything. It answers one request after the other and remembers them.
pub(crate) fn stand_in(
    answer: impl Fn(usize, &Asked) -> (u16, String) + Send + 'static,
) -> (String, Arc<Mutex<Vec<Asked>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&asked);
    std::thread::spawn(move || {
        let mut count = 0;
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                continue;
            }
            let (mut headers, mut length) = (String::new(), 0);
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.strip_prefix("content-length: ") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&header);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request = Asked {
                line: line.trim().into(),
                headers,
                body: String::from_utf8(body).unwrap(),
            };
            let (status, text) = answer(count, &request);
            count += 1;
            lock(&seen).push(request);
            let _ = write!(
                socket,
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                text.len()
            );
        }
    });
    (address, asked)
}

/// A call that is stopped may have opened its connection and sent nothing yet.
#[test]
fn a_connection_without_a_request_is_not_remembered() {
    let (address, asked) = stand_in(|count, _| (200, count.to_string()));
    let host = address.strip_prefix("http://").unwrap();
    drop(std::net::TcpStream::connect(host).unwrap());
    let mut socket = std::net::TcpStream::connect(host).unwrap();
    socket.write_all(b"GET /first HTTP/1.1\r\n\r\n").unwrap();
    let mut answer = String::new();
    socket.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("\r\n0"), "{answer}");
    let asked = lock(&asked);
    let lines: Vec<_> = asked.iter().map(|asked| asked.line.as_str()).collect();
    assert_eq!(lines, ["GET /first HTTP/1.1"]);
}
