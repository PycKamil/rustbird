// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Local calendars for Rustbird: iCalendar (RFC 5545) subset —
//! `VEVENT` parse/build, `RRULE` recurrence expansion, and `.ics`
//! file storage (one file per calendar under `<profile>/Calendars/`).
//!
//! Times are epoch seconds (true UTC instants). `DTSTART` in UTC
//! (`...Z`) is taken as-is, floating times are interpreted in the
//! system local zone, and `TZID` times are converted from that zone
//! (`tz` module, system zoneinfo database; unknown zones fall back
//! to UTC). `DATE` (all-day) values keep naive day epochs.
//! Recurrence supports
//! `FREQ=DAILY|WEEKLY|MONTHLY|YEARLY` with `INTERVAL`, `COUNT`,
//! `UNTIL`, `BYDAY` (including monthly ordinals like `2TU`/`-1FR`),
//! `BYMONTHDAY`, and `BYMONTH`.

use rustbird_core::{civil_from_days, days_from_civil, weekday_from_days};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
pub mod imip;
pub mod sync;
pub mod tz;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CalendarEvent {
    pub uid: String,
    pub summary: String,
    pub description: String,
    pub location: String,
    /// Epoch seconds (UTC); midnight for all-day events.
    pub start: i64,
    /// Epoch seconds; exclusive end for all-day events (next midnight).
    pub end: i64,
    pub all_day: bool,
    /// Raw `RRULE` value (without the property name), if recurring.
    pub rrule: Option<String>,
    /// IANA zone from `DTSTART;TZID=…` (normalized), if any. Recurrence
    /// expands in this zone's wall clock so times stay put across DST.
    pub tzid: Option<String>,
    /// Minutes before the start to fire a `VALARM` reminder (negative =
    /// after the start); `None` = no reminder.
    pub reminder_minutes: Option<i64>,
}

/// A `VTODO` task stored alongside events in a calendar.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CalendarTask {
    pub uid: String,
    pub summary: String,
    pub description: String,
    /// Due date/time (epoch seconds); `None` = no due date.
    pub due: Option<i64>,
    pub all_day: bool,
    pub completed: bool,
    pub priority: Option<u8>,
}

impl CalendarEvent {
    pub fn duration(&self) -> i64 {
        (self.end - self.start).max(0)
    }

    /// Occurrence start times in `[from, to)`, ascending. Recurring
    /// events are expanded (COUNT/UNTIL honoured from `DTSTART`).
    pub fn occurrences_between(&self, from: i64, to: i64) -> Vec<i64> {
        if self
            .rrule
            .as_deref()
            .map(|r| r.trim())
            .unwrap_or("")
            .is_empty()
        {
            return if self.start >= from && self.start < to {
                vec![self.start]
            } else {
                Vec::new()
            };
        }
        let Some(rule) = RRule::parse(self.rrule.as_deref().unwrap()) else {
            return if self.start >= from && self.start < to {
                vec![self.start]
            } else {
                Vec::new()
            };
        };
        // TZID events expand in wall-clock space so the local time
        // stays put across DST transitions; candidates convert back
        // to UTC instants (UNTIL bounds are UTC instants).
        if !self.all_day {
            if let Some(tzid) = self.tzid.as_deref() {
                if let Some(local_start) = tz::utc_to_local(tzid, self.start) {
                    let mut out = Vec::new();
                    let mut produced = 0usize;
                    let bound_local = tz::utc_to_local(tzid, to).unwrap_or(to) + 172_800;
                    rule.for_each_candidate(local_start, bound_local, |cand| {
                        let utc = tz::local_to_utc(tzid, cand).unwrap_or(cand);
                        if let Some(bound) = rule.until_bound {
                            if utc >= bound {
                                return false;
                            }
                        }
                        produced += 1;
                        if produced > 100_000 {
                            return false;
                        }
                        if let Some(count) = rule.count {
                            if produced > count {
                                return false;
                            }
                        }
                        if utc >= from && utc < to {
                            out.push(utc);
                        }
                        if let Some(count) = rule.count {
                            if produced >= count {
                                return false;
                            }
                        }
                        true
                    });
                    return out;
                }
            }
        }
        let mut out = Vec::new();
        let mut produced = 0usize;
        rule.for_each_candidate(self.start, to, |cand| {
            if let Some(bound) = rule.until_bound {
                if cand >= bound {
                    return false;
                }
            }
            produced += 1;
            if produced > 100_000 {
                return false;
            }
            if let Some(count) = rule.count {
                if produced > count {
                    return false;
                }
            }
            if cand >= from && cand < to {
                out.push(cand);
            }
            if let Some(count) = rule.count {
                if produced >= count {
                    return false;
                }
            }
            true
        });
        out
    }
}

// ------------------------------------------------------------------- RRULE
#[derive(Clone, Copy, Debug, PartialEq)]
enum Freq {
    Daily,
    Weekly,
    Monthly,
    Yearly,
}

#[derive(Clone, Copy, Debug)]
enum ByDay {
    /// Every such weekday (0=Sunday).
    Plain(u32),
    /// Nth (positive) or from-end (negative) such weekday in a month.
    Ordinal(i32, u32),
}

struct RRule {
    freq: Freq,
    interval: i64,
    count: Option<usize>,
    /// Exclusive upper bound on occurrence starts.
    until_bound: Option<i64>,
    byday: Vec<ByDay>,
    bymonth: Vec<u32>,
    bymonthday: Vec<i64>,
}

fn weekday_code(s: &str) -> Option<u32> {
    Some(match s {
        "SU" => 0,
        "MO" => 1,
        "TU" => 2,
        "WE" => 3,
        "TH" => 4,
        "FR" => 5,
        "SA" => 6,
        _ => return None,
    })
}

