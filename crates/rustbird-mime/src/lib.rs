// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Behaviour follows Mozilla Thunderbird's mailnews/mime/ (libmime)
// (MPL-2.0); implemented from the RFCs directly — see module docs
// and NOTICE.

//! rustbird-mime: RFC 5322 / MIME parsing and building.
//!
//! Thunderbird equivalent: `mailnews/mime/` (libmime). Implemented from the
//! RFCs directly — headers, encoded-words (RFC 2047), base64, quoted-
//! printable, multipart trees, RFC 5322 dates and address lists.

use rustbird_core::*;

pub mod html;

// ---------------------------------------------------------------- base64

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_val(c: u8) -> Option<u32> {
    match c {
        b'A'..=b'Z' => Some((c - b'A') as u32),
        b'a'..=b'z' => Some((c - b'a' + 26) as u32),
        b'0'..=b'9' => Some((c - b'0' + 52) as u32),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

/// Tolerant decode: ignores whitespace/junk, accepts missing padding.
/// Streaming accumulator — no intermediate `Vec<u32>` copy of the input.
fn b64_decode(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut nbits = 0u32;
    for &c in s {
        let Some(v) = b64_val(c) else { continue };
        acc = (acc << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((acc >> nbits) as u8);
        }
    }
    out
}

// ---------------------------------------------------------------- quoted-printable

fn qp_decode(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] == b'=' && i + 1 < data.len() {
            if data[i + 1] == b'\r' && i + 2 < data.len() && data[i + 2] == b'\n' {
                i += 3; // soft line break
                continue;
            }
            if data[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < data.len() {
                let h = (data[i + 1] as char).to_digit(16);
                let l = (data[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (h, l) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(data[i]);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------- encoded-words (RFC 2047)

fn needs_encoding(s: &str) -> bool {
    s.chars().any(|c| !c.is_ascii() || c == '\r' || c == '\n')
}

/// Encode a header value: plain if ASCII, else one or more `=?utf-8?b?...?=`
/// words (chunked on char boundaries so each word stays well under 75 chars).
fn encode_header_value(s: &str) -> String {
    if !needs_encoding(s) {
        return s.to_string();
    }
    let mut words = Vec::new();
    let mut chunk: Vec<u8> = Vec::new();
    for c in s.chars() {
        let mut buf = [0u8; 4];
        let bytes = c.encode_utf8(&mut buf).as_bytes();
        if !chunk.is_empty() && chunk.len() + bytes.len() > 45 {
            words.push(format!("=?utf-8?b?{}?=", b64_encode(&chunk)));
            chunk.clear();
        }
        chunk.extend_from_slice(bytes);
    }
    if !chunk.is_empty() {
        words.push(format!("=?utf-8?b?{}?=", b64_encode(&chunk)));
    }
    words.join("\r\n ")
}

fn decode_encoded_word(word: &str) -> Option<String> {
    // =?charset?B|Q?text?=
    let inner = word.strip_prefix("=?")?.strip_suffix("?=")?;
    let mut parts = inner.splitn(3, '?');
    // RFC 2231 allows a language suffix: =?utf-8*en?Q?...?=
    let charset = parts.next()?.split('*').next().unwrap_or("");
    let enc = parts.next()?;
    let text = parts.next()?;
    let bytes = if enc.eq_ignore_ascii_case("b") {
        b64_decode(text.as_bytes())
    } else if enc.eq_ignore_ascii_case("q") {
        let mut v: Vec<u8> = Vec::new();
        let b = text.as_bytes();
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'_' => {
                    v.push(b' ');
                    i += 1;
                }
                b'=' if i + 2 < b.len() => {
                    let h = (b[i + 1] as char).to_digit(16);
                    let l = (b[i + 2] as char).to_digit(16);
                    match (h, l) {
                        (Some(h), Some(l)) => v.push((h * 16 + l) as u8),
                        _ => v.push(b[i]),
                    }
                    i += 3;
                }
                c => {
                    v.push(c);
                    i += 1;
                }
            }
        }
        v
    } else {
        return None;
    };
    Some(body_to_string(&bytes, Some(charset)))
}

/// Charset handling: UTF-8 passthrough; Latin-1/Windows-1252 mapped per byte;
/// anything else falls back to lossy UTF-8.
fn decode_charset(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => bytes
            .iter()
            .map(|&b| match b {
                0x80..=0x9F => cp1252(b),
                _ => b as char,
            })
            .collect(),
    }
}

pub(crate) fn cp1252_char(b: u8) -> char {
    cp1252(b)
}

fn cp1252(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => b as char,
    }
}

/// Byte length of the encoded-word beginning at the start of `s` (`=?`),
/// or None when its terminator `?=` is missing. The terminator can only
/// follow the charset and encoding separators, so Q-encoded text that starts
/// with `=` (e.g. `?Q?=E2...`) is not mistaken for the terminator.
fn encoded_word_end(s: &str) -> Option<usize> {
    let rest = s.strip_prefix("=?")?;
    let charset_end = rest.find('?')?;
    let after_charset = &rest[charset_end + 1..];
    let encoding_end = after_charset.find('?')?;
    let text_start = 2 + charset_end + 1 + encoding_end + 1;
    let end = s[text_start..].find("?=")?;
    Some(text_start + end + 2)
}

/// Decode all encoded-words in a header value. Whitespace between adjacent
/// encoded-words is dropped (RFC 2047 §6.2).
fn decode_header_value(s: &str) -> String {
    if !s.contains("=?") {
        return s.trim().to_string();
    }
    let mut out = String::new();
    let mut rest = s;
    let mut prev_word = false;
    loop {
        let Some(start) = rest.find("=?") else {
            if !prev_word {
                out.push_str(rest);
            } else {
                out.push_str(rest.trim());
            }
            break;
        };
        let Some(end) = encoded_word_end(&rest[start..]).map(|rel| start + rel) else {
            out.push_str(rest);
            break;
        };
        match decode_encoded_word(&rest[start..end]) {
            Some(decoded) => {
                if prev_word {
                    out.push_str(rest[..start].trim_end());
                } else {
                    out.push_str(&rest[..start]);
                }
                out.push_str(&decoded);
                prev_word = true;
            }
            None => {
                out.push_str(&rest[..end]);
                prev_word = false;
            }
        }
        rest = &rest[end..];
        if prev_word {
            // Skip linear whitespace before next word only if another word follows.
            let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            if trimmed.starts_with("=?") {
                rest = trimmed;
            } else {
                prev_word = false;
            }
        }
    }
    out.trim().to_string()
}

// ---------------------------------------------------------------- dates (RFC 5322)

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

fn zone_offset_secs(z: &str) -> Option<i64> {
    let z = z.trim();
    if let Some(rest) = z.strip_prefix(['+', '-']) {
        let sign = if z.starts_with('-') { -1 } else { 1 };
        let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() >= 4 {
            let h: i64 = digits[..2].parse().ok()?;
            let m: i64 = digits[2..4].parse().ok()?;
            return Some(sign * (h * 3600 + m * 60));
        }
        return None;
    }
    Some(match z.to_ascii_uppercase().as_str() {
        "UT" | "UTC" | "GMT" | "Z" => 0,
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        // Military single-letter zones: treat A-Z (except J) as their RFC offsets.
        _ => {
            let c = z.chars().next()?.to_ascii_uppercase();
            if ('A'..='I').contains(&c) {
                ((c as i64 - 'A' as i64) + 1) * 3600
            } else if ('K'..='M').contains(&c) {
                ((c as i64 - 'K' as i64) + 10) * 3600
            } else if ('N'..='Y').contains(&c) {
                -(((c as i64 - 'N' as i64) + 1) * 3600)
            } else {
                0
            }
        }
    })
}

/// Parse an RFC 5322 date-time to unix seconds. Tolerates comments `(...)`,
/// obsolete 2-digit years, missing weekday, and `HH:MM` without seconds.
fn parse_date(s: &str) -> Option<i64> {
    // Strip comments.
    let mut clean = String::new();
    let mut depth = 0i32;
    for c in s.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            _ if depth == 0 => clean.push(c),
            _ => {}
        }
    }
    let toks: Vec<&str> = clean.split_whitespace().collect();
    let mut day: Option<u32> = None;
    let mut month: Option<u32> = None;
    let mut year: Option<i64> = None;
    let mut time: Option<(i64, i64, i64)> = None;
    let mut offset: i64 = 0;
    for t in &toks {
        let tt = t.trim_end_matches(',');
        if tt.contains(':') {
            let p: Vec<i64> = tt.split(':').filter_map(|x| x.parse().ok()).collect();
            if p.len() >= 2 {
                time = Some((p[0], p[1], *p.get(2).unwrap_or(&0)));
            }
        } else if let Some(mi) = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(tt)) {
            month = Some((mi + 1) as u32);
        } else if (tt.starts_with('+') || tt.starts_with('-'))
            && tt.len() >= 3
            && tt[1..].chars().all(|c| c.is_ascii_digit())
        {
            offset = zone_offset_secs(tt).unwrap_or(0);
        } else if let Ok(n) = tt.parse::<i64>() {
            if year.is_none() && month.is_some() {
                year = Some(if n < 100 {
                    if n < 50 {
                        n + 2000
                    } else {
                        n + 1900
                    }
                } else {
                    n
                });
            } else if day.is_none() && (1..=31).contains(&n) {
                day = Some(n as u32);
            } else if year.is_none() {
                year = Some(if n < 100 {
                    if n < 50 {
                        n + 2000
                    } else {
                        n + 1900
                    }
                } else {
                    n
                });
            }
        } else if zone_offset_secs(tt).is_some() && !DAYS.iter().any(|d| d.eq_ignore_ascii_case(tt))
        {
            offset = zone_offset_secs(tt)?;
        }
        // Weekday tokens are ignored.
    }
    let (day, month, year) = (day?, month?, year?);
    let (h, mi, sec) = time.unwrap_or((0, 0, 0));
    Some(days_from_civil(year, month, day) * 86400 + h * 3600 + mi * 60 + sec - offset)
}

