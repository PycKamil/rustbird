// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal CalDAV client (RFC 4791 / 6578) over hand-rolled HTTP/1.1,
//! TLS via `native-tls` for `https` bases. Used for Google Calendar
//! (`https://calendar.google.com/calendar/dav/`) with the profile's
//! OAuth bearer token; see `rustbird_calendar::sync` for how remote
//! calendars are mirrored into the local `.ics` store.
//!
//! Only the read side is implemented: principal/home-set discovery,
//! calendar listing, and `sync-collection` REPORTs (initial and
//! incremental via sync-token). XML is matched by local-name only, so
//! any prefix mapping (`D:`, `C:`, …) works.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
type HttpResponse = Result<(u16, Vec<(String, String)>, String), String>;

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteCalendar {
    pub href: String,
    pub display_name: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MemberChange {
    /// Resource href as reported by the server.
    pub href: String,
    /// Inline ICS text when the server returned it in the report
    /// (many servers don't for sync-collection; then `ics` is `None`
    /// with `deleted == false` and the caller GETs the resource).
    pub ics: Option<String>,
    /// Resource deleted on the server (only a 404 propstat).
    pub deleted: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SyncCollection {
    pub changes: Vec<MemberChange>,
    pub sync_token: Option<String>,
}

pub struct CalDavClient {
    host: String,
    port: u16,
    use_tls: bool,
    base_path: String,
    token: String,
}

impl CalDavClient {
    pub fn new(host: &str, port: u16, use_tls: bool, base_path: &str, token: &str) -> CalDavClient {
        CalDavClient {
            host: host.to_string(),
            port,
            use_tls,
            base_path: if base_path.ends_with('/') {
                base_path.to_string()
            } else {
                format!("{base_path}/")
            },
            token: token.to_string(),
        }
    }

    /// Google Calendar's CalDAV endpoint.
    pub fn google(token: &str) -> CalDavClient {
        CalDavClient::new("calendar.google.com", 443, true, "/calendar/dav/", token)
    }

    /// `DAV:current-user-principal` href for the authenticated user.
    pub fn current_user_principal(&self) -> Result<String, String> {
        let body = request_body_principal();
        let xml = self.dav("PROPFIND", &self.base_path.clone(), Some(&body), Some("0"))?;
        nested_text(&xml, "current-user-principal", "href")
            .map(|s| s.trim().to_string())
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "caldav: no current-user-principal href in response".to_string())
    }

    /// `CalDAV:calendar-home-set` href for a principal href.
    pub fn calendar_home_set(&self, principal_href: &str) -> Result<String, String> {
        let body = request_body_home_set();
        let xml = self.dav("PROPFIND", principal_href, Some(&body), Some("0"))?;
        let responses = parse_responses(&xml);
        let resp = responses.first().ok_or("caldav: empty home-set response")?;
        resp.calendar_home_set
            .clone()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "caldav: no calendar-home-set in response".to_string())
    }

    /// Calendars under a calendar home set (Depth:1 listing; the home
    /// collection itself and non-calendar collections are skipped).
    pub fn list_calendars(&self, home_href: &str) -> Result<Vec<RemoteCalendar>, String> {
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:propfind xmlns:D=\"DAV:\"><D:allprop/></D:propfind>";
        let xml = self.dav("PROPFIND", home_href, Some(body), Some("1"))?;
        Ok(parse_responses(&xml)
            .into_iter()
            .filter(|r| r.is_calendar)
            .filter_map(|r| {
                let href = r.href?;
                if href == home_href || href.is_empty() {
                    return None;
                }
                Some(RemoteCalendar {
                    href,
                    display_name: r.display_name.unwrap_or_default(),
                })
            })
            .collect())
    }

    /// One `sync-collection` REPORT round trip for a calendar.
    /// `sync_token: None` (or empty) is an initial full sync.
    pub fn sync_collection(
        &self,
        href: &str,
        sync_token: Option<&str>,
    ) -> Result<SyncCollection, String> {
        let body = request_body_sync_collection(sync_token.unwrap_or(""));
        let xml = self.dav("REPORT", href, Some(&body), Some("1"))?;
        Ok(parse_sync_collection(&xml))
    }

    /// GET one calendar resource (`.ics` href from a report).
    pub fn get_resource(&self, href: &str) -> Result<String, String> {
        self.dav("GET", href, None, None)
    }

    fn dav(
        &self,
        method: &str,
        path: &str,
        body: Option<&str>,
        depth: Option<&str>,
    ) -> Result<String, String> {
        let mut target = Target {
            host: self.host.clone(),
            port: self.port,
            use_tls: self.use_tls,
            path: path.to_string(),
        };
        let mut send_token = true;
        for _ in 0..=5 {
            let (status, headers, resp_body) = self.request_once(
                method,
                &target,
                if send_token { Some(&self.token) } else { None },
                body,
                depth,
            )?;
            match status {
                200..=299 => return Ok(resp_body),
                301 | 302 | 307 | 308 => {
                    let loc = headers
                        .iter()
                        .find(|(k, _)| k == "location")
                        .map(|(_, v)| v.clone())
                        .ok_or_else(|| format!("caldav: HTTP {status} without Location"))?;
                    let next = resolve_redirect(&target, &loc);
                    send_token = next.host == self.host && next.port == self.port;
                    target = next;
                }
                401 | 403 => {
                    return Err(format!(
                        "caldav: HTTP {status} for {method} {} — the signed-in token lacks calendar access; sign in again to grant it (GUI: Settings → Sign in with Google, CLI: `rustbird account oauth`)", target.path
                    ));
                }
                other => return Err(format!("caldav: HTTP {other} for {method} {}", target.path)),
            }
        }
        Err("caldav: too many redirects".to_string())
    }

    fn request_once(
        &self,
        method: &str,
        target: &Target,
        token: Option<&str>,
        body: Option<&str>,
        depth: Option<&str>,
    ) -> HttpResponse {
        let stream = TcpStream::connect((target.host.as_str(), target.port))
            .map_err(|e| format!("caldav: connect {}:{}: {}", target.host, target.port, e))?;
        stream
            .set_read_timeout(Some(REQUEST_TIMEOUT))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(REQUEST_TIMEOUT))
            .map_err(|e| e.to_string())?;
        let mut writer: Box<dyn crate::Io> = if target.use_tls {
            let connector = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
            let tls = connector
                .connect(&target.host, stream)
                .map_err(|e| format!("caldav: TLS to {}: {}", target.host, e))?;
            Box::new(tls)
        } else {
            Box::new(stream)
        };
        let body = body.unwrap_or("");
        let host_hdr =
            if (target.use_tls && target.port == 443) || (!target.use_tls && target.port == 80) {
                target.host.clone()
            } else {
                format!("{}:{}", target.host, target.port)
            };
        let mut req = format!("{method} {} HTTP/1.1\r\nHost: {host_hdr}\r\n", target.path);
        if let Some(t) = token {
            req.push_str(&format!("Authorization: Bearer {t}\r\n"));
        }
        req.push_str("Content-Type: application/xml; charset=utf-8\r\n");
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        if let Some(d) = depth {
            req.push_str(&format!("Depth: {d}\r\n"));
        }
        req.push_str("Connection: close\r\n\r\n");
        writer
            .write_all(req.as_bytes())
            .map_err(|e| e.to_string())?;
        writer
            .write_all(body.as_bytes())
            .map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
        let mut raw = Vec::new();
        writer.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        parse_http_response(&raw)
    }
}

