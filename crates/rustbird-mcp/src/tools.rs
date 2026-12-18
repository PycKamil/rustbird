// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MCP tool definitions and implementations (all read-only).

use super::McpServer;
use rustbird_calendar::{format_dt_value, CalendarStore};
use rustbird_core::{
    civil_from_days, format_addresses, parse_ymd, Flags, MessageMeta, Profile, SearchQuery,
};
use rustbird_store::Store;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BODY_CHARS: usize = 20_000;
const DEFAULT_EVENT_WINDOW_BACK: i64 = 30 * 86400;
const DEFAULT_EVENT_WINDOW_FWD: i64 = 90 * 86400;

type ToolResult = Result<Value, String>;

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// ISO-8601 UTC rendering (`2026-12-14`, or `2026-12-14T12:00:00Z`).
fn iso(ts: i64, all_day: bool) -> String {
    let v = format_dt_value(ts, all_day); // YYYYMMDD[THHMMSSZ]
    if all_day {
        format!("{}-{}-{}", &v[0..4], &v[4..6], &v[6..8])
    } else {
        format!(
            "{}-{}-{}T{}:{}:{}Z",
            &v[0..4],
            &v[4..6],
            &v[6..8],
            &v[9..11],
            &v[11..13],
            &v[13..15]
        )
    }
}

/// Accept epoch seconds, `YYYY-MM-DD`, or ISO date-time (optional `Z`
/// or `±HH:MM` offset). Returns epoch seconds (UTC).
fn parse_time_arg(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    if let Some(ts) = parse_ymd(s) {
        return Some(ts);
    }
    // Split off a numeric timezone offset: ...+09:00 / ...-05:30
    let (core, offset) = match s.rfind(['+', '-']) {
        Some(i) if i > 10 && s[i + 1..].contains(':') => {
            let (h, m) = s[i + 1..].split_once(':')?;
            let sign: i64 = if s.as_bytes()[i] == b'-' { -1 } else { 1 };
            let off = sign * (h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60);
            (&s[..i], off)
        }
        _ => (s.strip_suffix('Z').unwrap_or(s), 0),
    };
    let (date, time) = core.split_once('T')?;
    let date: String = date.chars().filter(|c| *c != '-').collect();
    let time: String = time.chars().filter(|c| *c != ':').collect();
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if date.len() != 8 || !digits(&date) || !digits(&time) || time.len() < 4 {
        return None;
    }
    let y: i64 = date[0..4].parse().ok()?;
    let mo: u32 = date[4..6].parse().ok()?;
    let d: u32 = date[6..8].parse().ok()?;
    let (y2, m2, d2) = civil_from_days(rustbird_core::days_from_civil(y, mo, d));
    if (y2, m2, d2) != (y, mo, d) {
        return None; // overflow date like 2026-02-40
    }
    let hh: i64 = time[0..2].parse().ok()?;
    let mm: i64 = time[2..4].parse().ok()?;
    let ss: i64 = if time.len() >= 6 {
        time[4..6].parse().ok()?
    } else {
        0
    };
    if hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    Some(rustbird_core::days_from_civil(y, mo, d) * 86400 + hh * 3600 + mm * 60 + ss - offset)
}

fn limit_arg(args: &Value, default: usize, max: usize) -> usize {
    args.get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, max))
        .unwrap_or(default)
}

fn offset_arg(args: &Value) -> usize {
    args.get("offset")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .unwrap_or(0)
}

fn meta_json(m: &MessageMeta) -> Value {
    json!({
        "id": m.id,
        "folder": m.folder,
        "from": m.from,
        "to": m.to,
        "subject": m.subject,
        "date": m.date.map(|t| iso(t, false)),
        "timestamp": m.effective_date(),
        "unread": m.is_unread(),
        "flagged": m.flags.contains(Flags::FLAGGED),
        "has_attachments": m.has_attachments,
        "size": m.size,
    })
}

fn store_of(server: &McpServer) -> Store {
    Store::new(server.profile_dir.join("Mail"))
}