fn parse_byday_token(tok: &str) -> Option<ByDay> {
    let tok = tok.trim();
    if tok.len() < 2 {
        return None;
    }
    let (num, code) = tok.split_at(tok.len() - 2);
    let wd = weekday_code(code)?;
    if num.is_empty() {
        Some(ByDay::Plain(wd))
    } else {
        Some(ByDay::Ordinal(num.parse().ok()?, wd))
    }
}

impl RRule {
    fn parse(text: &str) -> Option<RRule> {
        let mut freq: Option<Freq> = None;
        let mut interval: i64 = 1;
        let mut count: Option<usize> = None;
        let mut until_bound: Option<i64> = None;
        let mut byday: Vec<ByDay> = Vec::new();
        let mut bymonth: Vec<u32> = Vec::new();
        let mut bymonthday: Vec<i64> = Vec::new();
        for part in text.split(';') {
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("FREQ") {
                freq = Some(match v.to_ascii_uppercase().as_str() {
                    "DAILY" => Freq::Daily,
                    "WEEKLY" => Freq::Weekly,
                    "MONTHLY" => Freq::Monthly,
                    "YEARLY" => Freq::Yearly,
                    _ => return None,
                });
            } else if k.eq_ignore_ascii_case("INTERVAL") {
                interval = v.parse::<i64>().ok().map(|i| i.max(1)).unwrap_or(1);
            } else if k.eq_ignore_ascii_case("COUNT") {
                count = v.parse::<usize>().ok();
            } else if k.eq_ignore_ascii_case("UNTIL") {
                until_bound = parse_dt_value(v)
                    .map(|(ts, all_day)| if all_day { ts + 86400 } else { ts + 1 });
            } else if k.eq_ignore_ascii_case("BYDAY") {
                byday = v.split(',').filter_map(parse_byday_token).collect();
            } else if k.eq_ignore_ascii_case("BYMONTH") {
                bymonth = v
                    .split(',')
                    .filter_map(|s| s.trim().parse::<u32>().ok())
                    .filter(|m| (1..=12).contains(m))
                    .collect();
            } else if k.eq_ignore_ascii_case("BYMONTHDAY") {
                bymonthday = v
                    .split(',')
                    .filter_map(|s| s.trim().parse::<i64>().ok())
                    .collect();
            }
        }
        Some(RRule {
            freq: freq?,
            interval,
            count,
            until_bound,
            byday,
            bymonth,
            bymonthday,
        })
    }

    /// Invoke `f` for each candidate occurrence start (>= `start`) in
    /// ascending order, while the period containing it starts before
    /// `to`. Stops when `f` returns false. No intermediate Vec is built,
    /// so callers can skip pre-window candidates without storing them.
    fn for_each_candidate<F: FnMut(i64) -> bool>(&self, start: i64, to: i64, mut f: F) {
        let start_day = start.div_euclid(86400);
        let tod = start - start_day * 86400;
        match self.freq {
            Freq::Daily => {
                let plain: Vec<u32> = self
                    .byday
                    .iter()
                    .map(|b| match b {
                        ByDay::Plain(w) => *w,
                        ByDay::Ordinal(_, w) => *w,
                    })
                    .collect();
                let mut k = 0i64;
                loop {
                    let day = start_day + k * self.interval;
                    let cand = day * 86400 + tod;
                    if cand >= to && k > 0 {
                        break;
                    }
                    if (plain.is_empty() || plain.contains(&(weekday_from_days(day) as u32)))
                        && !f(cand)
                    {
                        return;
                    }
                    k += 1;
                    if k > 100_000 {
                        break;
                    }
                }
            }
            Freq::Weekly => {
                let offsets: Vec<i64> = {
                    let mut v: Vec<i64> = self
                        .byday
                        .iter()
                        .filter_map(|b| match b {
                            ByDay::Plain(w) => Some((*w as i64 + 6) % 7),
                            _ => None,
                        })
                        .collect();
                    if v.is_empty() {
                        v.push((weekday_from_days(start_day) as i64 + 6) % 7);
                    }
                    v.sort_unstable();
                    v.dedup();
                    v
                };
                let week0 = start_day - (weekday_from_days(start_day) as i64 + 6) % 7;
                let mut w = 0i64;
                'outer: loop {
                    let ws = week0 + w * self.interval * 7;
                    if ws * 86400 + tod >= to && w > 0 {
                        break;
                    }
                    for off in &offsets {
                        let cand = (ws + off) * 86400 + tod;
                        if cand >= start && !f(cand) {
                            break 'outer;
                        }
                    }
                    w += 1;
                    if w > 100_000 {
                        break;
                    }
                }
            }
            Freq::Monthly => {
                let (sy, sm, _sd) = civil_from_days(start_day);
                let mut k = 0i64;
                'outer: loop {
                    let idx = sy * 12 + (sm as i64 - 1) + k * self.interval;
                    let (y, m) = (idx.div_euclid(12), idx.rem_euclid(12) as u32 + 1);
                    if days_from_civil(y, m, 1) * 86400 >= to && k > 0 {
                        break;
                    }
                    for d in self.month_days(y, m, start_day) {
                        let cand = d * 86400 + tod;
                        if cand >= start && !f(cand) {
                            break 'outer;
                        }
                    }
                    k += 1;
                    if k > 100_000 {
                        break;
                    }
                }
            }
            Freq::Yearly => {
                let (sy, sm, _sd) = civil_from_days(start_day);
                let months: Vec<u32> = if self.bymonth.is_empty() {
                    vec![sm]
                } else {
                    let mut v = self.bymonth.clone();
                    v.sort_unstable();
                    v.dedup();
                    v
                };
                let mut k = 0i64;
                'outer: loop {
                    let y = sy + k * self.interval;
                    if days_from_civil(y, 1, 1) * 86400 >= to && k > 0 {
                        break;
                    }
                    for &m in &months {
                        for d in self.month_days(y, m, start_day) {
                            let cand = d * 86400 + tod;
                            if cand >= start && !f(cand) {
                                break 'outer;
                            }
                        }
                    }
                    k += 1;
                    if k > 100_000 {
                        break;
                    }
                }
            }
        }
    }

    /// Days of month `m`/`y` matching the rule (default: `start`'s
    /// day-of-month, skipping months where it does not exist).
    fn month_days(&self, y: i64, m: u32, start_day: i64) -> Vec<i64> {
        let last = days_in_month(y, m);
        let first = days_from_civil(y, m, 1);
        let mut days = Vec::new();
        if !self.bymonthday.is_empty() {
            for &bd in &self.bymonthday {
                let dom = if bd > 0 { bd } else { last as i64 + bd + 1 };
                if dom >= 1 && dom <= last as i64 {
                    days.push(first + dom - 1);
                }
            }
        } else if !self.byday.is_empty() {
            for b in &self.byday {
                match *b {
                    ByDay::Plain(wd) => {
                        for dom in 1..=last {
                            let d = first + dom as i64 - 1;
                            if weekday_from_days(d) as u32 == wd {
                                days.push(d);
                            }
                        }
                    }
                    ByDay::Ordinal(n, wd) => {
                        let matches: Vec<i64> = (1..=last)
                            .map(|dom| first + dom as i64 - 1)
                            .filter(|d| weekday_from_days(*d) as u32 == wd)
                            .collect();
                        let pick = if n > 0 {
                            matches.get((n - 1) as usize).copied()
                        } else if n < 0 {
                            matches
                                .get(matches.len().saturating_sub((-n) as usize))
                                .copied()
                        } else {
                            None
                        };
                        if let Some(d) = pick {
                            days.push(d);
                        }
                    }
                }
            }
        } else {
            let (_y, _m, sd) = civil_from_days(start_day);
            if sd <= last {
                days.push(first + sd as i64 - 1);
            }
        }
        days.sort_unstable();
        days.dedup();
        days
    }
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    (days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1)) as u32
}