/// Format unix seconds as RFC 5322 date in UTC (`+0000`).
pub fn format_date(ts: i64) -> String {
    let days = ts.div_euclid(86400);
    let secs = ts.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} +0000",
        DAYS[weekday_from_days(days)],
        d,
        MONTHS[(m - 1) as usize],
        y,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------- address lists

fn split_unquoted(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut esc = false;
    let mut angle = 0i32;
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
            continue;
        }
        match c {
            '\\' if in_q => {
                cur.push(c);
                esc = true;
            }
            '"' => {
                in_q = !in_q;
                cur.push(c);
            }
            '<' if !in_q => {
                angle += 1;
                cur.push(c);
            }
            '>' if !in_q => {
                angle -= 1;
                cur.push(c);
            }
            c if c == sep && !in_q && angle <= 0 => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    if !cur.trim().is_empty() || !out.is_empty() {
        out.push(cur);
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_string()
    }
}

/// Parse a To/From/Cc header value into mailboxes. Handles display names
/// (quoted or encoded-word), bare addr-specs, and group-less lists.
pub fn parse_address_list(s: &str) -> Vec<MailAddress> {
    let mut out = Vec::new();
    for part in split_unquoted(s, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(lt) = part.find('<') {
            let name = part[..lt].trim().trim_end_matches(':');
            let email = part[lt + 1..]
                .split('>')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let name = decode_header_value(&unquote(name));
            // Route form `a@b (Name) <a@b>` duplicates: keep angle email.
            out.push(MailAddress {
                name: if name.is_empty() { None } else { Some(name) },
                email,
            });
        } else {
            let decoded = decode_header_value(part);
            // `Name a@b` without angles: last token containing '@' is the email.
            let toks: Vec<&str> = decoded.split_whitespace().collect();
            if let Some(pos) = toks.iter().rposition(|t| t.contains('@')) {
                let email = toks[pos]
                    .trim_matches(|c| c == '<' || c == '>' || c == '"')
                    .to_string();
                let name = if pos == 0 && toks.len() == 1 {
                    None
                } else {
                    let n = toks[..pos].join(" ").trim_matches('"').trim().to_string();
                    if n.is_empty() {
                        None
                    } else {
                        Some(n)
                    }
                };
                out.push(MailAddress { name, email });
            } else if !decoded.is_empty() {
                out.push(MailAddress {
                    name: None,
                    email: decoded,
                });
            }
        }
    }
    out
}

