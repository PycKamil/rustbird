// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Minimal IANA timezone support: TZif database parser (RFC 8536
//! v1/v2/v3) over the system zoneinfo database, plus conversion
//! between UTC epochs and local wall-clock "naive" epochs (seconds
//! as if UTC). Unknown zone names resolve to `None`; callers fall
//! back to treating the value as UTC. Offsets beyond the last
//! explicit TZif transition use the last transition's type (the
//! POSIX footer string is not evaluated), which covers tzdata
//! explicit transitions through 2037+.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};

#[derive(Clone, Debug)]
enum PosixRule {
    /// Mmonth.week.weekday (weekday 0 = Sunday, week 5 = last).
    Month(u32, u8, u8),
    /// Jn: 1..365, February 29 never counted.
    JulianNoLeap(u16),
    /// n: 0..365, February 29 counted.
    DayOfYear(u16),
}

#[derive(Clone, Debug)]
struct PosixTz {
    std_east: i32,
    dst: Option<(i32, PosixRule, i32, PosixRule, i32)>,
}

struct Zone {
    /// (transition utc epoch, ttinfo index), ascending.
    transitions: Vec<(i64, usize)>,
    /// (utc offset seconds, is_dst) per ttinfo index.
    types: Vec<(i32, bool)>,
    /// POSIX TZ footer rule for dates after the explicit transitions
    /// (required by "slim" tzdata files used on Windows/MSYS).
    posix: Option<PosixTz>,
}

static CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<Zone>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn zone_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("TZDIR") {
        if !d.is_empty() {
            dirs.push(PathBuf::from(d));
        }
    }
    for d in [
        "/usr/share/zoneinfo",
        "/usr/share/lib/zoneinfo",
        "/var/db/timezone/zoneinfo",
        "/etc/zoneinfo",
        // Common Windows installations that ship a copy of the IANA database.
        r"C:\msys64\usr\share\zoneinfo",
        r"C:\msys64\ucrt64\share\zoneinfo",
        r"C:\Program Files\Git\usr\share\zoneinfo",
        r"C:\Program Files\Git\mingw64\share\zoneinfo",
    ] {
        let path = PathBuf::from(d);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }
    dirs
}

/// Normalize an iCalendar TZID to an IANA name for zone lookup:
/// strip a leading `/`, map common Windows zone names, keep the rest.
pub(crate) fn normalize_tzid(tzid: &str) -> String {
    let t = tzid.trim().trim_matches('"').trim_start_matches('/');
    match t {
        "Eastern Standard Time" => "America/New_York".into(),
        "Central Standard Time" => "America/Chicago".into(),
        "Mountain Standard Time" => "America/Denver".into(),
        "Pacific Standard Time" => "America/Los_Angeles".into(),
        "GMT Standard Time" => "Europe/London".into(),
        "W. Europe Standard Time" => "Europe/Berlin".into(),
        "Romance Standard Time" => "Europe/Paris".into(),
        "Central European Standard Time" => "Europe/Budapest".into(),
        "India Standard Time" => "Asia/Kolkata".into(),
        "Tokyo Standard Time" => "Asia/Tokyo".into(),
        "China Standard Time" => "Asia/Shanghai".into(),
        "AUS Eastern Standard Time" => "Australia/Sydney".into(),
        "New Zealand Standard Time" => "Pacific/Auckland".into(),
        "UTC" | "GMT0" | "Zulu" | "Etc/UTC" => "UTC".into(),
        other => other.to_string(),
    }
}

fn load_zone(iana: &str) -> Option<Arc<Zone>> {
    if iana == "UTC" {
        return Some(Arc::new(Zone {
            transitions: Vec::new(),
            types: vec![(0, false)],
            posix: None,
        }));
    }
    if iana.contains("..") || iana.starts_with('/') {
        return None;
    }
    for dir in zone_dirs() {
        if let Ok(bytes) = std::fs::read(dir.join(iana)) {
            if let Some(z) = parse_tzif(&bytes) {
                return Some(Arc::new(z));
            }
        }
    }
    None
}

fn zone(iana: &str) -> Option<Arc<Zone>> {
    let mut cache = CACHE.lock().ok()?;
    match cache.get(iana) {
        Some(z) => z.clone(),
        None => {
            let z = load_zone(iana);
            cache.insert(iana.to_string(), z.clone());
            z
        }
    }
}