// (stream types above are boxed as `crate::Io`, as in `connect()`.)

#[derive(Clone)]
struct Target {
    host: String,
    port: u16,
    use_tls: bool,
    path: String,
}

fn resolve_redirect(cur: &Target, location: &str) -> Target {
    if let Some(rest) = location.strip_prefix("https://") {
        let (hostport, path) = split_host_path(rest);
        let (host, port) = split_port(hostport, 443);
        return Target {
            host,
            port,
            use_tls: true,
            path,
        };
    }
    if let Some(rest) = location.strip_prefix("http://") {
        let (hostport, path) = split_host_path(rest);
        let (host, port) = split_port(hostport, 80);
        return Target {
            host,
            port,
            use_tls: false,
            path,
        };
    }
    if let Some(q) = location.find(['?', '#']) {
        let _ = q;
    }
    let path = if location.starts_with('/') {
        location.to_string()
    } else {
        let dir = cur.path.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        format!("{dir}/{location}")
    };
    Target {
        path,
        ..cur.clone()
    }
}

fn split_host_path(rest: &str) -> (String, String) {
    match rest.find('/') {
        Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
        None => (rest.to_string(), "/".to_string()),
    }
}

fn split_port(hostport: String, default: u16) -> (String, u16) {
    match hostport.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(port) => (h.to_string(), port),
            Err(_) => (hostport, default),
        },
        None => (hostport, default),
    }
}