pub(crate) fn tool_defs() -> Value {
    json!([
        {
            "name": "list_accounts",
            "description": "List configured Rustbird accounts (id, name, email only; no secrets).",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_folders",
            "description": "List mail folders with total and unread message counts.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_mail",
            "description": "List recent messages, newest first. Optionally restrict to one folder or unread only.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "description": "Folder name; omit for all folders" },
                    "unread_only": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                },
            },
        },
        {
            "name": "search_mail",
            "description": "Full-text search over mail (subject, addresses, body). Query syntax: words, from:X, to:X, subject:X, is:unread, is:flagged, has:attachment, before:YYYY-MM-DD, after:YYYY-MM-DD, tag:NAME (e.g. tag:Work, tag:\"To Do\").",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "folder": { "type": "string", "description": "Folder name; omit to search all folders" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50 },
                    "offset": { "type": "integer", "minimum": 0, "default": 0 },
                },
                "required": ["query"],
            },
        },
        {
            "name": "get_message",
            "description": "Read one message by id (from search_mail/list_mail), including body and attachment metadata (not attachment contents).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "folder": { "type": "string", "description": "Folder name; omit to look in all folders" },
                },
                "required": ["id"],
            },
        },
        {
            "name": "list_calendars",
            "description": "List calendars with id, name and event counts.",
            "inputSchema": { "type": "object", "properties": {} },
        },
        {
            "name": "list_events",
            "description": "List calendar event occurrences in a time window (recurring events expanded), oldest first. Defaults: from 30 days ago to 90 days ahead. Times are ISO-8601 UTC; from/to accept epoch seconds or ISO strings.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "description": "Window start, e.g. 2026-12-01 or 2026-12-01T09:00:00Z" },
                    "to": { "type": "string", "description": "Window end (exclusive)" },
                    "calendar_id": { "type": "string", "description": "Restrict to one calendar id" },
                    "query": { "type": "string", "description": "Case-insensitive substring match on summary, location, description" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 },
                },
            },
        },
    ])
}