// -------------------------------------------------------------- date values
/// Parse `YYYYMMDD` (all-day) or `YYYYMMDDTHHMMSS[Z]`. Returns
/// (epoch seconds, is_date).
fn parse_dt_value(v: &str) -> Option<(i64, bool)> {
    let v = v.trim();
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if v.len() == 8 && digits(v) {
        let y: i64 = v[0..4].parse().ok()?;
        let m: u32 = v[4..6].parse().ok()?;
        let d: u32 = v[6..8].parse().ok()?;
        if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
            return None;
        }
        return Some((days_from_civil(y, m, d) * 86400, true));
    }
    let core = v.strip_suffix('Z').unwrap_or(v);
    if core.len() != 15 || &core[8..9] != "T" || !digits(&core[0..8]) || !digits(&core[9..15]) {
        return None;
    }
    let y: i64 = core[0..4].parse().ok()?;
    let m: u32 = core[4..6].parse().ok()?;
    let d: u32 = core[6..8].parse().ok()?;
    let hh: i64 = core[9..11].parse().ok()?;
    let mm: i64 = core[11..13].parse().ok()?;
    let ss: i64 = core[13..15].parse().ok()?;
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) || hh > 23 || mm > 59 || ss > 60 {
        return None;
    }
    Some((
        days_from_civil(y, m, d) * 86400 + hh * 3600 + mm * 60 + ss,
        false,
    ))
}

/// Convert a DTSTART/DTEND value+params to (UTC epoch, is_date, tzid):
/// `Z` suffix = UTC as-is; `TZID` param = that zone's wall clock;
/// floating = system local zone. Unknown zones fall back to the
/// naive value (previous behavior).
pub(crate) fn dt_to_epoch(
    value: &str,
    params: &HashMap<String, String>,
) -> Option<(i64, bool, Option<String>)> {
    let (naive, is_date) = parse_dt_value(value)?;
    if is_date {
        return Some((naive, true, None));
    }
    if value.trim().ends_with('Z') {
        return Some((naive, false, None));
    }
    if let Some(tzid) = params.get("TZID") {
        let norm = tz::normalize_tzid(tzid);
        return Some((
            tz::local_to_utc(&norm, naive).unwrap_or(naive),
            false,
            Some(norm),
        ));
    }
    let floating = tz::local_tzid()
        .and_then(|z| tz::local_to_utc(&z, naive))
        .unwrap_or(naive);
    Some((floating, false, None))
}

pub fn format_dt_value(ts: i64, all_day: bool) -> String {
    let (y, m, d) = civil_from_days(ts.div_euclid(86400));
    if all_day {
        format!("{:04}{:02}{:02}", y, m, d)
    } else {
        let tod = ts.rem_euclid(86400);
        format!(
            "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
            y,
            m,
            d,
            tod / 3600,
            (tod % 3600) / 60,
            tod % 60
        )
    }
}

/// Parse an iCalendar `DURATION` (`P1DT2H`, `PT30M`, `P1W`, …).
fn parse_duration(v: &str) -> Option<i64> {
    let v = v.trim();
    let (sign, rest) = if let Some(r) = v.strip_prefix('-') {
        (-1i64, r)
    } else {
        (1i64, v.strip_prefix('+').unwrap_or(v))
    };
    let rest = rest.strip_prefix('P')?;
    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut total: i64 = 0;
    let read_num = |s: &str, unit: char| -> Option<i64> {
        let (num, _) = s.split_once(unit)?;
        num.parse().ok()
    };
    if let Some(w) = date_part
        .strip_suffix('W')
        .and_then(|n| n.parse::<i64>().ok())
    {
        // `P1W` is the whole duration; mixed forms are invalid, but be lenient.
        total += w * 7 * 86400;
    } else {
        let mut dpart = date_part;
        if let Some(idx) = dpart.find('D') {
            total += dpart[..idx].parse::<i64>().ok()? * 86400;
            dpart = &dpart[idx + 1..];
        }
        if !dpart.is_empty() {
            // Year/month durations cannot be mapped to fixed seconds.
            return None;
        }
    }
    if let Some(t) = time_part {
        let mut t = t;
        for (unit, mult) in [('H', 3600i64), ('M', 60), ('S', 1)] {
            if let Some(idx) = t.find(unit) {
                let n: i64 = t[..idx].parse().ok()?;
                total += n * mult;
                t = &t[idx + 1..];
            }
        }
        if !t.is_empty() {
            return None;
        }
    }
    let _ = read_num;
    Some(sign * total)
}