/// Render one mailbox for a header (encoded-word display name).
fn format_mailbox_header(a: &MailAddress) -> String {
    match &a.name {
        Some(n) if !n.is_empty() => {
            if needs_encoding(n) {
                format!("{} <{}>", encode_header_value(n), a.email)
            } else if n.chars().any(|c| ",;\"<>@()[]{}\\".contains(c)) {
                format!(
                    "\"{}\" <{}>",
                    n.replace('\\', "\\\\").replace('"', "\\\""),
                    a.email
                )
            } else {
                format!("{} <{}>", n, a.email)
            }
        }
        _ => a.email.clone(),
    }
}

// ---------------------------------------------------------------- header parsing

const MAX_HEADER_BYTES: usize = 1024 * 1024;

/// Byte offset where the body starts (just past the blank line ending the
/// headers), or `raw.len().min(MAX_HEADER_BYTES)` if no blank line exists
/// within the cap. Operates on raw bytes only — callers can slice a
/// header-only prefix without touching/validating the body.
pub fn header_block_end(raw: &[u8]) -> usize {
    let limit = raw.len().min(MAX_HEADER_BYTES);
    let mut line_start = 0usize;
    while line_start < limit {
        match raw[line_start..limit].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                let nl = line_start + rel;
                let line_end = if nl > line_start && raw[nl - 1] == b'\r' {
                    nl - 1
                } else {
                    nl
                };
                if line_end == line_start {
                    return nl + 1; // blank line: body starts after it
                }
                line_start = nl + 1;
            }
            None => break,
        }
    }
    limit
}

/// Split raw message into (headers, body). Headers are unfolded; values are
/// RFC2047-decoded only when accessed through typed fields by callers — here
/// stored decoded for subject/names convenience, raw otherwise. Only the
/// header slice is UTF-8-decoded; the body is returned as a borrowed slice.
pub fn split_headers_body(raw: &[u8]) -> (Vec<(String, String)>, &[u8]) {
    let body_start = header_block_end(raw).min(raw.len());
    let mut header_end = body_start;
    // Strip the blank-line terminator (and its line ending) from the head.
    if header_end >= 2 && &raw[header_end - 2..header_end] == b"\n\n" {
        header_end -= 2;
    } else if header_end >= 4 && &raw[header_end - 4..header_end] == b"\r\n\r\n" {
        header_end -= 4;
    } else if header_end >= 3
        && (&raw[header_end - 3..header_end] == b"\r\n\n"
            || &raw[header_end - 3..header_end] == b"\n\r\n")
    {
        header_end -= 3;
    }
    let head = String::from_utf8_lossy(&raw[..header_end.min(body_start)]);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in head.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(last) = headers.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (headers, &raw[body_start..])
}

/// Top-level multipart boundary, if the message is multipart.
/// Borrowed scan mirroring `content_type_params` semantics (quote-aware
/// `;` splitting) without allocating the parameter map — this runs once
/// per message on folder-listing paths.
#[allow(unused_assignments)]
pub fn multipart_boundary(headers: &[(String, String)]) -> Option<String> {
    let ct = header_get(headers, "Content-Type")?;
    let mut seg_start = 0usize;
    let mut in_q = false;
    let mut esc = false;
    let mut angle = 0i32;
    let mut is_first = true;
    let mut found: Option<String> = None;
    // Visit one `;`-segment (quote-aware splitting, as `split_unquoted`):
    // the first must be `multipart/…`; later ones update `found` on a
    // `boundary=` parameter (last wins, as the old HashMap build did).
    macro_rules! visit {
        ($seg:expr) => {
            if is_first {
                is_first = false;
                let t = $seg.trim();
                if !t
                    .get(..10)
                    .is_some_and(|p| p.eq_ignore_ascii_case("multipart/"))
                {
                    return None;
                }
            } else if let Some((k, v)) = $seg.trim().split_once('=') {
                if k.trim().eq_ignore_ascii_case("boundary") {
                    let b = unquote(v.trim());
                    found = Some(if b.ends_with([' ', '\t']) {
                        b.trim_end().to_string()
                    } else {
                        b
                    });
                }
            }
        };
    }
    for (i, c) in ct.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match c {
            '\\' if in_q => esc = true,
            '"' => in_q = !in_q,
            '<' if !in_q => angle += 1,
            '>' if !in_q => angle -= 1,
            ';' if !in_q && angle <= 0 => {
                visit!(&ct[seg_start..i]);
                seg_start = i + 1;
            }
            _ => {}
        }
    }
    visit!(&ct[seg_start..]);
    found
}

fn header_get<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Parse `Content-Type: text/plain; charset=utf-8; boundary=...` parameters.
fn content_type_params(value: &str) -> (String, std::collections::HashMap<String, String>) {
    let mut map = std::collections::HashMap::new();
    let mut it = split_unquoted(value, ';').into_iter();
    let main = it.next().unwrap_or_default().trim().to_ascii_lowercase();
    for p in it {
        if let Some((k, v)) = p.split_once('=') {
            map.insert(k.trim().to_ascii_lowercase(), unquote(v.trim()));
        }
    }
    (
        if main.is_empty() {
            "text/plain".into()
        } else {
            main
        },
        map,
    )
}

fn decode_transfer<'a>(body: &'a [u8], encoding: Option<&str>) -> std::borrow::Cow<'a, [u8]> {
    match encoding.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("base64") => std::borrow::Cow::Owned(b64_decode(body)),
        Some("quoted-printable") => std::borrow::Cow::Owned(qp_decode(body)),
        _ => std::borrow::Cow::Borrowed(body),
    }
}

/// Decoded byte length of `body` under `encoding`, computed without
/// materializing the decoded bytes (mirrors `decode_transfer`).
fn decoded_len(body: &[u8], encoding: Option<&str>) -> u64 {
    match encoding.map(|e| e.trim().to_ascii_lowercase()).as_deref() {
        Some("base64") => {
            let valid = body.iter().filter(|&&c| b64_val(c).is_some()).count() as u64;
            valid * 3 / 4
        }
        Some("quoted-printable") => {
            let mut n = 0u64;
            let mut i = 0usize;
            while i < body.len() {
                if body[i] == b'=' && i + 1 < body.len() {
                    if body[i + 1] == b'\r' && i + 2 < body.len() && body[i + 2] == b'\n' {
                        i += 3;
                        continue;
                    }
                    if body[i + 1] == b'\n' {
                        i += 2;
                        continue;
                    }
                    if i + 2 < body.len()
                        && (body[i + 1] as char).is_ascii_hexdigit()
                        && (body[i + 2] as char).is_ascii_hexdigit()
                    {
                        i += 3;
                        n += 1;
                        continue;
                    }
                }
                n += 1;
                i += 1;
            }
            n
        }
        _ => body.len() as u64,
    }
}

