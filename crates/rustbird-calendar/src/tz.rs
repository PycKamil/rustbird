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

struct Zone {
    /// (transition utc epoch, ttinfo index), ascending.
    transitions: Vec<(i64, usize)>,
    /// (utc offset seconds, is_dst) per ttinfo index.
    types: Vec<(i32, bool)>,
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
    ] {
        dirs.push(PathBuf::from(d));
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
    Some(Zone { transitions, types })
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
    parse_block(b, v2_hdr + 44, &c2, 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i64, m: u32, d: u32, h: i64) -> i64 {
        crate::days_from_civil(y, m, d) * 86400 + h * 3600
    }

    #[test]
    fn berlin_offsets_winter_summer() {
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