// ------------------------------------------------------------------- parse
struct ParsedCalendar {
    pub name: Option<String>,
    pub events: Vec<CalendarEvent>,
    pub tasks: Vec<CalendarTask>,
}

pub(crate) fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') | Some('N') => out.push('\n'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

pub(crate) fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if (line.starts_with(' ') || line.starts_with('\t')) && !lines.is_empty() {
            let last = lines.len() - 1;
            lines[last].push_str(&line[1..]);
        } else {
            lines.push(line.to_string());
        }
    }
    lines
}

/// Split `NAME;PARAM=VAL;OTHER=x:value` into (name, params, value).
pub(crate) fn split_prop(line: &str) -> Option<(String, HashMap<String, String>, String)> {
    // First colon OUTSIDE a quoted parameter value: `CN="Bob: Smith"` must
    // not end the head.
    let mut in_quotes = false;
    let colon = line
        .char_indices()
        .find(|(_, c)| {
            if *c == '"' {
                in_quotes = !in_quotes;
            }
            !in_quotes && *c == ':'
        })
        .map(|(i, _)| i)?;
    let (head, value) = line.split_at(colon);
    let value = &value[1..];
    let mut parts = head.split(';');
    let name = parts.next()?.trim().to_ascii_uppercase();
    let mut params = HashMap::new();
    for p in parts {
        if let Some((k, v)) = p.split_once('=') {
            params.insert(
                k.trim().to_ascii_uppercase(),
                v.trim().trim_matches('"').to_string(),
            );
        }
    }
    Some((name, params, value.to_string()))
}

fn parse_ics(text: &str) -> Result<ParsedCalendar, String> {
    let mut name: Option<String> = None;
    let mut events: Vec<CalendarEvent> = Vec::new();
    let mut tasks: Vec<CalendarTask> = Vec::new();
    let mut cur: Option<CalendarEvent> = None;
    let mut cur_task: Option<CalendarTask> = None;
    let mut cur_duration: Option<i64> = None;
    let mut in_alarm = false;
    let mut saw_calendar = false;
    for line in unfold(text) {
        let upper = line.to_ascii_uppercase();
        if upper == "BEGIN:VCALENDAR" {
            saw_calendar = true;
            continue;
        }
        if upper == "BEGIN:VEVENT" {
            cur = Some(CalendarEvent::default());
            cur_duration = None;
            in_alarm = false;
            continue;
        }
        if upper == "END:VEVENT" {
            if let Some(mut ev) = cur.take() {
                if ev.end == 0 && ev.start != 0 {
                    ev.end = if let Some(d) = cur_duration {
                        ev.start + d
                    } else if ev.all_day {
                        ev.start + 86400
                    } else {
                        ev.start
                    };
                }
                if ev.uid.is_empty() {
                    ev.uid = format!("rustbird-imported-{}-{}", ev.start, events.len());
                }
                events.push(ev);
            }
            in_alarm = false;
            continue;
        }
        if upper == "BEGIN:VTODO" {
            cur_task = Some(CalendarTask::default());
            continue;
        }
        if upper == "END:VTODO" {
            if let Some(mut t) = cur_task.take() {
                if t.uid.is_empty() {
                    t.uid = format!("rustbird-task-{}-{}", t.due.unwrap_or(0), tasks.len());
                }
                tasks.push(t);
            }
            continue;
        }
        if upper == "BEGIN:VALARM" {
            in_alarm = true;
            continue;
        }
        if upper == "END:VALARM" {
            in_alarm = false;
            continue;
        }
        let Some((prop, params, value)) = split_prop(&line) else {
            continue;
        };
        if let Some(ev) = cur.as_mut() {
            if in_alarm {
                if prop == "TRIGGER" && ev.reminder_minutes.is_none() {
                    if let Some(secs) = parse_duration(value.trim()) {
                        // TRIGGER is relative to DTSTART; negative = before.
                        ev.reminder_minutes = Some(-secs / 60);
                    }
                }
                continue;
            }
            match prop.as_str() {
                "UID" => ev.uid = value.trim().to_string(),
                "SUMMARY" => ev.summary = unescape(&value),
                "DESCRIPTION" => ev.description = unescape(&value),
                "LOCATION" => ev.location = unescape(&value),
                "RRULE" => ev.rrule = Some(value.trim().to_string()),
                "DURATION" => cur_duration = parse_duration(value.trim()),
                "DTSTART" => {
                    if let Some((ts, is_date, tzid)) = dt_to_epoch(value.trim(), &params) {
                        ev.start = ts;
                        ev.tzid = tzid;
                        ev.all_day = is_date
                            || params
                                .get("VALUE")
                                .map(|v| v.eq_ignore_ascii_case("DATE"))
                                .unwrap_or(false);
                    }
                }
                "DTEND" => {
                    if let Some((ts, _, _)) = dt_to_epoch(value.trim(), &params) {
                        ev.end = ts;
                    }
                }
                _ => {}
            }
            continue;
        }
        if let Some(t) = cur_task.as_mut() {
            match prop.as_str() {
                "UID" => t.uid = value.trim().to_string(),
                "SUMMARY" => t.summary = unescape(&value),
                "DESCRIPTION" => t.description = unescape(&value),
                "STATUS" => t.completed = value.trim().eq_ignore_ascii_case("COMPLETED"),
                "PRIORITY" => t.priority = value.trim().parse().ok(),
                "DUE" => {
                    if let Some((ts, is_date, _)) = dt_to_epoch(value.trim(), &params) {
                        t.due = Some(ts);
                        t.all_day = is_date
                            || params
                                .get("VALUE")
                                .map(|v| v.eq_ignore_ascii_case("DATE"))
                                .unwrap_or(false);
                    }
                }
                "COMPLETED" => t.completed = true,
                _ => {}
            }
            continue;
        }
        if prop == "X-WR-CALNAME" {
            name = Some(unescape(value.trim()));
        }
    }
    if !saw_calendar && events.is_empty() && tasks.is_empty() {
        return Err("not an iCalendar file (no VCALENDAR/VEVENT/VTODO found)".into());
    }
    Ok(ParsedCalendar {
        name,
        events,
        tasks,
    })
}

