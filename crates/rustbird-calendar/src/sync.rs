// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! CalDAV → local store sync (read-only mirror).
//!
//! Each remote calendar maps to one local `.ics` file via
//! [`CalendarStore`], named `slugify("<account>-<href-stem>")` so it is
//! stable across runs and unique per account. Incremental state
//! (sync-token + href→UIDs, needed because delete report entries carry
//! no UID) lives in `Calendars/<local-id>.caldav.json` next to the
//! `.ics`. State is written after the calendar file; replaying a sync
//! round with an older token is idempotent (upserts by UID, deletes by
//! mapped UIDs).
//!
//! Remote calendars that vanish from discovery are left untouched
//! locally rather than deleted on a possibly-glitchy listing. Event
//! times with `TZID` keep the documented floating-as-UTC behaviour of
//! the local store.

use rustbird_core::Account;
use rustbird_proto::caldav::{CalDavClient, MemberChange};
use rustbird_proto::oauth;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

use super::{parse_ics, slugify, CalendarEvent, CalendarStore, StoredCalendar};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct CalDavState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sync_token: Option<String>,
    /// Remote member href → UIDs it carried at last successful sync.
    #[serde(default)]
    href_uids: HashMap<String, Vec<String>>,
}

/// Sync every remote calendar for one account into the local store.
/// Returns the number of applied changes (upserts + deletes).
/// Requires an OAuth-configured server (IMAP preferred) on the account;
/// the bearer token comes from the profile token store.
pub fn sync_account(profile_dir: &Path, acc: &Account) -> Result<usize, String> {
    let cfg = [&acc.imap, &acc.pop3, &acc.smtp]
        .into_iter()
        .flatten()
        .find(|c| c.oauth.as_ref().is_some_and(|o| o.provider.is_google()))
        .ok_or_else(|| {
            format!(
                "account {} has no Google OAuth server for CalDAV (needs Google sign-in; Microsoft calendars are not supported yet)",
                acc.id
            )
        })?;
    let token = oauth::bearer_token(cfg, profile_dir).map_err(|e| e.to_string())?;
    let client = CalDavClient::google(&token);
    sync_account_with_client(profile_dir, acc, &client)
}

pub(crate) fn sync_account_with_client(
    profile_dir: &Path,
    acc: &Account,
    client: &CalDavClient,
) -> Result<usize, String> {
    let principal = client.current_user_principal()?;
    let home = client.calendar_home_set(&principal)?;
    let remote_calendars = client.list_calendars(&home)?;
    let store = CalendarStore::new(profile_dir);
    let existing = store.list();
    let mut total = 0usize;
    for remote in &remote_calendars {
        let local_id = local_id(&acc.id, &remote.href);
        let state_path = profile_dir
            .join("Calendars")
            .join(format!("{local_id}.caldav.json"));
        let mut state = load_state(&state_path);
        let initial = state.sync_token.is_none();
        let mut cal = existing
            .iter()
            .find(|c| c.id == local_id)
            .cloned()
            .unwrap_or(StoredCalendar {
                id: local_id.clone(),
                name: remote.display_name.clone(),
                events: Vec::new(),
                tasks: Vec::new(),
            });
        if !remote.display_name.is_empty() {
            cal.name = remote.display_name.clone();
        }
        let report = client.sync_collection(&remote.href, state.sync_token.as_deref())?;
        let mut changes = report.changes;
        for ch in &mut changes {
            if !ch.deleted && ch.ics.is_none() {
                ch.ics = Some(client.get_resource(&ch.href)?);
            }
        }
        if initial {
            cal.events.clear();
            state.href_uids.clear();
        }
        total += apply_changes(&mut cal.events, &mut state.href_uids, &changes);
        if let Some(tok) = &report.sync_token {
            state.sync_token = Some(tok.clone());
        }
        store.save(&cal)?;
        save_state(&state_path, &state)?;
    }
    Ok(total)
}

fn local_id(account_id: &str, href: &str) -> String {
    // Last TWO segments: Google calendars all end in /events/, so the
    // last segment alone collides across calendars (and would reuse
    // another calendar's sync-token, which Google rejects).
    let mut segments = href
        .trim_end_matches('/')
        .rsplit('/')
        .filter(|s| !s.is_empty());
    let stem = segments.next().unwrap_or(href);
    let parent = segments.next().unwrap_or("");
    slugify(&format!("{account_id}-{parent}-{stem}"))
}

