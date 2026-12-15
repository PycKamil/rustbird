// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Loopback HTTP transport: `POST /mcp` with JSON-RPC payloads
//! (Streamable HTTP, stateless — no SSE stream, `GET` is 405).

use super::McpServer;
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_BODY: usize = 1 << 20;
const MAX_HEADERS: usize = 64 << 10;

/// Running HTTP MCP server on `127.0.0.1:<port>`.
pub struct HttpServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl HttpServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }

    /// Stop accepting and join the accept thread.
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
    }
}

/// Bind `127.0.0.1:port` (0 = ephemeral) and serve in a background thread.
pub fn serve_http(profile_dir: PathBuf, port: u16) -> io::Result<HttpServer> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let bound = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let server = McpServer::new(profile_dir);
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&shutdown);
    // Fixed worker pool (bounded queue): no thread-per-connection.
    // Excess connections beyond the queue get 503 instead of spawning.
    const WORKERS: usize = 4;
    const QUEUE: usize = 32;
    let (tx, rx) = std::sync::mpsc::sync_channel::<(TcpStream, Arc<McpServer>)>(QUEUE);
    let rx = Arc::new(std::sync::Mutex::new(rx));
    for _ in 0..WORKERS {
        let rx = Arc::clone(&rx);
        std::thread::spawn(move || loop {
            let job = {
                let lock = rx.lock().unwrap_or_else(|p| p.into_inner());
                lock.recv()
            };
            match job {
                Ok((stream, server)) => handle_conn(stream, server),
                Err(_) => break,
            }
        });
    }
    let handle = std::thread::spawn(move || {
        while !flag.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let job = (stream, Arc::clone(&server));
                    if let Err(std::sync::mpsc::TrySendError::Full((mut stream, _))) =
                        tx.try_send(job)
                    {
                        respond(
                            &mut stream,
                            "503 Service Unavailable",
                            &rpc_error_body(-32000, "server busy"),
                        );
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });
    Ok(HttpServer {
        port: bound,
        shutdown,
        handle: Some(handle),
    })
}

fn respond(stream: &mut TcpStream, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn rpc_error_body(code: i64, message: &str) -> Vec<u8> {
    json!({
        "jsonrpc": "2.0", "id": null,
        "error": { "code": code, "message": message },
    })
    .to_string()
    .into_bytes()
}

fn handle_conn(stream: TcpStream, server: Arc<McpServer>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut writer = stream;

    // Read header block.
    let mut head = String::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) => {}
            Err(_) => return,
        }
        head.push_str(&line);
        if line == "\r\n" || line.is_empty() || head.len() > MAX_HEADERS {
            break;
        }
    }
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let (mut content_length, mut expect_continue) = (0usize, false);
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "content-length" => content_length = v.trim().parse().unwrap_or(0),
            "expect" if v.trim().eq_ignore_ascii_case("100-continue") => expect_continue = true,
            _ => {}
        }
    }
    let route = path.split('?').next().unwrap_or("").trim_end_matches('/');
    if route != "/mcp" {
        respond(
            &mut writer,
            "404 Not Found",
            &rpc_error_body(-32600, "not found"),
        );
        return;
    }
    if method != "POST" {
        respond(
            &mut writer,
            "405 Method Not Allowed",
            &rpc_error_body(-32600, "stateless server: POST only"),
        );
        return;
    }
    if content_length > MAX_BODY {
        respond(
            &mut writer,
            "413 Payload Too Large",
            &rpc_error_body(-32600, "body too large"),
        );
        return;
    }
    if expect_continue {
        let _ = writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = writer.flush();
    }
    let mut body = vec![0u8; content_length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            respond(
                &mut writer,
                "200 OK",
                &rpc_error_body(-32700, &format!("parse error: {}", e)),
            );
            return;
        }
    };
    match server.handle(&req) {
        Some(resp) => respond(&mut writer, "200 OK", resp.to_string().as_bytes()),
        None => respond(&mut writer, "202 Accepted", b""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(port: u16, body: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn http_roundtrip_and_notification() {
        let profile = crate::tests::fixture_profile("http");
        let mut http = serve_http(profile, 0).unwrap();
        let port = http.port();
        assert!(port != 0);

        let resp = post(
            port,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        );
        assert!(resp.contains("200 OK"), "resp: {}", resp);
        assert!(resp.contains("\"rustbird\""), "resp: {}", resp);

        // Notification -> 202, empty body.
        let resp = post(
            port,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        );
        assert!(resp.contains("202 Accepted"), "resp: {}", resp);

        // GET -> 405 (stateless, no SSE stream).
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            s,
            "GET /mcp HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains("405"), "resp: {}", out);

        http.shutdown();
    }
}