// ------------------------------------------------------------------- build
pub(crate) fn fold_line(line: &str) -> Vec<String> {
    // RFC 5545: content lines SHOULD NOT exceed 75 octets.
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_bytes = 0usize;
    for ch in line.chars() {
        let n = ch.len_utf8();
        if cur_bytes + n > 75 && !cur.is_empty() {
            out.push(cur);
            cur = String::from(" ");
            cur_bytes = 1;
        }
        cur.push(ch);
        cur_bytes += n;
    }
    out.push(cur);
    out
}

#[cfg(test)]
fn build_ics(name: &str, events: &[CalendarEvent]) -> String {
    build_ics_full(name, events, &[])
}

fn build_ics_full(name: &str, events: &[CalendarEvent], tasks: &[CalendarTask]) -> String {
    let mut sorted: Vec<&CalendarEvent> = events.iter().collect();
    sorted.sort_by_key(|e| (e.start, e.uid.clone()));
    let mut lines: Vec<String> = vec![
        "BEGIN:VCALENDAR".into(),
        "VERSION:2.0".into(),
        "PRODID:-//Rustbird//Calendar//EN".into(),
        "CALSCALE:GREGORIAN".into(),
        format!("X-WR-CALNAME:{}", escape(name)),
    ];
    for ev in sorted {
        let end = if ev.end > ev.start {
            ev.end
        } else if ev.all_day {
            ev.start + 86400
        } else {
            ev.start
        };
        lines.push("BEGIN:VEVENT".into());
        lines.push(format!("UID:{}", ev.uid));
        lines.push(format!("DTSTAMP:{}", format_dt_value(ev.start, false)));
        if ev.all_day {
            lines.push(format!(
                "DTSTART;VALUE=DATE:{}",
                format_dt_value(ev.start, true)
            ));
            lines.push(format!("DTEND;VALUE=DATE:{}", format_dt_value(end, true)));
        } else if let Some(tzid) = ev.tzid.as_deref().filter(|t| !t.is_empty()) {
            let wall = |ts: i64| format_dt_value(ts, false).trim_end_matches('Z').to_string();
            let start_wall = tz::utc_to_local(tzid, ev.start).map(wall);
            let end_wall = tz::utc_to_local(tzid, end).map(wall);
            match (start_wall, end_wall) {
                (Some(s), Some(e)) => {
                    lines.push(format!("DTSTART;TZID={}:{}", tzid, s));
                    lines.push(format!("DTEND;TZID={}:{}", tzid, e));
                }
                _ => {
                    lines.push(format!("DTSTART:{}", format_dt_value(ev.start, false)));
                    lines.push(format!("DTEND:{}", format_dt_value(end, false)));
                }
            }
        } else {
            lines.push(format!("DTSTART:{}", format_dt_value(ev.start, false)));
            lines.push(format!("DTEND:{}", format_dt_value(end, false)));
        }
        lines.push(format!("SUMMARY:{}", escape(&ev.summary)));
        if !ev.location.is_empty() {
            lines.push(format!("LOCATION:{}", escape(&ev.location)));
        }
        if !ev.description.is_empty() {
            lines.push(format!("DESCRIPTION:{}", escape(&ev.description)));
        }
        if let Some(rr) = &ev.rrule {
            if !rr.trim().is_empty() {
                lines.push(format!("RRULE:{}", rr.trim()));
            }
        }
        if let Some(m) = ev.reminder_minutes {
            let trigger = if m >= 0 {
                format!("-PT{}M", m)
            } else {
                format!("PT{}M", -m)
            };
            lines.push("BEGIN:VALARM".into());
            lines.push("ACTION:DISPLAY".into());
            lines.push(format!("DESCRIPTION:{}", escape(&ev.summary)));
            lines.push(format!("TRIGGER:{}", trigger));
            lines.push("END:VALARM".into());
        }
        lines.push("END:VEVENT".into());
    }
    let mut sorted_tasks: Vec<&CalendarTask> = tasks.iter().collect();
    sorted_tasks.sort_by_key(|t| (t.due.unwrap_or(i64::MAX), t.uid.clone()));
    for t in sorted_tasks {
        lines.push("BEGIN:VTODO".into());
        lines.push(format!("UID:{}", t.uid));
        lines.push(format!(
            "DTSTAMP:{}",
            format_dt_value(t.due.unwrap_or(0), false)
        ));
        lines.push(format!("SUMMARY:{}", escape(&t.summary)));
        if !t.description.is_empty() {
            lines.push(format!("DESCRIPTION:{}", escape(&t.description)));
        }
        if let Some(due) = t.due {
            if t.all_day {
                lines.push(format!("DUE;VALUE=DATE:{}", format_dt_value(due, true)));
            } else {
                lines.push(format!("DUE:{}", format_dt_value(due, false)));
            }
        }
        if let Some(p) = t.priority {
            lines.push(format!("PRIORITY:{}", p));
        }
        if t.completed {
            lines.push("STATUS:COMPLETED".into());
            lines.push(format!(
                "COMPLETED:{}",
                format_dt_value(t.due.unwrap_or(0), false)
            ));
        } else {
            lines.push("STATUS:NEEDS-ACTION".into());
        }
        lines.push("END:VTODO".into());
    }
    lines.push("END:VCALENDAR".into());
    let mut out = String::new();
    for line in &lines {
        for folded in fold_line(line) {
            out.push_str(&folded);
            out.push_str("\r\n");
        }
    }
    out
}