/// UTC offset (seconds east) of `tzid` at UTC instant `utc_ts`.
fn offset_at(tzid: &str, utc_ts: i64) -> Option<i32> {
    let iana = normalize_tzid(tzid);
    let z = zone(&iana)?;
    if z.types.is_empty() {
        return None;
    }
    if let Some(posix) = &z.posix {
        let after_last = z.transitions.last().is_none_or(|(t, _)| utc_ts >= *t);
        if after_last {
            if let Some(off) = posix_offset_at(posix, utc_ts) {
                return Some(off);
            }
        }
    }
    let idx = match z.transitions.binary_search_by(|(t, _)| t.cmp(&utc_ts)) {
        Ok(i) => z.transitions[i].1,
        Err(0) => z.types.iter().position(|&(_, dst)| !dst).unwrap_or(0),
        Err(i) => z.transitions[i - 1].1,
    };
    z.types
        .get(idx)
        .map(|(off, _)| *off)
        .or_else(|| z.types.first().map(|(o, _)| *o))
}

/// Convert a local wall-clock naive epoch in `tzid` to a UTC epoch.
/// DST gaps resolve to one side of the gap (single refinement step).
pub fn local_to_utc(tzid: &str, naive_local: i64) -> Option<i64> {
    let o1 = offset_at(tzid, naive_local)?;
    let utc = naive_local - o1 as i64;
    Some(match offset_at(tzid, utc) {
        Some(o2) => naive_local - o2 as i64,
        None => utc,
    })
}

/// Convert a UTC epoch to local wall-clock naive epoch in `tzid`.
pub fn utc_to_local(tzid: &str, utc_ts: i64) -> Option<i64> {
    offset_at(tzid, utc_ts).map(|o| utc_ts + o as i64)
}

/// The system local zone as an IANA name, from `$TZ` or the
/// `/etc/localtime` symlink (macOS: `/var/db/timezone/zoneinfo/...`).
/// `None` when it cannot be determined (callers treat floating
/// times as UTC, the previous behavior).
pub fn local_tzid() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim().trim_start_matches(':');
        if !tz.is_empty() {
            return Some(normalize_tzid(tz));
        }
    }
    let target = std::fs::read_link("/etc/localtime").ok()?;
    let s = target.to_string_lossy();
    if let Some(pos) = s.rfind("zoneinfo/") {
        return Some(s[pos + "zoneinfo/".len()..].to_string());
    }
    // Resolved absolute path without a "zoneinfo/" component.
    let name = target.file_name()?.to_string_lossy().into_owned();
    if name.contains('/') {
        Some(name)
    } else {
        None
    }
}

fn be_u32(b: &[u8], off: usize) -> Option<u32> {
    b.get(off..off + 4)
        .map(|s| u32::from_be_bytes(s.try_into().unwrap()))
}

struct Counts {
    leap: usize,
    time: usize,
    types: usize,
    chars: usize,
    stdwall: usize,
    utoff: usize,
}

fn counts(b: &[u8], hdr: usize) -> Option<Counts> {
    // hdr = offset of the six-count block (20 from header start):
    // isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt.
    Some(Counts {
        leap: be_u32(b, hdr + 8)? as usize,
        time: be_u32(b, hdr + 12)? as usize,
        types: be_u32(b, hdr + 16)? as usize,
        chars: be_u32(b, hdr + 20)? as usize,
        stdwall: be_u32(b, hdr)? as usize,
        utoff: be_u32(b, hdr + 4)? as usize,
    })
}

fn block_size(c: &Counts, time_size: usize, leap_size: usize) -> usize {
    c.time * time_size + c.time + c.types * 6 + c.chars + c.leap * leap_size + c.stdwall + c.utoff
}

fn parse_block(b: &[u8], data: usize, c: &Counts, time_size: usize) -> Option<Zone> {
    let mut transitions = Vec::with_capacity(c.time);
    let mut p = data;
    let read_times = |p: &mut usize| -> Option<Vec<i64>> {
        let mut v = Vec::with_capacity(c.time);
        for _ in 0..c.time {
            let t = if time_size == 8 {
                i64::from_be_bytes(b.get(*p..*p + 8)?.try_into().ok()?)
            } else {
                i32::from_be_bytes(b.get(*p..*p + 4)?.try_into().ok()?) as i64
            };
            *p += time_size;
            v.push(t);
        }
        Some(v)
    };
    let times = read_times(&mut p)?;
    let idx: Vec<usize> = (0..c.time)
        .map(|_| -> Option<usize> {
            let v = *b.get(p)? as usize;
            p += 1;
            Some(v)
        })
        .collect::<Option<Vec<_>>>()?;
    let mut types = Vec::with_capacity(c.types);
    for _ in 0..c.types {
        let off = i32::from_be_bytes(b.get(p..p + 4)?.try_into().ok()?);
        let dst = *b.get(p + 4)? != 0;
        types.push((off, dst));
        p += 6;
    }
    transitions.extend(times.into_iter().zip(idx));
    Some(Zone {
        transitions,
        types,
        posix: None,
    })
}