/// Decode `bytes` in the declared `charset` (any WHATWG label:
/// ISO-8859-x, windows-125x, KOI8, Shift_JIS, GBK, Big5, ...). Unknown or
/// missing labels fall back to UTF-8, then Windows-1252 for invalid UTF-8.
fn body_to_string(bytes: &[u8], charset: Option<&str>) -> String {
    let label = charset.map(|c| c.trim().trim_matches('"')).unwrap_or("");
    match encoding_rs::Encoding::for_label_no_replacement(label.as_bytes()) {
        // `decode_without_bom_handling` keeps a declared charset authoritative.
        Some(enc) if enc != encoding_rs::UTF_8 => {
            enc.decode_without_bom_handling(bytes).0.into_owned()
        }
        _ => decode_charset(bytes),
    }
}

// ---------------------------------------------------------------- parsing

struct ParseOut {
    text_parts: Vec<String>,
    html_parts: Vec<String>,
    attachments: Vec<Attachment>,
    top_headers: Option<Vec<(String, String)>>,
}

/// Split a multipart body into part ranges by boundary lines. Ranges are
/// slices of `body` (including line endings) — no per-line copying.
fn multipart_ranges<'a>(body: &'a [u8], marker: &[u8], end_marker: &[u8]) -> Vec<&'a [u8]> {
    let mut parts = Vec::new();
    let mut cur_start: Option<usize> = None;
    let mut pos = 0usize;
    while pos <= body.len() {
        let line_end = match body[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel,
            None => body.len(),
        };
        let mut t_end = line_end;
        if t_end > pos && body[t_end - 1] == b'\r' {
            t_end -= 1;
        }
        while t_end > pos && matches!(body[t_end - 1], b' ' | b'\t') {
            t_end -= 1;
        }
        let line = &body[pos..t_end];
        let next = if line_end < body.len() {
            line_end + 1
        } else {
            line_end
        };
        if line == marker {
            if let Some(s) = cur_start {
                parts.push(&body[s..pos]);
            }
            cur_start = Some(next);
        } else if line == end_marker {
            if let Some(s) = cur_start {
                parts.push(&body[s..pos]);
            }
            cur_start = None;
            break;
        }
        if line_end >= body.len() {
            break;
        }
        pos = next;
    }
    if let Some(s) = cur_start {
        parts.push(&body[s..]);
    }
    parts
}

/// Which attachment bytes to materialize during a parse.
#[derive(Clone, Copy)]
enum AttachmentMode {
    /// Decode none; record decoded sizes only.
    Lazy,
    /// Decode only the attachment with this ordinal (0-based among
    /// attachments, in document order).
    Only(usize),
}

impl ParseOut {
    fn push_attachment(
        &mut self,
        filename: Option<String>,
        content_type: String,
        data: Vec<u8>,
        content_id: Option<String>,
        decoded_size: u64,
    ) {
        let part_index = self.attachments.len();
        self.attachments.push(Attachment {
            filename,
            content_type,
            data,
            content_id,
            decoded_size: Some(decoded_size),
            part_index: Some(part_index),
        });
    }
}

fn parse_part(raw: &[u8], out: &mut ParseOut, depth: usize, mode: AttachmentMode) {
    if depth > 24 {
        return;
    }
    let (headers, body) = split_headers_body(raw);
    if depth == 0 {
        out.top_headers = Some(headers.clone());
    }
    let ctype_raw = header_get(&headers, "Content-Type").unwrap_or("text/plain");
    let (ctype, params) = content_type_params(ctype_raw);
    let encoding = header_get(&headers, "Content-Transfer-Encoding");
    let disposition = header_get(&headers, "Content-Disposition").unwrap_or("");
    let (disp_kind, disp_params) = content_type_params(disposition);

    if ctype.starts_with("multipart/") {
        if let Some(boundary) = params.get("boundary") {
            let boundary = boundary.trim_end();
            let marker = format!("--{}", boundary);
            let end_marker = format!("{}--", marker);
            for p in multipart_ranges(body, marker.as_bytes(), end_marker.as_bytes()) {
                parse_part(p, out, depth + 1, mode);
            }
        }
        return;
    }

    let filename = disp_params
        .get("filename")
        .cloned()
        .or_else(|| params.get("name").cloned());
    // `text/calendar` is an attachment even without a disposition: that
    // is how iTIP meeting invitations arrive (Thunderbird: invite.ics).
    let is_attachment = disp_kind.starts_with("attachment")
        || (filename.is_some() && !ctype.starts_with("text/"))
        || ctype == "text/calendar";
    // Skip materializing attachment bytes the caller did not ask for;
    // the decoded length is still computed exactly (see `decoded_len`).
    let ordinal = out.attachments.len();
    let looks_like_attachment = is_attachment
        || ctype == "message/rfc822"
        || (!ctype.starts_with("text/")
            && ctype != "application/octet-stream"
            && filename.is_some());
    let skip_data = looks_like_attachment
        && match mode {
            AttachmentMode::Lazy => true,
            AttachmentMode::Only(i) => ordinal != i,
        };
    let decoded = if skip_data {
        std::borrow::Cow::Borrowed(&[][..])
    } else {
        decode_transfer(body, encoding)
    };
    let dec_len = if skip_data {
        decoded_len(body, encoding)
    } else {
        decoded.len() as u64
    };
    if ctype == "message/rfc822" {
        out.push_attachment(
            filename.or_else(|| Some("message.eml".into())),
            ctype.clone(),
            decoded.into_owned(),
            header_get(&headers, "Content-ID").map(|s| s.trim_matches(['<', '>']).to_string()),
            dec_len,
        );
        return;
    }

    if is_attachment
        || (!ctype.starts_with("text/")
            && ctype != "application/octet-stream"
            && filename.is_some())
    {
        out.push_attachment(
            filename,
            ctype,
            decoded.into_owned(),
            header_get(&headers, "Content-ID").map(|s| s.trim_matches(['<', '>']).to_string()),
            dec_len,
        );
    } else if ctype == "text/html" {
        out.html_parts.push(body_to_string(
            &decoded,
            params.get("charset").map(|s| s.as_str()),
        ));
    } else if ctype.starts_with("text/") || decoded.iter().all(|&b| b != 0) {
        if !is_attachment {
            out.text_parts.push(body_to_string(
                &decoded,
                params.get("charset").map(|s| s.as_str()),
            ));
        } else {
            out.push_attachment(filename, ctype, decoded.into_owned(), None, dec_len);
        }
    } else {
        out.push_attachment(filename, ctype, decoded.into_owned(), None, dec_len);
    }
}