/// Text of `local` inside the first `parent` element (e.g. the href
/// nested in `current-user-principal` / `calendar-home-set`).
fn nested_text(xml: &str, parent: &str, local: &str) -> Option<String> {
    let p = find_elements(xml, parent).into_iter().next()?;
    first_text(&p.inner, local)
}

fn parse_http_response(raw: &[u8]) -> HttpResponse {
    let text = String::from_utf8_lossy(raw);
    let sep = text
        .find("\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| text.find("\n\n").map(|i| (i, 2)))
        .ok_or("caldav: malformed HTTP response")?;
    let (head_end, sep_len) = sep;
    let head = &text[..head_end];
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("caldav: empty HTTP response")?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("caldav: bad status line: {status_line}"))?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let raw_body = &text[head_end + sep_len..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body = if chunked {
        dechunk(raw_body)
    } else {
        raw_body.to_string()
    };
    Ok((status, headers, body))
}

fn dechunk(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find("\r\n") {
        let line_end = pos + rel;
        let size_str = body[pos..line_end].trim().split(';').next().unwrap_or("0");
        let size = usize::from_str_radix(size_str, 16).unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = line_end + 2;
        let end = (start + size).min(bytes.len());
        out.extend_from_slice(&bytes[start..end]);
        pos = end;
        if body[pos..].starts_with("\r\n") {
            pos += 2;
        } else if body[pos..].starts_with('\n') {
            pos += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn request_body_principal() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:propfind xmlns:D=\"DAV:\"><D:prop><D:current-user-principal/></D:prop></D:propfind>".to_string()
}

fn request_body_home_set() -> String {
    "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:propfind xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><D:prop><C:calendar-home-set/></D:prop></D:propfind>".to_string()
}

fn request_body_sync_collection(sync_token: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:sync-collection xmlns:D=\"DAV:\"><D:sync-token>{}</D:sync-token><D:sync-level>1</D:sync-level><D:limit><D:nresults>10000</D:nresults></D:limit><D:prop><D:getetag/></D:prop></D:sync-collection>",
        xml_escape(sync_token)
    )
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(semi) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let ent = &tail[1..semi];
        match ent {
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "amp" => out.push('&'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let cp = ent
                    .strip_prefix("#x")
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse::<u32>().ok()));
                match cp.and_then(char::from_u32) {
                    Some(c) => out.push(c),
                    None => out.push_str(&tail[..=semi]),
                }
            }
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    out
}

// ------------------------------------------------------------ XML bits

struct ElementSpan {
    inner: String,
    start: usize,
    end: usize,
}

/// Elements whose local name matches `local`, with raw inner XML.
fn find_elements(xml: &str, local: &str) -> Vec<ElementSpan> {
    let mut out = Vec::new();
    let bytes = xml.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(lt) = xml[i..].find('<').map(|p| i + p) else {
            break;
        };
        let Some(gt_rel) = xml[lt..].find('>').map(|p| lt + p) else {
            break;
        };
        let mut name_end = lt + 1;
        while name_end < gt_rel && !bytes[name_end].is_ascii_whitespace() && bytes[name_end] != b'/'
        {
            name_end += 1;
        }
        let full = &xml[lt + 1..name_end];
        if full.is_empty()
            || full.starts_with('?')
            || full.starts_with('!')
            || full.starts_with('/')
        {
            i = gt_rel + 1;
            continue;
        }
        if local_name(full) != local {
            i = gt_rel + 1;
            continue;
        }
        if xml[lt..gt_rel].ends_with('/') {
            out.push(ElementSpan {
                inner: String::new(),
                start: lt,
                end: gt_rel + 1,
            });
            i = gt_rel + 1;
            continue;
        }
        let close = format!("</{full}>");
        let Some(close_rel) = xml[gt_rel + 1..].find(&close) else {
            break;
        };
        let inner_start = gt_rel + 1;
        let inner_end = inner_start + close_rel;
        out.push(ElementSpan {
            inner: xml[inner_start..inner_end].to_string(),
            start: lt,
            end: inner_end + close.len(),
        });
        i = inner_end + close.len();
    }
    out
}

fn local_name(full: &str) -> &str {
    full.rsplit(':').next().unwrap_or(full)
}