fn parse_tzif(b: &[u8]) -> Option<Zone> {
    if b.get(0..4)? != b"TZif" {
        return None;
    }
    let version = *b.get(4)?;
    let c1 = counts(b, 20)?;
    if version == 0 {
        return parse_block(b, 44, &c1, 4);
    }
    let v2_hdr = 44 + block_size(&c1, 4, 8);
    if b.get(v2_hdr..v2_hdr + 4)? != b"TZif" {
        return parse_block(b, 44, &c1, 4);
    }
    let c2 = counts(b, v2_hdr + 20)?;
    let mut z = parse_block(b, v2_hdr + 44, &c2, 8)?;
    let footer_start = v2_hdr + 44 + block_size(&c2, 8, 8);
    if b.get(footer_start) == Some(&b'\n') {
        let rest = &b[footer_start + 1..];
        if let Some(end) = rest.iter().position(|&c| c == b'\n') {
            let footer = String::from_utf8_lossy(&rest[..end]);
            z.posix = parse_posix_tz(&footer);
        }
    }
    Some(z)
}

fn parse_posix_name(b: &[u8], i: &mut usize) -> Option<()> {
    if b.get(*i) == Some(&b'<') {
        *i += 1;
        while *i < b.len() && b[*i] != b'>' {
            *i += 1;
        }
        if b.get(*i) != Some(&b'>') {
            return None;
        }
        *i += 1;
        return Some(());
    }
    let start = *i;
    while *i < b.len() && b[*i].is_ascii_alphabetic() {
        *i += 1;
    }
    (*i > start).then_some(())
}

/// Parse `[+-]h[:mm[:ss]]` as written in POSIX TZ strings (positive west).
fn parse_posix_offset(b: &[u8], i: &mut usize) -> Option<i32> {
    let mut sign = 1i32;
    if b.get(*i) == Some(&b'-') {
        sign = -1;
        *i += 1;
    } else if b.get(*i) == Some(&b'+') {
        *i += 1;
    }
    let start = *i;
    while *i < b.len() && b[*i].is_ascii_digit() {
        *i += 1;
    }
    if *i == start {
        return None;
    }
    let h: i32 = std::str::from_utf8(&b[start..*i]).ok()?.parse().ok()?;
    let mut mins = 0i32;
    let mut secs = 0i32;
    if b.get(*i) == Some(&b':') {
        *i += 1;
        let s = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        mins = std::str::from_utf8(&b[s..*i]).ok()?.parse().ok()?;
        if b.get(*i) == Some(&b':') {
            *i += 1;
            let s = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            secs = std::str::from_utf8(&b[s..*i]).ok()?.parse().ok()?;
        }
    }
    Some(sign * (h * 3600 + mins * 60 + secs))
}

fn parse_posix_rule(b: &[u8], i: &mut usize) -> Option<(PosixRule, i32)> {
    let rule = match b.get(*i)? {
        b'M' => {
            *i += 1;
            let num = |b: &[u8], i: &mut usize| -> Option<u32> {
                let start = *i;
                while *i < b.len() && b[*i].is_ascii_digit() {
                    *i += 1;
                }
                if *i == start {
                    return None;
                }
                std::str::from_utf8(&b[start..*i]).ok()?.parse().ok()
            };
            let month = num(b, i)?;
            if b.get(*i) != Some(&b'.') {
                return None;
            }
            *i += 1;
            let week = num(b, i)? as u8;
            if b.get(*i) != Some(&b'.') {
                return None;
            }
            *i += 1;
            let weekday = num(b, i)? as u8;
            PosixRule::Month(month, week, weekday)
        }
        b'J' => {
            *i += 1;
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            let n: u16 = std::str::from_utf8(&b[start..*i]).ok()?.parse().ok()?;
            PosixRule::JulianNoLeap(n)
        }
        c if c.is_ascii_digit() => {
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            let n: u16 = std::str::from_utf8(&b[start..*i]).ok()?.parse().ok()?;
            PosixRule::DayOfYear(n)
        }
        _ => return None,
    };
    let time = if b.get(*i) == Some(&b'/') {
        *i += 1;
        parse_posix_offset(b, i)?
    } else {
        2 * 3600
    };
    Some((rule, time))
}

fn parse_posix_tz(s: &str) -> Option<PosixTz> {
    let b = s.trim().as_bytes();
    if b.is_empty() {
        return None;
    }
    let mut i = 0usize;
    parse_posix_name(b, &mut i)?;
    let std_west = parse_posix_offset(b, &mut i)?;
    let std_east = -std_west;
    if i >= b.len() {
        return Some(PosixTz {
            std_east,
            dst: None,
        });
    }
    parse_posix_name(b, &mut i)?;
    let dst_east = if i < b.len() && b[i] != b',' {
        -parse_posix_offset(b, &mut i)?
    } else {
        std_east + 3600
    };
    if b.get(i) != Some(&b',') {
        return Some(PosixTz {
            std_east,
            dst: None,
        });
    }
    i += 1;
    let (start_rule, start_time) = parse_posix_rule(b, &mut i)?;
    if b.get(i) != Some(&b',') {
        return None;
    }
    i += 1;
    let (end_rule, end_time) = parse_posix_rule(b, &mut i)?;
    Some(PosixTz {
        std_east,
        dst: Some((dst_east, start_rule, start_time, end_rule, end_time)),
    })
}