/// Parse a full RFC 5322 message without decoding attachment bodies (entries
/// keep filename/content-type and decoded size, with empty data and a
/// `part_index` for on-demand decoding via [`parse_attachment`]).
pub fn parse_message_lazy_attachments(raw: &[u8]) -> Message {
    parse_message_mode(raw, AttachmentMode::Lazy)
}

/// Decode only attachment `part_index` (0-based, document order) from
/// `raw`; other attachments keep metadata with empty data. Returns None
/// when there is no such attachment.
pub fn parse_attachment(raw: &[u8], part_index: usize) -> Option<Attachment> {
    let mut out = ParseOut {
        text_parts: Vec::new(),
        html_parts: Vec::new(),
        attachments: Vec::new(),
        top_headers: None,
    };
    parse_part(raw, &mut out, 0, AttachmentMode::Only(part_index));
    out.attachments.into_iter().nth(part_index)
}

fn parse_message_mode(raw: &[u8], mode: AttachmentMode) -> Message {
    let mut out = ParseOut {
        text_parts: Vec::new(),
        html_parts: Vec::new(),
        attachments: Vec::new(),
        top_headers: None,
    };
    parse_part(raw, &mut out, 0, mode);
    let headers = out.top_headers.unwrap_or_default();
    let get = |n: &str| header_get(&headers, n);
    let subject = get("Subject").map(decode_header_value).unwrap_or_default();
    let date = get("Date").and_then(parse_date);
    let message_id = get("Message-ID").map(|s| s.trim().trim_matches(['<', '>']).to_string());
    let head_end = header_block_end(raw);
    let mut m = Message {
        id: message_id.clone().unwrap_or_else(|| {
            format!(
                "msg-{:x}",
                simple_hash(&raw[..head_end]).wrapping_add(raw.len() as u64)
            )
        }),
        message_id,
        from: get("From").map(parse_address_list).unwrap_or_default(),
        to: get("To").map(parse_address_list).unwrap_or_default(),
        cc: get("Cc").map(parse_address_list).unwrap_or_default(),
        subject,
        date,
        text_body: out.text_parts.join("\n"),
        html_body: if out.html_parts.is_empty() {
            None
        } else {
            Some(out.html_parts.join("\n"))
        },
        attachments: out.attachments,
        headers,
        size: raw.len() as u64,
        ..Default::default()
    };
    if m.text_body.is_empty() {
        if let Some(h) = &m.html_body {
            m.text_body = html_to_text(h);
        }
    }
    m
}

/// Headers-only parse for listing. Only the header block of `raw` is
/// examined (pass a header-only prefix for best effect). Attachment
/// presence is a marker based on top-level headers; listing code that
/// needs accuracy scans part headers (see store).
pub fn parse_message_meta(raw: &[u8]) -> Message {
    let head_end = header_block_end(raw);
    let (headers, _body) = split_headers_body(&raw[..head_end]);
    let get = |n: &str| header_get(&headers, n);
    let message_id = get("Message-ID").map(|s| s.trim().trim_matches(['<', '>']).to_string());
    let has_attachments = get("Content-Transfer-Encoding").is_some()
        || get("Content-Type").is_some_and(|v| v.to_ascii_lowercase().contains("boundary="))
        || get("Content-Disposition")
            .is_some_and(|v| v.to_ascii_lowercase().contains("attachment"));
    let mut m = Message {
        id: message_id.clone().unwrap_or_else(|| {
            format!(
                "msg-{:x}",
                simple_hash(&raw[..head_end]).wrapping_add(raw.len() as u64)
            )
        }),
        message_id,
        from: get("From").map(parse_address_list).unwrap_or_default(),
        to: get("To").map(parse_address_list).unwrap_or_default(),
        cc: get("Cc").map(parse_address_list).unwrap_or_default(),
        subject: get("Subject").map(decode_header_value).unwrap_or_default(),
        date: get("Date").and_then(parse_date),
        headers,
        size: raw.len() as u64,
        ..Default::default()
    };
    if has_attachments {
        // Marker attachment so metas report has_attachments=true; data unused.
        m.attachments.push(Attachment {
            filename: None,
            content_type: "multipart/mixed".into(),
            data: Vec::new(),
            content_id: None,
            decoded_size: None,
            part_index: None,
        });
    }
    m
}

/// Stream-scan MIME part headers for an attachment (disposition attachment
/// or filename, or non-text Content-Type with `name=`), stopping at the
/// first hit or the closing boundary. Reads sequentially, allocates one
/// reused line buffer, decodes nothing. `body` is everything after the
/// top-level headers.
pub fn parts_have_attachment<R: std::io::Read>(body: R, boundary: &str) -> bool {
    use std::io::BufRead;
    let marker = format!("--{}", boundary);
    let end_marker = format!("{}--", marker);
    let mut reader = std::io::BufReader::with_capacity(32 * 1024, body);
    let mut line: Vec<u8> = Vec::with_capacity(1024);
    let mut in_part_headers = false;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) => {}
        }
        let mut t = &line[..];
        while matches!(t.last(), Some(b'\n' | b'\r' | b' ' | b'\t')) {
            t = &t[..t.len() - 1];
        }
        if t == marker.as_bytes() {
            in_part_headers = true;
            continue;
        }
        if t == end_marker.as_bytes() {
            return false;
        }
        if !in_part_headers {
            continue;
        }
        if t.is_empty() {
            in_part_headers = false;
            continue;
        }
        // Header line (possibly folded — sufficient for a presence scan).
        let lower_start = t
            .iter()
            .take(24)
            .map(|b| b.to_ascii_lowercase())
            .collect::<Vec<u8>>();
        let is_disp = lower_start.starts_with(b"content-disposition:");
        let is_ctype = lower_start.starts_with(b"content-type:");
        if is_disp {
            let v = String::from_utf8_lossy(t).to_ascii_lowercase();
            if v.contains("attachment") || v.contains("filename=") {
                return true;
            }
        } else if is_ctype {
            let v = String::from_utf8_lossy(t).to_ascii_lowercase();
            if (v.contains("name=") && !v.contains("text/")) || v.contains("text/calendar") {
                return true;
            }
        }
    }
}