// ------------------------------------------------------------------- store
#[derive(Clone, Debug)]
pub struct StoredCalendar {
    /// Filename stem under `<profile>/Calendars/`.
    pub id: String,
    pub name: String,
    pub events: Vec<CalendarEvent>,
    pub tasks: Vec<CalendarTask>,
}

pub fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "calendar".into()
    } else {
        trimmed.to_string()
    }
}

/// One `.ics` file per calendar in `<profile_dir>/Calendars/`.
pub struct CalendarStore {
    profile_dir: PathBuf,
    dir: PathBuf,
}

impl CalendarStore {
    pub fn new(profile_dir: &Path) -> CalendarStore {
        CalendarStore {
            profile_dir: profile_dir.to_path_buf(),
            dir: profile_dir.join("Calendars"),
        }
    }

    pub fn list(&self) -> Vec<StoredCalendar> {
        let _ = std::fs::create_dir_all(&self.dir);
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().map(|e| e == "ics").unwrap_or(false) {
                    if let Ok(bytes) =
                        rustbird_core::secure::read_profile_bytes(&self.profile_dir, &path)
                    {
                        if let Ok(text) = String::from_utf8(bytes) {
                            if let Ok(parsed) = parse_ics(&text) {
                                let id = path
                                    .file_stem()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "calendar".into());
                                let name = parsed.name.clone().unwrap_or_else(|| id.clone());
                                out.push(StoredCalendar {
                                    id,
                                    name,
                                    events: parsed.events,
                                    tasks: parsed.tasks,
                                });
                            }
                        }
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn ensure_default(&self) -> StoredCalendar {
        let mut cals = self.list();
        if let Some(first) = cals.first() {
            return first.clone();
        }
        let cal = StoredCalendar {
            id: "calendar".into(),
            name: "Calendar".into(),
            events: Vec::new(),
            tasks: Vec::new(),
        };
        let _ = self.save(&cal);
        cals.push(cal.clone());
        cal
    }

    pub fn create(&self, name: &str) -> StoredCalendar {
        let base = slugify(name);
        let mut id = base.clone();
        let mut n = 2;
        while self.path_for(&id).exists() {
            id = format!("{}-{}", base, n);
            n += 1;
        }
        let cal = StoredCalendar {
            id,
            name: name.trim().to_string(),
            events: Vec::new(),
            tasks: Vec::new(),
        };
        let _ = self.save(&cal);
        cal
    }

    pub fn delete(&self, id: &str) {
        let _ = std::fs::remove_file(self.path_for(&slugify(id)));
    }

    pub fn save(&self, cal: &StoredCalendar) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let text = build_ics_full(&cal.name, &cal.events, &cal.tasks);
        rustbird_core::secure::write_profile_bytes(
            &self.profile_dir,
            &self.path_for(&cal.id),
            text.as_bytes(),
            true,
        )
        .map_err(|e| e.to_string())
    }

    /// Merge events and tasks from ICS text into calendar `id` (by UID).
    /// Returns the number of events and tasks imported.
    pub fn import_into(&self, id: &str, ics_text: &str) -> Result<usize, String> {
        let parsed = parse_ics(ics_text)?;
        let mut cals = self.list();
        let idx = cals
            .iter()
            .position(|c| c.id == id)
            .ok_or_else(|| format!("no such calendar: {}", id))?;
        let n = parsed.events.len() + parsed.tasks.len();
        for ev in parsed.events {
            if let Some(existing) = cals[idx].events.iter_mut().find(|e| e.uid == ev.uid) {
                *existing = ev;
            } else {
                cals[idx].events.push(ev);
            }
        }
        for task in parsed.tasks {
            if let Some(existing) = cals[idx].tasks.iter_mut().find(|t| t.uid == task.uid) {
                *existing = task;
            } else {
                cals[idx].tasks.push(task);
            }
        }
        self.save(&cals[idx])?;
        Ok(n)
    }

    /// Remove the event with this UID from the first calendar holding it
    /// (iMIP cancel). Returns whether an event was removed.
    pub fn remove_event(&self, uid: &str) -> bool {
        let mut cals = self.list();
        for c in cals.iter_mut() {
            let before = c.events.len();
            c.events.retain(|e| e.uid != uid);
            if c.events.len() != before {
                let _ = self.save(c);
                return true;
            }
        }
        false
    }

    pub fn export(&self, id: &str) -> Result<String, String> {
        let cal = self
            .list()
            .into_iter()
            .find(|c| c.id == id)
            .ok_or_else(|| format!("no such calendar: {}", id))?;
        Ok(build_ics_full(&cal.name, &cal.events, &cal.tasks))
    }

    fn path_for(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{}.ics", slugify(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(y: i64, m: u32, d: u32, hh: i64, mm: i64) -> i64 {
        days_from_civil(y, m, d) * 86400 + hh * 3600 + mm * 60
    }

    #[test]
    fn parse_basic_event() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:a1\r\nDTSTART:20260105T093000Z\r\nDTEND:20260105T103000Z\r\nSUMMARY:Team\\, sync\\; weekly\r\nLOCATION:Room 4\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let parsed = parse_ics(ics).unwrap();
        assert_eq!(parsed.events.len(), 1);
        let ev = &parsed.events[0];
        assert_eq!(ev.uid, "a1");
        assert_eq!(ev.summary, "Team, sync; weekly");
        assert_eq!(ev.start, ts(2026, 1, 5, 9, 30));
        assert_eq!(ev.end, ts(2026, 1, 5, 10, 30));
        assert!(!ev.all_day);
    }