fn has_element(xml: &str, local: &str) -> bool {
    !find_elements(xml, local).is_empty()
}

/// Text content of the first element with this local name: CDATA
/// sections are unwrapped verbatim, other text is entity-unescaped.
fn first_text(xml: &str, local: &str) -> Option<String> {
    let el = find_elements(xml, local).into_iter().next()?;
    Some(decode_text(&el.inner))
}

fn decode_text(inner: &str) -> String {
    if !inner.contains("<![CDATA[") {
        return xml_unescape(inner.trim());
        // note: trim only outer whitespace of the text node itself
    }
    let mut out = String::new();
    let mut rest = inner;
    while let Some(i) = rest.find("<![CDATA[") {
        out.push_str(&xml_unescape(&rest[..i]));
        let after = &rest[i + "<![CDATA[".len()..];
        match after.find("]]>") {
            Some(end) => {
                out.push_str(&after[..end]);
                rest = &after[end + 3..];
            }
            None => {
                out.push_str(after);
                rest = "";
            }
        }
    }
    out.push_str(&xml_unescape(rest));
    out
}

#[derive(Default)]
struct DavResponse {
    href: Option<String>,
    display_name: Option<String>,
    calendar_home_set: Option<String>,
    is_calendar: bool,
}

fn parse_responses(xml: &str) -> Vec<DavResponse> {
    find_elements(xml, "response")
        .iter()
        .map(|el| {
            let inner = &el.inner;
            let resourcetype = find_elements(inner, "resourcetype")
                .into_iter()
                .next()
                .map(|e| e.inner)
                .unwrap_or_default();
            DavResponse {
                href: first_text(inner, "href").map(|s| s.trim().to_string()),
                display_name: first_text(inner, "displayname"),
                calendar_home_set: nested_text(inner, "calendar-home-set", "href"),
                is_calendar: has_element(&resourcetype, "calendar"),
            }
        })
        .collect()
}

fn parse_sync_collection(xml: &str) -> SyncCollection {
    let responses = find_elements(xml, "response");
    let mut changes = Vec::new();
    for el in &responses {
        let inner = &el.inner;
        let Some(href) = first_text(inner, "href")
            .map(|s| s.trim().to_string())
            .filter(|h| !h.is_empty())
        else {
            continue;
        };
        let data = first_text(inner, "calendar-data").filter(|d| !d.trim().is_empty());
        let statuses: Vec<String> = find_elements(inner, "status")
            .iter()
            .map(|e| decode_text(&e.inner))
            .collect();
        let has200 = statuses.iter().any(|s| s.contains("200"));
        let deleted = !has200 && statuses.iter().any(|s| s.contains("404"));
        if has200 || deleted {
            changes.push(MemberChange {
                href,
                ics: data,
                deleted,
            });
        }
    }
    // The collection-level sync-token sits outside any <response>;
    // strip response spans, then read the first token in the remainder.
    let mut remainder = String::with_capacity(xml.len());
    let mut pos = 0usize;
    for el in &responses {
        remainder.push_str(&xml[pos..el.start]);
        pos = el.end;
    }
    remainder.push_str(&xml[pos..]);
    let sync_token = first_text(&remainder, "sync-token")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    SyncCollection {
        changes,
        sync_token,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRINCIPAL_XML: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:multistatus xmlns:D="DAV:"><D:response><D:href>/calendar/dav/</D:href><D:propstat><D:prop><D:current-user-principal><D:href>/calendar/dav/user/</D:href></D:current-user-principal></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response></D:multistatus>"#;

    #[test]
    fn principal_href_extracted() {
        let responses = parse_responses(PRINCIPAL_XML);
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].href.as_deref(), Some("/calendar/dav/"));
        // current-user-principal wraps its own href; first href in the
        // block is the request URI, so engine code uses home-set step
        // href — assert the nested principal href is findable:
        assert!(first_text(
            &find_elements(PRINCIPAL_XML, "response")[0].inner,
            "current-user-principal"
        )
        .is_some());
    }

    const CALENDAR_LIST_XML: &str = r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:">
 <D:response><D:href>/calendar/dav/user/calendar/</D:href><D:propstat><D:prop><D:displayname>user</D:displayname><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
 <D:response><D:href>/calendar/dav/user/calendar/work%40group.calendar.google.com/</D:href><D:propstat><D:prop><D:displayname>Work</D:displayname><D:resourcetype><D:collection/><C:calendar xmlns:C="urn:ietf:params:xml:ns:caldav"/></D:resourcetype></D:prop></D:propstat></D:response>
 <D:response><D:href>/calendar/dav/user/calendar/inbox/</D:href><D:propstat><D:prop><D:displayname>Inbox</D:displayname><D:resourcetype><D:collection/><C:calendar xmlns:C="urn:ietf:params:xml:ns:caldav"/></D:resourcetype></D:prop></D:propstat></D:response>