pub(crate) fn call_tool(server: &McpServer, name: &str, args: &Value) -> ToolResult {
    match name {
        "list_accounts" => {
            let profile = Profile::load(&server.profile_dir);
            Ok(json!({
                "accounts": profile.accounts.iter()
                    .map(|a| json!({ "id": a.id, "name": a.name, "email": a.email }))
                    .collect::<Vec<_>>(),
            }))
        }
        "list_folders" => {
            let store = store_of(server);
            let mut folders = Vec::new();
            for name in store.list_folders().map_err(|e| e.to_string())? {
                let (total, unread) = store.folder_stats(&name).unwrap_or((0, 0));
                folders.push(json!({ "name": name, "total": total, "unread": unread }));
            }
            Ok(json!({ "folders": folders }))
        }
        "list_mail" => {
            let store = store_of(server);
            let limit = limit_arg(args, 50, 200);
            let offset = offset_arg(args);
            let unread_only = args
                .get("unread_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Paged store APIs: only the requested page is materialized
            // (folder listings come from the store's cached index).
            let (page, total) = match args.get("folder").and_then(Value::as_str) {
                Some(f) => {
                    let shared = store.list_messages_shared(f).map_err(|e| e.to_string())?;
                    let total = shared
                        .iter()
                        .filter(|m| !unread_only || m.is_unread())
                        .count();
                    (
                        store
                            .list_messages_page(f, offset, limit, unread_only)
                            .map_err(|e| e.to_string())?,
                        total,
                    )
                }
                None => {
                    let mut total = 0usize;
                    for f in store.list_folders().map_err(|e| e.to_string())? {
                        let shared = store.list_messages_shared(&f).map_err(|e| e.to_string())?;
                        total += shared
                            .iter()
                            .filter(|m| !unread_only || m.is_unread())
                            .count();
                    }
                    (
                        store
                            .list_all_messages_page(offset, limit, unread_only)
                            .map_err(|e| e.to_string())?,
                        total,
                    )
                }
            };
            Ok(json!({
                "messages": page.iter().map(meta_json).collect::<Vec<_>>(),
                "total": total,
                "limit": limit,
                "offset": offset,
            }))
        }
        "search_mail" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or("search_mail requires a string 'query' argument")?;
            let q = SearchQuery::parse(query)
                .resolve_tags(&rustbird_core::TagSet::load(&server.profile_dir));
            let store = store_of(server);
            let limit = limit_arg(args, 50, 200);
            let offset = offset_arg(args);
            // Stop scanning once offset+limit matches are collected
            // (per folder); `truncated` flags possibly-missed newer hits.
            let cap = offset.saturating_add(limit);
            let (metas, truncated) = match args.get("folder").and_then(Value::as_str) {
                Some(f) => store
                    .search_folder_limited(f, &q, cap)
                    .map_err(|e| e.to_string())?,
                None => store
                    .search_all_limited(&q, cap)
                    .map_err(|e| e.to_string())?,
            };
            let total = metas.len();
            let page: Vec<&MessageMeta> = metas.iter().skip(offset).take(limit).collect();
            Ok(json!({
                "query": query,
                "messages": page.iter().map(|m| meta_json(m)).collect::<Vec<_>>(),
                "total": total,
                "limit": limit,
                "offset": offset,
                "truncated": truncated,
            }))
        }
        "get_message" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .ok_or("get_message requires a string 'id' argument")?;
            let store = store_of(server);
            let folder_arg = args.get("folder").and_then(Value::as_str);
            let (folder, key) = match folder_arg {
                Some(f) => (
                    f.to_string(),
                    store.resolve_id(f, id).map_err(|e| e.to_string())?,
                ),
                None => {
                    let mut found = None;
                    for f in store.list_folders().map_err(|e| e.to_string())? {
                        if let Ok(k) = store.resolve_id(&f, id) {
                            found = Some((f, k));
                            break;
                        }
                    }
                    found.ok_or_else(|| format!("message {} not found in any folder", id))?
                }
            };
            let msg = store
                .read_message(&folder, &key)
                .map_err(|e| e.to_string())?;
            let headers = msg
                .headers
                .iter()
                .fold(serde_json::Map::new(), |mut map, (k, v)| {
                    let entry = map.entry(k.clone()).or_insert_with(|| json!(""));
                    if entry.as_str().unwrap_or("").is_empty() {
                        *entry = json!(v);
                    } else {
                        let joined = format!("{}, {}", entry.as_str().unwrap_or(""), v);
                        *entry = json!(joined);
                    }
                    map
                });
            let (body, truncated) = if msg.text_body.chars().count() > MAX_BODY_CHARS {
                (
                    msg.text_body
                        .chars()
                        .take(MAX_BODY_CHARS)
                        .collect::<String>(),
                    true,
                )
            } else {
                (msg.text_body.clone(), false)
            };
            Ok(json!({
                "id": msg.id,
                "folder": msg.folder,
                "from": format_addresses(&msg.from),
                "to": format_addresses(&msg.to),
                "cc": format_addresses(&msg.cc),
                "subject": msg.subject,
                "date": msg.date.map(|t| iso(t, false)),
                "flags": msg.flags.to_imap(),
                "headers": headers,
                "text_body": body,
                "body_truncated": truncated,
                "attachments": msg.attachments.iter().map(|a| json!({
                    "filename": a.filename,
                    "content_type": a.content_type,
                    "size": a.size(),
                })).collect::<Vec<_>>(),
            }))
        }
        "list_calendars" => {
            let cals = CalendarStore::new(&server.profile_dir).list();
            Ok(json!({
                "calendars": cals.iter().map(|c| json!({
                    "id": c.id, "name": c.name, "event_count": c.events.len(),
                })).collect::<Vec<_>>(),
            }))
        }
        "list_events" => {
            let now = now_ts();
            let from = match args.get("from") {
                Some(v) => parse_time_arg(v).ok_or("'from' is not a valid date/time")?,
                None => now - DEFAULT_EVENT_WINDOW_BACK,
            };
            let to = match args.get("to") {
                Some(v) => parse_time_arg(v).ok_or("'to' is not a valid date/time")?,
                None => now + DEFAULT_EVENT_WINDOW_FWD,
            };
            if to <= from {
                return Err("'to' must be after 'from'".into());
            }
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase());
            let only_cal = args.get("calendar_id").and_then(Value::as_str);
            let cals = CalendarStore::new(&server.profile_dir).list();
            if let Some(id) = only_cal {
                if !cals.iter().any(|c| c.id == id) {
                    return Err(format!("no such calendar: {}", id));
                }
            }
            let mut events: Vec<Value> = Vec::new();
            for cal in &cals {
                if let Some(id) = only_cal {
                    if cal.id != id {
                        continue;
                    }
                }
                for ev in &cal.events {
                    if let Some(q) = &query {
                        let hay = format!("{} {} {}", ev.summary, ev.location, ev.description)
                            .to_ascii_lowercase();
                        if !hay.contains(q) {
                            continue;
                        }
                    }
                    let dur = ev.duration();
                    // Start the scan at `from - dur` so events already
                    // in progress at `from` are included.
                    for occ in ev.occurrences_between(from - dur, to) {
                        let occ_end = occ + dur;
                        if occ_end <= from || occ >= to {
                            continue;
                        }
                        events.push(json!({
                            "calendar_id": cal.id,
                            "calendar_name": cal.name,
                            "uid": ev.uid,
                            "summary": ev.summary,
                            "location": ev.location,
                            "description": ev.description,
                            "all_day": ev.all_day,
                            "recurring": ev.rrule.is_some(),
                            "start": iso(occ, ev.all_day),
                            "end": iso(occ_end, ev.all_day),
                            "start_ts": occ,
                            "end_ts": occ_end,
                        }));
                    }
                }
            }
            events.sort_by_key(|e| e["start_ts"].as_i64().unwrap_or(0));
            let limit = limit_arg(args, 100, 500);
            let total = events.len();
            events.truncate(limit);
            Ok(json!({
                "from": iso(from, false),
                "to": iso(to, false),
                "events": events,
                "total": total,
            }))
        }
        other => Err(format!("unknown tool: {}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_time_variants() {
        assert_eq!(parse_time_arg(&json!("2026-12-14")), Some(1797206400));
        assert_eq!(
            parse_time_arg(&json!("2026-12-14T12:00:00Z")),
            Some(1797249600)
        );
        assert_eq!(
            parse_time_arg(&json!("2026-12-14T13:00:00+01:00")),
            Some(1797249600)
        );
        assert_eq!(parse_time_arg(&json!(1797249600)), Some(1797249600));
        assert_eq!(parse_time_arg(&json!("2026-02-40")), None);
        assert_eq!(parse_time_arg(&json!("garbage")), None);
    }
}