fn is_leap_year(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: u32) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn posix_rule_day(year: i64, rule: &PosixRule) -> i64 {
    let jan1 = rustbird_core::days_from_civil(year, 1, 1);
    match rule {
        PosixRule::Month(month, week, weekday) => {
            let first = rustbird_core::days_from_civil(year, *month, 1);
            let first_wday = (first + 4).rem_euclid(7);
            let mut day = 1 + (*weekday as i64 - first_wday).rem_euclid(7) + (*week as i64 - 1) * 7;
            let dim = days_in_month(year, *month);
            while day > dim {
                day -= 7;
            }
            first + day - 1
        }
        PosixRule::JulianNoLeap(n) => {
            let mut d = jan1 + *n as i64 - 1;
            if is_leap_year(year) && *n >= 60 {
                d += 1;
            }
            d
        }
        PosixRule::DayOfYear(n) => jan1 + *n as i64,
    }
}

fn posix_offset_at(tz: &PosixTz, utc_ts: i64) -> Option<i32> {
    let Some((dst_east, start_rule, start_time, end_rule, end_time)) = &tz.dst else {
        return Some(tz.std_east);
    };
    // Approximate the local year and gather transitions around it so
    // southern-hemisphere seasons and year boundaries work.
    let approx_year =
        rustbird_core::civil_from_days((utc_ts + tz.std_east as i64).div_euclid(86400)).0;
    let mut events: Vec<(i64, bool)> = Vec::with_capacity(6);
    for year in approx_year - 1..=approx_year + 1 {
        let start_local = posix_rule_day(year, start_rule) * 86400 + *start_time as i64;
        let end_local = posix_rule_day(year, end_rule) * 86400 + *end_time as i64;
        events.push((start_local - tz.std_east as i64, true));
        events.push((end_local - *dst_east as i64, false));
    }
    events.sort_by_key(|(t, _)| *t);
    let mut is_dst = false;
    for (t, dst) in events {
        if t <= utc_ts {
            is_dst = dst;
        } else {
            break;
        }
    }
    Some(if is_dst { *dst_east } else { tz.std_east })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i64, m: u32, d: u32, h: i64) -> i64 {
        rustbird_core::days_from_civil(y, m, d) * 86400 + h * 3600
    }

    #[test]
    fn berlin_offsets_winter_summer() {
        if offset_at("Europe/Berlin", utc(2026, 1, 15, 12)).is_none() {
            eprintln!("skipping: no system IANA zoneinfo database");
            return;
        }
        // CET = UTC+1 in January, CEST = UTC+2 in July.
        assert_eq!(offset_at("Europe/Berlin", utc(2026, 1, 15, 12)), Some(3600));
        assert_eq!(offset_at("Europe/Berlin", utc(2026, 7, 15, 12)), Some(7200));
        assert_eq!(offset_at("UTC", utc(2026, 7, 15, 12)), Some(0));
        assert_eq!(offset_at("No/Such_Zone", utc(2026, 7, 15, 12)), None);
        // Windows name normalization.
        assert_eq!(
            offset_at("W. Europe Standard Time", utc(2026, 7, 15, 12)),
            Some(7200)
        );
    }

    #[test]
    fn local_utc_roundtrip() {
        if offset_at("Europe/Berlin", utc(2026, 1, 15, 12)).is_none() {
            eprintln!("skipping: no system IANA zoneinfo database");
            return;
        }
        for (tz, naive) in [
            ("Europe/Berlin", utc(2026, 1, 15, 9)),
            ("Europe/Berlin", utc(2026, 7, 15, 9)),
            ("America/New_York", utc(2026, 7, 15, 9)),
            ("Asia/Tokyo", utc(2026, 7, 15, 9)),
        ] {
            let u = local_to_utc(tz, naive).unwrap();
            assert_eq!(utc_to_local(tz, u), Some(naive), "{tz} {naive}");
        }
        assert_eq!(
            local_to_utc("Europe/Berlin", utc(2026, 1, 15, 9)),
            Some(utc(2026, 1, 15, 8))
        );
        assert_eq!(
            local_to_utc("Europe/Berlin", utc(2026, 7, 15, 9)),
            Some(utc(2026, 7, 15, 7))
        );
    }

    #[test]
    fn local_tzid_resolves_or_none() {
        // Environment-dependent: just require no panic and a sane answer.
        if let Some(z) = local_tzid() {
            assert!(offset_at(&z, utc(2026, 6, 1, 12)).is_some(), "{z}");
        }
    }
}