    #[test]
    fn parse_all_day_and_duration() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:d1\nDTSTART;VALUE=DATE:20260214\nSUMMARY:Holiday\nEND:VEVENT\nBEGIN:VEVENT\nUID:d2\nDTSTART:20260214T120000Z\nDURATION:PT90M\nSUMMARY:Lunch\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(ics).unwrap();
        assert!(parsed.events[0].all_day);
        assert_eq!(parsed.events[0].end - parsed.events[0].start, 86400);
        assert_eq!(parsed.events[1].duration(), 5400);
    }

    #[test]
    fn roundtrip_build_parse() {
        let ev = CalendarEvent {
            uid: "u1".into(),
            summary: "Long title ".repeat(20),
            description: "Line one\nLine two; with, punctuation".into(),
            location: "Office".into(),
            start: ts(2026, 3, 1, 8, 0),
            end: ts(2026, 3, 1, 9, 0),
            all_day: false,
            rrule: Some("FREQ=WEEKLY;BYDAY=MO,WE".into()),
            tzid: None,
            reminder_minutes: None,
        };
        let text = build_ics("Work", std::slice::from_ref(&ev));
        assert!(text.lines().all(|l| l.len() <= 76));
        let parsed = parse_ics(&text).unwrap();
        assert_eq!(parsed.name.as_deref(), Some("Work"));
        assert_eq!(parsed.events, vec![ev]);
    }

    #[test]
    fn tzid_parse_and_roundtrip() {
        if tz::local_to_utc("Europe/Berlin", ts(2026, 1, 15, 9, 0)).is_none() {
            eprintln!("skipping: no system IANA zoneinfo database");
            return;
        }
        // Winter CET (+1): 09:00 Berlin = 08:00Z. Summer CEST (+2): 07:00Z.
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:w1\nDTSTART;TZID=Europe/Berlin:20260115T090000\nDTEND;TZID=Europe/Berlin:20260115T100000\nSUMMARY:Winter\nEND:VEVENT\nBEGIN:VEVENT\nUID:s1\nDTSTART;TZID=Europe/Berlin:20260715T090000\nSUMMARY:Summer\nEND:VEVENT\nEND:VCALENDAR\n";
        let parsed = parse_ics(ics).unwrap();
        assert_eq!(parsed.events[0].start, ts(2026, 1, 15, 8, 0));
        assert_eq!(parsed.events[0].end, ts(2026, 1, 15, 9, 0));
        assert_eq!(parsed.events[0].tzid.as_deref(), Some("Europe/Berlin"));
        assert_eq!(parsed.events[1].start, ts(2026, 7, 15, 7, 0));
        // Roundtrip through build_ics keeps TZID + wall time.
        let text = build_ics("Z", &parsed.events);
        assert!(
            text.contains("DTSTART;TZID=Europe/Berlin:20260115T090000"),
            "{text}"
        );
        assert!(
            text.contains("DTSTART;TZID=Europe/Berlin:20260715T090000"),
            "{text}"
        );
        let reparsed = parse_ics(&text).unwrap();
        assert_eq!(reparsed.events, parsed.events);
    }

    #[test]
    fn tzid_recurrence_stays_at_wall_clock_across_dst() {
        if tz::local_to_utc("Europe/Berlin", ts(2026, 1, 15, 9, 0)).is_none() {
            eprintln!("skipping: no system IANA zoneinfo database");
            return;
        }
        // Mondays 09:00 Berlin; DST starts Sun 2026-03-29.
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:dst\nDTSTART;TZID=Europe/Berlin:20260323T090000\nDTEND;TZID=Europe/Berlin:20260323T100000\nRRULE:FREQ=WEEKLY;COUNT=3\nSUMMARY:Weekly\nEND:VEVENT\nEND:VCALENDAR\n";
        let ev = parse_ics(ics).unwrap().events.into_iter().next().unwrap();
        let occ = ev.occurrences_between(0, ts(2026, 5, 1, 0, 0));
        assert_eq!(occ.len(), 3);
        assert_eq!(occ[0], ts(2026, 3, 23, 8, 0), "CET week");
        assert_eq!(
            occ[1],
            ts(2026, 3, 30, 7, 0),
            "CEST week: 09:00 wall = 07:00Z"
        );
        assert_eq!(occ[2], ts(2026, 4, 6, 7, 0));
    }

    #[test]
    fn floating_uses_system_local_zone() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:f1\nDTSTART:20260115T090000\nSUMMARY:Floating\nEND:VEVENT\nEND:VCALENDAR\n";
        let ev = parse_ics(ics).unwrap().events.into_iter().next().unwrap();
        let naive = ts(2026, 1, 15, 9, 0);
        let expected = tz::local_tzid()
            .and_then(|z| tz::local_to_utc(&z, naive))
            .unwrap_or(naive);
        assert_eq!(ev.start, expected);
        assert_eq!(ev.tzid, None);
    }

    #[test]
    fn rrule_daily_count() {
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Standup".into(),
            start: ts(2026, 1, 5, 9, 0),
            end: ts(2026, 1, 5, 9, 15),
            rrule: Some("FREQ=DAILY;COUNT=3".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(0, ts(2026, 2, 1, 0, 0));
        assert_eq!(occ.len(), 3);
        assert_eq!(occ[0], ts(2026, 1, 5, 9, 0));
        assert_eq!(occ[2], ts(2026, 1, 7, 9, 0));
    }

    #[test]
    fn rrule_weekly_byday_and_until() {
        // 2026-01-05 is a Monday.
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Gym".into(),
            start: ts(2026, 1, 5, 18, 0),
            end: ts(2026, 1, 5, 19, 0),
            rrule: Some("FREQ=WEEKLY;BYDAY=MO,WE;UNTIL=20260114".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(0, ts(2026, 3, 1, 0, 0));
        assert_eq!(
            occ,
            vec![
                ts(2026, 1, 5, 18, 0),
                ts(2026, 1, 7, 18, 0),
                ts(2026, 1, 12, 18, 0),
                ts(2026, 1, 14, 18, 0)
            ]
        );
    }

    #[test]
    fn rrule_monthly_ordinal() {
        // Second Tuesday: 2026-01-13; second Tuesday of Feb 2026 is Feb 10.
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Review".into(),
            start: ts(2026, 1, 13, 10, 0),
            end: ts(2026, 1, 13, 11, 0),
            rrule: Some("FREQ=MONTHLY;BYDAY=2TU;COUNT=2".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(0, ts(2026, 6, 1, 0, 0));
        assert_eq!(occ, vec![ts(2026, 1, 13, 10, 0), ts(2026, 2, 10, 10, 0)]);
    }

    #[test]
    fn rrule_monthly_default_day_skips_short_months() {
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Payday-ish".into(),
            start: ts(2026, 1, 31, 9, 0),
            end: ts(2026, 1, 31, 10, 0),
            rrule: Some("FREQ=MONTHLY;COUNT=3".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(0, ts(2026, 8, 1, 0, 0));
        assert_eq!(
            occ,
            vec![
                ts(2026, 1, 31, 9, 0),
                ts(2026, 3, 31, 9, 0),
                ts(2026, 5, 31, 9, 0)
            ]
        );
    }

    #[test]
    fn rrule_yearly() {
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Anniversary".into(),
            start: ts(2025, 6, 15, 12, 0),
            end: ts(2025, 6, 15, 13, 0),
            rrule: Some("FREQ=YEARLY;COUNT=2".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(0, ts(2028, 1, 1, 0, 0));
        assert_eq!(occ, vec![ts(2025, 6, 15, 12, 0), ts(2026, 6, 15, 12, 0)]);
    }

    #[test]
    fn occurrences_window_excludes_outside() {
        let ev = CalendarEvent {
            uid: "r".into(),
            summary: "Daily".into(),
            start: ts(2026, 1, 1, 9, 0),
            end: ts(2026, 1, 1, 10, 0),
            rrule: Some("FREQ=DAILY".into()),
            ..Default::default()
        };
        let occ = ev.occurrences_between(ts(2026, 1, 3, 0, 0), ts(2026, 1, 5, 0, 0));
        assert_eq!(occ, vec![ts(2026, 1, 3, 9, 0), ts(2026, 1, 4, 9, 0)]);
    }

    #[test]
    fn store_create_import_export() {
        let dir = std::env::temp_dir().join(format!("rustbird-cal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(&dir);
        let cal = store.create("My Work Calendar");
        assert_eq!(cal.id, "my-work-calendar");
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:x1\nDTSTART:20260105T090000Z\nSUMMARY:A\nEND:VEVENT\nEND:VCALENDAR\n";
        assert_eq!(store.import_into(&cal.id, ics).unwrap(), 1);
        // Re-import replaces by UID instead of duplicating.
        assert_eq!(store.import_into(&cal.id, ics).unwrap(), 1);
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].events.len(), 1);
        let exported = store.export(&cal.id).unwrap();
        assert!(exported.contains("SUMMARY:A"));
        store.delete(&cal.id);
        assert!(store.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_and_builds_tasks_and_alarms() {
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:e1\nDTSTART:20260105T090000Z\nDTEND:20260105T100000Z\nSUMMARY:Standup\nBEGIN:VALARM\nACTION:DISPLAY\nDESCRIPTION:Reminder\nTRIGGER:-PT15M\nEND:VALARM\nEND:VEVENT\nBEGIN:VTODO\nUID:t1\nSUMMARY:Pay invoice\nDUE;VALUE=DATE:20260110\nPRIORITY:1\nSTATUS:NEEDS-ACTION\nEND:VTODO\nBEGIN:VTODO\nUID:t2\nSUMMARY:Done thing\nDUE:20260111T120000Z\nSTATUS:COMPLETED\nEND:VTODO\nEND:VCALENDAR\n";
        let parsed = parse_ics(ics).unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert_eq!(parsed.events[0].reminder_minutes, Some(15));
        assert_eq!(parsed.tasks.len(), 2);
        assert_eq!(parsed.tasks[0].uid, "t1");
        assert_eq!(parsed.tasks[0].summary, "Pay invoice");
        assert_eq!(
            parsed.tasks[0].due,
            Some(days_from_civil(2026, 1, 10) * 86400)
        );
        assert!(parsed.tasks[0].all_day);
        assert_eq!(parsed.tasks[0].priority, Some(1));
        assert!(!parsed.tasks[0].completed);
        assert!(parsed.tasks[1].completed);
        assert_eq!(parsed.tasks[1].due, Some(ts(2026, 1, 11, 12, 0)));

        let text = build_ics_full("Work", &parsed.events, &parsed.tasks);
        assert!(text.contains("BEGIN:VALARM"));
        assert!(text.contains("TRIGGER:-PT15M"));
        assert!(text.contains("BEGIN:VTODO"));
        assert!(text.contains("STATUS:COMPLETED"));
        let round = parse_ics(&text).unwrap();
        assert_eq!(round.events[0].reminder_minutes, Some(15));
        assert_eq!(round.tasks.len(), 2);
        assert_eq!(round.tasks[0].summary, "Pay invoice");
        assert!(round.tasks[1].completed);
    }

    #[test]
    fn remove_event_by_uid() {
        let dir = std::env::temp_dir().join(format!("rustbird-cal-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = CalendarStore::new(&dir);
        let cal = store.ensure_default();
        let ics = "BEGIN:VCALENDAR\nBEGIN:VEVENT\nUID:rm-1\nDTSTART:20260105T090000Z\nSUMMARY:Gone\nEND:VEVENT\nEND:VCALENDAR\n";
        store.import_into(&cal.id, ics).unwrap();
        assert!(store.remove_event("rm-1"));
        assert!(!store.remove_event("rm-1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