fn simple_hash(data: &[u8]) -> u64 {
    // FNV-1a
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn html_to_text(html: &str) -> String {
    html::to_text(html)
}

// ---------------------------------------------------------------- building

fn wrap76(s: &str) -> String {
    let mut out = String::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let end = (i + 76).min(b.len());
        out.push_str(std::str::from_utf8(&b[i..end]).unwrap_or(""));
        out.push_str("\r\n");
        i = end;
    }
    out
}

pub fn make_message_id(date_ts: i64, random: u64, domain: &str) -> String {
    let host = if domain.contains('@') {
        domain.rsplit('@').next().unwrap_or("localhost")
    } else {
        domain
    };
    format!("<{}.{}.{}@{}>", date_ts, random, std::process::id(), host)
}

/// `<id>` for a message-id token, or None when it contains whitespace
/// or control characters (header-injection guard).
fn angle_id(id: &str) -> Option<String> {
    let id = id.trim().trim_matches(['<', '>']);
    if id.is_empty()
        || id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '<' || c == '>')
    {
        return None;
    }
    Some(format!("<{}>", id))
}

/// Folded References value: ids space-joined, wrapped at 78 cols.
fn fold_ids(ids: &[String]) -> String {
    let mut out = String::new();
    let mut col = 12usize; // "References: "
    for (i, id) in ids.iter().enumerate() {
        if i > 0 {
            if col + 1 + id.len() > 78 {
                out.push_str("\r\n ");
                col = 1;
            } else {
                out.push(' ');
                col += 1;
            }
        }
        out.push_str(id);
        col += id.len();
    }
    out
}

/// Append the account signature after the `-- ` separator line.
/// Idempotent: a body already containing the signature is unchanged.
fn with_signature(text: &str, signature: Option<&str>) -> String {
    let Some(sig) = signature
        .map(|s| s.trim_end_matches(['\r', '\n']))
        .filter(|s| !s.trim().is_empty())
    else {
        return text.to_string();
    };
    if text.contains(sig) {
        return text.to_string();
    }
    if text.is_empty() {
        format!("-- \n{}\n", sig)
    } else if text.ends_with("\n\n") {
        format!("{}-- \n{}\n", text, sig)
    } else if text.ends_with('\n') {
        format!("{}\n-- \n{}\n", text, sig)
    } else {
        format!("{}\n\n-- \n{}\n", text, sig)
    }
}

fn with_signature_html(html: &str, signature: Option<&str>) -> String {
    let Some(sig) = signature
        .map(|s| s.trim_end_matches(['\r', '\n']))
        .filter(|s| !s.trim().is_empty())
    else {
        return html.to_string();
    };
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    if html.contains(&esc(sig.lines().next().unwrap_or(""))) && html.contains("-- <br>") {
        return html.to_string();
    }
    let body = sig.lines().map(esc).collect::<Vec<_>>().join("<br>");
    format!("{}<br>-- <br>{}<br>", html, body)
}

