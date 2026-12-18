// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Rustbird MCP server: exposes the local mail store and calendars to
//! MCP clients (agents) as read-only tools.
//!
//! Stateless by design: every tool call re-opens the profile store, so
//! data synced by the GUI/CLI while the server runs is visible at once.
//!
//! Transports:
//! - stdio (`serve_stdio`): newline-delimited JSON-RPC, as launched by
//!   MCP clients that spawn a command (`rustbird mcp`).
//! - HTTP (`serve_http`): loopback-only `POST /mcp` (Streamable HTTP,
//!   stateless; no SSE stream), used when enabled from GUI Settings.

mod http;
mod tools;

use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub use http::{serve_http, HttpServer};

/// Supported MCP protocol versions, newest first.
const PROTOCOL_VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const SERVER_NAME: &str = "rustbird";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default HTTP port when enabled from GUI Settings (`mcp_port` setting).
pub const DEFAULT_HTTP_PORT: u16 = 8787;

/// Handle one decoded JSON-RPC request. `None` = notification, no reply.
pub struct McpServer {
    pub profile_dir: PathBuf,
}

impl McpServer {
    pub fn new(profile_dir: PathBuf) -> Arc<McpServer> {
        Arc::new(McpServer { profile_dir })
    }

    pub fn handle(&self, req: &Value) -> Option<Value> {
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let id = req.get("id").cloned();
        let params = req.get("params").cloned().unwrap_or(Value::Null);
        match method {
            "initialize" => {
                let requested = params.get("protocolVersion").and_then(Value::as_str);
                let version = requested
                    .filter(|v| PROTOCOL_VERSIONS.contains(v))
                    .unwrap_or(PROTOCOL_VERSIONS[0]);
                Some(ok(
                    id,
                    json!({
                        "protocolVersion": version,
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": SERVER_NAME, "version": SERVER_VERSION },
                    }),
                ))
            }
            "ping" => Some(ok(id, json!({}))),
            "tools/list" => Some(ok(id, json!({ "tools": tools::tool_defs() }))),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match tools::call_tool(self, name, &args) {
                    Ok(payload) => Some(ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": payload.to_string() }],
                            "structuredContent": payload,
                            "isError": false,
                        }),
                    )),
                    Err(msg) => Some(ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": msg }],
                            "isError": true,
                        }),
                    )),
                }
            }
            // Unknown notifications are silently dropped; unknown
            // requests (with an id) get a JSON-RPC error.
            _ if id.is_none() => None,
            _ => Some(err(id, -32601, format!("method not found: {}", method))),
        }
    }
}

fn ok(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.unwrap_or(Value::Null), "result": result })
}

fn err(id: Option<Value>, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id.unwrap_or(Value::Null),
        "error": { "code": code, "message": message },
    })
}

/// Run the stdio transport until stdin closes.
pub fn serve_stdio(profile_dir: PathBuf) -> std::io::Result<()> {
    use std::io::{BufRead, Write};
    let server = McpServer::new(profile_dir);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(req) => server.handle(&req),
            Err(e) => Some(err(None, -32700, format!("parse error: {}", e))),
        };
        if let Some(resp) = response {
            writeln!(stdout, "{}", resp)?;
            stdout.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustbird_calendar::{CalendarEvent, CalendarStore, StoredCalendar};
    use rustbird_core::Flags;
    use rustbird_store::Store;

    pub(crate) fn fixture_profile(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("rustbird-mcp-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&p);
        let store = Store::new(p.join("Mail"));
        store.init().unwrap();
        let raw = b"From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: Lunch plans\r\nDate: Mon, 14 Dec 2026 12:00:00 +0000\r\n\r\nPizza at noon?\r\n";
        store.add_message("Inbox", raw, Flags::default()).unwrap();
        let raw2 = b"From: Bob <bob@example.com>\r\nTo: me@example.com\r\nSubject: Invoice 42\r\nDate: Tue, 15 Dec 2026 09:00:00 +0000\r\n\r\nPlease pay.\r\n";
        store.add_message("Inbox", raw2, Flags::SEEN).unwrap();
        let cal = StoredCalendar {
            id: "calendar".into(),
            name: "Calendar".into(),
            events: vec![CalendarEvent {
                uid: "ev1".into(),
                summary: "Team lunch".into(),
                description: "Bring dessert".into(),
                location: "Cafe".into(),
                start: 1797235200, // 2026-12-14T…Z approx; window-relative below
                end: 1797238800,
                all_day: false,
                rrule: None,
                tzid: None,
                reminder_minutes: None,
            }],
            tasks: Vec::new(),
        };
        CalendarStore::new(&p).save(&cal).unwrap();
        p
    }

    fn call(server: &McpServer, req: Value) -> Value {
        server.handle(&req).expect("expected response")
    }

    #[test]
    fn protocol_basics() {
        let server = McpServer::new(fixture_profile("proto"));
        let init = call(
            &server,
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-03-26" },
            }),
        );
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "rustbird");

        let unknown_version = call(
            &server,
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "initialize",
                "params": { "protocolVersion": "1999-01-01" },
            }),
        );
        assert_eq!(unknown_version["result"]["protocolVersion"], "2025-06-18");

        // Notifications get no response.
        assert!(server
            .handle(&json!({
                "jsonrpc": "2.0", "method": "notifications/initialized",
            }))
            .is_none());

        let missing = call(
            &server,
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "nope/missing",
            }),
        );
        assert_eq!(missing["error"]["code"], -32601);

        let list = call(
            &server,
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/list",
            }),
        );
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"search_mail"), "tools: {:?}", names);
        assert!(names.contains(&"list_events"), "tools: {:?}", names);
        assert!(names.contains(&"get_message"), "tools: {:?}", names);
    }

    #[test]
    fn tool_calls() {
        let server = McpServer::new(fixture_profile("tools"));
        let payload = |name: &str, args: Value| -> Value {
            let r = call(
                &server,
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": name, "arguments": args },
                }),
            );
            assert_eq!(r["result"]["isError"], false, "{}", r);
            r["result"]["structuredContent"].clone()
        };

        let folders = payload("list_folders", json!({}));
        let inbox = folders["folders"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == "Inbox")
            .expect("Inbox folder");
        assert_eq!(inbox["unread"], 1);

        let found = payload("search_mail", json!({ "query": "lunch" }));
        assert_eq!(found["messages"].as_array().unwrap().len(), 1);
        assert_eq!(found["messages"][0]["subject"], "Lunch plans");

        let recent = payload("list_mail", json!({ "unread_only": true, "limit": 5 }));
        assert_eq!(recent["messages"].as_array().unwrap().len(), 1);

        let id = found["messages"][0]["id"].as_str().unwrap();
        let msg = payload("get_message", json!({ "id": id, "folder": "Inbox" }));
        assert_eq!(msg["subject"], "Lunch plans");
        assert!(msg["text_body"]
            .as_str()
            .unwrap()
            .contains("Pizza at noon?"));

        // Wide window around the fixture event (2026-12-13 .. 2026-12-20).
        let events = payload(
            "list_events",
            json!({
                "from": "2026-12-01", "to": "2027-01-01",
            }),
        );
        let evs = events["events"].as_array().unwrap();
        assert_eq!(evs.len(), 1, "events: {}", events);
        assert_eq!(evs[0]["summary"], "Team lunch");
        assert!(evs[0]["start"].as_str().unwrap().starts_with("2026-12-"));

        // Unknown tool = tool-level error, not a crash.
        let r = call(
            &server,
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": { "name": "delete_everything", "arguments": {} },
            }),
        );
        assert_eq!(r["result"]["isError"], true);
    }
}
