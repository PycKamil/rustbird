// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour modelled on Mozilla Thunderbird's calendar/itip.js +
// nsIMsgInvitation (MPL-2.0); see NOTICE.
//! iTIP (iCalendar Message-Based Interoperability Protocol): meeting
//! invitations delivered as `text/calendar` mail attachments. Parse an
//! invitation (`METHOD:REQUEST`), build the iTIP REPLY an attendee sends
//! back (`METHOD:REPLY` carrying the local `PARTSTAT`), and track the
//! local response per event UID in `<profile>/invites.json`.
//! Thunderbird equivalent: `calendar/base/content/itip.js`,
//! `nsIMsgInvitation`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::{dt_to_epoch, escape, fold_line, split_prop, unescape, unfold};

/// One ORGANIZER/ATTENDEE property.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attendee {
    pub cn: String,
    pub email: String,
    /// ROLE (REQ-PARTICIPANT etc.); empty when absent.
    pub role: String,
    /// PARTSTAT; NEEDS-ACTION when absent.
    pub partstat: String,
}

/// A parsed meeting invitation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Invitation {
    /// METHOD:REQUEST/REPLY/CANCEL/PUBLISH/COUNTER (PUBLISH when absent).
    pub method: String,
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    pub sequence: i64,
    pub organizer: Attendee,
    pub attendees: Vec<Attendee>,
    /// Original DTSTART/DTEND lines, re-emitted verbatim in the reply so
    /// TZID parameters survive the round trip.
    pub dtstart: String,
    pub dtend: String,
    /// The invitation's ICS text as received.
    pub raw: String,
}

fn mailto(v: &str) -> String {
    let v = v.trim();
    // Checked slice: byte 7 may split a multi-byte char in a hostile value.
    if v.len() > 7
        && v.get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("mailto:"))
    {
        v[7..].to_string()
    } else {
        v.to_string()
    }
}

fn attendee_from(params: &HashMap<String, String>, value: &str) -> Attendee {
    Attendee {
        // Parameter values keep their RFC 5545 escapes; unescape once here
        // so the reply's CN is not double-escaped.
        cn: params.get("CN").map(|v| unescape(v)).unwrap_or_default(),
        email: mailto(value),
        role: params.get("ROLE").cloned().unwrap_or_default(),
        partstat: params
            .get("PARTSTAT")
            .cloned()
            .unwrap_or_else(|| "NEEDS-ACTION".into()),
    }
}

/// Parse a `text/calendar` invitation. Errors when there is no VEVENT.
pub fn parse_invitation(ics: &str) -> Result<Invitation, String> {
    let mut method: Option<String> = None;
    let mut in_event = false;
    let mut saw_event = false;
    let mut inv = Invitation {
        method: String::new(),
        uid: String::new(),
        summary: String::new(),
        location: String::new(),
        start: 0,
        end: 0,
        all_day: false,
        sequence: 0,
        organizer: Attendee {
            cn: String::new(),
            email: String::new(),
            role: String::new(),
            partstat: String::new(),
        },
        attendees: Vec::new(),
        dtstart: String::new(),
        dtend: String::new(),
        raw: ics.to_string(),
    };
    for line in unfold(ics) {
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VCALENDAR" || upper == "END:VCALENDAR" {
            continue;
        }
        if upper == "BEGIN:VEVENT" {
            in_event = true;
            saw_event = true;
            continue;
        }
        if upper == "END:VEVENT" {
            in_event = false;
            continue;
        }
        let Some((prop, params, value)) = split_prop(&line) else {
            continue;
        };
        match prop.as_str() {
            "METHOD" if !in_event => method = Some(value.trim().to_ascii_uppercase()),
            "UID" if in_event => inv.uid = value.trim().to_string(),
            "SUMMARY" if in_event => inv.summary = unescape(&value),
            "LOCATION" if in_event => inv.location = unescape(&value),
            "SEQUENCE" if in_event => inv.sequence = value.trim().parse().unwrap_or(0),
            "DTSTART" if in_event => {
                inv.dtstart = line.clone();
                if let Some((ts, is_date, _)) = dt_to_epoch(value.trim(), &params) {
                    inv.start = ts;
                    inv.all_day = is_date;
                }
            }
            "DTEND" if in_event => {
                inv.dtend = line.clone();
                if let Some((ts, _, _)) = dt_to_epoch(value.trim(), &params) {
                    inv.end = ts;
                }
            }
            "ORGANIZER" if in_event => inv.organizer = attendee_from(&params, &value),
            "ATTENDEE" if in_event => inv.attendees.push(attendee_from(&params, &value)),
            _ => {}
        }
    }
    if !saw_event {
        return Err("not a meeting invitation (no VEVENT found)".into());
    }
    inv.method = method.unwrap_or_else(|| "PUBLISH".into());
    if inv.end == 0 {
        inv.end = if inv.all_day {
            inv.start + 86400
        } else {
            inv.start
        };
    }
    Ok(inv)
}