/// Build a complete RFC 5322 message. Bcc is never emitted as a header.
pub fn build_message(c: &ComposeMessage) -> Vec<u8> {
    let ts = c.date.unwrap_or_else(now_unix);
    let mut extra_attach: Vec<&Attachment> = c.attachments.iter().collect();
    let has_html = c
        .html_body
        .as_ref()
        .map(|h| !h.trim().is_empty())
        .unwrap_or(false);
    let has_attach = !extra_attach.is_empty();

    let mut headers = String::new();
    headers.push_str(&format!("From: {}\r\n", format_mailbox_header(&c.from)));
    if !c.to.is_empty() {
        headers.push_str(&format!(
            "To: {}\r\n",
            c.to.iter()
                .map(format_mailbox_header)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !c.cc.is_empty() {
        headers.push_str(&format!(
            "Cc: {}\r\n",
            c.cc.iter()
                .map(format_mailbox_header)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    headers.push_str(&format!("Subject: {}\r\n", encode_header_value(&c.subject)));
    headers.push_str(&format!("Date: {}\r\n", format_date(ts)));
    if let Some(mid) = &c.message_id {
        headers.push_str(&format!(
            "Message-ID: {}\r\n",
            if mid.starts_with('<') {
                mid.clone()
            } else {
                format!("<{}>", mid)
            }
        ));
    }
    if let Some(mid) = c.in_reply_to.as_deref().filter(|s| !s.trim().is_empty()) {
        if let Some(a) = angle_id(mid) {
            headers.push_str(&format!("In-Reply-To: {}\r\n", a));
        }
    }
    if !c.references.is_empty() {
        let ids: Vec<String> = c.references.iter().filter_map(|r| angle_id(r)).collect();
        if !ids.is_empty() {
            headers.push_str(&format!("References: {}\r\n", fold_ids(&ids)));
        }
    }
    headers.push_str("MIME-Version: 1.0\r\n");

    let boundary_seed = format!("rustbird-{}-{}", ts, std::process::id());
    let text_with_sig = with_signature(&c.text_body, c.signature.as_deref());
    let html_with_sig = c
        .html_body
        .as_deref()
        .map(|h| with_signature_html(h, c.signature.as_deref()));
    let mut body_out: Vec<u8> = Vec::new();

    let write_text_part = |out: &mut Vec<u8>, ctype: &str, content: &str| {
        out.extend_from_slice(format!("Content-Type: {}; charset=utf-8\r\n", ctype).as_bytes());
        out.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
        out.extend_from_slice(wrap76(&b64_encode(content.as_bytes())).as_bytes());
    };

    if has_attach {
        let outer = format!("{}-outer", boundary_seed.replace('-', "_"));
        headers.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=\"{}\"\r\n",
            outer
        ));
        headers.push_str("\r\n");
        body_out.extend_from_slice(headers.as_bytes());
        if has_html {
            let inner = format!("{}-alt", boundary_seed.replace('-', "_").replace('_', "-"));
            body_out.extend_from_slice(
                format!(
                    "--{}\r\nContent-Type: multipart/alternative; boundary=\"{}\"\r\n\r\n",
                    outer, inner
                )
                .as_bytes(),
            );
            body_out.extend_from_slice(format!("--{}\r\n", inner).as_bytes());
            write_text_part(
                &mut body_out,
                "text/plain",
                &normalize_newlines(&text_with_sig),
            );
            body_out.extend_from_slice(format!("--{}\r\n", inner).as_bytes());
            write_text_part(&mut body_out, "text/html", html_with_sig.as_ref().unwrap());
            body_out.extend_from_slice(format!("--{}--\r\n", inner).as_bytes());
        } else {
            body_out.extend_from_slice(format!("--{}\r\n", outer).as_bytes());
            write_text_part(
                &mut body_out,
                "text/plain",
                &normalize_newlines(&text_with_sig),
            );
        }
        for att in extra_attach.drain(..) {
            let fname = att.filename.clone().unwrap_or_else(|| "attachment".into());
            let fname_enc = if needs_encoding(&fname) {
                encode_header_value(&fname)
            } else {
                fname.replace('"', "%22")
            };
            body_out.extend_from_slice(format!("--{}\r\n", outer).as_bytes());
            body_out.extend_from_slice(
                format!(
                    "Content-Type: {}; name=\"{}\"\r\n",
                    att.content_type, fname_enc
                )
                .as_bytes(),
            );
            body_out.extend_from_slice(
                format!(
                    "Content-Disposition: attachment; filename=\"{}\"\r\n",
                    fname_enc
                )
                .as_bytes(),
            );
            body_out.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n");
            if let Some(cid) = &att.content_id {
                body_out.extend_from_slice(
                    format!("Content-ID: <{}>\r\n", cid.trim_matches(['<', '>'])).as_bytes(),
                );
            }
            body_out.extend_from_slice(b"\r\n");
            body_out.extend_from_slice(wrap76(&b64_encode(&att.data)).as_bytes());
        }
        body_out.extend_from_slice(format!("--{}--\r\n", outer).as_bytes());
        body_out
    } else if has_html {
        headers.push_str(&format!(
            "Content-Type: multipart/alternative; boundary=\"{}-alt\"\r\n\r\n",
            boundary_seed
        ));
        body_out.extend_from_slice(headers.as_bytes());
        let bnd = format!("{}-alt", boundary_seed);
        body_out.extend_from_slice(format!("--{}\r\n", bnd).as_bytes());
        write_text_part(
            &mut body_out,
            "text/plain",
            &normalize_newlines(&text_with_sig),
        );
        body_out.extend_from_slice(format!("--{}\r\n", bnd).as_bytes());
        write_text_part(&mut body_out, "text/html", html_with_sig.as_ref().unwrap());
        body_out.extend_from_slice(format!("--{}--\r\n", bnd).as_bytes());
        body_out
    } else {
        headers.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        headers.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
        body_out.extend_from_slice(headers.as_bytes());
        body_out.extend_from_slice(
            wrap76(&b64_encode(normalize_newlines(&text_with_sig).as_bytes())).as_bytes(),
        );
        body_out
    }
}

fn normalize_newlines(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\n', "\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_vectors() {
        assert_eq!(b64_encode(b""), "");
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(b64_decode(b"aGVsbG8gd29ybGQ="), b"hello world");
        assert_eq!(b64_decode(b"Zm8"), b"fo"); // missing padding tolerated
        assert_eq!(b64_decode(b"Zm9v\nYmFy"), b"foobar");
    }

    #[test]
    fn qp_decode_vectors() {
        assert_eq!(
            qp_decode(b"Caf=C3=A9 =3D test =3D\r\nline2"),
            "Café = test =\r\nline2".as_bytes()
        );
        assert_eq!(qp_decode(b"a=20b =\r\nc"), b"a b c");
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("Thu, 01 Jan 1970 00:00:00 +0000"), Some(0));
        assert_eq!(
            parse_date("Fri, 21 Nov 1997 09:55:06 -0600"),
            Some(880127706)
        );
        assert_eq!(parse_date("21 Nov 97 09:55:06 GMT"), Some(880106106));
        assert_eq!(
            parse_date("Mon, 02 Jan 2006 15:04:05 -0700 (PST)"),
            Some(1136239445)
        );
        assert_eq!(format_date(0), "Thu, 01 Jan 1970 00:00:00 +0000");
        assert_eq!(parse_date(&format_date(1700000000)), Some(1700000000));
    }

    #[test]
    fn encoded_words() {
        assert_eq!(decode_header_value("=?UTF-8?Q?Caf=C3=A9?="), "Café");
        assert_eq!(decode_header_value("=?UTF-8?B?Q2Fmw6k=?="), "Café");
        // Adjacent words: inter-word whitespace dropped.
        assert_eq!(decode_header_value("=?UTF-8?Q?a?= =?UTF-8?Q?b?="), "ab");
        // Q text beginning with an escape starts with `=`, directly after the
        // `?Q?` separator; the terminator search must skip that `?=`.
        assert_eq!(
            decode_header_value("=?utf-8?Q?=E2=80=9CVingio=20namai?="),
            "\u{201C}Vingio namai"
        );
        assert_eq!(
            decode_header_value("plain =?UTF-8?Q?x?= tail"),
            "plain x tail"
        );
        let enc = encode_header_value("Grüße, Welt!");
        assert!(enc.contains("=?utf-8?b?"));
        assert_eq!(
            decode_header_value(&enc.replace("\r\n ", " ")),
            "Grüße, Welt!"
        );
    }

    #[test]
    fn address_lists() {
        let v = parse_address_list(
            "\"Doe, Jane\" <jane@example.com>, bob@example.org, =?UTF-8?Q?J=C3=BCrgen?= <j@x.de>",
        );
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].name.as_deref(), Some("Doe, Jane"));
        assert_eq!(v[0].email, "jane@example.com");
        assert_eq!(v[1].email, "bob@example.org");
        assert_eq!(v[2].name.as_deref(), Some("Jürgen"));
        assert!(parse_address_list("").is_empty());
    }

    const FIXTURE: &[u8] = b"From: \"Doe, Jane\" <jane@example.com>\r\nTo: bob@example.org, Carol <carol@example.net>\r\nSubject: =?UTF-8?Q?Caf=C3=A9_time?=\r\nDate: Fri, 21 Nov 1997 09:55:06 -0600\r\nMessage-ID: <abc123@example.com>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"BOUND\"\r\n\r\n--BOUND\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nHello=20Bob=\r\nsecond line\r\n--BOUND\r\nContent-Type: text/plain; name=\"note.txt\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"note.txt\"\r\n\r\ncGF5bG9hZA==\r\n--BOUND--\r\n";

    #[test]
    fn parse_multipart_fixture() {
        let m = parse_message_mode(FIXTURE, AttachmentMode::Only(0));
        assert_eq!(m.from.len(), 1);
        assert_eq!(m.from[0].name.as_deref(), Some("Doe, Jane"));
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.subject, "Café time");
        assert_eq!(m.date, Some(880127706));
        assert!(
            m.text_body.contains("Hello Bobsecond line"),
            "got: {:?}",
            m.text_body
        );
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].filename.as_deref(), Some("note.txt"));
        assert_eq!(m.attachments[0].data, b"payload");
    }

    #[test]
    fn text_calendar_is_an_attachment() {
        let raw = b"Subject: Invite\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nLunch.\r\n--B\r\nContent-Type: text/calendar; method=request; name=invite.ics\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--B--\r\n";
        let m = parse_message_mode(raw, AttachmentMode::Lazy);
        assert_eq!(m.text_body.trim(), "Lunch.");
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].filename.as_deref(), Some("invite.ics"));
        assert_eq!(m.attachments[0].content_type, "text/calendar");
    }

    #[test]
    fn lazy_attachments_carry_exact_size_and_decode_on_demand() {
        let eager = parse_message_mode(FIXTURE, AttachmentMode::Only(0));
        let lazy = parse_message_lazy_attachments(FIXTURE);
        assert_eq!(lazy.attachments.len(), 1);
        let a = &lazy.attachments[0];
        assert!(a.data.is_empty() && a.is_lazy());
        assert_eq!(a.size(), eager.attachments[0].data.len() as u64);
        assert_eq!(a.part_index, Some(0));
        let one = parse_attachment(FIXTURE, 0).unwrap();
        assert_eq!(one.data, b"payload");
        assert!(parse_attachment(FIXTURE, 1).is_none());
        assert!(lazy.text_body.contains("Hello Bob"));
    }

    #[test]
    fn parse_folded_and_simple() {
        let raw = b"Subject: long subject\r\n continues here\r\nFrom: a@b.c\r\n\r\nbody text";
        let m = parse_message_mode(raw, AttachmentMode::Only(0));
        assert_eq!(m.subject, "long subject continues here");
        assert_eq!(m.text_body.trim(), "body text");
    }

    #[test]
    fn build_parse_roundtrip() {
        let mut c = ComposeMessage {
            from: MailAddress::named("Jürgen Böb", "j@x.de"),
            to: vec![MailAddress::named("Doe, Jane", "jane@example.com")],
            cc: vec![],
            bcc: vec![MailAddress::plain("hidden@example.com")],
            subject: "Grüße!".into(),
            text_body: "Plain body\nsecond line".into(),
            html_body: Some("<p>Plain <b>body</b></p>".into()),
            attachments: vec![Attachment {
                filename: Some("däta.bin".into()),
                content_type: "application/octet-stream".into(),
                data: vec![0, 1, 2, 255],
                content_id: None,
                decoded_size: None,
                part_index: None,
            }],
            date: Some(1700000000),
            message_id: Some("<roundtrip@rustbird>".into()),
            in_reply_to: Some("<parent@rustbird>".into()),
            references: vec!["grandparent@rustbird".into(), "parent@rustbird".into()],
            signature: Some("Jürgen Böb\nExample GmbH".into()),
        };
        let raw = build_message(&c);
        let text = String::from_utf8_lossy(&raw);
        assert!(!text.contains("hidden@example.com"), "bcc leaked");
        let m = parse_message_mode(&raw, AttachmentMode::Only(0));
        assert_eq!(m.subject, "Grüße!");
        assert_eq!(m.from[0].name.as_deref(), Some("Jürgen Böb"));
        assert_eq!(m.date, Some(1700000000));
        assert!(m.text_body.contains("Plain body"), "got {:?}", m.text_body);
        assert!(m
            .html_body
            .as_deref()
            .unwrap()
            .starts_with("<p>Plain <b>body</b></p>"));
        assert_eq!(m.header("In-Reply-To"), Some("<parent@rustbird>"));
        assert_eq!(
            m.header("References"),
            Some("<grandparent@rustbird> <parent@rustbird>")
        );
        assert!(
            m.text_body.contains("-- \r\nJürgen Böb\r\nExample GmbH"),
            "signature missing: {:?}",
            m.text_body
        );
        assert!(
            m.html_body
                .as_deref()
                .unwrap()
                .contains("-- <br>Jürgen Böb<br>Example GmbH"),
            "html signature missing"
        );
        assert_eq!(m.attachments.len(), 1);
        assert_eq!(m.attachments[0].data, vec![0u8, 1, 2, 255]);
        c.attachments.clear();
        let _ = c;
    }

    #[test]
    fn declared_charsets_decode() {
        // ISO-8859-2 "Cześć" in a QP body and in an encoded-word subject.
        let raw = b"Subject: =?ISO-8859-2?Q?Cze=B6=E6?=\r\nContent-Type: text/plain; charset=\"iso-8859-2\"\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nCze=B6=E6 Kamil\r\n";
        let m = parse_message_mode(raw, AttachmentMode::Only(0));
        assert_eq!(m.subject, "Cześć");
        assert_eq!(m.text_body.trim(), "Cześć Kamil");
        // KOI8-R body; unknown label falls back to UTF-8.
        assert_eq!(
            body_to_string(&[0xF0, 0xD2, 0xC9, 0xD7, 0xC5, 0xD4], Some("koi8-r")),
            "Привет"
        );
        assert_eq!(
            body_to_string("zażółć".as_bytes(), Some("x-unknown")),
            "zażółć"
        );
    }

    #[test]
    fn html_fallback() {
        assert_eq!(
            html_to_text("<p>Hello <b>World</b></p><script>x()</script>"),
            "Hello World"
        );
        assert_eq!(html_to_text("Fish &amp; Chips &lt;3"), "Fish & Chips <3");
    }
}