fn load_state(path: &Path) -> CalDavState {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save_state(path: &Path, state: &CalDavState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(path, bytes).map_err(|e| e.to_string())
}

/// Apply report changes to local events. Upserts replace by UID;
/// stale UIDs previously mapped to a re-reported href are dropped;
/// deletes (`ics: None`) remove every UID mapped to the href.
/// Returns the number of changes applied.
fn apply_changes(
    events: &mut Vec<CalendarEvent>,
    href_uids: &mut HashMap<String, Vec<String>>,
    changes: &[MemberChange],
) -> usize {
    let mut applied = 0usize;
    for change in changes {
        if change.deleted {
            if let Some(uids) = href_uids.remove(&change.href) {
                events.retain(|e| !uids.contains(&e.uid));
            }
            applied += 1;
        } else if let Some(text) = &change.ics {
            let Ok(parsed) = parse_ics(text) else {
                continue;
            };
            let new_uids: Vec<String> = parsed.events.iter().map(|e| e.uid.clone()).collect();
            if let Some(old) = href_uids.get(&change.href) {
                let stale: Vec<String> = old
                    .iter()
                    .filter(|u| !new_uids.contains(u))
                    .cloned()
                    .collect();
                events.retain(|e| !stale.contains(&e.uid));
            }
            for ev in parsed.events {
                match events.iter_mut().find(|e| e.uid == ev.uid) {
                    Some(slot) => *slot = ev,
                    None => events.push(ev),
                }
            }
            href_uids.insert(change.href.clone(), new_uids);
            applied += 1;
        }
    }
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn sample_event(uid: &str, summary: &str) -> CalendarEvent {
        CalendarEvent {
            uid: uid.into(),
            summary: summary.into(),
            ..Default::default()
        }
    }

    #[test]
    fn apply_upsert_delete_and_stale_uid_drop() {
        let mut events = vec![sample_event("u1", "One"), sample_event("u2", "Two")];
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        map.insert("/cal/a.ics".into(), vec!["u1".into()]);
        map.insert("/cal/b.ics".into(), vec!["u2".into()]);
        let ics = "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:u1\nDTSTART:20261216T100000Z\nDTEND:20261216T110000Z\nSUMMARY:One v2\nEND:VEVENT\nBEGIN:VEVENT\nUID:u3\nDTSTART:20261216T120000Z\nDTEND:20261216T130000Z\nSUMMARY:Three\nEND:VEVENT\nEND:VCALENDAR";
        let changes = vec![
            MemberChange {
                href: "/cal/a.ics".into(),
                ics: Some(ics.into()),
                deleted: false,
            },
            MemberChange {
                href: "/cal/b.ics".into(),
                ics: None,
                deleted: true,
            },
        ];
        assert_eq!(apply_changes(&mut events, &mut map, &changes), 2);
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .any(|e| e.uid == "u1" && e.summary == "One v2"));
        assert!(events.iter().any(|e| e.uid == "u3"));
        assert!(!events.iter().any(|e| e.uid == "u2"));
        assert_eq!(map.get("/cal/a.ics").map(|v| v.len()), Some(2));
        assert!(!map.contains_key("/cal/b.ics"));
    }

    const PRINCIPAL_XML: &str = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/calendar/dav/</D:href><D:propstat><D:prop><D:current-user-principal><D:href>/calendar/dav/user/</D:href></D:current-user-principal></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#;
    const HOMESET_XML: &str = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/calendar/dav/user/</D:href><D:propstat><D:prop><C:calendar-home-set xmlns:C="urn:ietf:params:xml:ns:caldav"><D:href>/calendar/dav/user/calendar/</D:href></C:calendar-home-set></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#;
    const LIST_XML: &str = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/calendar/dav/user/calendar/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response><D:response><D:href>/calendar/dav/user/calendar/work.ics/</D:href><D:propstat><D:prop><D:displayname>Work</D:displayname><D:resourcetype><D:collection/><C:calendar xmlns:C="urn:ietf:params:xml:ns:caldav"/></D:resourcetype></D:prop></D:propstat></D:response></D:multistatus>"#;
    const REPORT_XML: &str = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:"><D:response><D:href>/calendar/dav/user/calendar/work.ics/ev1.ics</D:href><D:propstat><D:prop><C:calendar-data xmlns:C="urn:ietf:params:xml:ns:caldav"><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:ev1@example.com
DTSTART:20261216T100000Z
DTEND:20261216T110000Z
SUMMARY:Planning Review
END:VEVENT
END:VCALENDAR]]></C:calendar-data></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response><D:sync-token>tok-1</D:sync-token></D:multistatus>"#;

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .ok();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    if let Some(hlen) = text.find("\r\n\r\n") {
                        let clen: usize = text[..hlen]
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|v| v.trim().parse().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if text.len() >= hlen + 4 + clen {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    fn mock_server() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let req = read_request(&mut stream);
                let first = req.lines().next().unwrap_or("");
                let body = if first.starts_with("REPORT") {
                    REPORT_XML
                } else if req.contains("current-user-principal") {
                    PRINCIPAL_XML
                } else if req.contains("calendar-home-set") {
                    HOMESET_XML
                } else {
                    LIST_XML
                };
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, handle)
    }

    #[test]
    fn sync_mirrors_remote_calendar_into_store() {
        let dir =
            std::env::temp_dir().join(format!("rustbird-caldav-sync-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (port, server) = mock_server();
        let client = CalDavClient::new("127.0.0.1", port, false, "/calendar/dav/", "dummy-token");
        let acc: Account = serde_json::from_value(serde_json::json!({
            "id": "test", "name": "T", "email": "t@example.com"
        }))
        .unwrap();
        let changed = sync_account_with_client(&dir, &acc, &client).expect("sync ok");
        let _ = server.join();
        assert_eq!(changed, 1);
        let store = CalendarStore::new(&dir.to_path_buf());
        let cals = store.list();
        assert_eq!(cals.len(), 1, "{cals:?}");
        assert_eq!(cals[0].name, "Work");
        assert_eq!(cals[0].events.len(), 1);
        assert_eq!(cals[0].events[0].summary, "Planning Review");
        assert_eq!(cals[0].events[0].uid, "ev1@example.com");
        let state = std::fs::read_to_string(
            dir.join("Calendars")
                .join(format!("{}.caldav.json", cals[0].id)),
        )
        .expect("state file");
        assert!(state.contains("tok-1"), "{}", state);
        assert!(state.contains("ev1@example.com"), "{}", state);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