/// Build the iTIP REPLY attachment for `partstat`
/// (ACCEPTED/TENTATIVE/DECLINED/DELEGATED), sent back to the organizer.
pub fn build_reply(
    inv: &Invitation,
    from_email: &str,
    from_cn: Option<&str>,
    partstat: &str,
    dtstamp: i64,
) -> String {
    let mut lines: Vec<String> = vec![
        "BEGIN:VCALENDAR".into(),
        "VERSION:2.0".into(),
        "PRODID:-//Rustbird//Calendar//EN".into(),
        "METHOD:REPLY".into(),
        "BEGIN:VEVENT".into(),
        format!("UID:{}", inv.uid),
        // RFC 5546: the reply's SEQUENCE lets the organizer correlate it
        // with the revision of the request being answered.
        format!("SEQUENCE:{}", inv.sequence),
        format!("DTSTAMP:{}", crate::format_dt_value(dtstamp, false)),
        format!("SUMMARY:{}", escape(&inv.summary)),
        format!("LOCATION:{}", escape(&inv.location)),
    ];
    // DTEND may be absent (DURATION-based events); an empty line would be
    // an invalid content line.
    if !inv.dtstart.is_empty() {
        lines.push(inv.dtstart.clone());
    }
    if !inv.dtend.is_empty() {
        lines.push(inv.dtend.clone());
    }
    let mut org = "ORGANIZER".to_string();
    if !inv.organizer.cn.is_empty() {
        org.push_str(&format!(";CN={}", escape(&inv.organizer.cn)));
    }
    org.push_str(&format!(":mailto:{}", inv.organizer.email));
    lines.push(org);
    let mut att = "ATTENDEE".to_string();
    if let Some(cn) = from_cn.filter(|c| !c.is_empty()) {
        att.push_str(&format!(";CN={}", escape(cn)));
    }
    // Carry the local attendee's ROLE (chair, non-participant) when the
    // invitation lists us; REQ-PARTICIPANT otherwise.
    let role = inv
        .attendees
        .iter()
        .find(|a| a.email.eq_ignore_ascii_case(from_email))
        .map(|a| a.role.as_str())
        .filter(|r| !r.is_empty())
        .unwrap_or("REQ-PARTICIPANT");
    att.push_str(&format!(
        ";ROLE={};PARTSTAT={}:mailto:{}",
        role, partstat, from_email
    ));
    lines.push(att);
    lines.push("END:VEVENT".into());
    lines.push("END:VCALENDAR".into());
    let mut out = String::new();
    for l in &lines {
        for f in fold_line(l) {
            out.push_str(&f);
            out.push_str("\r\n");
        }
    }
    out
}

/// The local attendee's response to one invitation, keyed by event UID.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InviteRecord {
    pub uid: String,
    pub method: String,
    pub organizer: String,
    pub organizer_cn: String,
    pub summary: String,
    pub location: String,
    pub start: i64,
    pub end: i64,
    pub all_day: bool,
    /// NEEDS-ACTION/ACCEPTED/TENTATIVE/DECLINED.
    pub partstat: String,
    pub sequence: i64,
    /// "folder#id" of the invitation message this record came from.
    pub message: String,
    pub updated: i64,
}

/// `<profile>/invites.json`: local responses to meeting invitations.
#[derive(Default)]
pub struct InviteStore {
    path: PathBuf,
    records: HashMap<String, InviteRecord>,
}

impl InviteStore {
    pub fn new(profile_dir: &Path) -> Self {
        Self {
            path: profile_dir.join("invites.json"),
            records: HashMap::new(),
        }
    }

    pub fn load(profile_dir: &Path) -> Self {
        let mut s = Self::new(profile_dir);
        if let Ok(bytes) = rustbird_core::secure::read_profile_bytes(profile_dir, &s.path) {
            if let Ok(map) = serde_json::from_slice::<HashMap<String, InviteRecord>>(&bytes) {
                s.records = map;
            }
        }
        s
    }

    pub fn get(&self, uid: &str) -> Option<&InviteRecord> {
        self.records.get(uid)
    }