</D:multistatus>"#;

    #[test]
    fn calendar_listing_skips_home_and_non_calendars() {
        let cals: Vec<RemoteCalendar> = parse_responses(CALENDAR_LIST_XML)
            .into_iter()
            .filter(|r| r.is_calendar)
            .filter_map(|r| {
                let href = r.href?;
                if href == "/calendar/dav/user/calendar/" {
                    return None;
                }
                Some(RemoteCalendar {
                    href,
                    display_name: r.display_name.unwrap_or_default(),
                })
            })
            .collect();
        assert_eq!(cals.len(), 2);
        assert_eq!(cals[0].display_name, "Work");
        assert!(cals[0].href.ends_with("work%40group.calendar.google.com/"));
    }

    const SYNC_XML: &str = r#"<?xml version="1.0" encoding="utf-8" ?>
<D:multistatus xmlns:D="DAV:">
 <D:response><D:href>/calendar/dav/user/calendar/work%40group.calendar.google.com/ev1.ics</D:href><D:propstat><D:prop><D:getetag>"abc"</D:getetag><C:calendar-data xmlns:C="urn:ietf:params:xml:ns:caldav"><![CDATA[BEGIN:VCALENDAR
VERSION:2.0
BEGIN:VEVENT
UID:ev1@example.com
DTSTART:20261216T100000Z
DTEND:20261216T110000Z
SUMMARY:Planning Review
END:VEVENT
END:VCALENDAR]]></C:calendar-data></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>
 <D:response><D:href>/calendar/dav/user/calendar/work%40group.calendar.google.com/gone.ics</D:href><D:propstat><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>
 <D:sync-token>http://example.com/sync/12345</D:sync-token>
</D:multistatus>"#;

    #[test]
    fn sync_collection_changes_and_token() {
        let out = parse_sync_collection(SYNC_XML);
        assert_eq!(
            out.sync_token.as_deref(),
            Some("http://example.com/sync/12345")
        );
        assert_eq!(out.changes.len(), 2);
        assert!(out.changes[0].href.ends_with("ev1.ics"));
        let ics = out.changes[0]
            .ics
            .clone()
            .expect("changed resource carries ics");
        assert!(ics.contains("UID:ev1@example.com"), "{}", ics);
        assert!(ics.contains("DTSTART:20261216T100000Z"), "{}", ics);
        assert_eq!(out.changes[1].ics, None);
        assert!(out.changes[1].href.ends_with("gone.ics"));
    }

    #[test]
    fn dechunk_decodes() {
        let enc = "5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(dechunk(enc), "hello world");
    }

    #[test]
    fn unescape_entities() {
        assert_eq!(xml_unescape("a &lt;b&gt; &amp; &#65;&#x42;"), "a <b> & AB");
    }

    #[test]
    fn google_style_propstats_classify_changes() {
        // Google answers sync-collection with a 200 getetag propstat
        // plus an empty calendar-data element under a 404 propstat:
        // that is a changed resource (caller must GET it), not a delete.
        let xml = r#"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:">
 <D:response><D:href>/cal/ev1.ics</D:href><D:propstat><D:status>HTTP/1.1 200 OK</D:status><D:prop><D:getetag>"1"</D:getetag></D:prop></D:propstat><D:propstat><D:status>HTTP/1.1 404 Not Found</D:status><D:prop><caldav:calendar-data xmlns:caldav="urn:ietf:params:xml:ns:caldav"/></D:prop></D:propstat></D:response>
 <D:response><D:href>/cal/gone.ics</D:href><D:propstat><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat></D:response>
 <D:sync-token>tok-9</D:sync-token></D:multistatus>"#;
        let out = parse_sync_collection(xml);
        assert_eq!(out.sync_token.as_deref(), Some("tok-9"));
        assert_eq!(out.changes.len(), 2);
        assert!(!out.changes[0].deleted && out.changes[0].ics.is_none());
        assert!(out.changes[1].deleted);
    }
}