    /// All records, most recently updated first.
    pub fn list(&self) -> Vec<InviteRecord> {
        let mut v: Vec<InviteRecord> = self.records.values().cloned().collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.updated));
        v
    }

    pub fn upsert(&mut self, rec: InviteRecord) {
        self.records.insert(rec.uid.clone(), rec);
        let _ = self.save();
    }

    pub fn remove(&mut self, uid: &str) {
        self.records.remove(uid);
        let _ = self.save();
    }

    fn save(&self) -> Result<(), String> {
        let profile = self.path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(profile).map_err(|e| e.to_string())?;
        let bytes = serde_json::to_vec_pretty(&self.records).map_err(|e| e.to_string())?;
        rustbird_core::secure::write_profile_bytes(profile, &self.path, &bytes, true)
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:inv-1@example.com\r\nSEQUENCE:2\r\nDTSTAMP:20261210T090000Z\r\nDTSTART:20261216T093000Z\r\nDTEND:20261216T103000Z\r\nSUMMARY:Team\\, sync\r\nLOCATION:Room 4\r\nORGANIZER;CN=Alice:mailto:alice@example.com\r\nATTENDEE;CN=Bob;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION:mailto:bob@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            .to_string()
    }

    #[test]
    fn parses_request() {
        let inv = parse_invitation(&sample()).unwrap();
        assert_eq!(inv.method, "REQUEST");
        assert_eq!(inv.uid, "inv-1@example.com");
        assert_eq!(inv.summary, "Team, sync");
        assert_eq!(inv.location, "Room 4");
        assert_eq!(inv.sequence, 2);
        assert_eq!(inv.organizer.cn, "Alice");
        assert_eq!(inv.organizer.email, "alice@example.com");
        assert_eq!(inv.attendees.len(), 1);
        assert_eq!(inv.attendees[0].email, "bob@example.com");
        assert_eq!(inv.attendees[0].partstat, "NEEDS-ACTION");
        assert!(inv.start > 0 && inv.end > inv.start);
        assert!(!inv.all_day);
    }

    #[test]
    fn no_method_is_publish() {
        let ics = sample().replace("METHOD:REQUEST\r\n", "");
        assert_eq!(parse_invitation(&ics).unwrap().method, "PUBLISH");
    }

    #[test]
    fn no_vevent_errors() {
        assert!(parse_invitation("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nEND:VCALENDAR\r\n").is_err());
    }

    #[test]
    fn reply_roundtrip() {
        let inv = parse_invitation(&sample()).unwrap();
        let reply = build_reply(&inv, "bob@example.com", Some("Bob"), "ACCEPTED", 1765900000);
        assert!(reply.contains("METHOD:REPLY"));
        assert!(reply.contains("PARTSTAT=ACCEPTED"));
        assert!(reply.contains("UID:inv-1@example.com"));
        assert!(reply.contains("DTSTART:20261216T093000Z"));
        // The reply itself parses back as an invitation.
        let back = parse_invitation(&reply).unwrap();
        assert_eq!(back.uid, inv.uid);
        assert_eq!(back.method, "REPLY");
        assert_eq!(back.organizer.email, "alice@example.com");
        assert_eq!(back.attendees[0].email, "bob@example.com");
        assert_eq!(back.attendees[0].partstat, "ACCEPTED");
        assert_eq!(back.start, inv.start);
    }

    #[test]
    fn reply_carries_sequence_and_chair_role() {
        let ics = sample().replace(
            "ATTENDEE;CN=Bob;ROLE=REQ-PARTICIPANT;PARTSTAT=NEEDS-ACTION:mailto:bob@example.com",
            "ATTENDEE;CN=Bob;ROLE=CHAIR;PARTSTAT=ACCEPTED:mailto:bob@example.com",
        );
        let inv = parse_invitation(&ics).unwrap();
        let reply = build_reply(&inv, "bob@example.com", Some("Bob"), "ACCEPTED", 1765900000);
        assert!(reply.contains("SEQUENCE:2"));
        assert!(reply.contains("ROLE=CHAIR"));
    }

    #[test]
    fn quoted_cn_with_colon_survives() {
        let ics = sample().replace(
            "ORGANIZER;CN=Alice:mailto:alice@example.com",
            "ORGANIZER;CN=\"Alice: Smith\":mailto:alice@example.com",
        );
        let inv = parse_invitation(&ics).unwrap();
        assert_eq!(inv.organizer.cn, "Alice: Smith");
        assert_eq!(inv.organizer.email, "alice@example.com");
    }

    #[test]
    fn reply_omits_absent_dtend() {
        let ics = sample().replace("DTEND:20261216T103000Z\r\n", "");
        let inv = parse_invitation(&ics).unwrap();
        let reply = build_reply(&inv, "bob@example.com", None, "ACCEPTED", 1765900000);
        assert!(!reply.contains("\r\n\r\n"));
    }

    #[test]
    fn mailto_survives_split_utf8() {
        // Byte 7 lands mid-character: checked slice, no panic, no prefix.
        assert_eq!(mailto("ab\u{e9}\u{1F600}x"), "ab\u{e9}\u{1F600}x");
    }

    #[test]
    fn invite_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rustbird-imip-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = InviteStore::load(&dir);
        assert!(store.get("u1").is_none());
        store.upsert(InviteRecord {
            uid: "u1".into(),
            method: "REQUEST".into(),
            organizer: "alice@example.com".into(),
            organizer_cn: "Alice".into(),
            summary: "Sync".into(),
            location: String::new(),
            start: 100,
            end: 200,
            all_day: false,
            partstat: "ACCEPTED".into(),
            sequence: 0,
            message: "Inbox#k1".into(),
            updated: 300,
        });
        drop(store);
        let mut store = InviteStore::load(&dir);
        let rec = store.get("u1").unwrap();
        assert_eq!(rec.partstat, "ACCEPTED");
        assert_eq!(rec.message, "Inbox#k1");
        store.remove("u1");
        assert!(InviteStore::load(&dir).get("u1").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
